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
//! 1. **Stage 1 (Chain search, baseline first):** Each chain first measures
//!    its starting operating point (the configured voltage and base
//!    frequency) and records it as the reference to beat. The search then
//!    follows BM1387 physics: at a fixed voltage the chain's own wall J/TH is
//!    close to `V^2`, and fixed overhead (control board, fans, PSU losses)
//!    is amortized by more hashrate, so the efficiency valley sits at the
//!    lowest voltage the chain tolerates, run at the highest clean
//!    frequency there. Stage 1 therefore *descends* in voltage at constant
//!    frequency (one frequency fallback per voltage) until the chain stops
//!    being clean or the PIC floor is reached, then *ascends* in frequency on
//!    the two lowest clean voltages while the chain stays clean, the score
//!    keeps improving, and the rig stays under its wall-power cap. Finally it
//!    re-measures the baseline and the two best points and adopts a new point
//!    only if it beats the baseline by more than the margin. Points are
//!    rejected on duplicate and hardware-error *rates*, never on a single
//!    stray event, and a starving (browning-out) point is abandoned within
//!    seconds. Because a 120 s window carries 2.5-3 % of Poisson counting
//!    noise, a healthy point is scored at its nominal hashrate and only a
//!    statistically significant shortfall counts, so lucky windows cannot
//!    win. Efficiency uses a self-contained wall-power model
//!    `(fixed_overhead + k * V^2 * f) / TH` calibrated against a wall meter.
//! 2. **Stage 2 (Bounded chip trim & final guard):** Starting from each
//!    chain's Stage 1 point, accumulate per-chip counters over long windows
//!    (cumulative across passes while a chip is unchanged). A chip is trimmed
//!    down only when it lags the frequency-normalized chain median by more
//!    than three Poisson standard deviations, or shows a sustained
//!    error/duplicate rate, and down-trims are bounded to a few steps unless
//!    the chip keeps hard-erroring. Strong, clean chips may be nudged up one
//!    step, once, and only in the first passes on a chain with almost no
//!    duplicates; a nudge that does not hold is rolled back for good. The
//!    pass count is hard-bounded. The final profile is then measured again
//!    and compared with the Stage 1 winner; if it is worse on J/TH or loses
//!    hashrate, the chain reverts to that point. The chosen profile is saved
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

/// Minimum allowed voltage in millivolts (matches `pic::Voltage::MIN`).
///
/// The PIC voltage DAC is one byte, so 7.95 V (DAC 254) is the lowest chain
/// voltage it can encode; DAC 255 would be ~7.94 V.
pub const MIN_VOLTAGE_MV: u32 = 7_950;

/// Maximum allowed voltage in millivolts (matches `pic::Voltage::MAX`).
pub const MAX_VOLTAGE_MV: u32 = 9_200;

/// Hard die temperature ceiling for autotuning (10 C below the 85 C cutoff).
pub const MAX_AUTOTUNE_DIE_C: f32 = 75.0;

/// Hard PCB temperature ceiling for autotuning (10 C below the 75 C cutoff).
pub const MAX_AUTOTUNE_PCB_C: f32 = 65.0;

/// Rig-wide fixed wall-power overhead in watts: everything that does not
/// scale with chain `V^2 * f`.
///
/// Calibrated against a wall-power meter on a three-chain S9 across
/// 8.10-8.30 V and 375-500 MHz (fit RMS error under 2 W): about 66 W for the
/// control board, chain leakage and PSU idle losses, plus fan power that
/// follows the cube of fan duty (about 18 W at 100 %, about 6 W at the
/// ~70 % duty the default 70 C fan target settles at).
pub const S9_FIXED_OVERHEAD_W: f64 = 72.0;

/// Default rig-wide wall-power cap for any Stage 1 point, in watts.
pub const S9_MAX_RIG_WALL_W: f64 = 1_000.0;

