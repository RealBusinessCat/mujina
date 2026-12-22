// SPDX-License-Identifier: GPL-3.0-or-later

//! Two-stage chain-then-chip autotuner for the Antminer S9.
//!
//! # Algorithm
//!
//! Naive chip-first autotuners push strong chips up while weak chips on the
//! same shared voltage domain brown out, causing long-run hashrate drift and
//! oscillation. This module tunes **chains first, then chips**, and locks the
//! converged profile so 24+ hour runs stay steady:
//!
//! 1. **Stage 1 (Chain sweep, baseline first):** Each chain first measures
//!    its starting operating point (the configured voltage and base
//!    frequency) over a long, low-noise window and records it as the
//!    reference to beat. It then measures a bounded coarse grid around that
//!    point (always including 8.20 V), re-measures the best candidates and
//!    averages them, and adopts a new point only if it beats the baseline by
//!    more than measurement noise. Candidates are rejected on duplicate and
//!    hardware-error *rates* over the whole window, never on a single stray
//!    event, and measured hashrate is capped against physical nominal so a
//!    lucky window cannot win. Efficiency is scored with a self-contained S9
//!    wall-power model `(fixed_overhead + k * V^2 * f) / TH` that includes
//!    the control board, fans, and PSU losses.
//! 2. **Stage 2 (Statistical chip trim & final guard):** Starting from each
//!    chain's Stage 1 point, accumulate per-chip counters over long windows
//!    (cumulative across passes while a chip is unchanged). A chip is trimmed
//!    down only when it lags the frequency-normalized chain median by more
//!    than three Poisson standard deviations, or shows a sustained
//!    error/duplicate rate, and down-trims are bounded to a few steps unless
//!    the chip keeps hard-erroring. Strong, clean chips at or above the
//!    median may be nudged up on their own merit. After trimming, the final
//!    profile is measured again and compared with the baseline; if it is
//!    worse on J/TH or loses unreasonable hashrate, the chain reverts to its
//!    best Stage 1 point (or the baseline). The chosen profile is saved
//!    atomically and **locked** so the tuner stops hunting.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use tracing::{info, warn};

use super::FREQ_RANGE_MHZ;
use super::pic::Voltage;
use super::thread::ChipStats;
use crate::api_client::types::{AutotunerChainStatus, AutotunerStatus};
use crate::asic::bm1387::{EXPECTED_CHIPS_ON_CHAIN, NUM_CORES_ON_CHIP};

/// Default path for the persisted autotuner profile.
pub const DEFAULT_PROFILE_PATH: &str = "/boot/mujina-tune.conf";

/// Current on-disk profile format version.
pub const PROFILE_VERSION: u32 = 1;

/// Maximum accepted profile file size in bytes (16 KiB).
pub const MAX_PROFILE_BYTES: usize = 16 * 1024;

/// Maximum accepted profile line count.
pub const MAX_PROFILE_LINES: usize = 512;

/// Minimum allowed voltage in millivolts (matches `pic::Voltage::MIN_VOLTS`).
pub const MIN_VOLTAGE_MV: u32 = 8_000;

/// Maximum allowed voltage in millivolts (matches `pic::Voltage::MAX_VOLTS`).
pub const MAX_VOLTAGE_MV: u32 = 9_200;

/// Hard die temperature ceiling for autotuning (10 C below the 85 C cutoff).
pub const MAX_AUTOTUNE_DIE_C: f32 = 75.0;

/// Hard PCB temperature ceiling for autotuning (10 C below the 75 C cutoff).
pub const MAX_AUTOTUNE_PCB_C: f32 = 65.0;

/// Rig-wide fixed wall-power overhead in watts (control board, fans, PSU
/// conversion losses). About 25-30 W per chain on a three-chain S9.
pub const S9_FIXED_OVERHEAD_W: f64 = 80.0;

/// Reference voltage always included in the Stage 1 grid, in millivolts.
pub const REFERENCE_VOLTAGE_MV: u32 = 8_200;

/// Counter for unique temporary filenames during atomic saves.
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Startup autotuner policy controlled by `MUJINA_S9_AUTOTUNE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AutotunePolicy {
    /// Disabled (default): manual environment settings apply unchanged.
    #[default]
    Off,
    /// Load saved profile if valid for active chains; otherwise tune and save.
    Auto,
    /// Ignore any saved profile, run a fresh two-stage tune, and overwrite.
    Force,
}

impl AutotunePolicy {
    /// Parse from `MUJINA_S9_AUTOTUNE`.
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" | "0" | "false" | "disabled" => Ok(Self::Off),
            "auto" | "1" | "true" | "on" => Ok(Self::Auto),
            "force" | "retune" => Ok(Self::Force),
            _ => bail!("expected off, auto, or force, got {raw:?}"),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Auto => "auto",
            Self::Force => "force",
        }
    }
}

/// Optimization objective controlled by `MUJINA_S9_AUTOTUNE_MODE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AutotuneMode {
    /// Minimize J/TH proxy while keeping zero duplicates and zero HW errors.
    #[default]
    Efficiency,
    /// Favor higher clean throughput while still penalizing inefficient over-volting.
    Balanced,
}

impl AutotuneMode {
    /// Parse from `MUJINA_S9_AUTOTUNE_MODE`.
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "efficiency" | "eff" => Ok(Self::Efficiency),
            "balanced" | "bal" => Ok(Self::Balanced),
            _ => bail!("expected efficiency or balanced, got {raw:?}"),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Efficiency => "efficiency",
            Self::Balanced => "balanced",
        }
    }
}

/// Overall autotuner lifecycle stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutotunerStage {
    Disabled,
    Stage1ChainSweep,
    Stage2ChipTrim,
    Locked,
}

impl AutotunerStage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Stage1ChainSweep => "stage1_chain_sweep",
            Self::Stage2ChipTrim => "stage2_chip_trim",
            Self::Locked => "locked",
        }
    }
}

/// Hardware action emitted by the autotuner for the board monitor to apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TuneAction {
    /// Update a chain's PIC DC-DC voltage in millivolts.
    SetChainVoltage { chain: u8, voltage_mv: u32 },
    /// Broadcast a new base PLL frequency (MHz) to all chips on a chain.
    SetChainFreq { chain: u8, freq_mhz: u32 },
    /// Set a single chip's PLL frequency (MHz) via unicast write.
    SetChipFreq { chain: u8, chip: u8, freq_mhz: u32 },
}

/// Point-in-time telemetry snapshot for one chain fed into [`Autotuner::tick`].
#[derive(Debug, Clone)]
pub struct ChainSnapshot {
    pub chain: u8,
    pub running: bool,
    pub hashing: bool,
    pub chip_count: usize,
    pub die_temp_c: Option<f32>,
    pub pcb_temp_c: Option<f32>,
    pub chips: [ChipStats; EXPECTED_CHIPS_ON_CHAIN],
}

/// Configuration for the two-stage autotuner.
#[derive(Debug, Clone, PartialEq)]
pub struct AutotunerConfig {
    pub policy: AutotunePolicy,
    pub mode: AutotuneMode,
    pub profile_path: PathBuf,
    pub min_voltage_mv: u32,
    pub max_voltage_mv: u32,
    pub voltage_step_mv: u32,
    pub min_freq_mhz: u32,
    pub max_freq_mhz: u32,
    pub stage1_freq_step_mhz: u32,
    pub stage2_chip_step_mhz: u32,
    pub max_chip_trim_down_mhz: u32,
    pub max_chip_nudge_up_mhz: u32,
    pub die_ceiling_c: f32,
    pub pcb_ceiling_c: f32,
    pub settle_duration: Duration,
    pub stage1_window: Duration,
    pub stage2_window: Duration,
    pub max_stage2_passes: usize,
    pub chip_difficulty: u32,
    pub min_efficiency_ratio: f64,
    pub min_valid_nonces_stage1: u64,
    pub max_nudge_batch: usize,
    pub board_drop_rollback_ratio: f64,
    pub lagging_chip_ratio: f64,
    pub strong_chip_ratio: f64,
    /// Rig-wide fixed wall overhead (control board, fans, PSU losses), watts.
    pub fixed_overhead_w: f64,
    /// Duplicate rate above which a Stage 1 window is rejected.
    pub max_duplicate_rate: f64,
    /// Hardware-error rate above which a Stage 1 window is rejected.
    pub max_hw_error_rate: f64,
    /// Relative J/TH improvement over the baseline required to adopt a point.
    pub baseline_margin: f64,
    /// Poisson z-score below which a chip counts as significantly lagging.
    pub trim_z_score: f64,
    /// Maximum ordinary down-trim steps per chip in Stage 2.
    pub max_down_steps: u32,
    /// Final-guard window measured after Stage 2, before locking.
    pub verify_window: Duration,
}

impl AutotunerConfig {
    /// Build a safe default configuration for the given policy and mode.
    pub fn for_mode(
        policy: AutotunePolicy,
        mode: AutotuneMode,
        profile_path: PathBuf,
        target_temp_c: f32,
        chip_difficulty: u32,
    ) -> Self {
        let die_ceiling_c = (target_temp_c + 10.0).clamp(55.0, MAX_AUTOTUNE_DIE_C);
        match mode {
            AutotuneMode::Efficiency => Self {
                policy,
                mode,
                profile_path,
                min_voltage_mv: 8_000,
                max_voltage_mv: 8_600,
                voltage_step_mv: 100,
                min_freq_mhz: 350,
                max_freq_mhz: 525,
                stage1_freq_step_mhz: 25,
                stage2_chip_step_mhz: 12,
                max_chip_trim_down_mhz: 100,
                max_chip_nudge_up_mhz: 24,
                die_ceiling_c,
                pcb_ceiling_c: MAX_AUTOTUNE_PCB_C,
                settle_duration: Duration::from_secs(10),
                stage1_window: Duration::from_secs(120),
                stage2_window: Duration::from_secs(300),
                max_stage2_passes: 8,
                chip_difficulty: chip_difficulty.max(1),
                min_efficiency_ratio: 0.90,
                min_valid_nonces_stage1: 10,
                max_nudge_batch: 4,
                board_drop_rollback_ratio: 0.98,
                lagging_chip_ratio: 0.75,
                strong_chip_ratio: 1.05,
                fixed_overhead_w: S9_FIXED_OVERHEAD_W,
                max_duplicate_rate: 0.015,
                max_hw_error_rate: 0.005,
                baseline_margin: 0.02,
                trim_z_score: 3.0,
                max_down_steps: 3,
                verify_window: Duration::from_secs(120),
            },
            AutotuneMode::Balanced => Self {
                policy,
                mode,
                profile_path,
                min_voltage_mv: 8_100,
                max_voltage_mv: 8_900,
                voltage_step_mv: 100,
                min_freq_mhz: 400,
                max_freq_mhz: 575,
                stage1_freq_step_mhz: 25,
                stage2_chip_step_mhz: 12,
                max_chip_trim_down_mhz: 100,
                max_chip_nudge_up_mhz: 48,
                die_ceiling_c,
                pcb_ceiling_c: MAX_AUTOTUNE_PCB_C,
                settle_duration: Duration::from_secs(10),
                stage1_window: Duration::from_secs(120),
                stage2_window: Duration::from_secs(300),
                max_stage2_passes: 8,
                chip_difficulty: chip_difficulty.max(1),
                min_efficiency_ratio: 0.90,
                min_valid_nonces_stage1: 10,
                max_nudge_batch: 4,
                board_drop_rollback_ratio: 0.98,
                lagging_chip_ratio: 0.75,
                strong_chip_ratio: 1.05,
                fixed_overhead_w: S9_FIXED_OVERHEAD_W,
                max_duplicate_rate: 0.015,
                max_hw_error_rate: 0.005,
                baseline_margin: 0.02,
                trim_z_score: 3.0,
                max_down_steps: 3,
                verify_window: Duration::from_secs(120),
            },
        }
    }

