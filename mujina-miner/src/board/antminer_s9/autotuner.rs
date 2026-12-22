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
//! 1. **Stage 1 (Chain sweep):** For each active chain independently, sweep
//!    voltage and broadcast frequency within safe hardware and thermal bounds.
//!    Measure clean settling windows of diff-64 valid nonces, duplicates, and
//!    below-target/HW errors. Detect voltage-domain brownouts early and back
//!    off so each chain locks at a zero-dupe, zero-error, high-efficiency
//!    `(voltage_mv, base_freq_mhz)`.
//! 2. **Stage 2 (Bounded chip trim & lock):** Starting from each chain's locked
//!    Stage 1 operating point, observe per-chip counters over clean settling
//!    windows. Trim lagging, duping, or erroring outlier chips down in clean
//!    PLL steps. Optionally nudge strong headroom chips up cautiously inside a
//!    tight board-level voltage-domain guard that immediately rolls back if
//!    chain total valid nonces drop or any sibling chip develops duplicates or
//!    errors. Once converged (or max passes reached), save the profile
//!    atomically and **lock** so the tuner stops hunting.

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
                stage1_window: Duration::from_secs(30),
                stage2_window: Duration::from_secs(45),
                max_stage2_passes: 8,
                chip_difficulty: chip_difficulty.max(1),
                min_efficiency_ratio: 0.90,
                min_valid_nonces_stage1: 10,
                max_nudge_batch: 4,
                board_drop_rollback_ratio: 0.98,
                lagging_chip_ratio: 0.75,
                strong_chip_ratio: 1.05,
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
                stage1_window: Duration::from_secs(30),
                stage2_window: Duration::from_secs(45),
                max_stage2_passes: 8,
                chip_difficulty: chip_difficulty.max(1),
                min_efficiency_ratio: 0.90,
                min_valid_nonces_stage1: 10,
                max_nudge_batch: 4,
                board_drop_rollback_ratio: 0.98,
                lagging_chip_ratio: 0.75,
                strong_chip_ratio: 1.05,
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
    pub fn start_tuning(config: AutotunerConfig, active_chains: &[(u8, usize)]) -> Result<Self> {
        config.validate()?;
        let mut chains = BTreeMap::new();
        for &(chain, chip_count) in active_chains {
            chains.insert(
                chain,
                ChainState::new_stage1(chip_count, config.min_voltage_mv, config.min_freq_mhz),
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

/// Best clean operating point discovered during Stage 1 for one chain.
#[derive(Debug, Clone, Copy)]
struct Stage1Candidate {
    voltage_mv: u32,
    freq_mhz: u32,
    effective_ths: f64,
    score: f64,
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

#[derive(Debug, Clone)]
struct Stage1State {
    candidate_voltage_mv: u32,
    candidate_freq_mhz: u32,
    phase: WindowPhase,
    best: Option<Stage1Candidate>,
    done: bool,
}

#[derive(Debug, Clone)]
struct Stage2State {
    pass: usize,
    phase: WindowPhase,
    /// Chips nudged up in the previous pass: `(chip_idx, previous_freq_mhz)`.
    pending_nudge_up: Vec<(u8, u32)>,
    /// Chain total valid nonces from the last clean window before a nudge-up.
    prev_chain_valid: u64,
    /// Set once a board-level rollback occurs so we stop pushing chips up.
    nudge_blocked: bool,
    /// Chips that should never be nudged up again.
    ceiling_reached: [bool; EXPECTED_CHIPS_ON_CHAIN],
    converged: bool,
}

#[derive(Debug, Clone)]
struct ChainState {
    chip_count: usize,
    voltage_mv: u32,
    base_freq_mhz: u32,
    chip_freqs: [u32; EXPECTED_CHIPS_ON_CHAIN],
    trimmed_down: [bool; EXPECTED_CHIPS_ON_CHAIN],
    stage1: Stage1State,
    stage2: Option<Stage2State>,
}

impl ChainState {
    fn new_stage1(chip_count: usize, start_voltage_mv: u32, start_freq_mhz: u32) -> Self {
        Self {
            chip_count,
            voltage_mv: start_voltage_mv,
            base_freq_mhz: start_freq_mhz,
            chip_freqs: [start_freq_mhz; EXPECTED_CHIPS_ON_CHAIN],
            trimmed_down: [false; EXPECTED_CHIPS_ON_CHAIN],
            stage1: Stage1State {
                candidate_voltage_mv: start_voltage_mv,
                candidate_freq_mhz: start_freq_mhz,
                phase: WindowPhase::ApplyPending,
                best: None,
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
            voltage_mv,
            base_freq_mhz,
            chip_freqs,
            trimmed_down,
            stage1: Stage1State {
                candidate_voltage_mv: voltage_mv,
                candidate_freq_mhz: base_freq_mhz,
                phase: WindowPhase::ApplyPending,
                best: None,
                done: true,
            },
            stage2: Some(Stage2State {
                pass: 0,
                phase: WindowPhase::ApplyPending,
                pending_nudge_up: Vec::new(),
                prev_chain_valid: 0,
                nudge_blocked: true,
                ceiling_reached: [true; EXPECTED_CHIPS_ON_CHAIN],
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

    fn enter_stage2(&mut self) {
        self.chip_freqs = [self.base_freq_mhz; EXPECTED_CHIPS_ON_CHAIN];
        self.trimmed_down = [false; EXPECTED_CHIPS_ON_CHAIN];
        self.stage2 = Some(Stage2State {
            pass: 0,
            phase: WindowPhase::Settling {
                elapsed: Duration::ZERO,
            },
            pending_nudge_up: Vec::new(),
            prev_chain_valid: 0,
            nudge_blocked: false,
            ceiling_reached: [false; EXPECTED_CHIPS_ON_CHAIN],
            converged: false,
        });
    }
}

/// Step Stage 1 (chain-level voltage/frequency sweep) for one chain.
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

    match &mut st.stage1.phase {
        WindowPhase::ApplyPending => {
            let v = st.stage1.candidate_voltage_mv;
            let f = st.stage1.candidate_freq_mhz;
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

            // Early abort on duplicates, HW/below-target errors, or thermal ceiling.
            if delta_dupes > 0 || delta_errors > 0 || !thermal_ok {
                info!(
                    chain = snap.chain,
                    voltage_mv = st.stage1.candidate_voltage_mv,
                    freq_mhz = st.stage1.candidate_freq_mhz,
                    delta_dupes,
                    delta_errors,
                    thermal_ok,
                    "Stage 1 candidate rejected early; backing off to next voltage step."
                );
                advance_stage1_voltage(config, snap.chain, st, actions);
                return;
            }

            if *measured < config.stage1_window {
                return;
            }

            let window_secs = measured.as_secs_f64().max(1e-6);
            let effective_ths = nonces_to_ths(delta_valid, config.chip_difficulty, window_secs);
            let nominal_ths = nominal_chain_ths(count, st.stage1.candidate_freq_mhz);
            let efficiency_ratio = if nominal_ths > 0.0 {
                effective_ths / nominal_ths
            } else {
                0.0
            };

            let clean = delta_valid >= config.min_valid_nonces_stage1
                && efficiency_ratio >= config.min_efficiency_ratio;

            if clean {
                let score = stage1_score(
                    config.mode,
                    st.stage1.candidate_voltage_mv,
                    st.stage1.candidate_freq_mhz,
                    effective_ths,
                );
                let candidate = Stage1Candidate {
                    voltage_mv: st.stage1.candidate_voltage_mv,
                    freq_mhz: st.stage1.candidate_freq_mhz,
                    effective_ths,
                    score,
                };
                let improved = st
                    .stage1
                    .best
                    .is_none_or(|prev| is_better_stage1(candidate, prev));
                if improved {
                    st.stage1.best = Some(candidate);
                }
                info!(
                    chain = snap.chain,
                    voltage_mv = candidate.voltage_mv,
                    freq_mhz = candidate.freq_mhz,
                    effective_ths = %format!("{:.3}", candidate.effective_ths),
                    efficiency_ratio = %format!("{:.3}", efficiency_ratio),
                    improved,
                    "Stage 1 candidate clean."
                );

                // Step frequency higher at the same voltage if room remains.
                let next_freq = st
                    .stage1
                    .candidate_freq_mhz
                    .saturating_add(config.stage1_freq_step_mhz);
                if next_freq <= config.max_freq_mhz {
                    st.stage1.candidate_freq_mhz = next_freq;
                    st.stage1.phase = WindowPhase::ApplyPending;
                } else {
                    advance_stage1_voltage(config, snap.chain, st, actions);
                }
            } else {
                info!(
                    chain = snap.chain,
                    voltage_mv = st.stage1.candidate_voltage_mv,
                    freq_mhz = st.stage1.candidate_freq_mhz,
                    delta_valid,
                    efficiency_ratio = %format!("{:.3}", efficiency_ratio),
                    "Stage 1 brownout/nonce drop detected; advancing voltage."
                );
                advance_stage1_voltage(config, snap.chain, st, actions);
            }
        }
    }
}

/// Move Stage 1 to the next voltage step, or lock the winning Stage 1 point.
fn advance_stage1_voltage(
    config: &AutotunerConfig,
    chain: u8,
    st: &mut ChainState,
    actions: &mut Vec<TuneAction>,
) {
    let next_v = st
        .stage1
        .candidate_voltage_mv
        .saturating_add(config.voltage_step_mv);
    if next_v <= config.max_voltage_mv {
        st.stage1.candidate_voltage_mv = next_v;
        st.stage1.candidate_freq_mhz = config.min_freq_mhz;
        st.stage1.phase = WindowPhase::ApplyPending;
    } else {
        let (win_v, win_f) = match st.stage1.best {
            Some(best) => (best.voltage_mv, best.freq_mhz),
            None => {
                warn!(
                    chain,
                    voltage_mv = config.min_voltage_mv,
                    freq_mhz = config.min_freq_mhz,
                    "Stage 1 found no clean candidate; falling back to conservative minimum."
                );
                (config.min_voltage_mv, config.min_freq_mhz)
            }
        };
        st.voltage_mv = win_v;
        st.base_freq_mhz = win_f;
        st.chip_freqs = [win_f; EXPECTED_CHIPS_ON_CHAIN];
        st.stage1.done = true;
        actions.push(TuneAction::SetChainVoltage {
            chain,
            voltage_mv: win_v,
        });
        actions.push(TuneAction::SetChainFreq {
            chain,
            freq_mhz: win_f,
        });
        info!(
            chain,
            voltage_mv = win_v,
            base_freq_mhz = win_f,
            "Stage 1 locked chain base operating point."
        );
    }
}

/// Step Stage 2 (bounded per-chip trim & convergence lock) for one chain.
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
    let Some(s2) = st.stage2.as_mut() else {
        return;
    };
    if s2.converged {
        return;
    }

    match &mut s2.phase {
        WindowPhase::ApplyPending => {
            s2.phase = WindowPhase::Settling {
                elapsed: Duration::ZERO,
            };
        }
        WindowPhase::Settling { elapsed: settled } => {
            *settled = settled.saturating_add(elapsed);
            if *settled >= config.settle_duration {
                s2.phase = WindowPhase::Measuring {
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
            if *measured < config.stage2_window {
                return;
            }

            let count = snap.chip_count.min(EXPECTED_CHIPS_ON_CHAIN);
            let mut per_chip = [(0u64, 0u64, 0u64); EXPECTED_CHIPS_ON_CHAIN];
            let mut valid_samples = Vec::with_capacity(count);
            let mut chain_total_valid = 0u64;
            let mut any_error_or_dupe = false;

            for i in 0..count {
                let d_valid = snap.chips[i]
                    .valid_nonces
                    .saturating_sub(baseline[i].valid_nonces);
                let d_dupes = snap.chips[i]
                    .duplicates
                    .saturating_sub(baseline[i].duplicates);
                let d_errors = snap.chips[i]
                    .hw_errors
                    .saturating_sub(baseline[i].hw_errors)
                    .saturating_add(
                        snap.chips[i]
                            .below_target
                            .saturating_sub(baseline[i].below_target),
                    );
                per_chip[i] = (d_valid, d_dupes, d_errors);
                valid_samples.push(d_valid);
                chain_total_valid = chain_total_valid.saturating_add(d_valid);
                if d_dupes > 0 || d_errors > 0 {
                    any_error_or_dupe = true;
                }
            }

            let median_valid = median_u64(&mut valid_samples);
            let thermal_ok = thermal_within_ceiling(config, snap.die_temp_c, snap.pcb_temp_c);
            let mut pass_actions = 0usize;

            // Step A: Board-level voltage-domain rollback guard for previous nudge-up.
            let mut rolled_back = false;
            if !s2.pending_nudge_up.is_empty() {
                let min_expected_valid =
                    (s2.prev_chain_valid as f64 * config.board_drop_rollback_ratio) as u64;
                let board_dropped =
                    s2.prev_chain_valid > 0 && chain_total_valid < min_expected_valid;
                if board_dropped || any_error_or_dupe || !thermal_ok {
                    warn!(
                        chain = snap.chain,
                        prev_chain_valid = s2.prev_chain_valid,
                        chain_total_valid,
                        any_error_or_dupe,
                        thermal_ok,
                        chips = s2.pending_nudge_up.len(),
                        "Stage 2 board-level voltage-domain guard tripped; rolling back chip nudge-up."
                    );
                    for (chip_idx, prev_freq) in s2.pending_nudge_up.drain(..) {
                        let idx = usize::from(chip_idx);
                        st.chip_freqs[idx] = prev_freq;
                        s2.ceiling_reached[idx] = true;
                        actions.push(TuneAction::SetChipFreq {
                            chain: snap.chain,
                            chip: chip_idx,
                            freq_mhz: prev_freq,
                        });
                        pass_actions += 1;
                    }
                    s2.nudge_blocked = true;
                    rolled_back = true;
                } else {
                    // Nudge-up held cleanly across the board.
                    s2.pending_nudge_up.clear();
                    s2.prev_chain_valid = chain_total_valid;
                }
            } else {
                s2.prev_chain_valid = chain_total_valid;
            }

            // Step B: Trim outlier chips down (errors, dupes, or severe lag).
            let min_chip_freq = st
                .base_freq_mhz
                .saturating_sub(config.max_chip_trim_down_mhz)
                .max(*FREQ_RANGE_MHZ.start());
            let lag_threshold = (median_valid as f64 * config.lagging_chip_ratio) as u64;
            let mut trimmed_this_pass = 0usize;

            if !rolled_back {
                for i in 0..count {
                    let (d_valid, d_dupes, d_errors) = per_chip[i];
                    let lagging = median_valid > 0 && d_valid < lag_threshold;
                    if d_dupes > 0 || d_errors > 0 || lagging {
                        let cur = st.chip_freqs[i];
                        let next = cur
                            .saturating_sub(config.stage2_chip_step_mhz)
                            .max(min_chip_freq);
                        s2.ceiling_reached[i] = true;
                        if next < cur {
                            st.chip_freqs[i] = next;
                            st.trimmed_down[i] = true;
                            actions.push(TuneAction::SetChipFreq {
                                chain: snap.chain,
                                chip: i as u8,
                                freq_mhz: next,
                            });
                            trimmed_this_pass += 1;
                            pass_actions += 1;
                        }
                    }
                }
            }

            // Step C: Bounded, cautious headroom nudge-up only when the entire
            // chain is clean and thermally comfortable.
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

            if !rolled_back
                && trimmed_this_pass == 0
                && !any_error_or_dupe
                && !s2.nudge_blocked
                && config.max_chip_nudge_up_mhz > 0
                && config.max_nudge_batch > 0
                && thermal_headroom
                && median_valid > 0
            {
                let strong_threshold =
                    (median_valid as f64 * config.strong_chip_ratio).ceil() as u64;
                let mut candidates: Vec<(usize, u64)> = (0..count)
                    .filter(|&i| {
                        !s2.ceiling_reached[i]
                            && !st.trimmed_down[i]
                            && st.chip_freqs[i].saturating_add(config.stage2_chip_step_mhz)
                                <= max_chip_freq
                            && per_chip[i].0 >= strong_threshold
                    })
                    .map(|i| (i, per_chip[i].0))
                    .collect();
                // Pick the strongest headroom chips first, bounded to max_nudge_batch.
                candidates.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                candidates.truncate(config.max_nudge_batch);

                for (idx, _) in candidates {
                    let prev = st.chip_freqs[idx];
                    let next = prev
                        .saturating_add(config.stage2_chip_step_mhz)
                        .min(max_chip_freq);
                    if next > prev {
                        st.chip_freqs[idx] = next;
                        s2.pending_nudge_up.push((idx as u8, prev));
                        actions.push(TuneAction::SetChipFreq {
                            chain: snap.chain,
                            chip: idx as u8,
                            freq_mhz: next,
                        });
                        pass_actions += 1;
                    }
                }
            }

            s2.pass += 1;
            if pass_actions == 0 || s2.pass >= config.max_stage2_passes {
                // If we hit max passes while a nudge was still unverified, do not
                // leave an unverified nudge active: lock only verified states.
                if !s2.pending_nudge_up.is_empty() && s2.pass >= config.max_stage2_passes {
                    for (chip_idx, prev_freq) in s2.pending_nudge_up.drain(..) {
                        st.chip_freqs[usize::from(chip_idx)] = prev_freq;
                        actions.push(TuneAction::SetChipFreq {
                            chain: snap.chain,
                            chip: chip_idx,
                            freq_mhz: prev_freq,
                        });
                    }
                }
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
                    "Stage 2 converged; chain profile locked."
                );
            } else {
                s2.phase = WindowPhase::Settling {
                    elapsed: Duration::ZERO,
                };
            }
        }
    }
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

/// Higher score is better.
///
/// CMOS dynamic power scales as `V^2 * f`. Dividing by `effective_ths` yields
/// a J/TH proxy (lower is more efficient).
fn stage1_score(mode: AutotuneMode, voltage_mv: u32, freq_mhz: u32, effective_ths: f64) -> f64 {
    let volts = f64::from(voltage_mv) / 1000.0;
    let power_proxy = volts * volts * f64::from(freq_mhz);
    let j_per_th_proxy = power_proxy / effective_ths.max(1e-9);
    match mode {
        // Minimize J/TH proxy => maximize its negative.
        AutotuneMode::Efficiency => -j_per_th_proxy,
        // Favor higher throughput while penalizing inefficient voltage steps.
        AutotuneMode::Balanced => effective_ths / j_per_th_proxy.sqrt(),
    }
}

fn is_better_stage1(candidate: Stage1Candidate, prev: Stage1Candidate) -> bool {
    const EPS: f64 = 1e-6;
    if candidate.score > prev.score + EPS {
        true
    } else if (candidate.score - prev.score).abs() <= EPS {
        // Tie-break toward higher clean hashrate, then lower voltage.
        candidate.effective_ths > prev.effective_ths
            || (candidate.effective_ths == prev.effective_ths
                && candidate.voltage_mv < prev.voltage_mv)
    } else {
        false
    }
}

fn median_u64(values: &mut [u64]) -> u64 {
    if values.is_empty() {
        return 0;
    }
    values.sort_unstable();
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        values[mid]
    } else {
        (values[mid - 1] / 2) + (values[mid] / 2) + ((values[mid - 1] % 2 + values[mid] % 2) / 2)
    }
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
        cfg.stage1_window = Duration::from_secs(60);
        cfg.stage2_window = Duration::from_secs(60);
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

    #[test]
    fn stage1_sweeps_efficiency_and_backs_off_on_brownout() {
        let tmp_dir =
            std::env::temp_dir().join(format!("mujina-autotuner-s1-{}", std::process::id()));
        let _ = fs::create_dir_all(&tmp_dir);
        let profile_path = tmp_dir.join("tune.conf");
        let cfg = test_config(AutotuneMode::Efficiency, profile_path);
        let mut tuner = Autotuner::start_tuning(cfg, &[(6, EXPECTED_CHIPS_ON_CHAIN)]).unwrap();

        let mut cur_v = 8_000u32;
        let mut cur_f = 400u32;
        let mut chips = [ChipStats::default(); EXPECTED_CHIPS_ON_CHAIN];

        // Simulated silicon:
        // - 8.0V clean up to 425 MHz, browns out at 450 MHz (drops 50% nonces)
        // - 8.1V clean up to 450 MHz, dupes at 475 MHz
        // - 8.2V clean up to 475 MHz (higher V^2 -> worse J/TH than 8.0V@425)
        for _ in 0..80 {
            if tuner.stage() != AutotunerStage::Stage1ChainSweep {
                break;
            }
            let actions = tuner.tick(Duration::from_secs(60), &[make_snap(6, chips)]);
            for a in actions {
                match a {
                    TuneAction::SetChainVoltage { voltage_mv, .. } => cur_v = voltage_mv,
                    TuneAction::SetChainFreq { freq_mhz, .. } => cur_f = freq_mhz,
                    TuneAction::SetChipFreq { .. } => {}
                }
            }
            let base_n = clean_nonces_per_chip(cur_f, 60.0);
            for c in &mut chips {
                if cur_v == 8_000 && cur_f >= 450 {
                    c.valid_nonces += base_n / 2;
                } else if cur_v == 8_100 && cur_f >= 475 {
                    c.valid_nonces += base_n;
                    c.duplicates += 1;
                } else {
                    c.valid_nonces += base_n;
                }
            }
        }

        assert_eq!(tuner.stage(), AutotunerStage::Stage2ChipTrim);
        assert_eq!(cur_v, 8_000);
        assert_eq!(cur_f, 425);
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn stage2_trims_outlier_chips_and_locks() {
        let tmp_dir =
            std::env::temp_dir().join(format!("mujina-autotuner-s2-trim-{}", std::process::id()));
        let _ = fs::create_dir_all(&tmp_dir);
        let profile_path = tmp_dir.join("tune.conf");
        let mut cfg = test_config(AutotuneMode::Efficiency, profile_path.clone());
        cfg.max_voltage_mv = 8_000;
        cfg.max_freq_mhz = 400;
        cfg.max_chip_nudge_up_mhz = 0;

        let mut tuner = Autotuner::start_tuning(cfg, &[(6, EXPECTED_CHIPS_ON_CHAIN)]).unwrap();
        let mut chip_freqs = [400u32; EXPECTED_CHIPS_ON_CHAIN];
        let mut chips = [ChipStats::default(); EXPECTED_CHIPS_ON_CHAIN];

        for _ in 0..80 {
            if tuner.stage() == AutotunerStage::Locked {
                break;
            }
            let actions = tuner.tick(Duration::from_secs(60), &[make_snap(6, chips)]);
            for a in actions {
                match a {
                    TuneAction::SetChainFreq { freq_mhz, .. } => {
                        chip_freqs = [freq_mhz; EXPECTED_CHIPS_ON_CHAIN];
                    }
                    TuneAction::SetChipFreq { chip, freq_mhz, .. } => {
                        chip_freqs[usize::from(chip)] = freq_mhz;
                    }
                    TuneAction::SetChainVoltage { .. } => {}
                }
            }
            let in_s2 = tuner.stage() == AutotunerStage::Stage2ChipTrim;
            for (idx, c) in chips.iter_mut().enumerate() {
                let n = clean_nonces_per_chip(chip_freqs[idx], 60.0);
                if in_s2 && idx == 7 && chip_freqs[idx] > 388 {
                    c.valid_nonces += n;
                    c.duplicates += 1;
                } else if in_s2 && idx == 19 && chip_freqs[idx] > 376 {
                    c.valid_nonces += n / 3;
                } else {
                    c.valid_nonces += n;
                }
            }
        }

        assert_eq!(tuner.stage(), AutotunerStage::Locked);
        assert!(tuner.profile_saved());
        assert_eq!(chip_freqs[7], 388);
        assert_eq!(chip_freqs[19], 376);
        assert_eq!(chip_freqs[0], 400);

        // Once locked, subsequent ticks emit zero actions (no hunting/oscillation).
        for _ in 0..10 {
            let actions = tuner.tick(Duration::from_secs(10), &[make_snap(6, chips)]);
            assert!(actions.is_empty());
        }

        let loaded = TuneProfile::load(&profile_path).unwrap();
        assert_eq!(loaded.chains[&6].voltage_mv, 8_000);
        assert_eq!(loaded.chains[&6].base_freq_mhz, 400);
        assert_eq!(loaded.chains[&6].chip_freqs.get(&7), Some(&388));
        assert_eq!(loaded.chains[&6].chip_freqs.get(&19), Some(&376));
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn stage2_headroom_nudge_rolls_back_on_sibling_brownout() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "mujina-autotuner-s2-rollback-{}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&tmp_dir);
        let profile_path = tmp_dir.join("tune.conf");
        let mut cfg = test_config(AutotuneMode::Balanced, profile_path);
        cfg.min_voltage_mv = 8_200;
        cfg.max_voltage_mv = 8_200;
        cfg.min_freq_mhz = 425;
        cfg.max_freq_mhz = 475;
        cfg.max_chip_nudge_up_mhz = 24;
        cfg.max_nudge_batch = 2;

        let mut tuner = Autotuner::start_tuning(cfg, &[(7, EXPECTED_CHIPS_ON_CHAIN)]).unwrap();
        let mut chip_freqs = [425u32; EXPECTED_CHIPS_ON_CHAIN];
        let mut chips = [ChipStats::default(); EXPECTED_CHIPS_ON_CHAIN];
        let mut saw_nudge_up = false;
        let mut saw_rollback = false;

        for _ in 0..100 {
            if tuner.stage() == AutotunerStage::Locked {
                break;
            }
            let actions = tuner.tick(Duration::from_secs(60), &[make_snap(7, chips)]);
            for a in actions {
                match a {
                    TuneAction::SetChainFreq { freq_mhz, .. } => {
                        chip_freqs = [freq_mhz; EXPECTED_CHIPS_ON_CHAIN];
                    }
                    TuneAction::SetChipFreq { chip, freq_mhz, .. } => {
                        let prev = chip_freqs[usize::from(chip)];
                        if freq_mhz > prev {
                            saw_nudge_up = true;
                        } else if freq_mhz < prev && prev > 425 {
                            saw_rollback = true;
                        }
                        chip_freqs[usize::from(chip)] = freq_mhz;
                    }
                    TuneAction::SetChainVoltage { .. } => {}
                }
            }

            let in_s1 = tuner.stage() == AutotunerStage::Stage1ChainSweep;
            let any_nudged = chip_freqs.iter().any(|&f| f > 425);
            for (idx, c) in chips.iter_mut().enumerate() {
                let n = clean_nonces_per_chip(chip_freqs[idx], 60.0);
                if in_s1 && chip_freqs[idx] >= 450 {
                    c.valid_nonces += n;
                    c.hw_errors += 1;
                } else if !in_s1 && any_nudged && idx == 40 {
                    c.valid_nonces += n / 2;
                    c.duplicates += 1;
                } else if !in_s1 && (idx == 0 || idx == 1) {
                    c.valid_nonces += (n * 115) / 100;
                } else {
                    c.valid_nonces += n;
                }
            }
        }

        assert!(saw_nudge_up, "expected tuner to try bounded headroom nudge");
        assert!(
            saw_rollback,
            "expected board-level guard to roll back nudge when sibling chip browned out"
        );
        assert_eq!(tuner.stage(), AutotunerStage::Locked);
        assert_eq!(chip_freqs[0], 425);
        assert_eq!(chip_freqs[1], 425);
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn stage2_headroom_nudge_keeps_clean_boost_and_locks() {
        let tmp_dir =
            std::env::temp_dir().join(format!("mujina-autotuner-s2-boost-{}", std::process::id()));
        let _ = fs::create_dir_all(&tmp_dir);
        let profile_path = tmp_dir.join("tune.conf");
        let mut cfg = test_config(AutotuneMode::Balanced, profile_path);
        cfg.min_voltage_mv = 8_200;
        cfg.max_voltage_mv = 8_200;
        cfg.min_freq_mhz = 425;
        cfg.max_freq_mhz = 475;
        cfg.max_chip_nudge_up_mhz = 12;
        cfg.max_nudge_batch = 2;

        let mut tuner = Autotuner::start_tuning(cfg, &[(8, EXPECTED_CHIPS_ON_CHAIN)]).unwrap();
        let mut chip_freqs = [425u32; EXPECTED_CHIPS_ON_CHAIN];
        let mut chips = [ChipStats::default(); EXPECTED_CHIPS_ON_CHAIN];

        for _ in 0..100 {
            if tuner.stage() == AutotunerStage::Locked {
                break;
            }
            let actions = tuner.tick(Duration::from_secs(60), &[make_snap(8, chips)]);
            for a in actions {
                match a {
                    TuneAction::SetChainFreq { freq_mhz, .. } => {
                        chip_freqs = [freq_mhz; EXPECTED_CHIPS_ON_CHAIN];
                    }
                    TuneAction::SetChipFreq { chip, freq_mhz, .. } => {
                        chip_freqs[usize::from(chip)] = freq_mhz;
                    }
                    TuneAction::SetChainVoltage { .. } => {}
                }
            }
            let in_s1 = tuner.stage() == AutotunerStage::Stage1ChainSweep;
            for (idx, c) in chips.iter_mut().enumerate() {
                let n = clean_nonces_per_chip(chip_freqs[idx], 60.0);
                if in_s1 && chip_freqs[idx] >= 450 {
                    c.valid_nonces += n;
                    c.hw_errors += 1;
                } else if !in_s1 && (idx == 2 || idx == 5) {
                    // Chips 2 and 5 run cleanly with +15% headroom and no sibling brownout.
                    c.valid_nonces += (n * 115) / 100;
                } else {
                    c.valid_nonces += n;
                }
            }
        }

        assert_eq!(tuner.stage(), AutotunerStage::Locked);
        assert_eq!(chip_freqs[2], 437);
        assert_eq!(chip_freqs[5], 437);
        assert_eq!(chip_freqs[0], 425);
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