/// Wall watts per chip per MHz per volt squared of chain dynamic power,
/// fitted together with [`S9_FIXED_OVERHEAD_W`]. With 114 cores per BM1387
/// this makes the chain's own contribution to wall J/TH almost exactly
/// `V^2`, which is why voltage is the dominant efficiency lever.
pub const S9_DYNAMIC_W_PER_V2_MHZ_PER_CHIP: f64 = 0.000_114_2;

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
    /// Rig-wide modeled wall-power cap for any Stage 1 point, watts.
    pub max_rig_wall_w: f64,
    /// Maximum frequency steps per Stage 1 ascent lane.
    pub max_ascent_steps: u32,
    /// Stage 2 passes (from the first) in which chips may be nudged up.
    pub max_nudge_passes: usize,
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
                min_voltage_mv: MIN_VOLTAGE_MV,
                max_voltage_mv: 8_600,
                voltage_step_mv: 100,
                min_freq_mhz: 350,
                max_freq_mhz: 600,
                stage1_freq_step_mhz: 25,
                stage2_chip_step_mhz: 12,
                max_chip_trim_down_mhz: 100,
                max_chip_nudge_up_mhz: 12,
                die_ceiling_c,
                pcb_ceiling_c: MAX_AUTOTUNE_PCB_C,
                settle_duration: Duration::from_secs(10),
                stage1_window: Duration::from_secs(120),
                stage2_window: Duration::from_secs(300),
                max_stage2_passes: 4,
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
                baseline_margin: 0.01,
                trim_z_score: 3.0,
                max_down_steps: 3,
                verify_window: Duration::from_secs(300),
                max_rig_wall_w: S9_MAX_RIG_WALL_W,
                max_ascent_steps: 4,
                max_nudge_passes: 2,
            },
            AutotuneMode::Balanced => Self {
                policy,
                mode,
                profile_path,
                min_voltage_mv: 8_100,
                max_voltage_mv: 8_900,
                voltage_step_mv: 100,
                min_freq_mhz: 400,
                max_freq_mhz: 600,
                stage1_freq_step_mhz: 25,
                stage2_chip_step_mhz: 12,
                max_chip_trim_down_mhz: 100,
                max_chip_nudge_up_mhz: 48,
                die_ceiling_c,
                pcb_ceiling_c: MAX_AUTOTUNE_PCB_C,
                settle_duration: Duration::from_secs(10),
                stage1_window: Duration::from_secs(120),
                stage2_window: Duration::from_secs(300),
                max_stage2_passes: 4,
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
                baseline_margin: 0.01,
                trim_z_score: 3.0,
                max_down_steps: 3,
                verify_window: Duration::from_secs(300),
                max_rig_wall_w: S9_MAX_RIG_WALL_W,
                max_ascent_steps: 4,
                max_nudge_passes: 2,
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
        if !self.max_rig_wall_w.is_finite()
            || self.max_rig_wall_w <= 0.0
            || self.max_rig_wall_w > S9_MAX_RIG_WALL_W
        {
            bail!(
                "autotuner max_rig_wall_w {} must be in (0, {S9_MAX_RIG_WALL_W}]",
                self.max_rig_wall_w
            );
        }
        if self.max_stage2_passes == 0 {
            bail!("autotuner max_stage2_passes must be > 0");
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
    /// Unix epoch seconds when the profile was saved. None for older
    /// profiles that predate this field (load falls back to the file mtime).
    pub created_unix: Option<u64>,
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
        if let Some(created) = self.created_unix {
            out.push_str(&format!("created_unix={created}\n"));
        }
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
        let mut created_unix: Option<u64> = None;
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

            if key == "created_unix" {
                if created_unix.is_some() {
                    bail!("line {}: duplicate created_unix key", idx + 1);
                }
                created_unix = Some(
                    val.parse::<u64>()
                        .map_err(|_| anyhow!("line {}: invalid created_unix {val:?}", idx + 1))?,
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
            created_unix,
        })
    }

    /// Load and validate a profile from disk with a bounded read.
    pub fn load(path: &Path) -> Result<Self> {
        validate_profile_path(path)?;
        let mut file = File::open(path)
            .with_context(|| format!("failed to open autotuner profile {}", path.display()))?;
        let mut buf = Vec::new();
        (&mut file)
            .take((MAX_PROFILE_BYTES + 1) as u64)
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
        let mut profile = Self::parse(&text)?;
        if profile.created_unix.is_none() {
            // Older profiles carry no timestamp: use the file modification time.
            profile.created_unix = file
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs());
        }
        Ok(profile)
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

        // Stamp the save time unless the profile already carries one.
        let mut stamped = self.clone();
        if stamped.created_unix.is_none() {
            stamped.created_unix = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .map(|d| d.as_secs());
        }
        let serialized = stamped.serialize();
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
    /// Creation time of the saved profile in use or saved this run.
    profile_created_unix: Option<u64>,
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
            profile_created_unix: None,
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
                for (&chip, &freq) in &cp.chip_freqs {
                    let idx = usize::from(chip);
                    if idx < EXPECTED_CHIPS_ON_CHAIN {
                        chip_freqs[idx] = freq;
                        trimmed_down[idx] = freq < cp.base_freq_mhz;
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
                    ),
                );
            }
        }
        Self {
            config,
            stage: AutotunerStage::Locked,
            profile_loaded: true,
            profile_saved: false,
            profile_created_unix: None,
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
                ChainState::new_stage1(chip_count, base_v, base_f, chain_total),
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
            profile_created_unix: None,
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
            created_unix: None,
        }
    }

    /// Record the creation time of the loaded profile.
    pub fn with_profile_created(mut self, created_unix: Option<u64>) -> Self {
        self.profile_created_unix = created_unix;
        self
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
            profile_created_unix: if self.stage == AutotunerStage::Locked {
                self.profile_created_unix
            } else {
                None
            },
            chains,
        }
    }

    /// Count chains that the caller stopped reporting toward the inactivity
    /// timeout, and lock any that exceed it at their baseline.
    fn lock_unreported_chains(
        &mut self,
        elapsed: Duration,
        snapshots: &[ChainSnapshot],
        stage: &str,
        actions: &mut Vec<TuneAction>,
    ) {
        for (&chain, st) in self.chains.iter_mut() {
            if snapshots.iter().any(|s| s.chain == chain) {
                continue;
            }
            let finished = if stage == "stage1" {
                st.stage1.done
            } else {
                st.stage2.as_ref().is_none_or(|s| s.converged)
            };
            if finished {
                continue;
            }
            st.inactive_for = st.inactive_for.saturating_add(elapsed);
            if st.inactive_for >= CHAIN_INACTIVE_TIMEOUT {
                lock_chain_at_baseline(chain, st, stage, actions);
            }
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
                self.lock_unreported_chains(elapsed, snapshots, "stage1", &mut actions);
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
                self.lock_unreported_chains(elapsed, snapshots, "stage2", &mut actions);
                if self.chains.values().all(ChainState::is_locked) {
                    let profile = self.current_profile();
                    match profile.save_atomic(&self.config.profile_path) {
                        Ok(()) => {
                            self.profile_saved = true;
                            self.profile_created_unix =
                                TuneProfile::load(&self.config.profile_path)
                                    .ok()
                                    .and_then(|p| p.created_unix);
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

/// Poisson standard deviations of benefit given to a measured hashrate
/// before it is compared with nominal for scoring.
///
/// A 120 s window on one chain sees only ~1,200-1,600 diff-64 nonces, so
/// the measured hashrate carries 2.5-3 % (1 sigma) of pure counting noise.
/// That is as large as the J/TH differences Stage 1 is trying to resolve,
/// so scoring on raw measured hashrate lets lucky windows win. Instead a
/// healthy point is scored at its physical nominal hashrate, and only a
/// shortfall beyond this many sigmas (real silent-core loss) counts.
const SCORING_NOISE_SIGMAS: f64 = 2.0;

/// Poisson standard deviations below nominal tolerated before a point
/// counts as unclean (browning out or losing cores).
const CLEAN_NOISE_SIGMAS: f64 = 3.0;

/// Minimum measured time before a Stage 1 point may be abandoned early.
const STAGE1_FAST_ABORT_AFTER: Duration = Duration::from_secs(30);

/// Expected chain nonces required before the early-abandon check applies.
const STAGE1_FAST_ABORT_MIN_EXPECTED: f64 = 200.0;

/// Measured/nominal hashrate ratio below which a point is abandoned early.
const STAGE1_FAST_ABORT_RATIO: f64 = 0.5;

/// One measured Stage 1 operating point (averaged over its windows).
#[derive(Debug, Clone, Copy)]
struct PointStats {
    voltage_mv: u32,
    freq_mhz: u32,
    /// Sum of (capped) measured TH/s over accepted windows.
    ths_sum: f64,
    windows: u32,
    /// Valid nonces summed over accepted windows; sets the counting noise.
    nonces: u64,
    /// Physical nominal chain TH/s at this frequency.
    nominal_ths: f64,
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

    /// Relative one-sigma Poisson noise of the averaged hashrate.
    fn noise(&self) -> f64 {
        if self.nonces == 0 {
            1.0
        } else {
            1.0 / (self.nonces as f64).sqrt()
        }
    }

    /// Measured over nominal hashrate.
    fn ratio(&self) -> f64 {
        if self.nominal_ths > 0.0 {
            self.avg_ths() / self.nominal_ths
        } else {
            0.0
        }
    }

    /// Hashrate used for scoring: nominal for a healthy point, the measured
    /// value (plus a noise allowance) when it is genuinely short.
    fn scoring_ths(&self) -> f64 {
        if self.nominal_ths <= 0.0 {
            return self.avg_ths();
        }
        let ratio = (self.ratio() + SCORING_NOISE_SIGMAS * self.noise()).min(1.0);
        self.nominal_ths * ratio
    }

    /// Usable and statistically indistinguishable from nominal hashrate.
    fn clean(&self, config: &AutotunerConfig) -> bool {
        let floor = (1.0 - CLEAN_NOISE_SIGMAS * self.noise()).max(config.min_efficiency_ratio);
        self.usable() && self.ratio() >= floor
    }
}

/// Stage 1 search phase.
///
/// The search exploits BM1387 physics: at a fixed chain voltage, wall J/TH
/// is roughly `V^2 * c + fixed_overhead / TH`, so it falls monotonically
/// with frequency for as long as every chip stays clean, and it falls
/// steeply with voltage. The efficiency valley therefore sits at the lowest
/// voltage the chain tolerates, run at the highest clean frequency there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage1PhaseKind {
    /// Walk the voltage down from the starting point at constant frequency
    /// until the chain stops being clean (one frequency fallback allowed per
    /// voltage) or the floor is reached.
    Descent,
    /// At the lowest clean voltages, walk the frequency up while the chain
    /// stays clean, the score keeps improving, and the rig stays under its
    /// wall-power cap.
    Ascent,
    /// Re-measure the baseline and the best two points, then pick.
    Confirm,
}

#[derive(Debug, Clone)]
struct Stage1State {
    baseline_voltage_mv: u32,
    baseline_freq_mhz: u32,
    kind: Stage1PhaseKind,
    current: (u32, u32),
    phase: WindowPhase,
    results: Vec<PointStats>,
    /// Voltages whose descent frequency fallback has already been tried.
    fallback_tried: Vec<u32>,
    /// Ascent lane voltages still to explore, lowest first.
    lanes: Vec<u32>,
    /// Previous point on the current ascent lane.
    lane_prev: Option<(u32, u32)>,
    /// Frequency steps taken on the current ascent lane.
    lane_steps: u32,
    /// Confirmation points still to re-measure.
    confirm_queue: Vec<(u32, u32)>,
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
    /// Chips that should never be nudged up again (already nudged once,
    /// whether the nudge held or was rolled back).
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
    /// Time this chain has spent stopped or not hashing in the current stage.
    inactive_for: Duration,
}

impl ChainState {
    fn new_stage1(chip_count: usize, base_v: u32, base_f: u32, chain_total: usize) -> Self {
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
                kind: Stage1PhaseKind::Descent,
                current: (base_v, base_f),
                phase: WindowPhase::ApplyPending,
                results: Vec::new(),
                fallback_tried: Vec::new(),
                lanes: Vec::new(),
                lane_prev: None,
                lane_steps: 0,
                confirm_queue: Vec::new(),
                winner: None,
                done: false,
            },
            stage2: None,
            inactive_for: Duration::ZERO,
        }
    }

    fn locked(
        chip_count: usize,
        voltage_mv: u32,
        base_freq_mhz: u32,
        chip_freqs: [u32; EXPECTED_CHIPS_ON_CHAIN],
        trimmed_down: [bool; EXPECTED_CHIPS_ON_CHAIN],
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
                kind: Stage1PhaseKind::Confirm,
                current: (voltage_mv, base_freq_mhz),
                phase: WindowPhase::ApplyPending,
                results: Vec::new(),
                fallback_tried: Vec::new(),
                lanes: Vec::new(),
                lane_prev: None,
                lane_steps: 0,
                confirm_queue: Vec::new(),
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
            inactive_for: Duration::ZERO,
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
        self.inactive_for = Duration::ZERO;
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

/// One finished measurement window: capped TH/s and the valid nonces behind it.
#[derive(Debug, Clone, Copy)]
struct WindowSample {
    ths: f64,
    nonces: u64,
}

/// Record a window for `point`; `None` marks the point rejected.
fn record_window(
    results: &mut Vec<PointStats>,
    point: (u32, u32),
    nominal_ths: f64,
    sample: Option<WindowSample>,
) {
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
                nonces: 0,
                nominal_ths,
                rejected: false,
            });
            results.len() - 1
        }
    };
    match sample {
        Some(s) => {
            results[idx].ths_sum += s.ths;
            results[idx].windows += 1;
            results[idx].nonces = results[idx].nonces.saturating_add(s.nonces);
        }
        None => results[idx].rejected = true,
    }
}