    /// Validate that all configured bounds stay inside hardware safety limits.
    pub fn validate(&self) -> Result<()> {
        validate_profile_path(&self.profile_path)?;
        if self.min_voltage_mv < MIN_VOLTAGE_MV
            || self.max_voltage_mv > MAX_VOLTAGE_MV
            || self.min_voltage_mv > self.max_voltage_mv
        {
            bail!(
                "autotuner voltage bounds {}..={} mV outside {MIN_VOLTAGE_MV}..={MAX_VOLTAGE_MV} mV",
                self.min_voltage_mv,
                self.max_voltage_mv
            );
        }
        if self.voltage_step_mv == 0 {
            bail!("autotuner voltage_step_mv must be > 0");
        }
        if self.min_freq_mhz < *FREQ_RANGE_MHZ.start()
            || self.max_freq_mhz > *FREQ_RANGE_MHZ.end()
            || self.min_freq_mhz > self.max_freq_mhz
        {
            bail!(
                "autotuner frequency bounds {}..={} MHz outside {}..={} MHz",
                self.min_freq_mhz,
                self.max_freq_mhz,
                FREQ_RANGE_MHZ.start(),
                FREQ_RANGE_MHZ.end()
            );
        }
        if self.stage1_freq_step_mhz == 0 || self.stage2_chip_step_mhz == 0 {
            bail!("autotuner frequency step must be > 0");
        }
        if !self.die_ceiling_c.is_finite()
            || self.die_ceiling_c <= 0.0
            || self.die_ceiling_c > MAX_AUTOTUNE_DIE_C
        {
            bail!(
                "autotuner die_ceiling_c {} must be in (0, {MAX_AUTOTUNE_DIE_C}]",
                self.die_ceiling_c
            );
        }
        if !self.pcb_ceiling_c.is_finite()
            || self.pcb_ceiling_c <= 0.0
            || self.pcb_ceiling_c > MAX_AUTOTUNE_PCB_C
        {
            bail!(
                "autotuner pcb_ceiling_c {} must be in (0, {MAX_AUTOTUNE_PCB_C}]",
                self.pcb_ceiling_c
            );
        }
        Ok(())
    }
}

/// Persisted tuning parameters for one chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainProfile {
    pub voltage_mv: u32,
    pub base_freq_mhz: u32,
    /// Per-chip frequency overrides (only chips differing from `base_freq_mhz`).
    pub chip_freqs: BTreeMap<u8, u32>,
}

/// Persisted tuning profile saved to `/boot/mujina-tune.conf`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TuneProfile {
    pub version: u32,
    pub mode: AutotuneMode,
    pub chains: BTreeMap<u8, ChainProfile>,
}

impl TuneProfile {
    /// Whether this profile contains valid tuning entries for every active chain.
    pub fn covers_chains(&self, active_chains: &[u8]) -> bool {
        !active_chains.is_empty() && active_chains.iter().all(|c| self.chains.contains_key(c))
    }

    /// Serialize to the canonical line-oriented `key=value` format.
    pub fn serialize(&self) -> String {
        let mut out = String::new();
        out.push_str("# Mujina Antminer S9 Autotuner Profile\n");
        out.push_str(&format!("version={}\n", self.version));
        out.push_str(&format!("mode={}\n", self.mode.as_str()));
        for (&chain, cp) in &self.chains {
            out.push_str(&format!("chain.{chain}.voltage_mv={}\n", cp.voltage_mv));
            out.push_str(&format!("chain.{chain}.freq_mhz={}\n", cp.base_freq_mhz));
            for (&chip, &freq_mhz) in &cp.chip_freqs {
                if freq_mhz != cp.base_freq_mhz {
                    out.push_str(&format!("chain.{chain}.chip.{chip}.freq_mhz={freq_mhz}\n"));
                }
            }
        }
        out
    }

    /// Strictly parse and validate a profile string.
    ///
    /// Rejects oversized input, control characters, unknown keys, duplicate
    /// keys, out-of-bounds indices/voltages/frequencies, and incomplete chain
    /// sections.
    pub fn parse(raw: &str) -> Result<Self> {
        if raw.len() > MAX_PROFILE_BYTES {
            bail!(
                "profile exceeds maximum size ({} > {MAX_PROFILE_BYTES} bytes)",
                raw.len()
            );
        }
        if raw
            .bytes()
            .any(|b| b == 0 || (b < 0x20 && !matches!(b, b'\n' | b'\r' | b'\t')))
        {
            bail!("profile contains invalid control bytes");
        }

        let mut version: Option<u32> = None;
        let mut mode: Option<AutotuneMode> = None;
        let mut voltages: BTreeMap<u8, u32> = BTreeMap::new();
        let mut freqs: BTreeMap<u8, u32> = BTreeMap::new();
        let mut chips: BTreeMap<(u8, u8), u32> = BTreeMap::new();

        for (idx, line) in raw.lines().enumerate() {
            if idx >= MAX_PROFILE_LINES {
                bail!("profile exceeds maximum line count ({MAX_PROFILE_LINES})");
            }
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let Some((key, val)) = trimmed.split_once('=') else {
                bail!("line {}: expected key=value", idx + 1);
            };
            let key = key.trim();
            let val = val.trim();
            if key.is_empty() || val.is_empty() || val.contains('=') {
                bail!("line {}: malformed key=value entry", idx + 1);
            }

            if key == "version" {
                if version.is_some() {
                    bail!("line {}: duplicate version key", idx + 1);
                }
                let v: u32 = val
                    .parse()
                    .map_err(|_| anyhow!("line {}: invalid version {val:?}", idx + 1))?;
                if v != PROFILE_VERSION {
                    bail!(
                        "line {}: unsupported profile version {v} (expected {PROFILE_VERSION})",
                        idx + 1
                    );
                }
                version = Some(v);
                continue;
            }

            if key == "mode" {
                if mode.is_some() {
                    bail!("line {}: duplicate mode key", idx + 1);
                }
                mode = Some(
                    AutotuneMode::parse(val)
                        .map_err(|e| anyhow!("line {}: invalid mode: {e}", idx + 1))?,
                );
                continue;
            }

            let parts: Vec<&str> = key.split('.').collect();
            match parts.as_slice() {
                ["chain", chain_s, "voltage_mv"] => {
                    let chain = parse_chain_index(chain_s, idx + 1)?;
                    let mv: u32 = val
                        .parse()
                        .map_err(|_| anyhow!("line {}: invalid voltage_mv {val:?}", idx + 1))?;
                    validate_voltage_mv(mv, idx + 1)?;
                    if voltages.insert(chain, mv).is_some() {
                        bail!("line {}: duplicate voltage_mv for chain {chain}", idx + 1);
                    }
                }
                ["chain", chain_s, "freq_mhz"] => {
                    let chain = parse_chain_index(chain_s, idx + 1)?;
                    let mhz: u32 = val
                        .parse()
                        .map_err(|_| anyhow!("line {}: invalid freq_mhz {val:?}", idx + 1))?;
                    validate_freq_mhz(mhz, idx + 1)?;
                    if freqs.insert(chain, mhz).is_some() {
                        bail!("line {}: duplicate freq_mhz for chain {chain}", idx + 1);
                    }
                }
                ["chain", chain_s, "chip", chip_s, "freq_mhz"] => {
                    let chain = parse_chain_index(chain_s, idx + 1)?;
                    let chip: u8 = chip_s
                        .parse()
                        .map_err(|_| anyhow!("line {}: invalid chip index {chip_s:?}", idx + 1))?;
                    if usize::from(chip) >= EXPECTED_CHIPS_ON_CHAIN {
                        bail!(
                            "line {}: chip index {chip} out of range (0..={})",
                            idx + 1,
                            EXPECTED_CHIPS_ON_CHAIN - 1
                        );
                    }
                    let mhz: u32 = val
                        .parse()
                        .map_err(|_| anyhow!("line {}: invalid chip freq_mhz {val:?}", idx + 1))?;
                    validate_freq_mhz(mhz, idx + 1)?;
                    if chips.insert((chain, chip), mhz).is_some() {
                        bail!(
                            "line {}: duplicate freq_mhz for chain {chain} chip {chip}",
                            idx + 1
                        );
                    }
                }
                _ => bail!("line {}: unknown key {key:?}", idx + 1),
            }
        }

        let version = version.ok_or_else(|| anyhow!("profile missing required version key"))?;
        let mode = mode.unwrap_or_default();

        let mut all_chains: BTreeMap<u8, ()> = BTreeMap::new();
        for &c in voltages.keys().chain(freqs.keys()) {
            all_chains.insert(c, ());
        }
        for &(c, _) in chips.keys() {
            all_chains.insert(c, ());
        }
        if all_chains.is_empty() {
            bail!("profile contains no chain entries");
        }

        let mut chains = BTreeMap::new();
        for c in all_chains.keys().copied() {
            let voltage_mv = voltages
                .get(&c)
                .copied()
                .ok_or_else(|| anyhow!("chain {c} missing voltage_mv"))?;
            let base_freq_mhz = freqs
                .get(&c)
                .copied()
                .ok_or_else(|| anyhow!("chain {c} missing freq_mhz"))?;
            let chip_freqs = chips
                .range((c, 0)..=(c, u8::MAX))
                .map(|(&(_, chip), &mhz)| (chip, mhz))
                .collect();
            chains.insert(
                c,
                ChainProfile {
                    voltage_mv,
                    base_freq_mhz,
                    chip_freqs,
                },
            );
        }

        Ok(Self {
            version,
            mode,
            chains,
        })
    }

    /// Load and validate a profile from disk with a bounded read.
    pub fn load(path: &Path) -> Result<Self> {
        validate_profile_path(path)?;
        let file = File::open(path)
            .with_context(|| format!("failed to open autotuner profile {}", path.display()))?;
        let mut buf = Vec::new();
        file.take((MAX_PROFILE_BYTES + 1) as u64)
            .read_to_end(&mut buf)
            .with_context(|| format!("failed to read autotuner profile {}", path.display()))?;
        if buf.len() > MAX_PROFILE_BYTES {
            bail!(
                "profile {} exceeds maximum size ({MAX_PROFILE_BYTES} bytes)",
                path.display()
            );
        }
        let text = String::from_utf8(buf)
            .with_context(|| format!("profile {} is not valid UTF-8", path.display()))?;
        Self::parse(&text)
    }

    /// Atomically write the profile to `path` (temp file in same directory +
    /// fsync + rename).
    pub fn save_atomic(&self, path: &Path) -> Result<()> {
        validate_profile_path(path)?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| anyhow!("profile path {} has no valid filename", path.display()))?;

        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(".{file_name}.tmp.{}.{seq}", std::process::id());
        let tmp_path = parent.join(tmp_name);

        let serialized = self.serialize();
        let write_result = (|| -> Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)
                .with_context(|| format!("failed to create temp file {}", tmp_path.display()))?;
            file.write_all(serialized.as_bytes())
                .with_context(|| format!("failed to write temp file {}", tmp_path.display()))?;
            file.sync_all()
                .with_context(|| format!("failed to fsync temp file {}", tmp_path.display()))?;
            drop(file);
            fs::rename(&tmp_path, path).with_context(|| {
                format!(
                    "failed to rename {} to {}",
                    tmp_path.display(),
                    path.display()
                )
            })?;
            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }

        // Best-effort parent directory fsync for crash durability.
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    }
}