/// Whether running every chain like this one at `(voltage_mv, freq_mhz)`
/// stays under the configured rig wall-power cap.
fn within_power_cap(
    config: &AutotunerConfig,
    st: &ChainState,
    voltage_mv: u32,
    freq_mhz: u32,
) -> bool {
    let chains = st.chain_total.max(1) as f64;
    let rig = modeled_chain_wall_w(
        config,
        st.chip_count,
        st.chain_total,
        voltage_mv,
        f64::from(freq_mhz),
    ) * chains;
    rig <= config.max_rig_wall_w
}

/// Queue `point` as the next Stage 1 window.
fn schedule_stage1(st: &mut ChainState, point: (u32, u32)) {
    st.stage1.current = point;
    st.stage1.phase = WindowPhase::ApplyPending;
}

/// Begin the frequency ascent on the two lowest clean voltages found.
fn begin_ascent(
    config: &AutotunerConfig,
    chain: u8,
    st: &mut ChainState,
    actions: &mut Vec<TuneAction>,
) {
    let mut volts: Vec<u32> = st
        .stage1
        .results
        .iter()
        .filter(|r| r.clean(config))
        .map(|r| r.voltage_mv)
        .collect();
    volts.sort_unstable();
    volts.dedup();
    volts.truncate(2);
    st.stage1.kind = Stage1PhaseKind::Ascent;
    st.stage1.lanes = volts;
    if !start_next_lane(config, st) {
        begin_confirm(config, chain, st, actions);
    }
}

/// Schedule the first step of the next ascent lane; false when none is left.
fn start_next_lane(config: &AutotunerConfig, st: &mut ChainState) -> bool {
    while !st.stage1.lanes.is_empty() {
        let v = st.stage1.lanes.remove(0);
        let Some(f_best) = st
            .stage1
            .results
            .iter()
            .filter(|r| r.voltage_mv == v && r.clean(config))
            .map(|r| r.freq_mhz)
            .max()
        else {
            continue;
        };
        let next_f = f_best.saturating_add(config.stage1_freq_step_mhz);
        if config.max_ascent_steps > 0
            && next_f <= config.max_freq_mhz
            && within_power_cap(config, st, v, next_f)
            && find_result(&st.stage1.results, (v, next_f)).is_none()
        {
            st.stage1.lane_prev = Some((v, f_best));
            st.stage1.lane_steps = 1;
            schedule_stage1(st, (v, next_f));
            return true;
        }
    }
    false
}

/// Queue the baseline and the two best other clean points for re-measuring.
fn begin_confirm(
    config: &AutotunerConfig,
    chain: u8,
    st: &mut ChainState,
    actions: &mut Vec<TuneAction>,
) {
    let baseline = (st.stage1.baseline_voltage_mv, st.stage1.baseline_freq_mhz);
    let mut ranked: Vec<PointStats> = st
        .stage1
        .results
        .iter()
        .copied()
        .filter(|r| r.clean(config) && (r.voltage_mv, r.freq_mhz) != baseline)
        .collect();
    ranked.sort_by(|a, b| {
        let sa = point_score(config, st.chip_count, st.chain_total, a);
        let sb = point_score(config, st.chip_count, st.chain_total, b);
        sb.partial_cmp(&sa).unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut queue = Vec::new();
    if find_result(&st.stage1.results, baseline).is_some_and(PointStats::usable) {
        queue.push(baseline);
    }
    queue.extend(ranked.iter().take(2).map(|r| (r.voltage_mv, r.freq_mhz)));
    st.stage1.kind = Stage1PhaseKind::Confirm;
    if queue.is_empty() {
        finish_stage1(config, chain, st, actions);
        return;
    }
    let first = queue.remove(0);
    st.stage1.confirm_queue = queue;
    schedule_stage1(st, first);
}

/// Decide the next Stage 1 window after the current one finished.
fn advance_stage1(
    config: &AutotunerConfig,
    chain: u8,
    st: &mut ChainState,
    actions: &mut Vec<TuneAction>,
) {
    let (v, f) = st.stage1.current;
    let point = find_result(&st.stage1.results, (v, f)).copied();
    let clean = point.is_some_and(|p| p.clean(config));
    match st.stage1.kind {
        Stage1PhaseKind::Descent => {
            if clean {
                let next_v = v
                    .saturating_sub(config.voltage_step_mv)
                    .max(config.min_voltage_mv);
                if next_v < v
                    && within_power_cap(config, st, next_v, f)
                    && find_result(&st.stage1.results, (next_v, f)).is_none()
                {
                    schedule_stage1(st, (next_v, f));
                    return;
                }
            } else {
                // A lower voltage often needs a slightly lower clock; give
                // each voltage below the starting point one fallback.
                let next_f = f.saturating_sub(config.stage1_freq_step_mhz.saturating_mul(2));
                if v < st.stage1.baseline_voltage_mv
                    && next_f >= config.min_freq_mhz
                    && !st.stage1.fallback_tried.contains(&v)
                {
                    st.stage1.fallback_tried.push(v);
                    schedule_stage1(st, (v, next_f));
                    return;
                }
            }
            begin_ascent(config, chain, st, actions);
        }
        Stage1PhaseKind::Ascent => {
            let prev_score = st
                .stage1
                .lane_prev
                .and_then(|p| find_result(&st.stage1.results, p).copied())
                .map(|p| point_score(config, st.chip_count, st.chain_total, &p));
            let improving = clean
                && point.zip(prev_score).is_none_or(|(p, ps)| {
                    point_score(config, st.chip_count, st.chain_total, &p) >= ps
                });
            let next_f = f.saturating_add(config.stage1_freq_step_mhz);
            if improving
                && st.stage1.lane_steps < config.max_ascent_steps
                && next_f <= config.max_freq_mhz
                && within_power_cap(config, st, v, next_f)
                && find_result(&st.stage1.results, (v, next_f)).is_none()
            {
                st.stage1.lane_prev = Some((v, f));
                st.stage1.lane_steps += 1;
                schedule_stage1(st, (v, next_f));
                return;
            }
            if !start_next_lane(config, st) {
                begin_confirm(config, chain, st, actions);
            }
        }
        Stage1PhaseKind::Confirm => {
            if st.stage1.confirm_queue.is_empty() {
                finish_stage1(config, chain, st, actions);
            } else {
                let next = st.stage1.confirm_queue.remove(0);
                schedule_stage1(st, next);
            }
        }
    }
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
    for r in s1.results.iter().filter(|r| r.clean(config)) {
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
    let chosen_j = find_result(&st.stage1.results, chosen)
        .map(|p| point_j_per_th(config, st.chip_count, st.chain_total, p));
    info!(
        chain,
        voltage_mv = chosen.0,
        base_freq_mhz = chosen.1,
        modeled_j_per_th = %format!("{:.2}", chosen_j.unwrap_or(f64::NAN)),
        baseline_voltage_mv = baseline_pt.0,
        baseline_freq_mhz = baseline_pt.1,
        baseline_j_per_th = %format!("{:.2}", base_j.unwrap_or(f64::NAN)),
        points_measured = st.stage1.results.len(),
        "Stage 1 locked chain base operating point."
    );
}

impl Stage1PhaseKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Descent => "descent",
            Self::Ascent => "ascent",
            Self::Confirm => "confirm",
        }
    }
}