/// Validate a profile path against empty paths, NUL bytes, and `..` traversal.
pub fn validate_profile_path(path: &Path) -> Result<()> {
    let raw = path.as_os_str().to_string_lossy();
    if raw.trim().is_empty() {
        bail!("autotuner profile path must not be empty");
    }
    if raw.contains('\0') {
        bail!("autotuner profile path must not contain NUL bytes");
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        bail!(
            "autotuner profile path {} must not contain parent-directory traversal (..)",
            path.display()
        );
    }
    if path.file_name().is_none() {
        bail!("autotuner profile path {} must name a file", path.display());
    }
    Ok(())
}

/// Two-stage chain-then-chip autotuner state machine.
pub struct Autotuner {
    config: AutotunerConfig,
    stage: AutotunerStage,
    profile_loaded: bool,
    profile_saved: bool,
    chains: BTreeMap<u8, ChainState>,
}

impl Autotuner {
    /// Create a disabled autotuner (`MUJINA_S9_AUTOTUNE=off`).
    pub fn disabled(config: AutotunerConfig) -> Self {
        Self {
            config,
            stage: AutotunerStage::Disabled,
            profile_loaded: false,
            profile_saved: false,
            chains: BTreeMap::new(),
        }
    }

    /// Create an autotuner already locked to a loaded profile.
    pub fn from_loaded_profile(
        config: AutotunerConfig,
        active_chains: &[(u8, usize)],
        profile: &TuneProfile,
    ) -> Self {
        let mut chains = BTreeMap::new();
        for &(chain, chip_count) in active_chains {
            if let Some(cp) = profile.chains.get(&chain) {
                let mut chip_freqs = [cp.base_freq_mhz; EXPECTED_CHIPS_ON_CHAIN];
                let mut trimmed_down = [false; EXPECTED_CHIPS_ON_CHAIN];
                let mut nudged_up = [false; EXPECTED_CHIPS_ON_CHAIN];
                for (&chip, &freq) in &cp.chip_freqs {
                    let idx = usize::from(chip);
                    if idx < EXPECTED_CHIPS_ON_CHAIN {
                        chip_freqs[idx] = freq;
                        if freq < cp.base_freq_mhz {
                            trimmed_down[idx] = true;
                        } else if freq > cp.base_freq_mhz {
                            nudged_up[idx] = true;
                        }
                    }
                }
                chains.insert(
                    chain,
                    ChainState::locked(
                        chip_count,
                        cp.voltage_mv,
                        cp.base_freq_mhz,
                        chip_freqs,
                        trimmed_down,
                        nudged_up,
                    ),
                );
            }
        }
        Self {
            config,
            stage: AutotunerStage::Locked,
            profile_loaded: true,
            profile_saved: false,
            chains,
        }
    }

    /// Create a fresh autotuner starting at Stage 1 (chain sweep).
    ///
    /// Each entry is `(chain, chip_count, voltage_mv, base_freq_mhz)`, where
    /// the voltage and frequency are the chain's starting operating point.
    /// That point is measured first and used as the baseline reference.
    pub fn start_tuning(
        config: AutotunerConfig,
        active_chains: &[(u8, usize, u32, u32)],
    ) -> Result<Self> {
        config.validate()?;
        let mut chains = BTreeMap::new();
        let chain_total = active_chains.len().max(1);
        for &(chain, chip_count, voltage_mv, freq_mhz) in active_chains {
            let base_v = voltage_mv.clamp(config.min_voltage_mv, config.max_voltage_mv);
            let base_f = freq_mhz.clamp(config.min_freq_mhz, config.max_freq_mhz);
            chains.insert(
                chain,
                ChainState::new_stage1(&config, chip_count, base_v, base_f, chain_total),
            );
        }
        let stage = if chains.is_empty() {
            AutotunerStage::Disabled
        } else {
            AutotunerStage::Stage1ChainSweep
        };
        Ok(Self {
            config,
            stage,
            profile_loaded: false,
            profile_saved: false,
            chains,
        })
    }

    /// Current autotuner stage.
    pub fn stage(&self) -> AutotunerStage {
        self.stage
    }

    /// Whether a saved profile was loaded at startup.
    pub fn profile_loaded(&self) -> bool {
        self.profile_loaded
    }

    /// Whether a converged profile has been saved during this run.
    pub fn profile_saved(&self) -> bool {
        self.profile_saved
    }

    /// Build the current [`TuneProfile`] from the chains' operating points.
    pub fn current_profile(&self) -> TuneProfile {
        let mut chains = BTreeMap::new();
        for (&chain, st) in &self.chains {
            let mut chip_freqs = BTreeMap::new();
            let count = st.chip_count.min(EXPECTED_CHIPS_ON_CHAIN);
            for idx in 0..count {
                if st.chip_freqs[idx] != st.base_freq_mhz {
                    chip_freqs.insert(idx as u8, st.chip_freqs[idx]);
                }
            }
            chains.insert(
                chain,
                ChainProfile {
                    voltage_mv: st.voltage_mv,
                    base_freq_mhz: st.base_freq_mhz,
                    chip_freqs,
                },
            );
        }
        TuneProfile {
            version: PROFILE_VERSION,
            mode: self.config.mode,
            chains,
        }
    }

    /// Build API-facing status DTO.
    pub fn status(&self) -> AutotunerStatus {
        let chains = self
            .chains
            .iter()
            .map(|(&chain, st)| {
                let count = st.chip_count.min(EXPECTED_CHIPS_ON_CHAIN);
                let trimmed_down_chips = (0..count).filter(|&i| st.trimmed_down[i]).count();
                let nudged_up_chips = (0..count)
                    .filter(|&i| st.chip_freqs[i] > st.base_freq_mhz)
                    .count();
                AutotunerChainStatus {
                    chain,
                    stage: st.stage_str().to_string(),
                    voltage_v: st.voltage_mv as f32 / 1000.0,
                    base_freq_mhz: st.base_freq_mhz,
                    trimmed_down_chips,
                    nudged_up_chips,
                    locked: st.is_locked(),
                }
            })
            .collect();
        AutotunerStatus {
            mode: self.config.policy.as_str().to_string(),
            profile_mode: self.config.mode.as_str().to_string(),
            stage: self.stage.as_str().to_string(),
            profile_path: (self.config.policy != AutotunePolicy::Off)
                .then(|| self.config.profile_path.display().to_string()),
            profile_loaded: self.profile_loaded,
            profile_saved: self.profile_saved,
            chains,
        }
    }

    /// Advance the autotuner by `elapsed` using the latest chain snapshots.
    ///
    /// Returns any hardware actions to apply. Once [`AutotunerStage::Locked`]
    /// or [`AutotunerStage::Disabled`], always returns an empty `Vec`.
    pub fn tick(&mut self, elapsed: Duration, snapshots: &[ChainSnapshot]) -> Vec<TuneAction> {
        if matches!(
            self.stage,
            AutotunerStage::Disabled | AutotunerStage::Locked
        ) {
            return Vec::new();
        }

        let mut actions = Vec::new();
        match self.stage {
            AutotunerStage::Stage1ChainSweep => {
                for snap in snapshots {
                    if let Some(st) = self.chains.get_mut(&snap.chain) {
                        step_stage1(&self.config, snap, st, elapsed, &mut actions);
                    }
                }
                if self.chains.values().all(ChainState::stage1_done) {
                    info!(
                        chains = self.chains.len(),
                        "Autotuner Stage 1 (chain sweep) complete; starting Stage 2 (bounded chip trim)."
                    );
                    self.stage = AutotunerStage::Stage2ChipTrim;
                    for st in self.chains.values_mut() {
                        st.enter_stage2();
                    }
                }
            }
            AutotunerStage::Stage2ChipTrim => {
                for snap in snapshots {
                    if let Some(st) = self.chains.get_mut(&snap.chain) {
                        step_stage2(&self.config, snap, st, elapsed, &mut actions);
                    }
                }
                if self.chains.values().all(ChainState::is_locked) {
                    let profile = self.current_profile();
                    match profile.save_atomic(&self.config.profile_path) {
                        Ok(()) => {
                            self.profile_saved = true;
                            info!(
                                path = %self.config.profile_path.display(),
                                chains = profile.chains.len(),
                                "Autotuner converged and locked; profile saved."
                            );
                        }
                        Err(e) => {
                            warn!(
                                path = %self.config.profile_path.display(),
                                error = format!("{e:#}"),
                                "Autotuner converged and locked, but failed to save profile."
                            );
                        }
                    }
                    self.stage = AutotunerStage::Locked;
                }
            }
            AutotunerStage::Disabled | AutotunerStage::Locked => {}
        }

        actions
    }
}

#[derive(Debug, Clone)]
enum WindowPhase {
    ApplyPending,
    Settling {
        elapsed: Duration,
    },
    Measuring {
        elapsed: Duration,
        baseline: Box<[ChipStats; EXPECTED_CHIPS_ON_CHAIN]>,
    },
}

/// One measured Stage 1 operating point.
#[derive(Debug, Clone, Copy)]
struct PointStats {
    voltage_mv: u32,
    freq_mhz: u32,
    /// Sum of (capped) effective TH/s over accepted windows.
    ths_sum: f64,
    windows: u32,
    rejected: bool,
}

impl PointStats {
    fn avg_ths(&self) -> f64 {
        if self.windows == 0 {
            0.0
        } else {
            self.ths_sum / f64::from(self.windows)
        }
    }

    fn usable(&self) -> bool {
        !self.rejected && self.windows > 0
    }
}

/// Stage 1 sweep phase: coarse grid, confirmation re-measures, done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage1PhaseKind {
    Coarse,
    Confirm,
}

#[derive(Debug, Clone)]
struct Stage1State {
    baseline_voltage_mv: u32,
    baseline_freq_mhz: u32,
    queue: Vec<(u32, u32)>,
    next: usize,
    kind: Stage1PhaseKind,
    current: (u32, u32),
    phase: WindowPhase,
    results: Vec<PointStats>,
    /// Chosen Stage 1 point after the baseline guard.
    winner: Option<(u32, u32)>,
    done: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage2PhaseKind {
    Trimming,
    Verify,
}

#[derive(Debug, Clone)]
struct Stage2State {
    pass: usize,
    kind: Stage2PhaseKind,
    phase: WindowPhase,
    /// Per-chip counters accumulated since that chip last changed frequency.
    accum: [ChipStats; EXPECTED_CHIPS_ON_CHAIN],
    accum_secs: [f64; EXPECTED_CHIPS_ON_CHAIN],
    down_steps: [u32; EXPECTED_CHIPS_ON_CHAIN],
    /// Chips nudged up and awaiting verification: `(chip_idx, previous_freq_mhz)`.
    pending_nudge_up: Vec<(u8, u32)>,
    /// Chips that should never be nudged up again.
    ceiling_reached: [bool; EXPECTED_CHIPS_ON_CHAIN],
    nudge_blocked: bool,
    /// Chain TH/s measured during the final verification window.
    verified_ths: Option<f64>,
    converged: bool,
}

#[derive(Debug, Clone)]
struct ChainState {
    chip_count: usize,
    chain_total: usize,
    voltage_mv: u32,
    base_freq_mhz: u32,
    chip_freqs: [u32; EXPECTED_CHIPS_ON_CHAIN],
    trimmed_down: [bool; EXPECTED_CHIPS_ON_CHAIN],
    stage1: Stage1State,
    stage2: Option<Stage2State>,
}

/// Build the bounded Stage 1 candidate list, baseline first.
fn stage1_candidates(config: &AutotunerConfig, base_v: u32, base_f: u32) -> Vec<(u32, u32)> {
    let mut volts = vec![base_v];
    for v in [
        base_v.saturating_sub(config.voltage_step_mv),
        base_v.saturating_add(config.voltage_step_mv),
        REFERENCE_VOLTAGE_MV,
    ] {
        if v >= config.min_voltage_mv && v <= config.max_voltage_mv && !volts.contains(&v) {
            volts.push(v);
        }
    }
    volts.sort_unstable();

    let coarse_step = config.stage1_freq_step_mhz.saturating_mul(2).max(1);
    let mut freqs = vec![base_f];
    for f in [
        base_f.saturating_sub(coarse_step),
        base_f.saturating_add(coarse_step),
    ] {
        if f >= config.min_freq_mhz && f <= config.max_freq_mhz && !freqs.contains(&f) {
            freqs.push(f);
        }
    }
    freqs.sort_unstable();

    let mut out = vec![(base_v, base_f)];
    for &v in &volts {
        for &f in &freqs {
            if (v, f) != (base_v, base_f) {
                out.push((v, f));
            }
        }
    }
    out
}

impl ChainState {
    fn new_stage1(
        config: &AutotunerConfig,
        chip_count: usize,
        base_v: u32,
        base_f: u32,
        chain_total: usize,
    ) -> Self {
        let queue = stage1_candidates(config, base_v, base_f);
        Self {
            chip_count,
            chain_total,
            voltage_mv: base_v,
            base_freq_mhz: base_f,
            chip_freqs: [base_f; EXPECTED_CHIPS_ON_CHAIN],
            trimmed_down: [false; EXPECTED_CHIPS_ON_CHAIN],
            stage1: Stage1State {
                baseline_voltage_mv: base_v,
                baseline_freq_mhz: base_f,
                queue,
                next: 0,
                kind: Stage1PhaseKind::Coarse,
                current: (base_v, base_f),
                phase: WindowPhase::ApplyPending,
                results: Vec::new(),
                winner: None,
                done: false,
            },
            stage2: None,
        }
    }