/// How long a chain may stay stopped or not hashing before the autotuner
/// gives up on it and locks it at its baseline operating point.
const CHAIN_INACTIVE_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Track how long `snap`'s chain has been stopped or not hashing. Returns
/// true once it has been inactive for [`CHAIN_INACTIVE_TIMEOUT`].
fn inactive_too_long(snap: &ChainSnapshot, st: &mut ChainState, elapsed: Duration) -> bool {
    if snap.running && snap.hashing {
        st.inactive_for = Duration::ZERO;
        return false;
    }
    st.inactive_for = st.inactive_for.saturating_add(elapsed);
    st.inactive_for >= CHAIN_INACTIVE_TIMEOUT
}

/// Give up tuning `chain`: restore its baseline voltage and frequency and
/// mark the given stage finished, so one dead chain cannot stall the others.
fn lock_chain_at_baseline(
    chain: u8,
    st: &mut ChainState,
    stage: &str,
    actions: &mut Vec<TuneAction>,
) {
    let voltage_mv = st.stage1.baseline_voltage_mv;
    let freq_mhz = st.stage1.baseline_freq_mhz;
    warn!(
        chain,
        stage,
        timeout_secs = CHAIN_INACTIVE_TIMEOUT.as_secs(),
        voltage_mv,
        freq_mhz,
        "Chain stopped hashing for too long; locking it at its baseline."
    );
    if st.voltage_mv != voltage_mv {
        actions.push(TuneAction::SetChainVoltage { chain, voltage_mv });
    }
    actions.push(TuneAction::SetChainFreq { chain, freq_mhz });
    st.voltage_mv = voltage_mv;
    st.base_freq_mhz = freq_mhz;
    st.chip_freqs = [freq_mhz; EXPECTED_CHIPS_ON_CHAIN];
    st.trimmed_down = [false; EXPECTED_CHIPS_ON_CHAIN];
    st.stage1.winner.get_or_insert((voltage_mv, freq_mhz));
    st.stage1.done = true;
    if let Some(s2) = st.stage2.as_mut() {
        s2.converged = true;
    }
}

/// Step Stage 1 (voltage descent, frequency ascent, confirmation) for one chain.
fn step_stage1(
    config: &AutotunerConfig,
    snap: &ChainSnapshot,
    st: &mut ChainState,
    elapsed: Duration,
    actions: &mut Vec<TuneAction>,
) {
    if st.stage1.done {
        return;
    }
    if !snap.running || !snap.hashing {
        if inactive_too_long(snap, st, elapsed) {
            lock_chain_at_baseline(snap.chain, st, "stage1", actions);
        }
        return;
    }
    st.inactive_for = Duration::ZERO;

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
            let nominal_ths = nominal_chain_ths(count, point.1);
            let window_secs = measured.as_secs_f64().max(1e-6);

            // Thermal ceiling is a safety limit: leave this candidate at once.
            if !thermal_ok {
                info!(
                    chain = snap.chain,
                    voltage_mv = point.0,
                    freq_mhz = point.1,
                    "Stage 1 candidate over thermal ceiling; skipping it."
                );
                record_window(&mut st.stage1.results, point, nominal_ths, None);
                advance_stage1(config, snap.chain, st, actions);
                return;
            }

            // A chain that is browning out shows it within seconds; do not
            // sit at a starving point for the whole window.
            if *measured >= STAGE1_FAST_ABORT_AFTER {
                let expected = nominal_ths * 1e12 * window_secs
                    / (f64::from(config.chip_difficulty.max(1)) * 2f64.powi(32));
                let so_far = nonces_to_ths(delta_valid, config.chip_difficulty, window_secs);
                if expected >= STAGE1_FAST_ABORT_MIN_EXPECTED
                    && so_far < nominal_ths * STAGE1_FAST_ABORT_RATIO
                {
                    warn!(
                        chain = snap.chain,
                        voltage_mv = point.0,
                        freq_mhz = point.1,
                        measured_ths = %format!("{so_far:.3}"),
                        nominal_ths = %format!("{nominal_ths:.3}"),
                        "Stage 1 point is starving (likely brownout); abandoning it early."
                    );
                    record_window(&mut st.stage1.results, point, nominal_ths, None);
                    advance_stage1(config, snap.chain, st, actions);
                    return;
                }
            }

            if *measured < config.stage1_window {
                return;
            }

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
                nominal_ths,
                (!rejected).then_some(WindowSample {
                    ths: effective_ths,
                    nonces: delta_valid,
                }),
            );
            let modeled_j = find_result(&st.stage1.results, point)
                .filter(|p| p.usable())
                .map(|p| point_j_per_th(config, st.chip_count, st.chain_total, p));
            info!(
                chain = snap.chain,
                phase = st.stage1.kind.as_str(),
                voltage_mv = point.0,
                freq_mhz = point.1,
                window_s = %format!("{window_secs:.0}"),
                effective_ths = %format!("{effective_ths:.3}"),
                nominal_ratio = %format!("{ratio:.3}"),
                duplicate_rate = %format!("{dupe_rate:.4}"),
                hw_error_rate = %format!("{err_rate:.4}"),
                modeled_j_per_th = %format!("{:.2}", modeled_j.unwrap_or(f64::NAN)),
                rejected,
                "Stage 1 window measured."
            );
            advance_stage1(config, snap.chain, st, actions);
        }
    }
}

/// Maximum measured/nominal hashrate ratio accepted for scoring.
const MAX_NOMINAL_RATIO: f64 = 1.05;

/// Modeled wall power (W) attributable to one chain: its share of the rig's
/// fixed overhead plus dynamic power proportional to `V^2 * f`.
///
/// Both coefficients are fitted to measured S9 wall power (~690 W at the
/// 8.20 V, 450/375/450 MHz baseline on three chains).
fn modeled_chain_wall_w(
    config: &AutotunerConfig,
    chip_count: usize,
    chain_total: usize,
    voltage_mv: u32,
    mean_freq_mhz: f64,
) -> f64 {
    let v = f64::from(voltage_mv) / 1000.0;
    let overhead = config.fixed_overhead_w / chain_total.max(1) as f64;
    overhead + S9_DYNAMIC_W_PER_V2_MHZ_PER_CHIP * chip_count.max(1) as f64 * v * v * mean_freq_mhz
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
    w / r.scoring_ths().max(1e-9)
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
        AutotuneMode::Balanced => r.scoring_ths() / j.sqrt(),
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

/// Chain duplicate rate above which Stage 2 nudges no chip up.
const STAGE2_NUDGE_MAX_CHAIN_DUPE_RATE: f64 = 0.001;

/// Step Stage 2 (statistical per-chip trim, final baseline guard) for one chain.
fn step_stage2(
    config: &AutotunerConfig,
    snap: &ChainSnapshot,
    st: &mut ChainState,
    elapsed: Duration,
    actions: &mut Vec<TuneAction>,
) {
    if st.stage2.as_ref().is_none_or(|s| s.converged) {
        return;
    }
    if !snap.running || !snap.hashing {
        if inactive_too_long(snap, st, elapsed) {
            lock_chain_at_baseline(snap.chain, st, "stage2", actions);
        }
        return;
    }
    st.inactive_for = Duration::ZERO;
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
    let pass = st.stage2.as_ref().expect("stage2 present").pass;
    let chain_attempts: u64 = (0..count).map(|i| valid[i] + dupes[i] + errors[i]).sum();
    let chain_dupes: u64 = dupes[..count].iter().sum();
    let chain_dupe_rate = chain_dupes as f64 / chain_attempts.max(1) as f64;
    // Nudges only amortize fixed overhead (chain J/TH at a fixed voltage is
    // ~V^2), so they are worth little and must never cost duplicates: allow
    // them only in the first passes, on a chain that is producing almost no
    // duplicates, and at most once per chip.
    if thermal_ok
        && thermal_headroom
        && !nudge_blocked
        && pass < config.max_nudge_passes
        && chain_dupe_rate <= STAGE2_NUDGE_MAX_CHAIN_DUPE_RATE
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
                let s2 = st.stage2.as_mut().expect("stage2 present");
                s2.pending_nudge_up.push((i as u8, prev));
                // One nudge per chip, ever: held or rolled back, it is done.
                s2.ceiling_reached[i] = true;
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

/// Maximum relative hashrate loss versus the Stage 1 winner accepted at the
/// final guard.
const FINAL_GUARD_MAX_HASHRATE_LOSS: f64 = 0.03;

/// Final guard: compare the trimmed profile with the Stage 1 winner (the
/// best point Stage 1 measured, or the baseline if Stage 1 kept it) and
/// revert to that point if Stage 2 made the chain worse.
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
    // Score the final profile the same noise-aware way as Stage 1 points.
    let mean_freq = st.mean_chip_freq();
    let nominal = (count as f64) * (NUM_CORES_ON_CHIP as f64) * mean_freq / 1e6;
    let measured_ths = nonces_to_ths(valid, config.chip_difficulty, secs.max(1e-6))
        .min(nominal * MAX_NOMINAL_RATIO);
    let final_stats = PointStats {
        voltage_mv: st.voltage_mv,
        freq_mhz: st.base_freq_mhz,
        ths_sum: measured_ths,
        windows: 1,
        nonces: valid,
        nominal_ths: nominal,
        rejected: false,
    };
    let final_ths = final_stats.scoring_ths();

    let baseline_pt = (st.stage1.baseline_voltage_mv, st.stage1.baseline_freq_mhz);
    let stage1_pt = st.stage1.winner.unwrap_or(baseline_pt);
    let reference = find_result(&st.stage1.results, stage1_pt)
        .or_else(|| find_result(&st.stage1.results, baseline_pt))
        .copied()
        .filter(PointStats::usable);

    let mut revert = false;
    let mut final_j = f64::NAN;
    let mut base_j = f64::NAN;
    if let Some(reference) = reference
        && final_ths > 0.0
    {
        final_j = profile_j_per_th(config, st, st.voltage_mv, mean_freq, final_ths);
        base_j = point_j_per_th(config, st.chip_count, st.chain_total, &reference);
        let worse_eff = final_j > base_j * (1.0 + config.baseline_margin);
        let lost_hash = final_ths < reference.scoring_ths() * (1.0 - FINAL_GUARD_MAX_HASHRATE_LOSS);
        revert = worse_eff || lost_hash;
    }

    let differs_from_stage1 = (st.voltage_mv, st.base_freq_mhz, st.mean_chip_freq())
        != (stage1_pt.0, stage1_pt.1, f64::from(stage1_pt.1))
        || st.chip_freqs[..count].iter().any(|&f| f != stage1_pt.1);
    if revert && differs_from_stage1 {
        warn!(
            chain = snap.chain,
            final_ths = %format!("{final_ths:.3}"),
            final_j_per_th = %format!("{final_j:.2}"),
            stage1_j_per_th = %format!("{base_j:.2}"),
            revert_voltage_mv = stage1_pt.0,
            revert_freq_mhz = stage1_pt.1,
            "Stage 2 result worse than the Stage 1 winner; reverting to it."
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
    // A missing reading is not proof that the chain is cool.
    die_temp_c.is_some_and(|d| d <= config.die_ceiling_c)
        && pcb_temp_c.is_some_and(|p| p <= config.pcb_ceiling_c)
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
        cfg.max_stage2_passes = 4;
        cfg.max_ascent_steps = 0;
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
    fn power_model_tracks_wall_meter_and_voltage_dominates() {
        let cfg = test_config(
            AutotuneMode::Efficiency,
            PathBuf::from("/boot/mujina-tune.conf"),
        );
        // Measured on the wall meter: 8.10/450, 8.20/375, 8.10/500 MHz with
        // fans pegged (~84 W of overhead) drew 712-718 W.
        let rig: f64 = [(8_100, 450.0), (8_200, 375.0), (8_100, 500.0)]
            .iter()
            .map(|&(v, f)| modeled_chain_wall_w(&cfg, 63, 3, v, f))
            .sum();
        assert!((695.0..=720.0).contains(&rig), "modeled rig wall {rig}");
        // The chain's own J/TH contribution is ~V^2.
        let dynamic = modeled_chain_wall_w(&cfg, 63, 1, 8_000, 450.0) - cfg.fixed_overhead_w;
        let ths = nominal_chain_ths(63, 450);
        assert!((dynamic / ths - 64.0).abs() < 1.0, "{}", dynamic / ths);
    }

    #[test]
    fn stage1_descends_to_floor_then_ascends_on_clean_silicon() {
        let (tmp_dir, profile_path) = tmp_profile("s1-descent");
        let mut cfg = test_config(AutotuneMode::Efficiency, profile_path);
        cfg.max_ascent_steps = 4;
        let mut tuner =
            Autotuner::start_tuning(cfg, &[(6, EXPECTED_CHIPS_ON_CHAIN, 8_200, 450)]).unwrap();
        let out = run_sim(&mut tuner, 6, 20_000, |_, _, _, _, _| (1.0, 0, 0));
        assert_eq!(
            &out.stage1_points[..3],
            &[(8_200, 450), (8_100, 450), (8_000, 450)],
            "baseline first, then a constant-frequency voltage descent"
        );
        assert!(out.stage1_points.contains(&(8_000, 475)), "ascent at floor");
        assert_eq!(tuner.stage(), AutotunerStage::Locked);
        // Lowest voltage at the highest clean frequency wins.
        assert_eq!(out.voltage_mv, 8_000);
        assert!(out.chip_freqs.iter().all(|&f| f == 475));
        // Bounded: descent 3 + ascent 2 + confirm 3 windows.
        assert!(out.stage1_points.len() <= 9, "{:?}", out.stage1_points);
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn stage1_stops_descent_at_brownout_and_tries_one_fallback() {
        let (tmp_dir, profile_path) = tmp_profile("s1-brownout");
        let mut cfg = test_config(AutotuneMode::Efficiency, profile_path);
        cfg.max_ascent_steps = 4;
        let mut tuner =
            Autotuner::start_tuning(cfg, &[(6, EXPECTED_CHIPS_ON_CHAIN, 8_200, 450)]).unwrap();
        // Below 8.1 V this chain starves regardless of frequency.
        let out = run_sim(&mut tuner, 6, 20_000, |v, _, _, _, _| {
            if v < 8_100 { (0.3, 0, 0) } else { (1.0, 0, 0) }
        });
        let st = &tuner.chains[&6];
        let brown = find_result(&st.stage1.results, (8_000, 450)).expect("8.0 V probed");
        assert!(!brown.usable(), "brownout must be rejected");
        let fallback = find_result(&st.stage1.results, (8_000, 400)).expect("fallback probed");
        assert!(!fallback.usable());
        assert!(
            !out.stage1_points
                .iter()
                .any(|&(v, f)| v == 8_000 && f < 400),
            "only one fallback per voltage"
        );
        assert_eq!(tuner.stage(), AutotunerStage::Locked);
        assert_eq!(out.voltage_mv, 8_100);
        assert_eq!(out.chip_freqs[0], 475);
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn production_efficiency_tune_is_time_bounded() {
        let (tmp_dir, profile_path) = tmp_profile("s-duration");
        let cfg = AutotunerConfig::for_mode(
            AutotunePolicy::Force,
            AutotuneMode::Efficiency,
            profile_path,
            crate::board::antminer_s9::thermal::DEFAULT_TARGET_C,
            64,
        );
        let mut tuner =
            Autotuner::start_tuning(cfg, &[(6, EXPECTED_CHIPS_ON_CHAIN, 8_200, 450)]).unwrap();
        // Clean down to the PIC floor, but above 500 MHz one chip duplicates.
        let ticks = std::cell::Cell::new(0usize);
        let out = run_sim(&mut tuner, 6, 50_000, |_, f, _, idx, _| {
            if idx == 0 {
                ticks.set(ticks.get() + 1);
            }
            if f > 500 && idx == 9 {
                (1.0, 2, 0)
            } else {
                (1.0, 0, 0)
            }
        });
        let minutes = ticks.get() as f64 * 2.0 / 60.0;
        eprintln!(
            "simulated tune: {minutes:.1} min, stage1 points {:?}, final {} mV / {:?}",
            out.stage1_points,
            out.voltage_mv,
            &out.chip_freqs[..4]
        );
        assert_eq!(tuner.stage(), AutotunerStage::Locked);
        assert_eq!(out.voltage_mv, MIN_VOLTAGE_MV);
        assert!(minutes < 75.0, "tune took {minutes:.1} min");
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn stage1_respects_rig_power_cap() {
        let (tmp_dir, profile_path) = tmp_profile("s1-cap");
        let mut cfg = test_config(AutotuneMode::Efficiency, profile_path);
        cfg.max_ascent_steps = 4;
        // One chain: 8.0 V / 450 MHz models ~279 W, 475 MHz ~291 W.
        cfg.max_rig_wall_w = 285.0;
        let mut tuner =
            Autotuner::start_tuning(cfg, &[(6, EXPECTED_CHIPS_ON_CHAIN, 8_200, 450)]).unwrap();
        let out = run_sim(&mut tuner, 6, 20_000, |_, _, _, _, _| (1.0, 0, 0));
        assert!(!out.stage1_points.iter().any(|&(_, f)| f > 450));
        assert_eq!((out.voltage_mv, out.chip_freqs[0]), (8_000, 450));
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn stage1_scoring_ignores_poisson_luck() {
        let cfg = test_config(
            AutotuneMode::Efficiency,
            PathBuf::from("/boot/mujina-tune.conf"),
        );
        let nominal = nominal_chain_ths(63, 450);
        let mk = |ratio: f64| PointStats {
            voltage_mv: 8_100,
            freq_mhz: 450,
            ths_sum: nominal * ratio,
            windows: 1,
            nonces: 1_400,
            nominal_ths: nominal,
            rejected: false,
        };
        // A lucky +4 % window scores no better than an unlucky -3 % one.
        let lucky = point_j_per_th(&cfg, 63, 1, &mk(1.04));
        let unlucky = point_j_per_th(&cfg, 63, 1, &mk(0.97));
        assert!((lucky - unlucky).abs() < 1e-9);
        assert!(mk(0.97).clean(&cfg));
        // A real 15 % shortfall is unclean and scored worse.
        assert!(!mk(0.85).clean(&cfg));
        assert!(point_j_per_th(&cfg, 63, 1, &mk(0.85)) > unlucky);
    }

    #[test]
    fn stage1_rejects_on_error_rate_not_single_stray_duplicate() {
        let (tmp_dir, profile_path) = tmp_profile("s1-rate");
        let mut cfg = test_config(AutotuneMode::Efficiency, profile_path);
        cfg.max_chip_nudge_up_mhz = 0;
        let mut tuner =
            Autotuner::start_tuning(cfg, &[(6, EXPECTED_CHIPS_ON_CHAIN, 8_200, 450)]).unwrap();
        let stray = std::cell::Cell::new(false);
        run_sim(&mut tuner, 6, 20_000, |v, f, _, _, _| {
            // One stray duplicate at 8.1 V / 450 MHz.
            if v == 8_100 && f == 450 && !stray.get() {
                stray.set(true);
                return (1.0, 1, 0);
            }
            (1.0, 0, 0)
        });
        let st = &tuner.chains[&6];
        let p = find_result(&st.stage1.results, (8_100, 450)).expect("8.1 V/450 measured");
        assert!(
            p.usable(),
            "single stray duplicate must not reject a window"
        );
        assert_eq!(tuner.stage(), AutotunerStage::Locked);
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn stage1_high_duplicate_rate_rejects_candidate() {
        let (tmp_dir, profile_path) = tmp_profile("s1-dupes");
        let cfg = test_config(AutotuneMode::Efficiency, profile_path);
        let mut tuner =
            Autotuner::start_tuning(cfg, &[(6, EXPECTED_CHIPS_ON_CHAIN, 8_200, 450)]).unwrap();
        let counter = std::cell::Cell::new(0u32);
        let out = run_sim(&mut tuner, 6, 20_000, |v, f, _, idx, _| {
            if v == 8_100 && f == 450 && idx == 3 {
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
        assert!(out.stage1_points.contains(&(8_100, 400)), "fallback tried");
        assert_ne!((out.voltage_mv, out.chip_freqs[0]), (8_100, 450));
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
        // Two steps of headroom: a chip must still be nudged only once.
        cfg.max_chip_nudge_up_mhz = 24;
        cfg.max_freq_mhz = 500;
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
        let s2 = tuner.chains[&8].stage2.as_ref().unwrap();
        assert!(s2.pass <= 4, "bounded passes: {}", s2.pass);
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
        // Reverted to the Stage 1 winner, every chip back at its base clock.
        let winner = tuner.chains[&7].stage1.winner.unwrap();
        assert_eq!((out.voltage_mv, out.chip_freqs[0]), winner);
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
            created_unix: None,
        };

        let tmp_dir =
            std::env::temp_dir().join(format!("mujina-autotuner-io-{}", std::process::id()));
        let _ = fs::create_dir_all(&tmp_dir);
        let path = tmp_dir.join("mujina-tune.conf");
        profile.save_atomic(&path).unwrap();
        let loaded = TuneProfile::load(&path).unwrap();
        // Saving stamps a creation time, so compare the tuning content.
        assert!(loaded.created_unix.is_some());
        assert_eq!(
            TuneProfile {
                created_unix: None,
                ..loaded
            },
            profile
        );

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
            created_unix: None,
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

    #[test]
    fn profile_timestamp_is_saved_loaded_and_optional() {
        let mut chains = BTreeMap::new();
        chains.insert(
            6,
            ChainProfile {
                voltage_mv: 8700,
                base_freq_mhz: 450,
                chip_freqs: BTreeMap::new(),
            },
        );
        let profile = TuneProfile {
            version: PROFILE_VERSION,
            mode: AutotuneMode::Efficiency,
            chains,
            created_unix: None,
        };
        let dir = std::env::temp_dir().join(format!(
            "mujina-profile-time-{}-{}",
            std::process::id(),
            TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tune.conf");

        // Saving stamps the current time, and loading returns it.
        let before = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        profile.save_atomic(&path).unwrap();
        let loaded = TuneProfile::load(&path).unwrap();
        let created = loaded.created_unix.expect("timestamp saved");
        assert!(created >= before && created <= before + 60);
        assert!(fs::read_to_string(&path).unwrap().contains("created_unix="));

        // An explicit timestamp round-trips unchanged.
        let explicit = TuneProfile {
            created_unix: Some(1_700_000_000),
            ..profile.clone()
        };
        assert_eq!(
            TuneProfile::parse(&explicit.serialize())
                .unwrap()
                .created_unix,
            Some(1_700_000_000)
        );

        // An older profile without the field loads, falling back to file mtime.
        fs::write(&path, profile.serialize()).unwrap();
        assert!(!profile.serialize().contains("created_unix="));
        let old = TuneProfile::load(&path).unwrap();
        assert!(old.created_unix.is_some());
        assert_eq!(old.chains, profile.chains);

        // A malformed timestamp is rejected.
        let bad = format!("{}created_unix=yesterday\n", profile.serialize());
        assert!(TuneProfile::parse(&bad).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