    fn locked(
        chip_count: usize,
        voltage_mv: u32,
        base_freq_mhz: u32,
        chip_freqs: [u32; EXPECTED_CHIPS_ON_CHAIN],
        trimmed_down: [bool; EXPECTED_CHIPS_ON_CHAIN],
        _nudged_up: [bool; EXPECTED_CHIPS_ON_CHAIN],
    ) -> Self {
        Self {
            chip_count,
            chain_total: 1,
            voltage_mv,
            base_freq_mhz,
            chip_freqs,
            trimmed_down,
            stage1: Stage1State {
                baseline_voltage_mv: voltage_mv,
                baseline_freq_mhz: base_freq_mhz,
                queue: Vec::new(),
                next: 0,
                kind: Stage1PhaseKind::Confirm,
                current: (voltage_mv, base_freq_mhz),
                phase: WindowPhase::ApplyPending,
                results: Vec::new(),
                winner: Some((voltage_mv, base_freq_mhz)),
                done: true,
            },
            stage2: Some(Stage2State {
                pass: 0,
                kind: Stage2PhaseKind::Trimming,
                phase: WindowPhase::ApplyPending,
                accum: [ChipStats::default(); EXPECTED_CHIPS_ON_CHAIN],
                accum_secs: [0.0; EXPECTED_CHIPS_ON_CHAIN],
                down_steps: [0; EXPECTED_CHIPS_ON_CHAIN],
                pending_nudge_up: Vec::new(),
                ceiling_reached: [true; EXPECTED_CHIPS_ON_CHAIN],
                nudge_blocked: true,
                verified_ths: None,
                converged: true,
            }),
        }
    }

    fn stage1_done(&self) -> bool {
        self.stage1.done
    }

    fn is_locked(&self) -> bool {
        self.stage1.done && self.stage2.as_ref().is_some_and(|s| s.converged)
    }

    fn stage_str(&self) -> &'static str {
        if self.is_locked() {
            "locked"
        } else if self.stage2.is_some() {
            "stage2_chip_trim"
        } else {
            "stage1_chain_sweep"
        }
    }

    fn mean_chip_freq(&self) -> f64 {
        let count = self.chip_count.clamp(1, EXPECTED_CHIPS_ON_CHAIN);
        let sum: u64 = self.chip_freqs[..count].iter().map(|&f| u64::from(f)).sum();
        sum as f64 / count as f64
    }

    fn enter_stage2(&mut self) {
        self.chip_freqs = [self.base_freq_mhz; EXPECTED_CHIPS_ON_CHAIN];
        self.trimmed_down = [false; EXPECTED_CHIPS_ON_CHAIN];
        self.stage2 = Some(Stage2State {
            pass: 0,
            kind: Stage2PhaseKind::Trimming,
            phase: WindowPhase::Settling {
                elapsed: Duration::ZERO,
            },
            accum: [ChipStats::default(); EXPECTED_CHIPS_ON_CHAIN],
            accum_secs: [0.0; EXPECTED_CHIPS_ON_CHAIN],
            down_steps: [0; EXPECTED_CHIPS_ON_CHAIN],
            pending_nudge_up: Vec::new(),
            ceiling_reached: [false; EXPECTED_CHIPS_ON_CHAIN],
            nudge_blocked: false,
            verified_ths: None,
            converged: false,
        });
    }
}

fn find_result(results: &[PointStats], point: (u32, u32)) -> Option<&PointStats> {
    results.iter().find(|r| (r.voltage_mv, r.freq_mhz) == point)
}

fn record_window(results: &mut Vec<PointStats>, point: (u32, u32), ths: Option<f64>) {
    let idx = match results
        .iter()
        .position(|r| (r.voltage_mv, r.freq_mhz) == point)
    {
        Some(i) => i,
        None => {
            results.push(PointStats {
                voltage_mv: point.0,
                freq_mhz: point.1,
                ths_sum: 0.0,
                windows: 0,
                rejected: false,
            });
            results.len() - 1
        }
    };
    match ths {
        Some(t) => {
            results[idx].ths_sum += t;
            results[idx].windows += 1;
        }
        None => results[idx].rejected = true,
    }
}

/// Apply the next Stage 1 candidate, or finish Stage 1 when none remain.
fn next_stage1_candidate(
    config: &AutotunerConfig,
    chain: u8,
    st: &mut ChainState,
    actions: &mut Vec<TuneAction>,
) {
    let s1 = &mut st.stage1;
    if s1.next < s1.queue.len() {
        s1.current = s1.queue[s1.next];
        s1.next += 1;
        s1.phase = WindowPhase::ApplyPending;
        return;
    }

    if s1.kind == Stage1PhaseKind::Coarse {
        // Confirmation: re-measure the baseline and the best two other
        // usable candidates, then average, so one lucky window cannot win.
        let mut ranked: Vec<PointStats> = s1
            .results
            .iter()
            .copied()
            .filter(|r| r.usable())
            .filter(|r| {
                (r.voltage_mv, r.freq_mhz) != (s1.baseline_voltage_mv, s1.baseline_freq_mhz)
            })
            .collect();
        ranked.sort_by(|a, b| {
            let sa = point_score(config, st.chip_count, st.chain_total, a);
            let sb = point_score(config, st.chip_count, st.chain_total, b);
            sb.partial_cmp(&sa).unwrap_or(std::cmp::Ordering::Equal)
        });
        let mut confirm = Vec::new();
        let baseline = (s1.baseline_voltage_mv, s1.baseline_freq_mhz);
        if find_result(&s1.results, baseline).is_some_and(PointStats::usable) {
            confirm.push(baseline);
        }
        for r in ranked.iter().take(2) {
            confirm.push((r.voltage_mv, r.freq_mhz));
        }
        s1.kind = Stage1PhaseKind::Confirm;
        s1.queue = confirm;
        s1.next = 0;
        if !s1.queue.is_empty() {
            s1.current = s1.queue[0];
            s1.next = 1;
            s1.phase = WindowPhase::ApplyPending;
            return;
        }
    }

    finish_stage1(config, chain, st, actions);
}

/// Pick the Stage 1 winner with the baseline guard and apply it.
fn finish_stage1(
    config: &AutotunerConfig,
    chain: u8,
    st: &mut ChainState,
    actions: &mut Vec<TuneAction>,
) {
    let s1 = &st.stage1;
    let baseline_pt = (s1.baseline_voltage_mv, s1.baseline_freq_mhz);
    let baseline = find_result(&s1.results, baseline_pt)
        .copied()
        .filter(PointStats::usable);

    let mut best: Option<PointStats> = None;
    for r in s1.results.iter().filter(|r| r.usable()) {
        let better = match best {
            None => true,
            Some(b) => {
                point_score(config, st.chip_count, st.chain_total, r)
                    > point_score(config, st.chip_count, st.chain_total, &b)
            }
        };
        if better {
            best = Some(*r);
        }
    }

    let chosen = match (baseline, best) {
        (Some(base), Some(b)) => {
            let base_j = point_j_per_th(config, st.chip_count, st.chain_total, &base);
            let b_j = point_j_per_th(config, st.chip_count, st.chain_total, &b);
            let beats_margin = b_j < base_j * (1.0 - config.baseline_margin);
            let score_better = point_score(config, st.chip_count, st.chain_total, &b)
                > point_score(config, st.chip_count, st.chain_total, &base);
            if beats_margin && score_better {
                (b.voltage_mv, b.freq_mhz)
            } else {
                baseline_pt
            }
        }
        (Some(_), None) => baseline_pt,
        (None, Some(b)) => (b.voltage_mv, b.freq_mhz),
        (None, None) => {
            warn!(
                chain,
                voltage_mv = baseline_pt.0,
                freq_mhz = baseline_pt.1,
                "Stage 1 found no clean candidate; keeping the starting operating point."
            );
            baseline_pt
        }
    };

    st.voltage_mv = chosen.0;
    st.base_freq_mhz = chosen.1;
    st.chip_freqs = [chosen.1; EXPECTED_CHIPS_ON_CHAIN];
    st.stage1.winner = Some(chosen);
    st.stage1.done = true;
    actions.push(TuneAction::SetChainVoltage {
        chain,
        voltage_mv: chosen.0,
    });
    actions.push(TuneAction::SetChainFreq {
        chain,
        freq_mhz: chosen.1,
    });
    let base_j = baseline.map(|b| point_j_per_th(config, st.chip_count, st.chain_total, &b));
    info!(
        chain,
        voltage_mv = chosen.0,
        base_freq_mhz = chosen.1,
        baseline_voltage_mv = baseline_pt.0,
        baseline_freq_mhz = baseline_pt.1,
        baseline_j_per_th = %format!("{:.2}", base_j.unwrap_or(f64::NAN)),
        "Stage 1 locked chain base operating point."
    );
}

/// Step Stage 1 (baseline-first chain voltage/frequency sweep) for one chain.
fn step_stage1(
    config: &AutotunerConfig,
    snap: &ChainSnapshot,
    st: &mut ChainState,
    elapsed: Duration,
    actions: &mut Vec<TuneAction>,
) {
    if st.stage1.done || !snap.running || !snap.hashing {
        return;
    }

    // Make sure the first candidate is scheduled.
    if st.stage1.next == 0 && matches!(st.stage1.phase, WindowPhase::ApplyPending) {
        if st.stage1.queue.is_empty() {
            finish_stage1(config, snap.chain, st, actions);
            return;
        }
        st.stage1.current = st.stage1.queue[0];
        st.stage1.next = 1;
    }

    match &mut st.stage1.phase {
        WindowPhase::ApplyPending => {
            let (v, f) = st.stage1.current;
            actions.push(TuneAction::SetChainVoltage {
                chain: snap.chain,
                voltage_mv: v,
            });
            actions.push(TuneAction::SetChainFreq {
                chain: snap.chain,
                freq_mhz: f,
            });
            st.voltage_mv = v;
            st.base_freq_mhz = f;
            st.chip_freqs = [f; EXPECTED_CHIPS_ON_CHAIN];
            st.stage1.phase = WindowPhase::Settling {
                elapsed: Duration::ZERO,
            };
        }
        WindowPhase::Settling { elapsed: settled } => {
            *settled = settled.saturating_add(elapsed);
            if *settled >= config.settle_duration {
                st.stage1.phase = WindowPhase::Measuring {
                    elapsed: Duration::ZERO,
                    baseline: Box::new(snap.chips),
                };
            }
        }
        WindowPhase::Measuring {
            elapsed: measured,
            baseline,
        } => {
            *measured = measured.saturating_add(elapsed);
            let count = snap.chip_count.min(EXPECTED_CHIPS_ON_CHAIN);
            let (delta_valid, delta_dupes, delta_errors) =
                chain_delta_totals(&snap.chips, baseline, count);
            let thermal_ok = thermal_within_ceiling(config, snap.die_temp_c, snap.pcb_temp_c);
            let point = st.stage1.current;

            // Thermal ceiling is a safety limit: leave this candidate at once.
            if !thermal_ok {
                info!(
                    chain = snap.chain,
                    voltage_mv = point.0,
                    freq_mhz = point.1,
                    "Stage 1 candidate over thermal ceiling; skipping it."
                );
                record_window(&mut st.stage1.results, point, None);
                next_stage1_candidate(config, snap.chain, st, actions);
                return;
            }

            if *measured < config.stage1_window {
                return;
            }

            let window_secs = measured.as_secs_f64().max(1e-6);
            let total = delta_valid + delta_dupes + delta_errors;
            let dupe_rate = if total > 0 {
                delta_dupes as f64 / total as f64
            } else {
                0.0
            };
            let err_rate = if total > 0 {
                delta_errors as f64 / total as f64
            } else {
                0.0
            };
            let measured_ths = nonces_to_ths(delta_valid, config.chip_difficulty, window_secs);
            let nominal_ths = nominal_chain_ths(count, point.1);
            // Cap impossible Poisson spikes so they cannot distort scoring.
            let effective_ths = measured_ths.min(nominal_ths * MAX_NOMINAL_RATIO);
            let ratio = if nominal_ths > 0.0 {
                effective_ths / nominal_ths
            } else {
                0.0
            };

            let rejected = dupe_rate > config.max_duplicate_rate
                || err_rate > config.max_hw_error_rate
                || delta_valid < config.min_valid_nonces_stage1
                || ratio < config.min_efficiency_ratio;

            record_window(
                &mut st.stage1.results,
                point,
                if rejected { None } else { Some(effective_ths) },
            );
            info!(
                chain = snap.chain,
                voltage_mv = point.0,
                freq_mhz = point.1,
                window_s = %format!("{window_secs:.0}"),
                effective_ths = %format!("{effective_ths:.3}"),
                nominal_ratio = %format!("{ratio:.3}"),
                duplicate_rate = %format!("{dupe_rate:.4}"),
                hw_error_rate = %format!("{err_rate:.4}"),
                rejected,
                confirm = st.stage1.kind == Stage1PhaseKind::Confirm,
                "Stage 1 window measured."
            );
            next_stage1_candidate(config, snap.chain, st, actions);
        }
    }
}

/// Maximum measured/nominal hashrate ratio accepted for scoring.
const MAX_NOMINAL_RATIO: f64 = 1.05;

/// Modeled wall power (W) attributable to one chain: its share of the rig's
/// fixed overhead plus dynamic power proportional to `V^2 * f`.
///
/// The dynamic coefficient is fitted to measured S9 wall power together with
/// the UI estimator's calibration (~694 W at the 8.20 V, 450/375/450 MHz
/// baseline on three chains).
fn modeled_chain_wall_w(
    config: &AutotunerConfig,
    chip_count: usize,
    chain_total: usize,
    voltage_mv: u32,
    mean_freq_mhz: f64,
) -> f64 {
    const DYNAMIC_W_PER_V2_MHZ_PER_CHIP: f64 = 0.000_113_7;
    let v = f64::from(voltage_mv) / 1000.0;
    let overhead = config.fixed_overhead_w / chain_total.max(1) as f64;
    overhead + DYNAMIC_W_PER_V2_MHZ_PER_CHIP * chip_count.max(1) as f64 * v * v * mean_freq_mhz
}

fn point_j_per_th(
    config: &AutotunerConfig,
    chip_count: usize,
    chain_total: usize,
    r: &PointStats,
) -> f64 {
    let w = modeled_chain_wall_w(
        config,
        chip_count,
        chain_total,
        r.voltage_mv,
        f64::from(r.freq_mhz),
    );
    w / r.avg_ths().max(1e-9)
}

/// Higher score is better.
fn point_score(
    config: &AutotunerConfig,
    chip_count: usize,
    chain_total: usize,
    r: &PointStats,
) -> f64 {
    let j = point_j_per_th(config, chip_count, chain_total, r);
    match config.mode {
        AutotuneMode::Efficiency => -j,
        AutotuneMode::Balanced => r.avg_ths() / j.sqrt(),
    }
}

fn profile_j_per_th(
    config: &AutotunerConfig,
    st: &ChainState,
    voltage_mv: u32,
    mean_freq_mhz: f64,
    ths: f64,
) -> f64 {
    modeled_chain_wall_w(
        config,
        st.chip_count,
        st.chain_total,
        voltage_mv,
        mean_freq_mhz,
    ) / ths.max(1e-9)
}

/// Expected diff-`chip_difficulty` nonces from one chip at `freq_mhz`.
fn expected_chip_nonces(freq_mhz: u32, chip_difficulty: u32, secs: f64) -> f64 {
    let hashes = (NUM_CORES_ON_CHIP as f64) * f64::from(freq_mhz) * 1e6 * secs;
    hashes / (f64::from(chip_difficulty.max(1)) * 2f64.powi(32))
}

fn add_chip_delta(dst: &mut ChipStats, cur: &ChipStats, base: &ChipStats) {
    dst.valid_nonces = dst
        .valid_nonces
        .saturating_add(cur.valid_nonces.saturating_sub(base.valid_nonces));
    dst.duplicates = dst
        .duplicates
        .saturating_add(cur.duplicates.saturating_sub(base.duplicates));
    dst.hw_errors = dst
        .hw_errors
        .saturating_add(cur.hw_errors.saturating_sub(base.hw_errors));
    dst.below_target = dst
        .below_target
        .saturating_add(cur.below_target.saturating_sub(base.below_target));
}

fn median_f64(values: &mut [f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        values[mid]
    } else {
        (values[mid - 1] + values[mid]) / 2.0
    }
}

/// Minimum expected nonces per chip before a Stage 2 trim decision.
const STAGE2_MIN_EXPECTED_NONCES: f64 = 40.0;

/// Step Stage 2 (statistical per-chip trim, final baseline guard) for one chain.
fn step_stage2(
    config: &AutotunerConfig,
    snap: &ChainSnapshot,
    st: &mut ChainState,
    elapsed: Duration,
    actions: &mut Vec<TuneAction>,
) {
    if !snap.running || !snap.hashing {
        return;
    }
    if st.stage2.as_ref().is_none_or(|s| s.converged) {
        return;
    }
    let count = snap.chip_count.min(EXPECTED_CHIPS_ON_CHAIN);

    enum Ev {
        None,
        StartMeasure,
        Measured,
    }
    let mut ev = Ev::None;
    {
        let s2 = st.stage2.as_mut().expect("stage2 present");
        match &mut s2.phase {
            WindowPhase::ApplyPending => {
                s2.phase = WindowPhase::Settling {
                    elapsed: Duration::ZERO,
                };
            }
            WindowPhase::Settling { elapsed: settled } => {
                *settled = settled.saturating_add(elapsed);
                if *settled >= config.settle_duration {
                    ev = Ev::StartMeasure;
                }
            }
            WindowPhase::Measuring {
                elapsed: measured,
                baseline,
            } => {
                *measured = measured.saturating_add(elapsed);
                let secs = elapsed.as_secs_f64();
                for i in 0..count {
                    add_chip_delta(&mut s2.accum[i], &snap.chips[i], &baseline[i]);
                    s2.accum_secs[i] += secs;
                }
                **baseline = snap.chips;
                let target = if s2.kind == Stage2PhaseKind::Verify {
                    config.verify_window
                } else {
                    config.stage2_window
                };
                if *measured >= target {
                    ev = Ev::Measured;
                }
            }
        }
        if matches!(ev, Ev::StartMeasure) {
            s2.phase = WindowPhase::Measuring {
                elapsed: Duration::ZERO,
                baseline: Box::new(snap.chips),
            };
        }
    }
    if !matches!(ev, Ev::Measured) {
        return;
    }

    let kind = st.stage2.as_ref().expect("stage2 present").kind;
    match kind {
        Stage2PhaseKind::Trimming => stage2_decide(config, snap, st, count, actions),
        Stage2PhaseKind::Verify => stage2_final_guard(config, snap, st, count, actions),
    }
}

fn reset_chip_accum(s2: &mut Stage2State, idx: usize) {
    s2.accum[idx] = ChipStats::default();
    s2.accum_secs[idx] = 0.0;
}

fn stage2_decide(
    config: &AutotunerConfig,
    snap: &ChainSnapshot,
    st: &mut ChainState,
    count: usize,
    actions: &mut Vec<TuneAction>,
) {
    let thermal_ok = thermal_within_ceiling(config, snap.die_temp_c, snap.pcb_temp_c);
    let step = config.stage2_chip_step_mhz;

    // Snapshot accumulated per-chip statistics.
    let s2 = st.stage2.as_ref().expect("stage2 present");
    let mut valid = [0u64; EXPECTED_CHIPS_ON_CHAIN];
    let mut dupes = [0u64; EXPECTED_CHIPS_ON_CHAIN];
    let mut errors = [0u64; EXPECTED_CHIPS_ON_CHAIN];
    let mut secs = [0f64; EXPECTED_CHIPS_ON_CHAIN];
    let mut enough = [false; EXPECTED_CHIPS_ON_CHAIN];
    for i in 0..count {
        valid[i] = s2.accum[i].valid_nonces;
        dupes[i] = s2.accum[i].duplicates;
        errors[i] = s2.accum[i].hw_errors + s2.accum[i].below_target;
        secs[i] = s2.accum_secs[i];
        let expected = expected_chip_nonces(st.chip_freqs[i], config.chip_difficulty, secs[i]);
        enough[i] = expected >= STAGE2_MIN_EXPECTED_NONCES;
    }

    // Frequency-normalized nonce rate per chip, and the chain median.
    let mut norm = [0f64; EXPECTED_CHIPS_ON_CHAIN];
    let mut samples = Vec::with_capacity(count);
    for i in 0..count {
        let denom = f64::from(st.chip_freqs[i].max(1)) * secs[i].max(1e-6);
        norm[i] = valid[i] as f64 / denom;
        if enough[i] {
            samples.push(norm[i]);
        }
    }
    let median_norm = median_f64(&mut samples);

    let mut changed = [false; EXPECTED_CHIPS_ON_CHAIN];
    let mut actions_count = 0usize;

    // Step A: verify chips nudged up in the previous decision.
    let pending = st
        .stage2
        .as_ref()
        .expect("stage2 present")
        .pending_nudge_up
        .clone();
    let mut still_pending = Vec::new();
    for (chip_idx, prev_freq) in pending {
        let i = usize::from(chip_idx);
        if i >= count {
            continue;
        }
        if !enough[i] {
            still_pending.push((chip_idx, prev_freq));
            continue;
        }
        let lambda = median_norm * f64::from(st.chip_freqs[i]) * secs[i];
        let z = if lambda > 0.0 {
            (valid[i] as f64 - lambda) / lambda.sqrt()
        } else {
            0.0
        };
        let bad = dupes[i] > 0 || errors[i] > 0 || z < -2.0 || !thermal_ok;
        if bad {
            warn!(
                chain = snap.chain,
                chip = chip_idx,
                z = %format!("{z:.2}"),
                "Stage 2 nudge-up did not hold; rolling that chip back."
            );
            st.chip_freqs[i] = prev_freq;
            actions.push(TuneAction::SetChipFreq {
                chain: snap.chain,
                chip: chip_idx,
                freq_mhz: prev_freq,
            });
            changed[i] = true;
            actions_count += 1;
            st.stage2.as_mut().expect("stage2 present").ceiling_reached[i] = true;
        }
    }
    st.stage2.as_mut().expect("stage2 present").pending_nudge_up = still_pending;

    // Step B: statistical down-trim of lagging or erroring chips.
    let min_chip_freq = st
        .base_freq_mhz
        .saturating_sub(config.max_chip_trim_down_mhz)
        .max(*FREQ_RANGE_MHZ.start());
    let mut trimmed_now = [false; EXPECTED_CHIPS_ON_CHAIN];
    for i in 0..count {
        if !enough[i] || changed[i] || median_norm <= 0.0 {
            continue;
        }
        let lambda = median_norm * f64::from(st.chip_freqs[i]) * secs[i];
        if lambda <= 0.0 {
            continue;
        }
        let z = (valid[i] as f64 - lambda) / lambda.sqrt();
        let attempts = valid[i] + dupes[i] + errors[i];
        let dupe_rate = dupes[i] as f64 / attempts.max(1) as f64;
        let err_rate = errors[i] as f64 / attempts.max(1) as f64;
        let sustained_dupes = dupes[i] >= 3 && dupe_rate > 0.02;
        let sustained_errors = errors[i] >= 2 && err_rate > 0.005;
        let hard_erroring =
            (dupes[i] >= 5 && dupe_rate > 0.05) || (errors[i] >= 3 && err_rate > 0.02);
        let lagging = z < -config.trim_z_score;
        if !(lagging || sustained_dupes || sustained_errors) {
            continue;
        }
        let s2 = st.stage2.as_mut().expect("stage2 present");
        if s2.down_steps[i] >= config.max_down_steps && !hard_erroring {
            continue;
        }
        let cur = st.chip_freqs[i];
        let next = cur.saturating_sub(step).max(min_chip_freq);
        if next < cur {
            st.chip_freqs[i] = next;
            st.trimmed_down[i] = next < st.base_freq_mhz;
            s2.down_steps[i] += 1;
            actions.push(TuneAction::SetChipFreq {
                chain: snap.chain,
                chip: i as u8,
                freq_mhz: next,
            });
            changed[i] = true;
            trimmed_now[i] = true;
            actions_count += 1;
            info!(
                chain = snap.chain,
                chip = i,
                z = %format!("{z:.2}"),
                dupes = dupes[i],
                errors = errors[i],
                from_mhz = cur,
                to_mhz = next,
                "Stage 2 trimmed statistically weak chip down."
            );
        }
    }

    // Step C: independent up-trim of strong, clean chips.
    let max_chip_freq = st
        .base_freq_mhz
        .saturating_add(config.max_chip_nudge_up_mhz)
        .min(config.max_freq_mhz)
        .min(*FREQ_RANGE_MHZ.end());
    let thermal_headroom = snap
        .die_temp_c
        .is_none_or(|d| d <= config.die_ceiling_c - 3.0)
        && snap
            .pcb_temp_c
            .is_none_or(|p| p <= config.pcb_ceiling_c - 3.0);
    let nudge_blocked = st.stage2.as_ref().expect("stage2 present").nudge_blocked;
    if thermal_ok
        && thermal_headroom
        && !nudge_blocked
        && config.max_chip_nudge_up_mhz > 0
        && config.max_nudge_batch > 0
        && median_norm > 0.0
    {
        let mut candidates: Vec<(usize, f64)> = (0..count)
            .filter(|&i| {
                let s2 = st.stage2.as_ref().expect("stage2 present");
                enough[i]
                    && !changed[i]
                    && !trimmed_now[i]
                    && !s2.ceiling_reached[i]
                    && !st.trimmed_down[i]
                    && dupes[i] == 0
                    && errors[i] == 0
                    && norm[i] >= median_norm * 1.03
                    && st.chip_freqs[i].saturating_add(step) <= max_chip_freq
            })
            .map(|i| (i, norm[i]))
            .collect();
        candidates.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        candidates.truncate(config.max_nudge_batch);
        for (i, _) in candidates {
            let prev = st.chip_freqs[i];
            let next = prev.saturating_add(step).min(max_chip_freq);
            if next > prev {
                st.chip_freqs[i] = next;
                actions.push(TuneAction::SetChipFreq {
                    chain: snap.chain,
                    chip: i as u8,
                    freq_mhz: next,
                });
                changed[i] = true;
                actions_count += 1;
                st.stage2
                    .as_mut()
                    .expect("stage2 present")
                    .pending_nudge_up
                    .push((i as u8, prev));
            }
        }
    }

    let s2 = st.stage2.as_mut().expect("stage2 present");
    for (i, was_changed) in changed.iter().enumerate().take(count) {
        if *was_changed {
            reset_chip_accum(s2, i);
        }
    }
    s2.pass += 1;
    let pending_left = !s2.pending_nudge_up.is_empty();
    if (actions_count == 0 && !pending_left) || s2.pass >= config.max_stage2_passes {
        // Do not lock an unverified nudge-up.
        if !s2.pending_nudge_up.is_empty() {
            for (chip_idx, prev_freq) in s2.pending_nudge_up.drain(..) {
                let i = usize::from(chip_idx);
                st.chip_freqs[i] = prev_freq;
                actions.push(TuneAction::SetChipFreq {
                    chain: snap.chain,
                    chip: chip_idx,
                    freq_mhz: prev_freq,
                });
            }
        }
        // Move to the final baseline guard measurement.
        let s2 = st.stage2.as_mut().expect("stage2 present");
        s2.kind = Stage2PhaseKind::Verify;
        s2.accum = [ChipStats::default(); EXPECTED_CHIPS_ON_CHAIN];
        s2.accum_secs = [0.0; EXPECTED_CHIPS_ON_CHAIN];
        s2.phase = WindowPhase::Settling {
            elapsed: Duration::ZERO,
        };
    } else {
        s2.phase = WindowPhase::Settling {
            elapsed: Duration::ZERO,
        };
    }
}

/// Maximum relative hashrate loss versus baseline accepted at the final guard.
const FINAL_GUARD_MAX_HASHRATE_LOSS: f64 = 0.08;

/// Final baseline guard: compare the trimmed profile with the baseline and
/// revert to the best Stage 1 point (or baseline) if it is worse.
fn stage2_final_guard(
    config: &AutotunerConfig,
    snap: &ChainSnapshot,
    st: &mut ChainState,
    count: usize,
    actions: &mut Vec<TuneAction>,
) {
    let s2 = st.stage2.as_ref().expect("stage2 present");
    let mut valid = 0u64;
    let mut secs = 0f64;
    for i in 0..count {
        valid += s2.accum[i].valid_nonces;
        secs = secs.max(s2.accum_secs[i]);
    }
    let final_ths = nonces_to_ths(valid, config.chip_difficulty, secs.max(1e-6))
        .min(nominal_chain_ths(count, st.base_freq_mhz) * MAX_NOMINAL_RATIO * 1.2);

    let baseline_pt = (st.stage1.baseline_voltage_mv, st.stage1.baseline_freq_mhz);
    let baseline = find_result(&st.stage1.results, baseline_pt)
        .copied()
        .filter(PointStats::usable);
    let stage1_pt = st.stage1.winner.unwrap_or(baseline_pt);

    let mut revert = false;
    let mut final_j = f64::NAN;
    let mut base_j = f64::NAN;
    if let Some(base) = baseline
        && final_ths > 0.0
    {
        final_j = profile_j_per_th(config, st, st.voltage_mv, st.mean_chip_freq(), final_ths);
        base_j = point_j_per_th(config, st.chip_count, st.chain_total, &base);
        let worse_eff = final_j > base_j * (1.0 + config.baseline_margin);
        let lost_hash = final_ths < base.avg_ths() * (1.0 - FINAL_GUARD_MAX_HASHRATE_LOSS);
        revert = worse_eff || lost_hash;
    }

    if revert
        && (st.voltage_mv, st.base_freq_mhz, st.mean_chip_freq())
            != (stage1_pt.0, stage1_pt.1, f64::from(stage1_pt.1))
        || (revert && st.chip_freqs[..count].iter().any(|&f| f != stage1_pt.1))
    {
        warn!(
            chain = snap.chain,
            final_ths = %format!("{final_ths:.3}"),
            final_j_per_th = %format!("{final_j:.2}"),
            baseline_j_per_th = %format!("{base_j:.2}"),
            revert_voltage_mv = stage1_pt.0,
            revert_freq_mhz = stage1_pt.1,
            "Stage 2 result worse than baseline; reverting to best Stage 1 point."
        );
        if st.voltage_mv != stage1_pt.0 {
            actions.push(TuneAction::SetChainVoltage {
                chain: snap.chain,
                voltage_mv: stage1_pt.0,
            });
        }
        st.voltage_mv = stage1_pt.0;
        st.base_freq_mhz = stage1_pt.1;
        actions.push(TuneAction::SetChainFreq {
            chain: snap.chain,
            freq_mhz: stage1_pt.1,
        });
        st.chip_freqs = [stage1_pt.1; EXPECTED_CHIPS_ON_CHAIN];
        st.trimmed_down = [false; EXPECTED_CHIPS_ON_CHAIN];
    } else if revert {
        revert = false;
    }

    let s2 = st.stage2.as_mut().expect("stage2 present");
    s2.verified_ths = Some(final_ths);
    s2.converged = true;
    let trimmed = (0..count).filter(|&i| st.trimmed_down[i]).count();
    let nudged = (0..count)
        .filter(|&i| st.chip_freqs[i] > st.base_freq_mhz)
        .count();
    info!(
        chain = snap.chain,
        voltage_mv = st.voltage_mv,
        base_freq_mhz = st.base_freq_mhz,
        passes = s2.pass,
        trimmed_down_chips = trimmed,
        nudged_up_chips = nudged,
        final_ths = %format!("{final_ths:.3}"),
        reverted_to_stage1 = revert,
        "Stage 2 converged; chain profile locked."
    );
}

fn chain_delta_totals(
    current: &[ChipStats; EXPECTED_CHIPS_ON_CHAIN],
    baseline: &[ChipStats; EXPECTED_CHIPS_ON_CHAIN],
    count: usize,
) -> (u64, u64, u64) {
    let mut valid = 0u64;
    let mut dupes = 0u64;
    let mut errors = 0u64;
    for i in 0..count {
        valid = valid.saturating_add(
            current[i]
                .valid_nonces
                .saturating_sub(baseline[i].valid_nonces),
        );
        dupes = dupes.saturating_add(current[i].duplicates.saturating_sub(baseline[i].duplicates));
        errors = errors
            .saturating_add(current[i].hw_errors.saturating_sub(baseline[i].hw_errors))
            .saturating_add(
                current[i]
                    .below_target
                    .saturating_sub(baseline[i].below_target),
            );
    }
    (valid, dupes, errors)
}

fn thermal_within_ceiling(
    config: &AutotunerConfig,
    die_temp_c: Option<f32>,
    pcb_temp_c: Option<f32>,
) -> bool {
    die_temp_c.is_none_or(|d| d <= config.die_ceiling_c)
        && pcb_temp_c.is_none_or(|p| p <= config.pcb_ceiling_c)
}

fn nonces_to_ths(valid_nonces: u64, chip_difficulty: u32, window_secs: f64) -> f64 {
    let hashes = (valid_nonces as f64) * f64::from(chip_difficulty) * (2f64.powi(32));
    (hashes / window_secs) / 1e12
}

fn nominal_chain_ths(chip_count: usize, freq_mhz: u32) -> f64 {
    // 1 hash per core per clock: chips * 114 * freq_mhz * 1e6 / 1e12.
    (chip_count as f64) * (NUM_CORES_ON_CHIP as f64) * f64::from(freq_mhz) / 1e6
}

fn parse_chain_index(raw: &str, line: usize) -> Result<u8> {
    let chain: u8 = raw
        .parse()
        .map_err(|_| anyhow!("line {line}: invalid chain index {raw:?}"))?;
    if !(1..=8).contains(&chain) {
        bail!("line {line}: chain index {chain} out of range (1..=8)");
    }
    Ok(chain)
}

fn validate_voltage_mv(mv: u32, line: usize) -> Result<()> {
    if !(MIN_VOLTAGE_MV..=MAX_VOLTAGE_MV).contains(&mv) {
        bail!("line {line}: voltage_mv {mv} out of range ({MIN_VOLTAGE_MV}..={MAX_VOLTAGE_MV})");
    }
    Voltage::new(mv as f32 / 1000.0)
        .map_err(|e| anyhow!("line {line}: invalid voltage_mv {mv}: {e}"))?;
    Ok(())
}

fn validate_freq_mhz(mhz: u32, line: usize) -> Result<()> {
    if !FREQ_RANGE_MHZ.contains(&mhz) {
        bail!(
            "line {line}: freq_mhz {mhz} out of range ({}..={})",
            FREQ_RANGE_MHZ.start(),
            FREQ_RANGE_MHZ.end()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config(mode: AutotuneMode, profile_path: PathBuf) -> AutotunerConfig {
        let mut cfg =
            AutotunerConfig::for_mode(AutotunePolicy::Force, mode, profile_path, 65.0, 64);
        cfg.min_voltage_mv = 8_000;
        cfg.max_voltage_mv = 8_200;
        cfg.voltage_step_mv = 100;
        cfg.min_freq_mhz = 400;
        cfg.max_freq_mhz = 475;
        cfg.stage1_freq_step_mhz = 25;
        cfg.stage2_chip_step_mhz = 12;
        cfg.settle_duration = Duration::from_secs(10);
        cfg.stage1_window = Duration::from_secs(120);
        cfg.stage2_window = Duration::from_secs(300);
        cfg.max_stage2_passes = 6;
        cfg
    }

    fn make_snap(chain: u8, chips: [ChipStats; EXPECTED_CHIPS_ON_CHAIN]) -> ChainSnapshot {
        ChainSnapshot {
            chain,
            running: true,
            hashing: true,
            chip_count: EXPECTED_CHIPS_ON_CHAIN,
            die_temp_c: Some(60.0),
            pcb_temp_c: Some(45.0),
            chips,
        }
    }

    /// Expected valid diff-64 nonces per chip for a clean window at `freq_mhz`.
    fn clean_nonces_per_chip(freq_mhz: u32, window_secs: f64) -> u64 {
        let chip_hashes = (NUM_CORES_ON_CHIP as f64) * f64::from(freq_mhz) * 1e6 * window_secs;
        let diff64 = 64.0 * 2f64.powi(32);
        (chip_hashes / diff64).round().max(1.0) as u64
    }

    #[test]
    fn env_policy_and_mode_parsing() {
        assert_eq!(AutotunePolicy::parse("off").unwrap(), AutotunePolicy::Off);
        assert_eq!(AutotunePolicy::parse("auto").unwrap(), AutotunePolicy::Auto);
        assert_eq!(
            AutotunePolicy::parse("FORCE").unwrap(),
            AutotunePolicy::Force
        );
        assert!(AutotunePolicy::parse("invalid").is_err());

        assert_eq!(
            AutotuneMode::parse("efficiency").unwrap(),
            AutotuneMode::Efficiency
        );
        assert_eq!(
            AutotuneMode::parse("Balanced").unwrap(),
            AutotuneMode::Balanced
        );
        assert!(AutotuneMode::parse("turbo").is_err());
    }

    /// Deterministic Poisson-like pseudo random generator for noise tests.
    struct Lcg(u64);

    impl Lcg {
        fn next_f64(&mut self) -> f64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((self.0 >> 11) as f64) / ((1u64 << 53) as f64)
        }

        /// Knuth Poisson sampler.
        fn poisson(&mut self, lambda: f64) -> u64 {
            let l = (-lambda).exp();
            let mut k = 0u64;
            let mut p = 1.0;
            loop {
                k += 1;
                p *= self.next_f64();
                if p <= l {
                    return k - 1;
                }
            }
        }
    }

    struct SimOutcome {
        voltage_mv: u32,
        chip_freqs: [u32; EXPECTED_CHIPS_ON_CHAIN],
        stage1_points: Vec<(u32, u32)>,
    }

    /// Drive the tuner with 2 s ticks until locked (or `max_ticks`).
    /// `behavior(v, chip_freq, in_stage2, chip) -> (nonce_factor, dupes, errors)`
    /// returns the fraction of nominal nonces produced plus error counts for
    /// the elapsed tick.
    fn run_sim<F>(tuner: &mut Autotuner, chain: u8, max_ticks: usize, mut behavior: F) -> SimOutcome
    where
        F: FnMut(u32, u32, bool, usize, f64) -> (f64, u64, u64),
    {
        let mut cur_v = 0u32;
        let mut chip_freqs = [0u32; EXPECTED_CHIPS_ON_CHAIN];
        let mut chips = [ChipStats::default(); EXPECTED_CHIPS_ON_CHAIN];
        let mut stage1_points = Vec::new();
        let mut frac = [0f64; EXPECTED_CHIPS_ON_CHAIN];
        let mut emitted = [0u64; EXPECTED_CHIPS_ON_CHAIN];
        for (i, f) in frac.iter_mut().enumerate() {
            // Stagger chips so rounding does not line up across the chain.
            *f = i as f64 / EXPECTED_CHIPS_ON_CHAIN as f64;
            emitted[i] = f.round() as u64;
        }
        let dt = 2.0;
        for _ in 0..max_ticks {
            if tuner.stage() == AutotunerStage::Locked {
                break;
            }
            let in_s1 = tuner.stage() == AutotunerStage::Stage1ChainSweep;
            let actions = tuner.tick(Duration::from_secs(2), &[make_snap(chain, chips)]);
            for a in actions {
                match a {
                    TuneAction::SetChainVoltage { voltage_mv, .. } => cur_v = voltage_mv,
                    TuneAction::SetChainFreq { freq_mhz, .. } => {
                        chip_freqs = [freq_mhz; EXPECTED_CHIPS_ON_CHAIN];
                        if in_s1 {
                            stage1_points.push((cur_v, freq_mhz));
                        }
                    }
                    TuneAction::SetChipFreq { chip, freq_mhz, .. } => {
                        chip_freqs[usize::from(chip)] = freq_mhz;
                    }
                }
            }
            let in_s2 = tuner.stage() == AutotunerStage::Stage2ChipTrim;
            for (idx, c) in chips.iter_mut().enumerate() {
                let (factor, d, e) = behavior(cur_v, chip_freqs[idx], in_s2, idx, dt);
                let f_mhz = chip_freqs[idx].max(1);
                let n = (NUM_CORES_ON_CHIP as f64) * f64::from(f_mhz) * 1e6 * dt
                    / (64.0 * 2f64.powi(32));
                // Emit rounded cumulative counts so each window sees close to
                // the expected nonce count (no per-tick floor bias).
                frac[idx] += n * factor;
                let target = frac[idx].round() as u64;
                if target > emitted[idx] {
                    c.valid_nonces += target - emitted[idx];
                    emitted[idx] = target;
                }
                c.duplicates += d;
                c.hw_errors += e;
            }
        }
        SimOutcome {
            voltage_mv: cur_v,
            chip_freqs,
            stage1_points,
        }
    }

    fn tmp_profile(name: &str) -> (PathBuf, PathBuf) {
        let tmp_dir = std::env::temp_dir().join(format!(
            "mujina-autotuner-{name}-{}-{}",
            std::process::id(),
            TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::create_dir_all(&tmp_dir);
        let p = tmp_dir.join("tune.conf");
        (tmp_dir, p)
    }

    #[test]
    fn stage1_candidates_start_with_baseline_and_include_8200mv() {
        let cfg = test_config(
            AutotuneMode::Efficiency,
            PathBuf::from("/boot/mujina-tune.conf"),
        );
        let mut cfg = cfg;
        cfg.min_voltage_mv = 8_000;
        cfg.max_voltage_mv = 8_600;
        cfg.min_freq_mhz = 350;
        cfg.max_freq_mhz = 525;
        let c = stage1_candidates(&cfg, 8_300, 450);
        assert_eq!(c[0], (8_300, 450));
        assert!(c.contains(&(8_200, 450)));
        assert!(c.contains(&(8_200, 400)));
        assert!(c.len() <= 12, "bounded candidate set, got {}", c.len());
        let c2 = stage1_candidates(&cfg, 8_200, 450);
        assert_eq!(c2[0], (8_200, 450));
        assert_eq!(c2.len(), 9);
    }

    #[test]
    fn power_model_includes_fixed_overhead_and_matches_baseline_wall_power() {
        let cfg = test_config(
            AutotuneMode::Efficiency,
            PathBuf::from("/boot/mujina-tune.conf"),
        );
        let rig: f64 = [(8_200, 450.0), (8_200, 375.0), (8_200, 450.0)]
            .iter()
            .map(|&(v, f)| modeled_chain_wall_w(&cfg, 63, 3, v, f))
            .sum();
        assert!((680.0..=710.0).contains(&rig), "modeled rig wall {rig}");

        // With fixed overhead, lowering frequency raises J/TH once hashrate
        // falls proportionally, whereas a pure V^2*f / TH proxy is flat.
        let hi = modeled_chain_wall_w(&cfg, 63, 3, 8_200, 450.0) / 3.05;
        let lo = modeled_chain_wall_w(&cfg, 63, 3, 8_200, 350.0) / (3.05 * 350.0 / 450.0);
        assert!(
            lo > hi,
            "low-frequency point should look less efficient: {lo} vs {hi}"
        );
    }

    #[test]
    fn stage1_measures_baseline_first_and_keeps_it_without_real_gain() {
        let (tmp_dir, profile_path) = tmp_profile("s1-baseline");
        let mut cfg = test_config(AutotuneMode::Efficiency, profile_path);
        cfg.max_freq_mhz = 525;
        let mut tuner =
            Autotuner::start_tuning(cfg, &[(6, EXPECTED_CHIPS_ON_CHAIN, 8_200, 450)]).unwrap();
        let out = run_sim(&mut tuner, 6, 20_000, |_, _, _, _, _| (1.0, 0, 0));
        assert_eq!(
            out.stage1_points[0],
            (8_200, 450),
            "baseline measured first"
        );
        // Uniform clean silicon at equal hashrate: the guard never accepts a
        // point worse than baseline, and a lower clean voltage may win.
        assert!(out.voltage_mv <= 8_200);
        let st = &tuner.chains[&6];
        let base = find_result(&st.stage1.results, (8_200, 450)).unwrap();
        let win = find_result(&st.stage1.results, (out.voltage_mv, out.chip_freqs[0])).unwrap();
        assert!(
            point_j_per_th(&tuner.config, 63, 1, win)
                <= point_j_per_th(&tuner.config, 63, 1, base) * (1.0 - 0.02)
                || (out.voltage_mv, out.chip_freqs[0]) == (8_200, 450)
        );
        assert_eq!(tuner.stage(), AutotunerStage::Locked);
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn stage1_rejects_on_error_rate_not_single_stray_duplicate() {
        let (tmp_dir, profile_path) = tmp_profile("s1-rate");
        let mut cfg = test_config(AutotuneMode::Efficiency, profile_path);
        cfg.max_chip_nudge_up_mhz = 0;
        let mut tuner =
            Autotuner::start_tuning(cfg, &[(6, EXPECTED_CHIPS_ON_CHAIN, 8_200, 450)]).unwrap();
        let stray = std::cell::Cell::new(false);
        let out = run_sim(&mut tuner, 6, 20_000, |v, f, _, _, _| {
            // One stray duplicate at 8.1 V / 450 MHz.
            if v == 8_100 && f == 450 && !stray.get() {
                stray.set(true);
                return (1.0, 1, 0);
            }
            // 8.1 V browns out at 400 MHz (simulated silicon quirk).
            if v == 8_100 && f == 400 {
                return (0.5, 0, 0);
            }
            (1.0, 0, 0)
        });
        let st = &tuner.chains[&6];
        let p = find_result(&st.stage1.results, (8_100, 450)).expect("8.1 V/450 measured");
        assert!(
            p.usable(),
            "single stray duplicate must not reject a window"
        );
        let brown = find_result(&st.stage1.results, (8_100, 400)).expect("8.1 V/400 measured");
        assert!(!brown.usable(), "brownout (nonce drop) must be rejected");
        assert_eq!(tuner.stage(), AutotunerStage::Locked);
        let _ = out;
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn stage1_high_duplicate_rate_rejects_candidate() {
        let (tmp_dir, profile_path) = tmp_profile("s1-dupes");
        let cfg = test_config(AutotuneMode::Efficiency, profile_path);
        let mut tuner =
            Autotuner::start_tuning(cfg, &[(6, EXPECTED_CHIPS_ON_CHAIN, 8_200, 450)]).unwrap();
        let counter = std::cell::Cell::new(0u32);
        run_sim(&mut tuner, 6, 20_000, |v, f, _, idx, _| {
            if v == 8_100 && f == 500 - 50 && idx == 3 {
                // ~ duplicates on one chip every other tick: well above 1.5%.
                let c = counter.get();
                counter.set(c + 1);
                return (1.0, u64::from(c.is_multiple_of(2)) * 3, 0);
            }
            (1.0, 0, 0)
        });
        let st = &tuner.chains[&6];
        let p = find_result(&st.stage1.results, (8_100, 450)).expect("measured");
        assert!(!p.usable(), "sustained duplicate rate must reject");
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn stage2_poisson_noise_on_healthy_chips_does_not_mass_trim() {
        let (tmp_dir, profile_path) = tmp_profile("s2-noise");
        let mut cfg = test_config(AutotuneMode::Efficiency, profile_path);
        cfg.max_chip_nudge_up_mhz = 0;
        let mut tuner =
            Autotuner::start_tuning(cfg, &[(6, EXPECTED_CHIPS_ON_CHAIN, 8_200, 450)]).unwrap();
        let mut rng = Lcg(42);
        let out = run_sim(&mut tuner, 6, 20_000, |_, f, in_s2, _, dt| {
            if in_s2 {
                let lambda = clean_nonces_per_chip(f, dt) as f64;
                let k = rng.poisson(lambda);
                (k as f64 / lambda, 0, 0)
            } else {
                (1.0, 0, 0)
            }
        });
        assert_eq!(tuner.stage(), AutotunerStage::Locked);
        let trimmed = out.chip_freqs.iter().filter(|&&f| f < 450).count();
        assert!(
            trimmed <= 2,
            "Poisson noise trimmed {trimmed} healthy chips"
        );
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn stage2_trims_weak_and_duping_chips_within_bounds() {
        let (tmp_dir, profile_path) = tmp_profile("s2-weak");
        let mut cfg = test_config(AutotuneMode::Efficiency, profile_path.clone());
        cfg.max_chip_nudge_up_mhz = 0;
        let mut tuner =
            Autotuner::start_tuning(cfg, &[(6, EXPECTED_CHIPS_ON_CHAIN, 8_200, 450)]).unwrap();
        let out = run_sim(&mut tuner, 6, 20_000, |_, f, in_s2, idx, _| {
            if in_s2 && idx == 7 && f > 426 {
                (0.9, 2, 0) // dupes until trimmed two steps
            } else if in_s2 && idx == 19 && f >= 438 {
                (0.35, 0, 0) // genuinely weak until trimmed one step
            } else {
                (1.0, 0, 0)
            }
        });
        assert_eq!(tuner.stage(), AutotunerStage::Locked);
        assert!(
            out.chip_freqs[7] <= 426,
            "duping chip trimmed: {}",
            out.chip_freqs[7]
        );
        assert!(out.chip_freqs[19] < 450, "weak chip trimmed");
        assert!(
            out.chip_freqs[19] >= 450 - 3 * 12,
            "down-trim bounded to 3 steps"
        );
        assert_eq!(out.chip_freqs[0], 450);
        let trimmed = out.chip_freqs.iter().filter(|&&f| f < 450).count();
        assert!(trimmed <= 4, "only weak chips trimmed, got {trimmed}");
        assert!(tuner.profile_saved());
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn stage2_strong_chips_trim_up_even_when_other_chips_are_trimmed() {
        let (tmp_dir, profile_path) = tmp_profile("s2-up");
        let mut cfg = test_config(AutotuneMode::Efficiency, profile_path);
        cfg.max_chip_nudge_up_mhz = 12;
        cfg.max_nudge_batch = 4;
        let mut tuner =
            Autotuner::start_tuning(cfg, &[(8, EXPECTED_CHIPS_ON_CHAIN, 8_200, 450)]).unwrap();
        let out = run_sim(&mut tuner, 8, 20_000, |_, f, in_s2, idx, _| {
            if in_s2 && idx == 19 && f >= 438 {
                (0.35, 0, 0) // weak until trimmed one step
            } else if in_s2 && (idx == 2 || idx == 5) {
                (1.15, 0, 0)
            } else {
                (1.0, 0, 0)
            }
        });
        assert_eq!(tuner.stage(), AutotunerStage::Locked);
        assert!(out.chip_freqs[19] < 450);
        assert_eq!(out.chip_freqs[2], 462, "strong chip nudged up");
        assert_eq!(out.chip_freqs[5], 462, "strong chip nudged up");
        assert_eq!(out.chip_freqs[0], 450);
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn final_guard_reverts_when_stage2_loses_hashrate() {
        let (tmp_dir, profile_path) = tmp_profile("s2-guard");
        let cfg = test_config(AutotuneMode::Efficiency, profile_path.clone());
        let mut tuner =
            Autotuner::start_tuning(cfg, &[(7, EXPECTED_CHIPS_ON_CHAIN, 8_200, 450)]).unwrap();
        // Chip 19 is weak and gets trimmed, but once any chip is trimmed the
        // shared voltage domain drags every chip down by 30%, so the trimmed
        // profile ends far below baseline and must be reverted.
        let trimmed = std::cell::Cell::new(false);
        let out = run_sim(&mut tuner, 7, 20_000, |_, f, in_s2, idx, _| {
            if in_s2 && idx == 19 && f < 450 {
                trimmed.set(true);
            }
            if in_s2 && idx == 19 && !trimmed.get() {
                return (0.35, 0, 0);
            }
            if in_s2 && trimmed.get() {
                return (0.7, 0, 0);
            }
            (1.0, 0, 0)
        });
        assert_eq!(tuner.stage(), AutotunerStage::Locked);
        assert_eq!(out.voltage_mv, 8_200);
        assert!(out.chip_freqs.iter().all(|&f| f == 450));
        let loaded = TuneProfile::load(&profile_path).unwrap();
        assert_eq!(loaded.chains[&7].base_freq_mhz, 450);
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn profile_round_trip_and_owasp_rejections() {
        let mut chains = BTreeMap::new();
        let mut chip_freqs = BTreeMap::new();
        chip_freqs.insert(0, 412);
        chip_freqs.insert(62, 437);
        chains.insert(
            6,
            ChainProfile {
                voltage_mv: 8_200,
                base_freq_mhz: 425,
                chip_freqs,
            },
        );
        chains.insert(
            7,
            ChainProfile {
                voltage_mv: 8_300,
                base_freq_mhz: 450,
                chip_freqs: BTreeMap::new(),
            },
        );
        let profile = TuneProfile {
            version: PROFILE_VERSION,
            mode: AutotuneMode::Efficiency,
            chains,
        };

        let tmp_dir =
            std::env::temp_dir().join(format!("mujina-autotuner-io-{}", std::process::id()));
        let _ = fs::create_dir_all(&tmp_dir);
        let path = tmp_dir.join("mujina-tune.conf");
        profile.save_atomic(&path).unwrap();
        let loaded = TuneProfile::load(&path).unwrap();
        assert_eq!(loaded, profile);

        // Path traversal rejected.
        assert!(validate_profile_path(Path::new("/boot/../etc/passwd")).is_err());
        assert!(validate_profile_path(Path::new("")).is_err());

        // Oversized input rejected.
        let oversized = "#".repeat(MAX_PROFILE_BYTES + 1);
        assert!(TuneProfile::parse(&oversized).is_err());

        // Out-of-bounds voltage, frequency, chip index, unknown keys, missing fields, NUL byte.
        assert!(
            TuneProfile::parse("version=1\nchain.6.voltage_mv=9500\nchain.6.freq_mhz=425\n")
                .is_err()
        );
        assert!(
            TuneProfile::parse("version=1\nchain.6.voltage_mv=8200\nchain.6.freq_mhz=700\n")
                .is_err()
        );
        assert!(
            TuneProfile::parse(
                "version=1\nchain.6.voltage_mv=8200\nchain.6.freq_mhz=425\nchain.6.chip.63.freq_mhz=400\n"
            )
            .is_err()
        );
        assert!(
            TuneProfile::parse(
                "version=1\nchain.6.voltage_mv=8200\nchain.6.freq_mhz=425\nevil=1\n"
            )
            .is_err()
        );
        assert!(
            TuneProfile::parse("version=2\nchain.6.voltage_mv=8200\nchain.6.freq_mhz=425\n")
                .is_err()
        );
        assert!(TuneProfile::parse("version=1\nchain.6.voltage_mv=8200\n").is_err());
        assert!(
            TuneProfile::parse("version=1\nchain.6.voltage_mv=8200\nchain.6.freq_mhz=425\0\n")
                .is_err()
        );

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn loaded_profile_starts_locked_with_zero_hunting() {
        let mut chains = BTreeMap::new();
        let mut chip_freqs = BTreeMap::new();
        chip_freqs.insert(3, 412);
        chains.insert(
            6,
            ChainProfile {
                voltage_mv: 8_200,
                base_freq_mhz: 425,
                chip_freqs,
            },
        );
        let profile = TuneProfile {
            version: PROFILE_VERSION,
            mode: AutotuneMode::Efficiency,
            chains,
        };
        let cfg = test_config(
            AutotuneMode::Efficiency,
            PathBuf::from("/boot/mujina-tune.conf"),
        );
        let mut tuner =
            Autotuner::from_loaded_profile(cfg, &[(6, EXPECTED_CHIPS_ON_CHAIN)], &profile);

        assert_eq!(tuner.stage(), AutotunerStage::Locked);
        assert!(tuner.profile_loaded());
        let st = tuner.status();
        assert_eq!(st.stage, "locked");
        assert_eq!(st.chains.len(), 1);
        assert_eq!(st.chains[0].trimmed_down_chips, 1);
        assert!(st.chains[0].locked);

        let chips = [ChipStats::default(); EXPECTED_CHIPS_ON_CHAIN];
        assert!(
            tuner
                .tick(Duration::from_secs(30), &[make_snap(6, chips)])
                .is_empty()
        );
    }
}
