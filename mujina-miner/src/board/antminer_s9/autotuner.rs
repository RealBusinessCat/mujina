// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 RealBusinessCat and Mujina contributors

//! Two-stage chain-then-chip autotuner for the Antminer S9.
//!
//! # Algorithm
//!
//! Naive chip-first autotuners push strong chips up while weak chips on the
//! same shared voltage domain brown out, causing long-run hashrate drift and
//! oscillation. This module tunes **chains first, then chips**, and locks the
//! converged profile so 24+ hour runs stay steady.
//!
//! While tuning, every chain runs at a low ticket difficulty
//! ([`TUNING_CHIP_DIFFICULTY`]) for four times the nonces of the normal
//! difficulty, which halves the counting noise; the normal difficulty is
//! restored when the tuner locks. Every point is scored on the **whole
//! rig's** modeled wall J/TH (the shared [`crate::board::s9_power`] model,
//! with the other chains as they last measured) using a conservative
//! hashrate: the measured ratio to nominal **minus one Poisson sigma**, so a
//! lucky window never wins and a real shortfall always costs.
//!
//! 1. **Stage 1 (Chain search, baseline first):** Every board is first
//!    restarted and checked, so chips stopped at an earlier start take
//!    part. Each chain then measures its starting point as the reference
//!    to beat, then *descends* in voltage in
//!    fine steps at constant frequency (one frequency fallback per voltage)
//!    until it stops being clean or reaches the PIC floor, then *ascends* in
//!    fine frequency steps on the two lowest clean voltages. A lane stops
//!    only when the chain is no longer clean or the score regresses by more
//!    than the measurement noise. The board is then restarted and checked
//!    again, and confirmation gives the baseline and the best points
//!    `confirm_windows` fresh windows each, highest voltage first, reaching
//!    each from the baseline in checked steps. A stopped chip or a
//!    below-target burst rejects a point; the board is restarted before
//!    the next one (one board at a time, at most
//!    [`TUNE_RESTARTS_PER_BOARD`] per tune) and the next voltage up is
//!    tried instead. A chain that still
//!    hashes significantly below nominal gets a short higher-voltage lane,
//!    adopted only if it improves the rig J/TH. Points are rejected on
//!    duplicate and hardware-error *rates*, and a starving point is
//!    abandoned within seconds.
//! 2. **Stage 2 (Probe, bounded chip trim & final guard):** A short probe at
//!    a slow, high-voltage point finds chips whose yield is low at any clock
//!    (dead cores); their expected yield is scaled down so they are not
//!    trimmed for nothing. Then per-chip counters accumulate over long
//!    windows. A chip with sustained duplicates or errors is trimmed down;
//!    a chip that only lags gets a *trial* trim that is kept only if its
//!    normalized yield measurably rises. Strong, clean chips are nudged up
//!    one verified step per pass (several steps at the voltage floor), and a
//!    nudge that does not hold is rolled back for good. Passes are
//!    hard-bounded. The final profile is measured again and compared with
//!    the Stage 1 winner on the same score; if it is worse, loses
//!    hashrate or has a chip that stopped, the chain reverts to that point. The chosen profile is saved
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
use crate::board::s9_power;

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

/// Chip ticket difficulty used while tuning: four times the nonces of the
/// default 64 halves the Poisson noise of every window.
pub const TUNING_CHIP_DIFFICULTY: u32 = 16;

/// Default rig-wide wall-power cap for any Stage 1 point, in watts.
pub const S9_MAX_RIG_WALL_W: f64 = 1_000.0;

/// Counter for unique temporary filenames during atomic saves.
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Startup autotuner policy controlled by `MUJINA_S9_AUTOTUNE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AutotunePolicy {
    /// Disabled (default): manual environment settings apply unchanged.
    #[default]
    Off,
    /// Loads the saved profile if it is valid for the active chains; otherwise
    /// tunes and saves a new one.
    Auto,
    /// Ignores any saved profile, runs a fresh two-stage tune, and
    /// overwrites the profile.
    Force,
}

impl AutotunePolicy {
    /// Parses from `MUJINA_S9_AUTOTUNE`.
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" | "0" | "false" | "disabled" => Ok(Self::Off),
            "auto" | "1" | "true" | "on" => Ok(Self::Auto),
            "force" | "retune" => Ok(Self::Force),
            _ => bail!("expected off, auto, or force, got {raw:?}"),
        }
    }

    /// Returns the policy name as written in `MUJINA_S9_AUTOTUNE`.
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
    /// Minimizes J/TH, rejecting points with too many duplicates or
    /// hardware errors.
    #[default]
    Efficiency,
    /// Favors higher clean throughput while still penalizing inefficient
    /// over-volting.
    Balanced,
}

impl AutotuneMode {
    /// Parses from `MUJINA_S9_AUTOTUNE_MODE`.
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "efficiency" | "eff" => Ok(Self::Efficiency),
            "balanced" | "bal" => Ok(Self::Balanced),
            _ => bail!("expected efficiency or balanced, got {raw:?}"),
        }
    }

    /// Returns the mode name as written in `MUJINA_S9_AUTOTUNE_MODE`.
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
    /// Autotune is off; chains run at their configured settings.
    Disabled,
    /// Stage 1: per-chain voltage and base frequency sweep.
    Stage1ChainSweep,
    /// Stage 2: per-chip frequency trims and nudges.
    Stage2ChipTrim,
    /// Start-up with a saved profile: chains came up at their baseline and
    /// are being walked to the saved settings while hashing.
    Resuming,
    /// Tuning has finished and the profile is applied.
    Locked,
}

impl AutotunerStage {
    /// Returns the stage name used in the API and logs.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Stage1ChainSweep => "stage1_chain_sweep",
            Self::Stage2ChipTrim => "stage2_chip_trim",
            Self::Resuming => "resuming",
            Self::Locked => "locked",
        }
    }
}

/// Hardware action emitted by the autotuner for the board monitor to apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TuneAction {
    /// Updates a chain's PIC DC-DC voltage in millivolts.
    SetChainVoltage { chain: u8, voltage_mv: u32 },
    /// Broadcasts a new base PLL frequency (MHz) to all chips on a chain.
    SetChainFreq { chain: u8, freq_mhz: u32 },
    /// Sets a single chip's PLL frequency (MHz) via unicast write.
    SetChipFreq { chain: u8, chip: u8, freq_mhz: u32 },
    /// Reprograms a chain's chip ticket difficulty (a power of two).
    SetChipDifficulty { chain: u8, difficulty: u32 },
    /// Turns one hashboard's supply off for `off`, then resets and fully
    /// brings it up again at its configured voltage and `start_freq_mhz`
    /// (never above its configured clock) while the others keep hashing.
    RestartChain {
        chain: u8,
        off: Duration,
        start_freq_mhz: u32,
    },
}

/// Point-in-time telemetry snapshot for one chain fed into [`Autotuner::tick`].
#[derive(Debug, Clone)]
pub struct ChainSnapshot {
    /// Hashboard connector number (6, 7 or 8).
    pub chain: u8,
    /// The chain's hash thread is running.
    pub running: bool,
    /// The chain is currently hashing (not paused or faulted).
    pub hashing: bool,
    /// Number of chips that answered enumeration.
    pub chip_count: usize,
    /// Hottest chip die temperature in °C, if a reading is available.
    pub die_temp_c: Option<f32>,
    /// Hottest board (PCB) temperature in °C, if a reading is available.
    pub pcb_temp_c: Option<f32>,
    /// Ticket difficulty the chain's nonces are currently counted at.
    pub chip_difficulty: u32,
    /// Cumulative per-chip nonce counters.
    pub chips: [ChipStats; EXPECTED_CHIPS_ON_CHAIN],
    /// The board is in its start ramp (see `thread::RAMP_START_MHZ`).
    /// The autotuner counts it as not hashing yet: no window starts and a
    /// restart is not back until the ramp is done.
    pub ramping: bool,
}

/// Configuration for the two-stage autotuner.
#[derive(Debug, Clone, PartialEq)]
pub struct AutotunerConfig {
    /// Whether to tune, reuse a saved profile, or force a new tune.
    pub policy: AutotunePolicy,
    /// Tuning goal (efficiency or balanced), which sets the bounds below.
    pub mode: AutotuneMode,
    /// Where the tuning profile is loaded from and saved to.
    pub profile_path: PathBuf,
    /// Lowest chain voltage Stage 1 may try, in millivolts.
    pub min_voltage_mv: u32,
    /// Highest chain voltage, in millivolts.
    pub max_voltage_mv: u32,
    /// Stage 1 voltage descent step, in millivolts.
    pub voltage_step_mv: u32,
    /// Lowest base or chip frequency, in MHz.
    pub min_freq_mhz: u32,
    /// Highest base or chip frequency, in MHz.
    pub max_freq_mhz: u32,
    /// Stage 1 frequency step in MHz; a failed descent falls back by
    /// twice this step.
    pub stage1_freq_step_mhz: u32,
    /// Stage 2 per-chip trim and nudge step, in MHz.
    pub stage2_chip_step_mhz: u32,
    /// Furthest Stage 2 may trim a chip below the chain base, in MHz.
    pub max_chip_trim_down_mhz: u32,
    /// Furthest Stage 2 may nudge a chip above the chain base, in MHz.
    pub max_chip_nudge_up_mhz: u32,
    /// Hottest die temperature (°C) at which a point still counts as safe.
    pub die_ceiling_c: f32,
    /// Hottest board temperature (°C) at which a point still counts as
    /// safe.
    pub pcb_ceiling_c: f32,
    /// Time to wait after a change before a measurement window starts.
    pub settle_duration: Duration,
    /// Length of one Stage 1 measurement window.
    pub stage1_window: Duration,
    /// Length of one Stage 2 measurement window.
    pub stage2_window: Duration,
    /// Most Stage 2 passes before the tuner locks.
    pub max_stage2_passes: usize,
    /// Chip ticket difficulty used once the tuner locks.
    pub chip_difficulty: u32,
    /// Lowest measured-to-nominal hashrate ratio a Stage 1 window may
    /// have before it is rejected.
    pub min_efficiency_ratio: f64,
    /// Fewest valid nonces a Stage 1 window needs to be scored.
    pub min_valid_nonces_stage1: u64,
    /// Most chips nudged up in one Stage 2 pass.
    pub max_nudge_batch: usize,
    /// Chip ticket difficulty while tuning (the normal one,
    /// `chip_difficulty`, is restored when the tuner locks).
    pub tuning_chip_difficulty: u32,
    /// Stage 1 ascent step in kHz (12.5 MHz steps are 12_500).
    pub ascent_step_khz: u32,
    /// Accepted windows the Stage 1 winner needs before it is adopted.
    pub confirm_windows: u32,
    /// Stage 2 yield probe operating point (clamped into the bounds).
    pub probe_voltage_mv: u32,
    /// Stage 2 yield probe frequency in MHz (see `probe_voltage_mv`).
    pub probe_freq_mhz: u32,
    /// Stage 2 yield probe window; zero skips the probe.
    pub probe_window: Duration,
    /// Voltages tried for a chain that hashes significantly below nominal.
    pub boost_min_voltage_mv: u32,
    /// Upper end of the weak-chain boost voltage range, in millivolts.
    pub boost_max_voltage_mv: u32,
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
    /// Builds a safe default configuration for the given policy and mode.
    pub fn for_mode(
        policy: AutotunePolicy,
        mode: AutotuneMode,
        profile_path: PathBuf,
        target_temp_c: f32,
        chip_difficulty: u32,
    ) -> Self {
        let die_ceiling_c = (target_temp_c + 10.0).clamp(55.0, MAX_AUTOTUNE_DIE_C);
        let chip_difficulty = chip_difficulty.max(1);
        // Never tune at a higher difficulty than the one configured.
        let tuning_chip_difficulty = TUNING_CHIP_DIFFICULTY.min(chip_difficulty);
        match mode {
            AutotuneMode::Efficiency => Self {
                policy,
                mode,
                profile_path,
                min_voltage_mv: MIN_VOLTAGE_MV,
                max_voltage_mv: 8_600,
                voltage_step_mv: 50,
                min_freq_mhz: 350,
                max_freq_mhz: 600,
                stage1_freq_step_mhz: 25,
                stage2_chip_step_mhz: 12,
                max_chip_trim_down_mhz: 100,
                max_chip_nudge_up_mhz: 48,
                die_ceiling_c,
                pcb_ceiling_c: MAX_AUTOTUNE_PCB_C,
                settle_duration: Duration::from_secs(10),
                stage1_window: Duration::from_secs(90),
                stage2_window: Duration::from_secs(240),
                max_stage2_passes: 6,
                chip_difficulty,
                min_efficiency_ratio: 0.90,
                min_valid_nonces_stage1: 10,
                max_nudge_batch: 4,
                tuning_chip_difficulty,
                ascent_step_khz: 12_500,
                confirm_windows: 2,
                probe_voltage_mv: 8_400,
                probe_freq_mhz: 350,
                probe_window: Duration::from_secs(240),
                boost_min_voltage_mv: 8_100,
                boost_max_voltage_mv: 8_300,
                max_duplicate_rate: 0.005,
                max_hw_error_rate: 0.005,
                baseline_margin: 0.01,
                trim_z_score: 3.0,
                max_down_steps: 3,
                verify_window: Duration::from_secs(300),
                max_rig_wall_w: S9_MAX_RIG_WALL_W,
                max_ascent_steps: 8,
                max_nudge_passes: 4,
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
                stage1_window: Duration::from_secs(90),
                stage2_window: Duration::from_secs(240),
                max_stage2_passes: 6,
                chip_difficulty,
                min_efficiency_ratio: 0.90,
                min_valid_nonces_stage1: 10,
                max_nudge_batch: 4,
                tuning_chip_difficulty,
                ascent_step_khz: 25_000,
                confirm_windows: 2,
                probe_voltage_mv: 8_400,
                probe_freq_mhz: 400,
                probe_window: Duration::from_secs(240),
                boost_min_voltage_mv: 8_200,
                boost_max_voltage_mv: 8_400,
                max_duplicate_rate: 0.005,
                max_hw_error_rate: 0.005,
                baseline_margin: 0.01,
                trim_z_score: 3.0,
                max_down_steps: 3,
                verify_window: Duration::from_secs(300),
                max_rig_wall_w: S9_MAX_RIG_WALL_W,
                max_ascent_steps: 4,
                max_nudge_passes: 4,
            },
        }
    }

    /// Validates that all configured bounds stay inside hardware safety limits.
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
        if !self.tuning_chip_difficulty.is_power_of_two() || !self.chip_difficulty.is_power_of_two()
        {
            bail!("autotuner chip difficulties must be powers of two");
        }
        if self.ascent_step_khz < 1_000 || self.confirm_windows == 0 {
            bail!("autotuner ascent step must be >= 1 MHz and confirm_windows > 0");
        }
        if self.boost_min_voltage_mv > self.boost_max_voltage_mv
            || self.boost_max_voltage_mv > MAX_VOLTAGE_MV
            || self.probe_voltage_mv > MAX_VOLTAGE_MV
        {
            bail!("autotuner boost/probe voltages outside {MIN_VOLTAGE_MV}..={MAX_VOLTAGE_MV} mV");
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
    /// Chain voltage in millivolts.
    pub voltage_mv: u32,
    /// Base PLL frequency for every chip on the chain, in MHz.
    pub base_freq_mhz: u32,
    /// Per-chip frequency overrides (only chips differing from `base_freq_mhz`).
    pub chip_freqs: BTreeMap<u8, u32>,
}

/// Persisted tuning profile saved to `/boot/mujina-tune.conf`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TuneProfile {
    /// Profile file format version.
    pub version: u32,
    /// Tuning mode the profile was made in.
    pub mode: AutotuneMode,
    /// Settings per hashboard connector.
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

    /// Loads and validates a profile from disk with a bounded read.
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

/// Validates a profile path against empty paths, NUL bytes, and `..` traversal.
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
    /// Latest fan duty, for the shared fan power in the rig model.
    fan_duty_percent: u8,
    /// Saved tuning of switched-off boards, carried into every profile this
    /// tuner saves so those boards keep it for when they are on again.
    kept_chains: BTreeMap<u8, ChainProfile>,
}

impl Autotuner {
    /// Creates a disabled autotuner (`MUJINA_S9_AUTOTUNE=off`).
    pub fn disabled(config: AutotunerConfig) -> Self {
        Self {
            config,
            stage: AutotunerStage::Disabled,
            profile_loaded: false,
            profile_saved: false,
            profile_created_unix: None,
            kept_chains: BTreeMap::new(),
            chains: BTreeMap::new(),
            fan_duty_percent: DEFAULT_FAN_DUTY_PERCENT,
        }
    }

    /// Creates an autotuner already locked to a loaded profile.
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
            kept_chains: BTreeMap::new(),
            chains,
            fan_duty_percent: DEFAULT_FAN_DUTY_PERCENT,
        }
    }

    /// Creates an autotuner that walks the chains from their baseline to a
    /// loaded profile while they hash, instead of powering them up at the
    /// saved settings. Chains powered up, reset and clocked straight at a
    /// low saved voltage came up with about a third of their hashrate, and
    /// stayed there, while the same settings reached under load held for
    /// hours.
    ///
    /// Each `starts` entry is `(chain, chip_count, voltage_mv, freq_mhz)`,
    /// the baseline the chain was brought up at. Per chain: measure the
    /// baseline, step the voltage toward the saved one by `voltage_step_mv`
    /// every `settle_duration` (the Stage 1 step size), apply the saved
    /// clocks, then measure them over `verify_window`. A chain that fails
    /// is restarted and walks to the saved voltage again; after a second
    /// failure it gets the slow restart and walks to the fallback voltage;
    /// after that it stays at its baseline for the rest of the run. The
    /// profile file is never rewritten here.
    pub fn resume_profile(
        config: AutotunerConfig,
        starts: &[(u8, usize, u32, u32)],
        profile: &TuneProfile,
    ) -> Self {
        let active: Vec<(u8, usize)> = starts.iter().map(|&(c, n, _, _)| (c, n)).collect();
        let mut tuner = Self::from_loaded_profile(config, &active, profile);
        for &(chain, _, base_v, base_f) in starts {
            if let Some(st) = tuner.chains.get_mut(&chain) {
                let mut targets = vec![st.voltage_mv];
                if st.voltage_mv < FALLBACK_VOLTAGE_MV && FALLBACK_VOLTAGE_MV < base_v {
                    targets.push(FALLBACK_VOLTAGE_MV);
                }
                st.resume = Some(ResumeState {
                    voltage_mv: st.voltage_mv,
                    base_freq_mhz: st.base_freq_mhz,
                    chip_freqs: st.chip_freqs,
                    trimmed_down: st.trimmed_down,
                    step: ResumeStep::Baseline(WindowPhase::ApplyPending),
                    targets,
                    target_idx: 0,
                    baseline_restarts: 0,
                    walk_restarts: 0,
                    walk_reason: String::new(),
                    reference_ratio: 1.0,
                    last_good_mv: base_v,
                    weak_at_baseline: [false; EXPECTED_CHIPS_ON_CHAIN],
                    watch_dropped: [false; EXPECTED_CHIPS_ON_CHAIN],
                    outcome: ResumeOutcome::Walking,
                    reason: String::new(),
                    since_unix: unix_now(),
                });
                // The chain runs at its baseline until the walk changes it.
                st.stage1.baseline_voltage_mv = base_v;
                st.stage1.restart_mv = base_v;
                st.stage1.baseline_freq_mhz = base_f;
                st.voltage_mv = base_v;
                st.base_freq_mhz = base_f;
                st.chip_freqs = [base_f; EXPECTED_CHIPS_ON_CHAIN];
                st.trimmed_down = [false; EXPECTED_CHIPS_ON_CHAIN];
            }
        }
        if tuner.chains.values().any(|st| st.resume.is_some()) {
            tuner.stage = AutotunerStage::Resuming;
        }
        tuner
    }

    /// Creates a fresh autotuner starting at Stage 1 (chain sweep).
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
            let mut st = ChainState::new_stage1(chip_count, base_v, base_f, chain_total);
            // Restart every board before the sweep (see [`TuneRestartKind`]).
            st.stage1.restart_mv = voltage_mv;
            st.stage1.restart = Some(TuneRestart::Queued(TuneRestartKind::BeforeSweep));
            chains.insert(chain, st);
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
            kept_chains: BTreeMap::new(),
            chains,
            fan_duty_percent: DEFAULT_FAN_DUTY_PERCENT,
        })
    }

    /// Current autotuner stage.
    pub fn stage(&self) -> AutotunerStage {
        self.stage
    }

    /// Whether a sweep, trim or saved-profile start is running (not
    /// disabled and not locked).
    pub fn is_tuning(&self) -> bool {
        matches!(
            self.stage,
            AutotunerStage::Stage1ChainSweep
                | AutotunerStage::Stage2ChipTrim
                | AutotunerStage::Resuming
        )
    }

    /// Report the fan duty the board currently applies (power model input).
    pub fn set_fan_duty(&mut self, duty_percent: u8) {
        self.fan_duty_percent = duty_percent.min(100);
    }

    /// The rest of the rig as seen from `chain`.
    fn rig_context(&self, chain: u8) -> RigContext {
        let (other_dc_w, other_ths) = self
            .chains
            .iter()
            .filter(|&(&c, _)| c != chain)
            .map(|(_, st)| st.rig_share())
            .fold((0.0, 0.0), |acc, (w, t)| (acc.0 + w, acc.1 + t));
        RigContext {
            other_dc_w,
            other_ths,
            shared_dc_w: s9_power::shared_dc_watts(self.fan_duty_percent),
        }
    }

    /// Whether a saved profile was loaded at startup.
    pub fn profile_loaded(&self) -> bool {
        self.profile_loaded
    }

    /// Whether a converged profile has been saved during this run.
    pub fn profile_saved(&self) -> bool {
        self.profile_saved
    }

    /// Builds the current [`TuneProfile`] from the chains' operating points.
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
        // Switched-off boards keep their saved lines.
        for (&chain, cp) in &self.kept_chains {
            chains.entry(chain).or_insert_with(|| cp.clone());
        }
        TuneProfile {
            version: PROFILE_VERSION,
            mode: self.config.mode,
            chains,
            created_unix: None,
        }
    }

    /// Keeps the saved tuning of switched-off boards (see `kept_chains`).
    pub fn keep_chains(&mut self, kept: BTreeMap<u8, ChainProfile>) {
        self.kept_chains = kept;
    }

    /// A profile holding only the switched-off boards' saved tuning, if any.
    pub fn kept_profile(&self) -> Option<TuneProfile> {
        (!self.kept_chains.is_empty()).then(|| TuneProfile {
            version: PROFILE_VERSION,
            mode: self.config.mode,
            chains: self.kept_chains.clone(),
            created_unix: None,
        })
    }

    /// Records the creation time of the loaded profile.
    pub fn with_profile_created(mut self, created_unix: Option<u64>) -> Self {
        self.profile_created_unix = created_unix;
        self
    }

    /// Builds API-facing status DTO.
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
                    saved_voltage_v: st.resume.as_ref().map(|r| r.voltage_mv as f32 / 1000.0),
                    resume_state: st.resume.as_ref().map(|r| r.outcome.as_str().to_string()),
                    resume_reason: st
                        .resume
                        .as_ref()
                        .filter(|r| !r.reason.is_empty())
                        .map(|r| r.reason.clone()),
                    resume_since_unix: st.resume.as_ref().and_then(|r| r.since_unix),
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

    /// Tuning is over: put every chain back on its normal ticket difficulty.
    fn restore_chip_difficulty(&self, actions: &mut Vec<TuneAction>) {
        if self.config.tuning_chip_difficulty == self.config.chip_difficulty {
            return;
        }
        for &chain in self.chains.keys() {
            actions.push(TuneAction::SetChipDifficulty {
                chain,
                difficulty: self.config.chip_difficulty,
            });
        }
        info!(
            chip_difficulty = self.config.chip_difficulty,
            "Autotuner restored the normal chip ticket difficulty."
        );
    }

    /// Counts chains that the caller stopped reporting toward the inactivity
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
            let finished = match stage {
                "stage1" => st.stage1.done,
                "resume" => st.is_locked(),
                _ => st.stage2.as_ref().is_none_or(|s| s.converged),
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
        // A board still ramping its clock is not hashing yet as far as
        // every stage is concerned (windows, restarts, inactivity).
        let ramped: Vec<ChainSnapshot> = snapshots
            .iter()
            .map(|s| ChainSnapshot {
                hashing: s.hashing && !s.ramping,
                ..s.clone()
            })
            .collect();
        let snapshots = ramped.as_slice();
        // A locked tuner only keeps watching chains that resumed a saved
        // profile.
        let watching = self.chains.values().any(|st| st.resume.is_some());
        if self.stage == AutotunerStage::Disabled
            || (self.stage == AutotunerStage::Locked && !watching)
        {
            return Vec::new();
        }

        let mut actions = Vec::new();
        match self.stage {
            AutotunerStage::Stage1ChainSweep => {
                // Only one board restarts at a time after the sweep began,
                // so the others keep measuring next to a full rig.
                let mut restart_free = !self.chains.values().any(|st| {
                    matches!(
                        st.stage1.restart,
                        Some(TuneRestart::Waiting(..) | TuneRestart::Checking(..))
                    )
                });
                for snap in snapshots {
                    let ctx = self.rig_context(snap.chain);
                    if let Some(st) = self.chains.get_mut(&snap.chain) {
                        step_stage1(
                            &self.config,
                            &ctx,
                            snap,
                            st,
                            elapsed,
                            &mut restart_free,
                            &mut actions,
                        );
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
                        st.enter_stage2(&self.config);
                    }
                }
            }
            AutotunerStage::Stage2ChipTrim => {
                for snap in snapshots {
                    let ctx = self.rig_context(snap.chain);
                    if let Some(st) = self.chains.get_mut(&snap.chain) {
                        step_stage2(&self.config, &ctx, snap, st, elapsed, &mut actions);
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
                    self.restore_chip_difficulty(&mut actions);
                }
            }
            AutotunerStage::Resuming => {
                for snap in snapshots {
                    if let Some(st) = self.chains.get_mut(&snap.chain) {
                        step_resume(&self.config, snap, st, elapsed, &mut actions);
                    }
                }
                self.lock_unreported_chains(elapsed, snapshots, "resume", &mut actions);
                if self.chains.values().all(ChainState::is_locked) {
                    info!(
                        chains = self.chains.len(),
                        "Saved-profile start-up finished; autotuner locked (profile file unchanged)."
                    );
                    self.stage = AutotunerStage::Locked;
                }
            }
            AutotunerStage::Locked => {
                // Chains running a saved profile stay watched; a chain whose
                // settings stop holding walks again.
                for snap in snapshots {
                    if let Some(st) = self.chains.get_mut(&snap.chain) {
                        step_resume(&self.config, snap, st, elapsed, &mut actions);
                    }
                }
                if !self.chains.values().all(ChainState::is_locked) {
                    self.stage = AutotunerStage::Resuming;
                }
            }
            AutotunerStage::Disabled => {}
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
        /// Ticket difficulty the window's nonces are counted at.
        difficulty: u32,
        baseline: Box<[ChipStats; EXPECTED_CHIPS_ON_CHAIN]>,
    },
}

/// Poisson standard deviations below nominal tolerated before a point
/// counts as unclean (browning out or losing cores).
const CLEAN_NOISE_SIGMAS: f64 = 3.0;

/// Minimum measured time before a Stage 1 point may be abandoned early.
const STAGE1_FAST_ABORT_AFTER: Duration = Duration::from_secs(30);

/// Expected chain nonces required before the early-abandon check applies.
const STAGE1_FAST_ABORT_MIN_EXPECTED: f64 = 200.0;

/// Measured/nominal hashrate ratio below which a point is abandoned early.
const STAGE1_FAST_ABORT_RATIO: f64 = 0.5;

/// Fan duty assumed for the power model until the board reports one.
const DEFAULT_FAN_DUTY_PERCENT: u8 = 80;

/// Voltage step of the weak-chain boost lane, millivolts.
const BOOST_STEP_MV: u32 = 100;

/// Measured/nominal ratio below which a chain counts as lagging and gets
/// the weak-chain boost lane (when the shortfall is also significant).
const WEAK_CHAIN_RATIO: f64 = 0.97;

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

    /// Conservative hashrate used for scoring: the measured ratio minus one
    /// Poisson sigma, so a lucky window never wins and a real shortfall
    /// always costs.
    fn lcb_ths(&self) -> f64 {
        self.nominal_ths * (self.ratio() - self.noise()).max(0.0)
    }

    /// Usable and statistically indistinguishable from the chain's
    /// reference yield (its baseline ratio, at most 1.0). A chain with a few
    /// dead cores is judged against what it can do, not against nominal;
    /// its shortfall still costs in the score.
    fn clean(&self, config: &AutotunerConfig, reference: f64) -> bool {
        let floor =
            (reference - CLEAN_NOISE_SIGMAS * self.noise()).max(config.min_efficiency_ratio);
        self.usable() && self.ratio() >= floor
    }

    /// Short of nominal by more than noise and by more than a few percent.
    fn lagging(&self) -> bool {
        self.ratio() < WEAK_CHAIN_RATIO && self.ratio() + 2.0 * self.noise() < 1.0
    }
}

/// Whether `p` is clean against `st`'s reference yield.
fn is_clean(config: &AutotunerConfig, st: &ChainState, p: &PointStats) -> bool {
    p.clean(config, st.stage1.reference_ratio)
}

/// The rest of the rig while one chain's operating point is scored: the
/// other chains as they last measured, plus the shared control board and
/// fans. Scoring on the whole rig's wall J/TH lets a chain spend a little
/// more power when that buys back more than its share of hashrate.
#[derive(Debug, Clone, Copy, Default)]
struct RigContext {
    other_dc_w: f64,
    other_ths: f64,
    shared_dc_w: f64,
}

impl RigContext {
    /// Rig wall J/TH with this chain drawing `chain_dc_w` for `chain_ths`.
    fn j_per_th(&self, chain_dc_w: f64, chain_ths: f64) -> f64 {
        s9_power::wall_watts(self.other_dc_w + self.shared_dc_w + chain_dc_w)
            / (self.other_ths + chain_ths).max(1e-9)
    }
}

/// Modeled DC watts of a chain of `chip_count` chips at a mean clock.
fn chain_dc_w(chip_count: usize, voltage_mv: u32, mean_freq_mhz: f64) -> f64 {
    let chips = chip_count.max(1) as f64;
    s9_power::chain_dc_watts(f64::from(voltage_mv) / 1000.0, chips, chips * mean_freq_mhz)
}

/// Rig wall J/TH of a measured point, on its conservative hashrate.
fn point_j_per_th(ctx: &RigContext, chip_count: usize, r: &PointStats) -> f64 {
    let dc = chain_dc_w(chip_count, r.voltage_mv, f64::from(r.freq_mhz));
    ctx.j_per_th(dc, r.lcb_ths())
}

/// Higher score is better.
fn point_score(
    config: &AutotunerConfig,
    ctx: &RigContext,
    chip_count: usize,
    r: &PointStats,
) -> f64 {
    let j = point_j_per_th(ctx, chip_count, r);
    match config.mode {
        AutotuneMode::Efficiency => -j,
        AutotuneMode::Balanced => r.lcb_ths() / j.sqrt(),
    }
}

/// Stage 1 search phase.
///
/// At a fixed chain voltage the chain's own wall J/TH is close to `V^2` and
/// the shared overhead is amortized by more hashrate, so the efficiency
/// valley sits at the lowest voltage the chain tolerates, run at the
/// highest clean frequency there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage1PhaseKind {
    /// Walk the voltage down from the starting point at constant frequency
    /// until the chain stops being clean (one frequency fallback allowed per
    /// voltage) or the floor is reached.
    Descent,
    /// At the lowest clean voltages, walk the frequency up in fine steps
    /// while the chain stays clean, the score does not regress beyond
    /// measurement noise, and the rig stays under its wall-power cap.
    Ascent,
    /// Re-measure the baseline and the best points (the winner at least
    /// `confirm_windows` times), try a lagging chain at higher voltage, then
    /// pick.
    Confirm,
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
    /// Frequency the current ascent lane started from.
    lane_base_mhz: u32,
    /// Previous point on the current ascent lane.
    lane_prev: Option<(u32, u32)>,
    /// Frequency steps taken on the current ascent lane.
    lane_steps: u32,
    /// Confirmation points still to re-measure.
    confirm_queue: Vec<(u32, u32)>,
    /// Whether the weak-chain higher-voltage lane has been queued.
    boost_tried: bool,
    /// Yield ratio clean points are judged against: the baseline's
    /// measured ratio plus one sigma, capped at 1.0 (1.0 until measured).
    reference_ratio: f64,
    /// Chosen Stage 1 point after the baseline guard.
    winner: Option<(u32, u32)>,
    done: bool,
    /// A board restart the tuner asked for, until its check window passed.
    restart: Option<TuneRestart>,
    /// Restarts used in this tune, not counting the one before the sweep
    /// (at most [`TUNE_RESTARTS_PER_BOARD`]).
    restarts: u32,
    /// Voltage a restarted board comes back at: its configured voltage,
    /// which may be under the tuner's floor.
    restart_mv: u32,
    /// Chips nearly silent at the baseline after the last restart. They
    /// cannot get worse, so they never reject a point.
    silent_at_baseline: [bool; EXPECTED_CHIPS_ON_CHAIN],
    /// The point being confirmed, and the checked steps left on the way to
    /// it (the last step is the point itself).
    confirm_target: Option<(u32, u32)>,
    route: Vec<(u32, u32)>,
    /// Moving to the chosen point after the confirmations: checked steps,
    /// no fresh windows.
    final_move: bool,
    /// Points that passed all their fresh confirmation windows.
    confirmed: Vec<(u32, u32)>,
}

/// Restarts the tuner may use on one board in one tune: the one before the
/// confirmations and one after each of up to two rejected points. A point is only tried
/// while a restart is left to recover the board if the point fails, so a
/// board never stays at a point that stopped its chips. The restart before
/// the sweep is not counted.
const TUNE_RESTARTS_PER_BOARD: u32 = 3;

/// While confirming, a chip giving under this share of its expected nonces
/// over a whole window counts as stopped and rejects the point. A marginal
/// chip at about half its expected nonces must not reject a point, and over
/// a 90 s tuning window a healthy chip almost never falls this low.
const TUNE_SILENT_CHIP_SHARE: f64 = 0.25;

/// Why the tuner restarts a board.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TuneRestartKind {
    /// Before the clock sweep, so chips that stopped at an earlier start
    /// take part in it. Every board at once.
    BeforeSweep,
    /// After the sweep, before the confirmation windows.
    BeforeConfirm,
    /// After a confirmation point was rejected.
    AfterReject,
}

/// A tuner board restart, one board at a time (except before the sweep).
#[derive(Debug, Clone)]
enum TuneRestart {
    /// Waiting for the board to hash (and for no other board restarting).
    Queued(TuneRestartKind),
    /// Switched off; waiting for it to hash again.
    Waiting(TuneRestartKind, RestartWait),
    /// Back: one check window at the baseline.
    Checking(TuneRestartKind, WindowPhase),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage2PhaseKind {
    /// Per-chip yield at a safe, slow point, to find clock-independent
    /// weak chips (dead cores) before any trimming.
    Probe,
    Trimming,
    Verify,
}

/// A lagging chip trimmed one step on trial. It keeps the lower clock only
/// if its normalized yield rises measurably; otherwise the trim is undone.
#[derive(Debug, Clone, Copy)]
struct TrialTrim {
    chip: u8,
    prev_freq_mhz: u32,
    /// Normalized yield (nonces per MHz-second) before the trim.
    prev_rate: f64,
    prev_nonces: u64,
}

#[derive(Debug, Clone)]
struct Stage2State {
    pass: usize,
    kind: Stage2PhaseKind,
    phase: WindowPhase,
    /// Ticket difficulty the accumulated counters were taken at.
    difficulty: u32,
    /// Per-chip counters accumulated since that chip last changed frequency.
    accum: [ChipStats; EXPECTED_CHIPS_ON_CHAIN],
    accum_secs: [f64; EXPECTED_CHIPS_ON_CHAIN],
    /// Share of a normal chip's yield each chip delivers at the probe point
    /// (below 1.0 only for a significant, clock-independent shortfall).
    capacity: [f64; EXPECTED_CHIPS_ON_CHAIN],
    down_steps: [u32; EXPECTED_CHIPS_ON_CHAIN],
    /// Chips nudged up and awaiting verification: `(chip_idx, previous_freq_mhz)`.
    pending_nudge_up: Vec<(u8, u32)>,
    /// Lagging chips trimmed on trial and awaiting their verdict.
    pending_trials: Vec<TrialTrim>,
    /// Chips whose trial trim did not help: never trimmed on lag again.
    no_trial: [bool; EXPECTED_CHIPS_ON_CHAIN],
    /// Chips that may not be nudged up again (a nudge was rolled back).
    ceiling_reached: [bool; EXPECTED_CHIPS_ON_CHAIN],
    nudge_blocked: bool,
    /// Chain TH/s measured during the final verification window.
    verified_ths: Option<f64>,
    converged: bool,
}

impl Stage2State {
    fn new(kind: Stage2PhaseKind, converged: bool) -> Self {
        Self {
            pass: 0,
            kind,
            phase: WindowPhase::ApplyPending,
            difficulty: 0,
            accum: [ChipStats::default(); EXPECTED_CHIPS_ON_CHAIN],
            accum_secs: [0.0; EXPECTED_CHIPS_ON_CHAIN],
            capacity: [1.0; EXPECTED_CHIPS_ON_CHAIN],
            down_steps: [0; EXPECTED_CHIPS_ON_CHAIN],
            pending_nudge_up: Vec::new(),
            pending_trials: Vec::new(),
            no_trial: [false; EXPECTED_CHIPS_ON_CHAIN],
            ceiling_reached: [converged; EXPECTED_CHIPS_ON_CHAIN],
            nudge_blocked: converged,
            verified_ths: None,
            converged,
        }
    }

    fn reset_accum(&mut self) {
        self.accum = [ChipStats::default(); EXPECTED_CHIPS_ON_CHAIN];
        self.accum_secs = [0.0; EXPECTED_CHIPS_ON_CHAIN];
    }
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
    /// Modeled DC watts and measured TH/s of the last accepted window, used
    /// as this chain's share when the other chains score the rig.
    latest: Option<(f64, f64)>,
    /// Tuning ticket difficulty already requested from this chain.
    requested_difficulty: Option<u32>,
    /// Walk to a saved profile after start-up (see
    /// [`Autotuner::resume_profile`]); `None` outside a saved-profile start.
    resume: Option<ResumeState>,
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
                lane_base_mhz: base_f,
                lane_prev: None,
                lane_steps: 0,
                confirm_queue: Vec::new(),
                boost_tried: false,
                reference_ratio: 1.0,
                winner: None,
                done: false,
                restart: None,
                restarts: 0,
                restart_mv: base_v,
                silent_at_baseline: [false; EXPECTED_CHIPS_ON_CHAIN],
                confirm_target: None,
                route: Vec::new(),
                final_move: false,
                confirmed: Vec::new(),
            },
            stage2: None,
            inactive_for: Duration::ZERO,
            latest: None,
            requested_difficulty: None,
            resume: None,
        }
    }

    fn locked(
        chip_count: usize,
        voltage_mv: u32,
        base_freq_mhz: u32,
        chip_freqs: [u32; EXPECTED_CHIPS_ON_CHAIN],
        trimmed_down: [bool; EXPECTED_CHIPS_ON_CHAIN],
    ) -> Self {
        let mut st = Self::new_stage1(chip_count, voltage_mv, base_freq_mhz, 1);
        st.chip_freqs = chip_freqs;
        st.trimmed_down = trimmed_down;
        st.stage1.kind = Stage1PhaseKind::Confirm;
        st.stage1.winner = Some((voltage_mv, base_freq_mhz));
        st.stage1.done = true;
        st.stage2 = Some(Stage2State::new(Stage2PhaseKind::Trimming, true));
        st
    }

    fn stage1_done(&self) -> bool {
        self.stage1.done
    }

    fn is_locked(&self) -> bool {
        self.resume.as_ref().is_none_or(ResumeState::settled)
            && self.stage1.done
            && self.stage2.as_ref().is_some_and(|s| s.converged)
    }

    fn stage_str(&self) -> &'static str {
        if self.resume.as_ref().is_some_and(|r| !r.settled()) {
            "resuming"
        } else if self.is_locked() {
            "locked"
        } else if self.stage2.is_some() {
            "stage2_chip_trim"
        } else {
            "stage1_chain_sweep"
        }
    }

    /// Nominal chain TH/s at the chain's current per-chip clocks.
    fn nominal_ths(&self) -> f64 {
        self.chip_count as f64 * NUM_CORES_ON_CHIP as f64 * self.mean_chip_freq() / 1e6
    }

    fn mean_chip_freq(&self) -> f64 {
        let count = self.chip_count.clamp(1, EXPECTED_CHIPS_ON_CHAIN);
        let sum: u64 = self.chip_freqs[..count].iter().map(|&f| u64::from(f)).sum();
        sum as f64 / count as f64
    }

    /// This chain's (DC watts, TH/s) share of the rig: its last accepted
    /// measurement, or the model at its current point before any.
    fn rig_share(&self) -> (f64, f64) {
        self.latest.unwrap_or_else(|| {
            let mean = self.mean_chip_freq();
            let ths = self.chip_count as f64 * NUM_CORES_ON_CHIP as f64 * mean / 1e6;
            (chain_dc_w(self.chip_count, self.voltage_mv, mean), ths)
        })
    }

    fn enter_stage2(&mut self, config: &AutotunerConfig) {
        self.inactive_for = Duration::ZERO;
        self.chip_freqs = [self.base_freq_mhz; EXPECTED_CHIPS_ON_CHAIN];
        self.trimmed_down = [false; EXPECTED_CHIPS_ON_CHAIN];
        let kind = if config.probe_window.is_zero() {
            Stage2PhaseKind::Trimming
        } else {
            Stage2PhaseKind::Probe
        };
        self.stage2 = Some(Stage2State::new(kind, false));
    }
}

fn find_result(results: &[PointStats], point: (u32, u32)) -> Option<&PointStats> {
    results.iter().find(|r| (r.voltage_mv, r.freq_mhz) == point)
}

#[derive(Debug, Clone, Copy)]
struct WindowSample {
    ths: f64,
    nonces: u64,
}

/// Records a window for `point`; `None` marks the point rejected.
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
    ctx: &RigContext,
    st: &ChainState,
    voltage_mv: u32,
    freq_mhz: u32,
) -> bool {
    let chains = st.chain_total.max(1) as f64;
    let dc = chain_dc_w(st.chip_count, voltage_mv, f64::from(freq_mhz)) * chains;
    s9_power::wall_watts(dc + ctx.shared_dc_w) <= config.max_rig_wall_w
}

/// Frequency of ascent step `k` above `base` (steps may be fractional MHz).
fn ascent_freq(config: &AutotunerConfig, base: u32, k: u32) -> u32 {
    base + (k * config.ascent_step_khz + 500) / 1000
}

/// Queue `point` as the next Stage 1 window.
fn schedule_stage1(st: &mut ChainState, point: (u32, u32)) {
    st.stage1.current = point;
    st.stage1.phase = WindowPhase::ApplyPending;
}

/// Ask a tuning chain for the low tuning ticket difficulty (once per run of
/// the chain; a chain that restarts is asked again).
fn request_tuning_difficulty(
    config: &AutotunerConfig,
    snap: &ChainSnapshot,
    st: &mut ChainState,
    actions: &mut Vec<TuneAction>,
) {
    let want = config.tuning_chip_difficulty;
    if snap.chip_difficulty != want && st.requested_difficulty != Some(want) {
        st.requested_difficulty = Some(want);
        actions.push(TuneAction::SetChipDifficulty {
            chain: snap.chain,
            difficulty: want,
        });
    }
}

/// Begin the frequency ascent on the two lowest clean voltages found.
fn begin_ascent(config: &AutotunerConfig, ctx: &RigContext, chain: u8, st: &mut ChainState) {
    let mut volts: Vec<u32> = st
        .stage1
        .results
        .iter()
        .filter(|r| is_clean(config, st, r))
        .map(|r| r.voltage_mv)
        .collect();
    volts.sort_unstable();
    volts.dedup();
    volts.truncate(2);
    st.stage1.kind = Stage1PhaseKind::Ascent;
    st.stage1.lanes = volts;
    if !start_next_lane(config, ctx, st) {
        begin_confirm(config, ctx, chain, st);
    }
}

/// Schedule the first step of the next ascent lane; false when none is left.
fn start_next_lane(config: &AutotunerConfig, ctx: &RigContext, st: &mut ChainState) -> bool {
    while !st.stage1.lanes.is_empty() {
        let v = st.stage1.lanes.remove(0);
        let Some(f_best) = st
            .stage1
            .results
            .iter()
            .filter(|r| r.voltage_mv == v && is_clean(config, st, r))
            .map(|r| r.freq_mhz)
            .max()
        else {
            continue;
        };
        let next_f = ascent_freq(config, f_best, 1);
        if config.max_ascent_steps > 0
            && next_f > f_best
            && next_f <= config.max_freq_mhz
            && within_power_cap(config, ctx, st, v, next_f)
            && find_result(&st.stage1.results, (v, next_f)).is_none()
        {
            st.stage1.lane_base_mhz = f_best;
            st.stage1.lane_prev = Some((v, f_best));
            st.stage1.lane_steps = 1;
            schedule_stage1(st, (v, next_f));
            return true;
        }
    }
    false
}

/// The clean point with the best rig score.
fn best_clean(config: &AutotunerConfig, ctx: &RigContext, st: &ChainState) -> Option<PointStats> {
    let mut best: Option<PointStats> = None;
    for r in st.stage1.results.iter().filter(|r| is_clean(config, st, r)) {
        let better = best.is_none_or(|b| {
            point_score(config, ctx, st.chip_count, r) > point_score(config, ctx, st.chip_count, &b)
        });
        if better {
            best = Some(*r);
        }
    }
    best
}

/// After the sweep: queue the baseline and the two best other clean points
/// for fresh windows, highest voltage first, and restart the board before
/// the first one. The sweep's windows are forgotten (only its rejected
/// points are kept, so they are not tried again): a point is adopted only
/// on windows measured after the restart.
fn begin_confirm(config: &AutotunerConfig, ctx: &RigContext, chain: u8, st: &mut ChainState) {
    let baseline = (st.stage1.baseline_voltage_mv, st.stage1.baseline_freq_mhz);
    let mut ranked: Vec<PointStats> = st
        .stage1
        .results
        .iter()
        .copied()
        .filter(|r| is_clean(config, st, r) && (r.voltage_mv, r.freq_mhz) != baseline)
        .collect();
    ranked.sort_by(|a, b| {
        let sa = point_score(config, ctx, st.chip_count, a);
        let sb = point_score(config, ctx, st.chip_count, b);
        sb.partial_cmp(&sa).unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut candidates: Vec<(u32, u32)> = ranked
        .iter()
        .take(2)
        .map(|r| (r.voltage_mv, r.freq_mhz))
        .collect();
    // Highest voltage first: the lowest point is the likeliest to stop
    // chips, and each point is reached from the baseline anyway.
    candidates.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let mut queue = vec![baseline];
    queue.extend(candidates);
    st.stage1
        .results
        .retain(|r| r.rejected && !queue.contains(&(r.voltage_mv, r.freq_mhz)));
    info!(
        chain,
        points = ?queue,
        "Stage 1 sweep done; restarting J{chain} before confirming its best points."
    );
    st.stage1.kind = Stage1PhaseKind::Confirm;
    st.stage1.confirm_queue = queue;
    st.stage1.restart = Some(TuneRestart::Queued(TuneRestartKind::BeforeConfirm));
}

/// Starts confirming the next queued point. A point other than the baseline
/// is only tried while a restart is left (see [`TUNE_RESTARTS_PER_BOARD`]).
/// After the queue, a lagging chain gets its higher-voltage lane once; then
/// the board moves to the chosen point in checked steps and Stage 1 ends.
fn next_confirm_target(
    config: &AutotunerConfig,
    ctx: &RigContext,
    chain: u8,
    st: &mut ChainState,
    actions: &mut Vec<TuneAction>,
) {
    let baseline = (st.stage1.baseline_voltage_mv, st.stage1.baseline_freq_mhz);
    st.stage1.confirm_target = None;
    st.stage1.final_move = false;
    loop {
        if let Some(&next) = st.stage1.confirm_queue.first() {
            if next != baseline && st.stage1.restarts >= TUNE_RESTARTS_PER_BOARD {
                info!(
                    chain,
                    skipped = ?st.stage1.confirm_queue,
                    "No tuner restart left for J{chain}; not confirming its remaining points."
                );
                st.stage1.confirm_queue.clear();
                st.stage1.boost_tried = true;
                continue;
            }
            st.stage1.confirm_queue.remove(0);
            start_route(config, st, next, false);
            return;
        }
        if st.stage1.boost_tried {
            break;
        }
        st.stage1.boost_tried = true;
        let Some(best) = best_clean(config, ctx, st).filter(PointStats::lagging) else {
            break;
        };
        let boosts: Vec<(u32, u32)> = (config.boost_min_voltage_mv..=config.boost_max_voltage_mv)
            .step_by(BOOST_STEP_MV as usize)
            .filter(|&v| {
                v > best.voltage_mv
                    && v <= config.max_voltage_mv
                    && within_power_cap(config, ctx, st, v, best.freq_mhz)
                    && find_result(&st.stage1.results, (v, best.freq_mhz)).is_none()
            })
            .map(|v| (v, best.freq_mhz))
            .collect();
        // Highest voltage first, as in the main queue.
        let boosts: Vec<(u32, u32)> = boosts.into_iter().rev().collect();
        if !boosts.is_empty() {
            info!(
                chain,
                ratio = %format!("{:.3}", best.ratio()),
                voltage_mv = best.voltage_mv,
                freq_mhz = best.freq_mhz,
                "Chain lags nominal hashrate; trying higher voltages for rig J/TH."
            );
        }
        st.stage1.confirm_queue = boosts;
    }
    let point = choose_stage1(config, ctx, st).map_or(baseline, |p| (p.voltage_mv, p.freq_mhz));
    let there = (st.voltage_mv, st.base_freq_mhz) == point
        && st.chip_freqs[..st.chip_count.min(EXPECTED_CHIPS_ON_CHAIN)]
            .iter()
            .all(|&f| f == point.1);
    if there {
        finish_stage1(config, ctx, chain, st, actions);
    } else {
        start_route(config, st, point, true);
    }
}

/// Schedules the checked steps from the board's current settings to
/// `target`: back to the baseline first if it is elsewhere, then the clock
/// at the baseline voltage, then the voltage down one step at a time (for a
/// higher-voltage point, the voltage up first, then the clock).
fn start_route(
    config: &AutotunerConfig,
    st: &mut ChainState,
    target: (u32, u32),
    final_move: bool,
) {
    let (bv, bf) = (st.stage1.baseline_voltage_mv, st.stage1.baseline_freq_mhz);
    let (tv, tf) = target;
    let count = st.chip_count.min(EXPECTED_CHIPS_ON_CHAIN);
    let mut route = Vec::new();
    if (st.voltage_mv, st.base_freq_mhz) != (bv, bf)
        || st.chip_freqs[..count].iter().any(|&f| f != bf)
    {
        route.push((bv, bf));
    }
    if tv > bv {
        route.push((tv, bf));
    } else {
        route.push((bv, tf));
        let mut v = bv;
        while v > tv {
            v = v.saturating_sub(config.voltage_step_mv).max(tv);
            route.push((v, tf));
        }
    }
    route.push(target);
    route.dedup();
    // No window for a step the board is already at (the point itself is
    // always measured).
    let at = (st.voltage_mv, st.base_freq_mhz);
    let uniform = st.chip_freqs[..count].iter().all(|&f| f == at.1);
    while route.len() > 1 && uniform && route[0] == at {
        route.remove(0);
    }
    st.stage1.confirm_target = Some(target);
    st.stage1.final_move = final_move;
    let first = route.remove(0);
    st.stage1.route = route;
    schedule_stage1(st, first);
}

/// A confirmation window (or a step on the way) finished; `why` says why
/// it failed. A failed point is rejected and the board restarted before
/// the next one (with no restart left, it goes back to its baseline).
fn confirm_window_done(
    config: &AutotunerConfig,
    ctx: &RigContext,
    chain: u8,
    st: &mut ChainState,
    sample: WindowSample,
    why: Option<String>,
    actions: &mut Vec<TuneAction>,
) {
    let Some(target) = st.stage1.confirm_target else {
        next_confirm_target(config, ctx, chain, st, actions);
        return;
    };
    let nominal = nominal_chain_ths(st.chip_count, target.1);
    if let Some(why) = why {
        let at = st.stage1.current;
        warn!(
            chain,
            voltage_mv = target.0,
            freq_mhz = target.1,
            at_voltage_mv = at.0,
            at_freq_mhz = at.1,
            reason = %why,
            "Stage 1 confirmation point rejected."
        );
        record_window(&mut st.stage1.results, target, nominal, None);
        st.stage1.confirmed.retain(|&p| p != target);
        // Try the same clock one voltage step up instead, unless that is a
        // point already known (or above the baseline voltage).
        let baseline = (st.stage1.baseline_voltage_mv, st.stage1.baseline_freq_mhz);
        let up = (target.0 + config.voltage_step_mv, target.1);
        let known = up == baseline
            || st.stage1.confirm_queue.contains(&up)
            || find_result(&st.stage1.results, up).is_some();
        if !st.stage1.final_move
            && target != baseline
            && up.0 <= baseline.0
            && !known
            && within_power_cap(config, ctx, st, up.0, up.1)
        {
            st.stage1.confirm_queue.push(up);
            st.stage1
                .confirm_queue
                .sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        }
        st.stage1.confirm_target = None;
        st.stage1.route.clear();
        st.stage1.final_move = false;
        if st.stage1.restarts < TUNE_RESTARTS_PER_BOARD {
            st.stage1.restart = Some(TuneRestart::Queued(TuneRestartKind::AfterReject));
        } else {
            warn!(
                chain,
                "No tuner restart left for J{chain}; keeping its baseline."
            );
            return_to_baseline(chain, st, actions);
        }
        return;
    }
    if !st.stage1.route.is_empty() {
        let next = st.stage1.route.remove(0);
        schedule_stage1(st, next);
        return;
    }
    if st.stage1.final_move {
        finish_stage1(config, ctx, chain, st, actions);
        return;
    }
    record_window(&mut st.stage1.results, target, nominal, Some(sample));
    let baseline = (st.stage1.baseline_voltage_mv, st.stage1.baseline_freq_mhz);
    let point = find_result(&st.stage1.results, target).copied();
    if target == baseline
        && let Some(b) = point.filter(PointStats::usable)
    {
        st.stage1.reference_ratio = (b.ratio() + b.noise()).min(1.0);
    }
    st.latest = Some((
        chain_dc_w(st.chip_count, target.0, f64::from(target.1)),
        sample.ths,
    ));
    if point.map_or(0, |p| p.windows) < config.confirm_windows {
        schedule_stage1(st, target);
        return;
    }
    st.stage1.confirmed.push(target);
    next_confirm_target(config, ctx, chain, st, actions);
}

/// A Stage 1 window was abandoned early (`why`): reject the point, or the
/// confirmation point being reached.
fn stage1_point_failed(
    config: &AutotunerConfig,
    ctx: &RigContext,
    chain: u8,
    st: &mut ChainState,
    why: String,
    actions: &mut Vec<TuneAction>,
) {
    if st.stage1.kind == Stage1PhaseKind::Confirm {
        let none = WindowSample {
            ths: 0.0,
            nonces: 0,
        };
        confirm_window_done(config, ctx, chain, st, none, Some(why), actions);
        return;
    }
    let point = st.stage1.current;
    let nominal = nominal_chain_ths(st.chip_count, point.1);
    record_window(&mut st.stage1.results, point, nominal, None);
    advance_stage1(config, ctx, chain, st, actions);
}

/// Chips under [`TUNE_SILENT_CHIP_SHARE`] of their expected nonces in a
/// window (`share` from [`chip_shares`]), leaving out chips already nearly
/// silent at the baseline after the restart.
fn stopped_chips(
    st: &ChainState,
    share: &[f64; EXPECTED_CHIPS_ON_CHAIN],
    difficulty: u32,
    secs: f64,
) -> Vec<usize> {
    let count = st.chip_count.min(EXPECTED_CHIPS_ON_CHAIN);
    (0..count)
        .filter(|&i| {
            expected_chip_nonces(st.chip_freqs[i], difficulty, secs) >= MIN_EXPECTED_CHIP_NONCES
                && share[i] < TUNE_SILENT_CHIP_SHARE
                && !st.stage1.silent_at_baseline[i]
        })
        .collect()
}

/// Advances a tuner board restart: send it once the board hashes (and, after
/// the sweep began, once no other board is restarting), wait for the board
/// to come back, then check one window at the baseline. A board that does
/// not come back, or is not clean, keeps its baseline. Chips still nearly
/// silent are logged and do not count against later points.
fn step_tune_restart(
    config: &AutotunerConfig,
    ctx: &RigContext,
    snap: &ChainSnapshot,
    st: &mut ChainState,
    elapsed: Duration,
    restart_free: &mut bool,
    actions: &mut Vec<TuneAction>,
) {
    let chain = snap.chain;
    let hashing = snap.running && snap.hashing;
    let Some(restart) = st.stage1.restart.take() else {
        return;
    };
    st.stage1.restart = match restart {
        TuneRestart::Queued(kind) => {
            let together = kind == TuneRestartKind::BeforeSweep;
            if !hashing || !(together || *restart_free) {
                Some(TuneRestart::Queued(kind))
            } else {
                if !together {
                    st.stage1.restarts += 1;
                    *restart_free = false;
                }
                info!(
                    chain,
                    reason = ?kind,
                    restart = st.stage1.restarts,
                    off_secs = RESTART_OFF.as_secs(),
                    "Tuner restarting hashboard J{chain}."
                );
                send_restart(chain, st, st.stage1.baseline_freq_mhz, actions);
                Some(TuneRestart::Waiting(kind, RestartWait::default()))
            }
        }
        TuneRestart::Waiting(kind, mut wait) => match wait.advance(config, hashing, elapsed) {
            RestartProgress::Waiting => Some(TuneRestart::Waiting(kind, wait)),
            RestartProgress::Back => {
                st.inactive_for = Duration::ZERO;
                // A tuner floor above the configured voltage: the baseline.
                let bv = st.stage1.baseline_voltage_mv;
                if st.voltage_mv != bv {
                    actions.push(TuneAction::SetChainVoltage {
                        chain,
                        voltage_mv: bv,
                    });
                    st.voltage_mv = bv;
                }
                Some(TuneRestart::Checking(kind, WindowPhase::ApplyPending))
            }
            RestartProgress::Failed => {
                warn!(
                    chain,
                    "Hashboard J{chain} did not come back from the tuner's restart; keeping its baseline."
                );
                return_to_baseline(chain, st, actions);
                None
            }
        },
        TuneRestart::Checking(kind, mut phase) => {
            if !hashing {
                if inactive_too_long(snap, st, elapsed) {
                    lock_chain_at_baseline(chain, st, "stage1", actions);
                    return;
                }
                st.stage1.restart = Some(TuneRestart::Checking(kind, WindowPhase::ApplyPending));
                return;
            }
            st.inactive_for = Duration::ZERO;
            request_tuning_difficulty(config, snap, st, actions);
            let freqs = st.chip_freqs;
            let Some(w) = measure_window(
                config,
                snap,
                &freqs,
                &mut phase,
                elapsed,
                RESUME_STEP_WINDOW,
            ) else {
                st.stage1.restart = Some(TuneRestart::Checking(kind, phase));
                return;
            };
            if let Some(why) = baseline_shortfall(config, st, &w) {
                warn!(chain, reason = %why, "Hashboard J{chain} is not clean after the tuner's restart; keeping its baseline.");
                return_to_baseline(chain, st, actions);
                return;
            }
            let count = st.chip_count.min(EXPECTED_CHIPS_ON_CHAIN);
            let silent: Vec<usize> = (0..count)
                .filter(|&i| w.weak[i] && w.share[i] < TUNE_SILENT_CHIP_SHARE)
                .collect();
            st.stage1.silent_at_baseline = [false; EXPECTED_CHIPS_ON_CHAIN];
            for &i in &silent {
                st.stage1.silent_at_baseline[i] = true;
            }
            if silent.is_empty() {
                info!(
                    chain,
                    "J{chain} is back from the tuner's restart with every chip hashing."
                );
            } else {
                let list = silent
                    .iter()
                    .map(|&i| format!("{i} ({:.0} %)", w.share[i] * 100.0))
                    .collect::<Vec<_>>()
                    .join(", ");
                warn!(
                    chain,
                    chips = %list,
                    "J{chain} is back from the tuner's restart; chips still nearly silent: {list}."
                );
            }
            match kind {
                TuneRestartKind::BeforeSweep => {
                    let first = st.stage1.current;
                    schedule_stage1(st, first);
                }
                _ => next_confirm_target(config, ctx, chain, st, actions),
            }
            None
        }
    };
}

/// Decide the next Stage 1 window after the current one finished.
fn advance_stage1(
    config: &AutotunerConfig,
    ctx: &RigContext,
    chain: u8,
    st: &mut ChainState,
    actions: &mut Vec<TuneAction>,
) {
    let (v, f) = st.stage1.current;
    let point = find_result(&st.stage1.results, (v, f)).copied();
    let clean = point.is_some_and(|p| is_clean(config, st, &p));
    match st.stage1.kind {
        Stage1PhaseKind::Descent => {
            if clean {
                let next_v = v
                    .saturating_sub(config.voltage_step_mv)
                    .max(config.min_voltage_mv);
                if next_v < v
                    && within_power_cap(config, ctx, st, next_v, f)
                    && find_result(&st.stage1.results, (next_v, f)).is_none()
                {
                    schedule_stage1(st, (next_v, f));
                    return;
                }
            } else {
                // A lower voltage often needs a lower clock; give each
                // voltage below the starting point one fallback, two
                // frequency steps down.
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
            begin_ascent(config, ctx, chain, st);
        }
        Stage1PhaseKind::Ascent => {
            let prev = st
                .stage1
                .lane_prev
                .and_then(|p| find_result(&st.stage1.results, p).copied());
            // Keep climbing unless the score regressed by more than the
            // combined counting noise of the two points.
            let improving = clean
                && point.zip(prev).is_none_or(|(p, q)| {
                    let noise = (p.noise().powi(2) + q.noise().powi(2)).sqrt();
                    let sp = point_score(config, ctx, st.chip_count, &p);
                    let sq = point_score(config, ctx, st.chip_count, &q);
                    sp >= sq - sq.abs() * noise
                });
            let next_f = ascent_freq(config, st.stage1.lane_base_mhz, st.stage1.lane_steps + 1);
            if improving
                && st.stage1.lane_steps < config.max_ascent_steps
                && next_f <= config.max_freq_mhz
                && within_power_cap(config, ctx, st, v, next_f)
                && find_result(&st.stage1.results, (v, next_f)).is_none()
            {
                st.stage1.lane_prev = Some((v, f));
                st.stage1.lane_steps += 1;
                schedule_stage1(st, (v, next_f));
                return;
            }
            if !start_next_lane(config, ctx, st) {
                begin_confirm(config, ctx, chain, st);
            }
        }
        // Confirmation windows end in [`confirm_window_done`].
        Stage1PhaseKind::Confirm => next_confirm_target(config, ctx, chain, st, actions),
    }
}

/// The Stage 1 winner: the best clean point when it beats the baseline by
/// the margin and on score, else the baseline; `None` when neither is usable.
fn choose_stage1(
    config: &AutotunerConfig,
    ctx: &RigContext,
    st: &ChainState,
) -> Option<PointStats> {
    let baseline_pt = (st.stage1.baseline_voltage_mv, st.stage1.baseline_freq_mhz);
    let baseline = find_result(&st.stage1.results, baseline_pt)
        .copied()
        .filter(PointStats::usable);
    let count = st.chip_count;
    match (baseline, best_clean(config, ctx, st)) {
        (Some(base), Some(b)) => {
            let base_j = point_j_per_th(ctx, count, &base);
            let b_j = point_j_per_th(ctx, count, &b);
            let beats_margin = b_j < base_j * (1.0 - config.baseline_margin);
            let score_better =
                point_score(config, ctx, count, &b) > point_score(config, ctx, count, &base);
            Some(if beats_margin && score_better {
                b
            } else {
                base
            })
        }
        (base, best) => base.or(best),
    }
}

/// Picks the Stage 1 winner with the baseline guard and applies it.
fn finish_stage1(
    config: &AutotunerConfig,
    ctx: &RigContext,
    chain: u8,
    st: &mut ChainState,
    actions: &mut Vec<TuneAction>,
) {
    let baseline_pt = (st.stage1.baseline_voltage_mv, st.stage1.baseline_freq_mhz);
    let baseline = find_result(&st.stage1.results, baseline_pt)
        .copied()
        .filter(PointStats::usable);
    let count = st.chip_count;

    let chosen = match choose_stage1(config, ctx, st) {
        Some(p) => p,
        None => {
            warn!(
                chain,
                voltage_mv = baseline_pt.0,
                freq_mhz = baseline_pt.1,
                "Stage 1 found no clean candidate; keeping the starting operating point."
            );
            PointStats {
                voltage_mv: baseline_pt.0,
                freq_mhz: baseline_pt.1,
                ths_sum: 0.0,
                windows: 0,
                nonces: 0,
                nominal_ths: nominal_chain_ths(count, baseline_pt.1),
                rejected: true,
            }
        }
    };

    let point = (chosen.voltage_mv, chosen.freq_mhz);
    st.voltage_mv = point.0;
    st.base_freq_mhz = point.1;
    st.chip_freqs = [point.1; EXPECTED_CHIPS_ON_CHAIN];
    st.stage1.winner = Some(point);
    st.stage1.done = true;
    if chosen.usable() {
        st.latest = Some((
            chain_dc_w(count, point.0, f64::from(point.1)),
            chosen.avg_ths(),
        ));
    }
    actions.push(TuneAction::SetChainVoltage {
        chain,
        voltage_mv: point.0,
    });
    actions.push(TuneAction::SetChainFreq {
        chain,
        freq_mhz: point.1,
    });
    let chosen_j = chosen.usable().then(|| point_j_per_th(ctx, count, &chosen));
    let base_j = baseline.map(|b| point_j_per_th(ctx, count, &b));
    info!(
        chain,
        voltage_mv = point.0,
        base_freq_mhz = point.1,
        windows = chosen.windows,
        ratio = %format!("{:.3}", chosen.ratio()),
        rig_j_per_th = %format!("{:.2}", chosen_j.unwrap_or(f64::NAN)),
        baseline_voltage_mv = baseline_pt.0,
        baseline_freq_mhz = baseline_pt.1,
        baseline_rig_j_per_th = %format!("{:.2}", base_j.unwrap_or(f64::NAN)),
        points_measured = st.stage1.results.len(),
        "Stage 1 locked chain base operating point."
    );
}

/// How long a chain may stay stopped or not hashing before the autotuner
/// gives up on it and locks it at its baseline operating point.
const CHAIN_INACTIVE_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Tracks how long `snap`'s chain has been stopped or not hashing. Returns
/// true once it has been inactive for [`CHAIN_INACTIVE_TIMEOUT`].
fn inactive_too_long(snap: &ChainSnapshot, st: &mut ChainState, elapsed: Duration) -> bool {
    if snap.running && snap.hashing {
        st.inactive_for = Duration::ZERO;
        return false;
    }
    // A chain that comes back has restarted at its normal difficulty.
    st.requested_difficulty = None;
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
    return_to_baseline(chain, st, actions);
}

/// Put `chain` back on its baseline voltage and clock (no per-chip
/// overrides) and mark every stage finished, including a saved-profile walk.
fn return_to_baseline(chain: u8, st: &mut ChainState, actions: &mut Vec<TuneAction>) {
    let voltage_mv = st.stage1.baseline_voltage_mv;
    let freq_mhz = st.stage1.baseline_freq_mhz;
    if st.voltage_mv != voltage_mv {
        actions.push(TuneAction::SetChainVoltage { chain, voltage_mv });
    }
    actions.push(TuneAction::SetChainFreq { chain, freq_mhz });
    st.voltage_mv = voltage_mv;
    st.base_freq_mhz = freq_mhz;
    st.chip_freqs = [freq_mhz; EXPECTED_CHIPS_ON_CHAIN];
    st.trimmed_down = [false; EXPECTED_CHIPS_ON_CHAIN];
    st.latest = None;
    st.stage1.winner.get_or_insert((voltage_mv, freq_mhz));
    st.stage1.done = true;
    if let Some(s2) = st.stage2.as_mut() {
        s2.converged = true;
    }
    if let Some(r) = st.resume.as_mut() {
        if !r.done() {
            // Only reached here while walking when the chain stopped reporting.
            r.outcome = ResumeOutcome::Baseline;
            r.reason = "the chain stopped hashing".to_string();
            r.since_unix = unix_now();
        }
        r.step = ResumeStep::Done;
    }
}

/// How a saved-profile start stands, for the status and the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeOutcome {
    /// Still walking to the saved settings.
    Walking,
    /// The hashboard is being restarted.
    Restarting,
    /// Running the saved settings.
    Held,
    /// Running a fallback voltage between the saved and the configured one
    /// (8.00 V) after the saved one didn't hold.
    Fallback,
    /// Back on the configured voltage and clocks: the tuned settings didn't
    /// hold.
    Baseline,
    /// Still below the expected speed after the last restart; left at its
    /// best working state at the configured voltage.
    BelowExpected,
}

impl ResumeOutcome {
    /// Name used in the status API.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Walking => "walking",
            Self::Restarting => "restarting",
            Self::Held => "held",
            Self::Fallback => "fallback",
            Self::Baseline => "baseline",
            Self::BelowExpected => "below_expected",
        }
    }
}

// Hashboard restart settings, kept together so they are easy to change once
// more is known. They are precautions, not a proven cure. On the test
// miner, a restart with the supply off for 6 to 16 s left one stuck board
// slow, while about 62 s off at the wall brought all three back to full
// rate (one try of each). Turning one board's supply off in software has
// not been shown to equal a wall power cut.
/// Supply-off time of every restart. The first restart of each kind (see
/// [`RestartCause`]) brings the board back at its configured voltage and
/// clocks (after the hash loop's start ramp), the second at a low clock.
const RESTART_OFF: Duration = Duration::from_secs(60);
/// Restarts per run for a board not clean at its configured settings.
const BASELINE_RESTARTS: u8 = 2;
/// Restarts per run for saved settings that didn't hold. With
/// [`BASELINE_RESTARTS`], a board restarts at most four times in a run,
/// however long it runs.
const WALK_RESTARTS: u8 = 2;
/// Clock the slow (second) restart of each kind starts at, never above the
/// configured clock: the bottom of the start ramp.
const SLOW_RESTART_START_MHZ: u32 = super::thread::RAMP_START_MHZ;
/// Clock step back up to the configured clock after a slow restart, each
/// step checked before the next (a stronger retry than the start ramp).
const SLOW_RESTART_STEP_MHZ: u32 = super::thread::RAMP_STEP_MHZ;
/// A restarted board that is not hashing again within this long after its
/// supply comes back on is given up on (the restart failed). The full
/// bring-up takes about 10 s and the start ramp about 30 s; the rest is
/// margin.
const RESTART_BRINGUP_TIMEOUT: Duration = Duration::from_secs(120);
/// What to do when a board is still slow after the last restart.
const WALL_POWER_ADVICE: &str =
    "Turn the miner off at the wall for about a minute, then turn it back on.";
/// Fallback voltage tried after the saved one didn't hold, when it lies
/// between the saved and the configured voltage.
const FALLBACK_VOLTAGE_MV: u32 = 8_000;
/// After the walk, the running check measures over this window and needs
/// this share of the expected hashrate (beyond three sigma).
const WATCH_WINDOW: Duration = Duration::from_secs(300);
const WATCH_MIN_YIELD: f64 = 0.90;

/// A saved profile being reached from the baseline after start-up, and
/// watched once reached.
#[derive(Debug, Clone)]
struct ResumeState {
    /// Saved chain voltage.
    voltage_mv: u32,
    /// Saved base clock and per-chip clocks, applied at the baseline voltage.
    base_freq_mhz: u32,
    chip_freqs: [u32; EXPECTED_CHIPS_ON_CHAIN],
    trimmed_down: [bool; EXPECTED_CHIPS_ON_CHAIN],
    step: ResumeStep,
    /// Voltages to walk to: the saved one, then the fallback (when it lies
    /// between the saved and the configured voltage).
    targets: Vec<u32>,
    /// Index of the current walk target; past the end means no more walks.
    /// The saved voltage is tried at the start and again after the first
    /// walk restart; after the second walk restart the walk goes to the
    /// fallback. Baseline restarts never change it.
    target_idx: usize,
    /// Restarts used so far because the board was not clean at its
    /// configured settings (at most [`BASELINE_RESTARTS`]).
    baseline_restarts: u8,
    /// Restarts used so far because the saved settings (or the fallback)
    /// didn't hold, on the walk or while watching (at most
    /// [`WALK_RESTARTS`]).
    walk_restarts: u8,
    /// Why the saved settings didn't hold (empty until they fail once):
    /// the reason a Fallback or Baseline outcome reports.
    walk_reason: String,
    /// Baseline measured/nominal yield (plus one sigma, at most 1.0): what
    /// this chain can do, used to set the expected hashrate.
    reference_ratio: f64,
    /// Last voltage whose window passed.
    last_good_mv: u32,
    /// Chips already weak at the baseline; only new ones count as dropouts.
    weak_at_baseline: [bool; EXPECTED_CHIPS_ON_CHAIN],
    /// Chips that dropped out in the previous watch window (see
    /// [`ResumeStep::Watch`]); cleared when hashing stops or on a restart.
    watch_dropped: [bool; EXPECTED_CHIPS_ON_CHAIN],
    outcome: ResumeOutcome,
    /// Why the walk is not on the saved settings (empty when held).
    reason: String,
    /// Unix seconds of the last outcome change.
    since_unix: Option<u64>,
}

impl ResumeState {
    /// Finished for good: nothing more to do.
    fn done(&self) -> bool {
        matches!(self.step, ResumeStep::Done)
    }

    /// Not changing settings: finished, or running and watched.
    fn settled(&self) -> bool {
        matches!(self.step, ResumeStep::Done | ResumeStep::Watch(_))
    }

    fn set_outcome(&mut self, outcome: ResumeOutcome, reason: String) {
        self.outcome = outcome;
        self.reason = reason;
        self.since_unix = unix_now();
    }
}

/// Steps of a saved-profile start. Every step but `Restarting` and
/// `Done` holds a settle-then-measure window.
#[derive(Debug, Clone)]
enum ResumeStep {
    /// At the baseline: confirm the chain hashes cleanly before any change.
    Baseline(WindowPhase),
    /// Saved clocks at the baseline voltage.
    Clocks(WindowPhase),
    /// One voltage step lower, with the saved clocks.
    StepVoltage(WindowPhase),
    /// At the walk target and normal difficulty: measure against expected.
    Verify(WindowPhase),
    /// Running the walk target: windows until a sustained shortfall. The
    /// below-target burst and the hashrate act on one window; dropped chips
    /// only when at least [`DROPPED_CHIPS_FOR_RESTART`] of the same chips
    /// are weak in two windows in a row (a 24 h run has about 280 windows
    /// per board, so a few marginal chips can line up once by chance).
    Watch(WindowPhase),
    /// Waiting for a restarted board to hash again (after its start ramp).
    /// `slow` marks a second restart, which comes back at a low clock and
    /// steps up with a checked window per step.
    Restarting {
        slow: bool,
        wait: RestartWait,
    },
    /// After a slow restart: one checked clock step at the baseline voltage.
    Ramp(WindowPhase),
    Done,
}

/// Below this share of the expected hashrate a step or the final check
/// fails. Bad starts measured 0.30-0.35 of nominal; good runs 0.97-1.0.
const RESUME_MIN_YIELD: f64 = 0.85;
/// A chip giving under this share of its expected nonces in a window counts
/// as weak (silent or far below expected).
const WEAK_CHIP_SHARE: f64 = 0.4;
/// A board is restarted for dropped chips only when at least this many
/// chips that were fine at the baseline are weak in the same window, about
/// 5 % of a 63-chip board. One or two weak chips cost only a few percent
/// of the board's hashrate, and a marginal chip (one at about 55 % of
/// normal gives about 25 nonces against a limit of 18 in a 60 s window)
/// trips the per-chip check in roughly 8 % of windows by counting noise
/// alone, which would restart a board on nearly half of all starts. Chips
/// that really lost their settings are caught by the below-target burst
/// and the hashrate checks, which are unchanged.
const DROPPED_CHIPS_FOR_RESTART: usize = 3;
/// Chips are judged only when a window expects at least this many nonces
/// from them, so counting noise cannot mark a healthy chip weak.
const MIN_EXPECTED_CHIP_NONCES: f64 = 20.0;
/// Measure window after the baseline, the clock change and each voltage
/// step. At the tuning difficulty (16) a 450 MHz chip is expected to give
/// about 45 nonces in 60 s, so a healthy chip under 40 % of that is a
/// beyond-3-sigma event.
const RESUME_STEP_WINDOW: Duration = Duration::from_secs(60);

/// Relative one-sigma Poisson noise of a window with `nonces` valid nonces.
fn nonce_noise(nonces: u64) -> f64 {
    if nonces == 0 {
        1.0
    } else {
        1.0 / (nonces as f64).sqrt()
    }
}

/// One voltage step from `from` toward `to`, never past it.
fn step_toward(from: u32, to: u32, step: u32) -> u32 {
    let step = step.max(1);
    if from > to {
        from.saturating_sub(step).max(to)
    } else {
        from.saturating_add(step).min(to)
    }
}

/// Current time in Unix seconds, if the clock is set.
fn unix_now() -> Option<u64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
}

/// A finished resume window.
struct ResumeSample {
    ths: f64,
    nonces: u64,
    /// Chips under [`WEAK_CHIP_SHARE`] of their expected nonces.
    weak: [bool; EXPECTED_CHIPS_ON_CHAIN],
    /// Each chip's share of its expected nonces (0.0 for chips not judged).
    share: [f64; EXPECTED_CHIPS_ON_CHAIN],
    /// Nonces below the chip ticket target in the window, on all chips.
    /// They are never in `ths` or `nonces` (the hash thread counts them
    /// apart from valid nonces).
    below_target: u64,
    secs: f64,
}

/// A chain with more nonces below the chip ticket target than this per
/// minute has chips that lost their settings (likely their ticket mask, and
/// probably their clock with it). Healthy runs logged 0 in their first
/// minutes and at most 12 per board in 9 hours; slow starts logged 166 to
/// 1,544 in their first 30 s. One stray nonce never trips it.
const BELOW_TARGET_BURST_PER_MIN: f64 = 50.0;

/// The below-target burst of a window, if it has one, as a reason.
fn below_target_burst(w: &ResumeSample) -> Option<String> {
    burst_reason(w.below_target, w.secs)
}

/// `below_target` nonces in `secs` as a burst reason, if they are one.
fn burst_reason(below_target: u64, secs: f64) -> Option<String> {
    let per_min = below_target as f64 * 60.0 / secs.max(1e-6);
    (per_min > BELOW_TARGET_BURST_PER_MIN).then(|| {
        format!(
            "{below_target} nonces below the chip ticket target in {secs:.0} s (chips likely lost their settings)"
        )
    })
}

/// Each chip's share of its expected nonces between `base` and `now` at
/// its clock in `chip_freqs`, whether it is weak (judged only when it
/// expects at least [`MIN_EXPECTED_CHIP_NONCES`]), and the nonces below the
/// chip ticket target on all chips.
fn chip_shares(
    now: &[ChipStats; EXPECTED_CHIPS_ON_CHAIN],
    base: &[ChipStats; EXPECTED_CHIPS_ON_CHAIN],
    chip_freqs: &[u32; EXPECTED_CHIPS_ON_CHAIN],
    count: usize,
    difficulty: u32,
    secs: f64,
) -> (
    [bool; EXPECTED_CHIPS_ON_CHAIN],
    [f64; EXPECTED_CHIPS_ON_CHAIN],
    u64,
) {
    let mut weak = [false; EXPECTED_CHIPS_ON_CHAIN];
    let mut share = [0.0; EXPECTED_CHIPS_ON_CHAIN];
    let mut below_target = 0;
    for i in 0..count {
        below_target += now[i].below_target.saturating_sub(base[i].below_target);
        let expected = expected_chip_nonces(chip_freqs[i], difficulty, secs);
        let got = now[i].valid_nonces.saturating_sub(base[i].valid_nonces) as f64;
        weak[i] = expected >= MIN_EXPECTED_CHIP_NONCES && got < WEAK_CHIP_SHARE * expected;
        if expected > 0.0 {
            share[i] = got / expected;
        }
    }
    (weak, share, below_target)
}

/// Advances a settle-then-measure window held in `phase`. Once `window` has
/// been measured, returns the chain's TH/s and valid nonces (counted as in
/// Stage 1) and which chips were weak at their clocks `chip_freqs`.
fn measure_window(
    config: &AutotunerConfig,
    snap: &ChainSnapshot,
    chip_freqs: &[u32; EXPECTED_CHIPS_ON_CHAIN],
    phase: &mut WindowPhase,
    elapsed: Duration,
    window: Duration,
) -> Option<ResumeSample> {
    match phase {
        WindowPhase::ApplyPending => {
            *phase = WindowPhase::Settling {
                elapsed: Duration::ZERO,
            };
            None
        }
        WindowPhase::Settling { elapsed: settled } => {
            *settled = settled.saturating_add(elapsed);
            if *settled >= config.settle_duration {
                *phase = WindowPhase::Measuring {
                    elapsed: Duration::ZERO,
                    difficulty: snap.chip_difficulty.max(1),
                    baseline: Box::new(snap.chips),
                };
            }
            None
        }
        WindowPhase::Measuring {
            elapsed: measured,
            difficulty,
            baseline,
        } => {
            let difficulty = *difficulty;
            if snap.chip_difficulty.max(1) != difficulty {
                // The ticket difficulty changed under the window: restart it.
                *phase = WindowPhase::Settling {
                    elapsed: Duration::ZERO,
                };
                return None;
            }
            *measured = measured.saturating_add(elapsed);
            if *measured < window {
                return None;
            }
            let count = snap.chip_count.min(EXPECTED_CHIPS_ON_CHAIN);
            let (valid, _, _) = chain_delta_totals(&snap.chips, baseline, count);
            let secs = measured.as_secs_f64().max(1e-6);
            let (weak, share, below_target) =
                chip_shares(&snap.chips, baseline, chip_freqs, count, difficulty, secs);
            Some(ResumeSample {
                ths: nonces_to_ths(valid, difficulty, secs),
                nonces: valid,
                weak,
                share,
                below_target,
                secs,
            })
        }
    }
}

/// Why a resume window failed, or `None` when it passed: a burst of nonces
/// below the chip ticket target, the chain under `min_yield` of its
/// expected hashrate (beyond three sigma), or chips that were fine at the
/// baseline gone silent or far below expected. A slow chain can show any
/// one of these without the others.
fn resume_shortfall(
    st: &ChainState,
    r: &ResumeState,
    w: &ResumeSample,
    min_yield: f64,
) -> Option<String> {
    if let Some(why) = hashrate_shortfall(st, r, w, min_yield) {
        return Some(why);
    }
    let dropped = dropped_chips(st, r, w);
    (dropped.len() >= DROPPED_CHIPS_FOR_RESTART).then(|| {
        format!(
            "{} chips ({}) went silent or far below expected",
            dropped.len(),
            chip_list(&dropped)
        )
    })
}

/// The window-level part of [`resume_shortfall`]: a below-target burst or
/// the chain under `min_yield` of its expected hashrate.
fn hashrate_shortfall(
    st: &ChainState,
    r: &ResumeState,
    w: &ResumeSample,
    min_yield: f64,
) -> Option<String> {
    if let Some(burst) = below_target_burst(w) {
        return Some(burst);
    }
    let expected = st.nominal_ths() * r.reference_ratio;
    let share = if expected > 0.0 {
        w.ths / expected
    } else {
        0.0
    };
    if share + CLEAN_NOISE_SIGMAS * nonce_noise(w.nonces) < min_yield {
        return Some(format!(
            "hashing {:.2} of an expected {expected:.2} TH/s",
            w.ths
        ));
    }
    None
}

/// Chips fine at the baseline that are weak in this window.
fn dropped_chips(st: &ChainState, r: &ResumeState, w: &ResumeSample) -> Vec<usize> {
    let count = st.chip_count.min(EXPECTED_CHIPS_ON_CHAIN);
    (0..count)
        .filter(|&i| w.weak[i] && !r.weak_at_baseline[i])
        .collect()
}

/// Chip numbers as "12, 40, 60".
fn chip_list(chips: &[usize]) -> String {
    chips
        .iter()
        .map(|c| c.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Chips weak in `w`, as "60 (31 %), 61 (12 %)".
fn weak_chip_shares(st: &ChainState, w: &ResumeSample) -> String {
    let count = st.chip_count.min(EXPECTED_CHIPS_ON_CHAIN);
    (0..count)
        .filter(|&i| w.weak[i])
        .map(|i| format!("{i} ({:.0} %)", w.share[i] * 100.0))
        .collect::<Vec<_>>()
        .join(", ")
}

/// What a checked window of the start-up walk is called in the log.
fn window_name(step: &ResumeStep) -> &'static str {
    match step {
        ResumeStep::Baseline(_) => "configured-settings check",
        ResumeStep::Clocks(_) => "saved-clocks check",
        ResumeStep::StepVoltage(_) => "voltage step",
        ResumeStep::Verify(_) => "final check",
        ResumeStep::Watch(_) => "running check",
        ResumeStep::Ramp(_) => "slow-restart clock step",
        ResumeStep::Restarting { .. } | ResumeStep::Done => "restart",
    }
}

/// Names every weak chip of a checked window (silent or under
/// [`WEAK_CHIP_SHARE`] of its expected nonces), with the share it gave
/// and the voltage and clock, in one line per board and window, and only
/// when there is one. Log only: what restarts a board is unchanged.
/// `note` is added to the end of the line.
fn log_weak_chips(chain: u8, st: &ChainState, step: &ResumeStep, w: &ResumeSample, note: &str) {
    let weak = weak_chip_shares(st, w);
    if weak.is_empty() {
        return;
    }
    info!(
        chain,
        voltage_mv = st.voltage_mv,
        freq_mhz = st.base_freq_mhz,
        "J{chain} weak chips at {:.2} V / {} MHz ({}), share of expected nonces: {weak}{note}",
        st.voltage_mv as f32 / 1000.0,
        st.base_freq_mhz,
        window_name(step)
    );
}

/// A clean window at the baseline voltage: no below-target burst and at
/// least `min_efficiency_ratio` of nominal at the current clocks.
fn baseline_shortfall(
    config: &AutotunerConfig,
    st: &ChainState,
    w: &ResumeSample,
) -> Option<String> {
    if let Some(burst) = below_target_burst(w) {
        return Some(burst);
    }
    let nominal = st.nominal_ths();
    let ratio = if nominal > 0.0 { w.ths / nominal } else { 0.0 };
    (ratio < config.min_efficiency_ratio)
        .then(|| format!("hashing {:.2} of a nominal {nominal:.2} TH/s", w.ths))
}

/// Ask for the normal ticket difficulty again after the walk's windows.
fn restore_resume_difficulty(
    config: &AutotunerConfig,
    chain: u8,
    st: &mut ChainState,
    actions: &mut Vec<TuneAction>,
) {
    if st.requested_difficulty.take().is_some() {
        actions.push(TuneAction::SetChipDifficulty {
            chain,
            difficulty: config.chip_difficulty,
        });
    }
}

/// Waiting for a restarted board to hash again, shared by the start-up walk
/// and the tuner.
#[derive(Debug, Clone, Copy, Default)]
struct RestartWait {
    seen_down: bool,
    waited: Duration,
}

/// Where a restart stands after a tick.
enum RestartProgress {
    Waiting,
    Back,
    Failed,
}

impl RestartWait {
    /// The board is back once it hashes after going down (or after a settle
    /// time, in case it was never seen down); it failed when it is not back
    /// within the off time plus [`RESTART_BRINGUP_TIMEOUT`].
    fn advance(
        &mut self,
        config: &AutotunerConfig,
        hashing: bool,
        elapsed: Duration,
    ) -> RestartProgress {
        self.waited = self.waited.saturating_add(elapsed);
        if !hashing {
            self.seen_down = true;
        }
        if hashing && (self.seen_down || self.waited >= config.settle_duration) {
            RestartProgress::Back
        } else if self.waited >= RESTART_OFF + RESTART_BRINGUP_TIMEOUT {
            RestartProgress::Failed
        } else {
            RestartProgress::Waiting
        }
    }
}

/// Switches `chain` off for [`RESTART_OFF`] and back on at its configured
/// voltage and `start_mhz`, and notes in `st` what it comes back at.
fn send_restart(chain: u8, st: &mut ChainState, start_mhz: u32, actions: &mut Vec<TuneAction>) {
    actions.push(TuneAction::RestartChain {
        chain,
        off: RESTART_OFF,
        start_freq_mhz: start_mhz,
    });
    // The board comes back at its configured voltage and ticket difficulty.
    st.requested_difficulty = None;
    st.voltage_mv = st.stage1.restart_mv;
    st.base_freq_mhz = start_mhz;
    st.chip_freqs = [start_mhz; EXPECTED_CHIPS_ON_CHAIN];
    st.trimmed_down = [false; EXPECTED_CHIPS_ON_CHAIN];
}

/// Ends the walk for good with `outcome` and logs it.
fn finish_resume(
    config: &AutotunerConfig,
    chain: u8,
    st: &mut ChainState,
    r: &mut ResumeState,
    outcome: ResumeOutcome,
    reason: String,
    actions: &mut Vec<TuneAction>,
) {
    restore_resume_difficulty(config, chain, st, actions);
    // Software restarts are used up: say plainly what still may help.
    let reason = if outcome == ResumeOutcome::BelowExpected {
        format!("{reason}. Still below expected speed after the last restart. {WALL_POWER_ADVICE}")
    } else {
        reason
    };
    r.set_outcome(outcome, reason);
    r.step = ResumeStep::Done;
    log_outcome(chain, st, r);
}

fn log_outcome(chain: u8, st: &ChainState, r: &ResumeState) {
    let saved_v = r.voltage_mv as f32 / 1000.0;
    let now_v = st.voltage_mv as f32 / 1000.0;
    match r.outcome {
        ResumeOutcome::Held => {
            info!(chain, voltage_v = %format!("{now_v:.2}"), "Saved profile verified after start-up.")
        }
        ResumeOutcome::Walking | ResumeOutcome::Restarting => {}
        ResumeOutcome::BelowExpected => warn!(
            chain,
            reason = %r.reason,
            "J{chain} is still below its expected speed after the last restart; leaving it at {now_v:.2} V and {} MHz. {WALL_POWER_ADVICE}",
            st.base_freq_mhz
        ),
        _ => warn!(
            chain,
            outcome = r.outcome.as_str(),
            reason = %r.reason,
            "Tuned settings didn't hold after restart: J{chain} is running at {now_v:.2} V instead of {saved_v:.2} V (profile file kept)."
        ),
    }
}

/// Why a saved-profile start restarts a board. Each cause has its own
/// budget, so a board that needed restarts to come up cleanly still gets
/// its tries at the saved settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RestartCause {
    /// Not clean at the configured settings (the baseline check or a slow
    /// restart's clock step failed). Never changes the walk target.
    Baseline,
    /// The saved settings or the fallback didn't hold (walk or Watch).
    Walk,
}

/// Restarts the hashboard for `cause`: the first time of each cause at
/// the configured settings, the second with a low start clock and checked
/// clock steps. Without a restart of that cause left, the chain is left as
/// it is and `None` is returned. The tuner's view of the chain goes to
/// what the board comes back at.
fn restart_board(
    chain: u8,
    st: &mut ChainState,
    r: &mut ResumeState,
    cause: RestartCause,
    reason: String,
    actions: &mut Vec<TuneAction>,
) -> Option<()> {
    let (used, limit, what) = match cause {
        RestartCause::Baseline => (
            &mut r.baseline_restarts,
            BASELINE_RESTARTS,
            "not clean at its configured settings",
        ),
        RestartCause::Walk => (
            &mut r.walk_restarts,
            WALK_RESTARTS,
            "saved settings didn't hold",
        ),
    };
    if *used >= limit {
        return None;
    }
    *used += 1;
    let n = *used;
    let slow = n >= 2;
    if cause == RestartCause::Walk {
        // After the first walk restart the saved voltage is tried again;
        // after the second, the fallback (index past the end when there is
        // none).
        r.target_idx = if n >= 2 { 1 } else { 0 };
    }
    let base_f = st.stage1.baseline_freq_mhz;
    let start = if slow {
        SLOW_RESTART_START_MHZ.min(base_f)
    } else {
        base_f
    };
    warn!(
        chain,
        restart = n,
        cause = ?cause,
        off_secs = RESTART_OFF.as_secs(),
        start_mhz = start,
        reason = %reason,
        "Restarting hashboard J{chain} ({what}: restart {n} of {limit} for this cause)."
    );
    send_restart(chain, st, start, actions);
    r.watch_dropped = [false; EXPECTED_CHIPS_ON_CHAIN];
    r.last_good_mv = st.voltage_mv;
    r.set_outcome(ResumeOutcome::Restarting, reason);
    r.step = ResumeStep::Restarting {
        slow,
        wait: RestartWait::default(),
    };
    Some(())
}

/// The saved settings (or the fallback) didn't hold: restart the board and
/// walk again (see [`restart_board`] for the target), or, with no restart
/// left, go back to the configured settings and stay there.
fn walk_failed(
    config: &AutotunerConfig,
    chain: u8,
    st: &mut ChainState,
    r: &mut ResumeState,
    why: String,
    actions: &mut Vec<TuneAction>,
) {
    let reason = format!("at {:.2} V: {why}", st.voltage_mv as f32 / 1000.0);
    r.walk_reason = reason.clone();
    if restart_board(chain, st, r, RestartCause::Walk, reason.clone(), actions).is_none() {
        return_to_baseline(chain, st, actions);
        finish_resume(
            config,
            chain,
            st,
            r,
            ResumeOutcome::Baseline,
            reason,
            actions,
        );
    }
}

/// Applies the saved clocks at the baseline voltage (a saved voltage above
/// the baseline is set first), so no clock is raised at a lower voltage.
fn apply_saved_clocks(
    chain: u8,
    st: &mut ChainState,
    r: &ResumeState,
    actions: &mut Vec<TuneAction>,
) {
    let target = r.targets[r.target_idx];
    if target > st.voltage_mv {
        actions.push(TuneAction::SetChainVoltage {
            chain,
            voltage_mv: target,
        });
        st.voltage_mv = target;
    }
    actions.push(TuneAction::SetChainFreq {
        chain,
        freq_mhz: r.base_freq_mhz,
    });
    for idx in 0..st.chip_count.min(EXPECTED_CHIPS_ON_CHAIN) {
        if r.chip_freqs[idx] != r.base_freq_mhz {
            actions.push(TuneAction::SetChipFreq {
                chain,
                chip: idx as u8,
                freq_mhz: r.chip_freqs[idx],
            });
        }
    }
    st.base_freq_mhz = r.base_freq_mhz;
    st.chip_freqs = r.chip_freqs;
    st.trimmed_down = r.trimmed_down;
}

/// Advances one chain's saved-profile start (see [`Autotuner::resume_profile`]).
/// Each chain is judged on its own. The board's fan loop and thermal and
/// fault protections keep running underneath; this only decides the
/// voltage, clocks, ticket difficulty and hashboard restarts.
fn step_resume(
    config: &AutotunerConfig,
    snap: &ChainSnapshot,
    st: &mut ChainState,
    elapsed: Duration,
    actions: &mut Vec<TuneAction>,
) {
    let Some(mut r) = st.resume.take() else {
        return;
    };
    advance_resume(config, snap, st, &mut r, elapsed, actions);
    st.resume = Some(r);
}

fn advance_resume(
    config: &AutotunerConfig,
    snap: &ChainSnapshot,
    st: &mut ChainState,
    r: &mut ResumeState,
    elapsed: Duration,
    actions: &mut Vec<TuneAction>,
) {
    let chain = snap.chain;
    let hashing = snap.running && snap.hashing;
    match &mut r.step {
        ResumeStep::Done => return,
        ResumeStep::Restarting { slow, wait } => {
            let slow = *slow;
            let progress = wait.advance(config, hashing, elapsed);
            if matches!(progress, RestartProgress::Back) {
                st.inactive_for = Duration::ZERO;
                r.step = if slow {
                    ResumeStep::Ramp(WindowPhase::ApplyPending)
                } else {
                    ResumeStep::Baseline(WindowPhase::ApplyPending)
                };
                // The restart reason is done with: while walking, only a
                // saved-settings failure is still worth showing.
                let reason = r.walk_reason.clone();
                r.set_outcome(ResumeOutcome::Walking, reason);
            } else if matches!(progress, RestartProgress::Failed) {
                let reason = format!("the restart didn't bring it back ({})", r.reason);
                finish_resume(
                    config,
                    chain,
                    st,
                    r,
                    ResumeOutcome::BelowExpected,
                    reason,
                    actions,
                );
            }
            return;
        }
        ResumeStep::Watch(phase) => {
            // No work, a pool reconnect, a board switched off or a restart
            // all stop hashing: start the window again afterwards.
            if !hashing {
                *phase = WindowPhase::ApplyPending;
                r.watch_dropped = [false; EXPECTED_CHIPS_ON_CHAIN];
                return;
            }
        }
        _ => {
            if !hashing {
                if inactive_too_long(snap, st, elapsed) {
                    lock_chain_at_baseline(chain, st, "resume", actions);
                    let reason = "the chain stopped hashing".to_string();
                    finish_resume(
                        config,
                        chain,
                        st,
                        r,
                        ResumeOutcome::Baseline,
                        reason,
                        actions,
                    );
                }
                return;
            }
        }
    }
    st.inactive_for = Duration::ZERO;
    let normal_difficulty = matches!(r.step, ResumeStep::Verify(_) | ResumeStep::Watch(_));
    if !normal_difficulty {
        // Small tickets give enough nonces per chip for one-minute windows.
        request_tuning_difficulty(config, snap, st, actions);
    }

    let freqs = st.chip_freqs;
    let window = match r.step {
        ResumeStep::Verify(_) => config.verify_window,
        ResumeStep::Watch(_) => WATCH_WINDOW,
        _ => RESUME_STEP_WINDOW,
    };
    let phase = match &mut r.step {
        ResumeStep::Baseline(p)
        | ResumeStep::Clocks(p)
        | ResumeStep::StepVoltage(p)
        | ResumeStep::Verify(p)
        | ResumeStep::Watch(p)
        | ResumeStep::Ramp(p) => p,
        ResumeStep::Restarting { .. } | ResumeStep::Done => return,
    };
    let Some(w) = measure_window(config, snap, &freqs, phase, elapsed, window) else {
        return;
    };
    // Name every weak chip of every checked window (the running check
    // adds its note below).
    if !matches!(r.step, ResumeStep::Watch(_)) {
        log_weak_chips(chain, st, &r.step, &w, "");
    }

    match r.step {
        ResumeStep::Baseline(_) => {
            if let Some(why) = baseline_shortfall(config, st, &w) {
                // Not clean at the configured settings: restart before any
                // step down, never walk from here.
                let reason = format!("at the configured settings: {why}");
                if restart_board(
                    chain,
                    st,
                    r,
                    RestartCause::Baseline,
                    reason.clone(),
                    actions,
                )
                .is_none()
                {
                    finish_resume(
                        config,
                        chain,
                        st,
                        r,
                        ResumeOutcome::BelowExpected,
                        reason,
                        actions,
                    );
                }
                return;
            }
            let nominal = st.nominal_ths();
            let ratio = if nominal > 0.0 { w.ths / nominal } else { 0.0 };
            r.reference_ratio = (ratio + nonce_noise(w.nonces)).min(1.0);
            r.weak_at_baseline = w.weak;
            if r.target_idx >= r.targets.len() {
                // Restarted after the last walk failed: stay here.
                let reason = r.walk_reason.clone();
                finish_resume(
                    config,
                    chain,
                    st,
                    r,
                    ResumeOutcome::Baseline,
                    reason,
                    actions,
                );
                return;
            }
            apply_saved_clocks(chain, st, r, actions);
            info!(
                chain,
                measured_ths = %format!("{:.3}", w.ths),
                nominal_ratio = %format!("{ratio:.3}"),
                target_mv = r.targets[r.target_idx],
                "Chain hashes cleanly at its baseline; applied the saved clocks at the baseline voltage."
            );
            r.step = ResumeStep::Clocks(WindowPhase::ApplyPending);
        }
        ResumeStep::Clocks(_) | ResumeStep::StepVoltage(_) => {
            let target = r.targets[r.target_idx];
            if let Some(why) = resume_shortfall(st, r, &w, RESUME_MIN_YIELD) {
                walk_failed(config, chain, st, r, why, actions);
            } else if st.voltage_mv == target {
                // At the target: check it at the normal difficulty.
                restore_resume_difficulty(config, chain, st, actions);
                r.step = ResumeStep::Verify(WindowPhase::ApplyPending);
            } else {
                r.last_good_mv = st.voltage_mv;
                let next = step_toward(st.voltage_mv, target, config.voltage_step_mv);
                actions.push(TuneAction::SetChainVoltage {
                    chain,
                    voltage_mv: next,
                });
                st.voltage_mv = next;
                r.step = ResumeStep::StepVoltage(WindowPhase::ApplyPending);
            }
        }
        ResumeStep::Verify(_) => match resume_shortfall(st, r, &w, RESUME_MIN_YIELD) {
            Some(why) => walk_failed(config, chain, st, r, why, actions),
            None => {
                if st.voltage_mv == r.voltage_mv {
                    r.set_outcome(ResumeOutcome::Held, String::new());
                } else {
                    let reason = r.walk_reason.clone();
                    r.set_outcome(ResumeOutcome::Fallback, reason);
                }
                log_outcome(chain, st, r);
                r.step = ResumeStep::Watch(WindowPhase::ApplyPending);
            }
        },
        ResumeStep::Watch(_) => {
            let dropped = dropped_chips(st, r, &w);
            let repeated: Vec<usize> = dropped
                .iter()
                .copied()
                .filter(|&i| r.watch_dropped[i])
                .collect();
            r.watch_dropped = [false; EXPECTED_CHIPS_ON_CHAIN];
            for &i in &dropped {
                r.watch_dropped[i] = true;
            }
            let note = if dropped.len() >= DROPPED_CHIPS_FOR_RESTART
                && repeated.len() < DROPPED_CHIPS_FOR_RESTART
            {
                format!(
                    "; {} of them ({}) were fine at the baseline: restarting only if the same chips are weak in the next window",
                    dropped.len(),
                    chip_list(&dropped)
                )
            } else {
                String::new()
            };
            log_weak_chips(chain, st, &r.step, &w, &note);
            let why = hashrate_shortfall(st, r, &w, WATCH_MIN_YIELD).or_else(|| {
                (repeated.len() >= DROPPED_CHIPS_FOR_RESTART).then(|| {
                    format!(
                        "{} chips ({}) went silent or far below expected in two windows in a row",
                        repeated.len(),
                        chip_list(&repeated)
                    )
                })
            });
            if let Some(why) = why {
                r.watch_dropped = [false; EXPECTED_CHIPS_ON_CHAIN];
                walk_failed(config, chain, st, r, why, actions);
            } else {
                // Keep watching with a fresh window.
                r.step = ResumeStep::Watch(WindowPhase::ApplyPending);
            }
        }
        ResumeStep::Ramp(_) => {
            let base_f = st.stage1.baseline_freq_mhz;
            if let Some(why) = baseline_shortfall(config, st, &w) {
                let failed = st.base_freq_mhz;
                let reason = format!("at the configured voltage and {failed} MHz: {why}");
                // Not clean at the configured voltage: a baseline restart
                // if one is left.
                if restart_board(
                    chain,
                    st,
                    r,
                    RestartCause::Baseline,
                    reason.clone(),
                    actions,
                )
                .is_some()
                {
                    return;
                }
                // None left: leave the board at its best working state, the
                // last clock that passed, or this one if none did. If even
                // the start clock fails, the low clock did not help: the
                // configured clock hashes more.
                let start = SLOW_RESTART_START_MHZ.min(base_f);
                let back = if failed > start {
                    failed.saturating_sub(SLOW_RESTART_STEP_MHZ).max(start)
                } else {
                    base_f
                };
                if back != failed {
                    actions.push(TuneAction::SetChainFreq {
                        chain,
                        freq_mhz: back,
                    });
                    st.base_freq_mhz = back;
                    st.chip_freqs = [back; EXPECTED_CHIPS_ON_CHAIN];
                }
                let restarts = r.baseline_restarts + r.walk_restarts;
                let reason = format!("after {restarts} restarts, {reason}");
                finish_resume(
                    config,
                    chain,
                    st,
                    r,
                    ResumeOutcome::BelowExpected,
                    reason,
                    actions,
                );
            } else if st.base_freq_mhz >= base_f && r.target_idx < r.targets.len() {
                // Back at the configured clock and clean after the slow
                // restart: this is the new baseline; walk to the current
                // target (the saved voltage unless the saved settings
                // already failed twice), saved clocks first at the
                // configured voltage.
                let nominal = st.nominal_ths();
                let ratio = if nominal > 0.0 { w.ths / nominal } else { 0.0 };
                r.reference_ratio = (ratio + nonce_noise(w.nonces)).min(1.0);
                r.weak_at_baseline = w.weak;
                apply_saved_clocks(chain, st, r, actions);
                let target_mv = r.targets[r.target_idx];
                info!(
                    chain,
                    target_mv,
                    "Chain hashes cleanly at its configured clock again; walking to {:.2} V.",
                    target_mv as f32 / 1000.0
                );
                r.step = ResumeStep::Clocks(WindowPhase::ApplyPending);
            } else if st.base_freq_mhz >= base_f {
                // Back at the configured clock and clean, with no walk
                // target left: stay at the configured settings for this run.
                let reason = r.walk_reason.clone();
                finish_resume(
                    config,
                    chain,
                    st,
                    r,
                    ResumeOutcome::Baseline,
                    reason,
                    actions,
                );
            } else {
                let next = (st.base_freq_mhz + SLOW_RESTART_STEP_MHZ).min(base_f);
                actions.push(TuneAction::SetChainFreq {
                    chain,
                    freq_mhz: next,
                });
                st.base_freq_mhz = next;
                st.chip_freqs = [next; EXPECTED_CHIPS_ON_CHAIN];
                r.step = ResumeStep::Ramp(WindowPhase::ApplyPending);
            }
        }
        ResumeStep::Restarting { .. } | ResumeStep::Done => {}
    }
}

/// Step Stage 1 (voltage descent, frequency ascent, confirmation) for one chain.
fn step_stage1(
    config: &AutotunerConfig,
    ctx: &RigContext,
    snap: &ChainSnapshot,
    st: &mut ChainState,
    elapsed: Duration,
    restart_free: &mut bool,
    actions: &mut Vec<TuneAction>,
) {
    if st.stage1.done {
        return;
    }
    if st.stage1.restart.is_some() {
        step_tune_restart(config, ctx, snap, st, elapsed, restart_free, actions);
        return;
    }
    if !snap.running || !snap.hashing {
        if inactive_too_long(snap, st, elapsed) {
            lock_chain_at_baseline(snap.chain, st, "stage1", actions);
        }
        return;
    }
    st.inactive_for = Duration::ZERO;
    request_tuning_difficulty(config, snap, st, actions);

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
                    difficulty: snap.chip_difficulty.max(1),
                    baseline: Box::new(snap.chips),
                };
            }
        }
        WindowPhase::Measuring {
            elapsed: measured,
            difficulty,
            baseline,
        } => {
            let difficulty = *difficulty;
            if snap.chip_difficulty.max(1) != difficulty {
                // The ticket difficulty changed under the window: restart it.
                st.stage1.phase = WindowPhase::Settling {
                    elapsed: Duration::ZERO,
                };
                return;
            }
            *measured = measured.saturating_add(elapsed);
            let count = snap.chip_count.min(EXPECTED_CHIPS_ON_CHAIN);
            let (delta_valid, delta_dupes, delta_errors) =
                chain_delta_totals(&snap.chips, baseline, count);
            let thermal_ok = thermal_within_ceiling(config, snap.die_temp_c, snap.pcb_temp_c);
            let point = st.stage1.current;
            let nominal_ths = nominal_chain_ths(count, point.1);
            let window_secs = measured.as_secs_f64().max(1e-6);
            let measured_for = *measured;

            // Thermal ceiling is a safety limit: leave this candidate at once.
            if !thermal_ok {
                info!(
                    chain = snap.chain,
                    voltage_mv = point.0,
                    freq_mhz = point.1,
                    "Stage 1 candidate over thermal ceiling; skipping it."
                );
                let why = "over the thermal ceiling".to_string();
                stage1_point_failed(config, ctx, snap.chain, st, why, actions);
                return;
            }

            // A chain that is browning out shows it within seconds; do not
            // sit at a starving point for the whole window.
            if measured_for >= STAGE1_FAST_ABORT_AFTER {
                let expected =
                    nominal_ths * 1e12 * window_secs / (f64::from(difficulty) * 2f64.powi(32));
                let so_far = nonces_to_ths(delta_valid, difficulty, window_secs);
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
                    let why = format!("starving at {so_far:.3} of a nominal {nominal_ths:.3} TH/s");
                    stage1_point_failed(config, ctx, snap.chain, st, why, actions);
                    return;
                }
            }

            // Steps on the way to a confirmation point get a short check
            // window, like the start-up walk.
            let confirming = st.stage1.kind == Stage1PhaseKind::Confirm;
            let on_route =
                confirming && (st.stage1.final_move || st.stage1.confirm_target != Some(point));
            let window = if on_route {
                RESUME_STEP_WINDOW
            } else {
                config.stage1_window
            };
            if measured_for < window {
                return;
            }

            let total = delta_valid + delta_dupes + delta_errors;
            let rate = |n: u64| {
                if total > 0 {
                    n as f64 / total as f64
                } else {
                    0.0
                }
            };
            let dupe_rate = rate(delta_dupes);
            let err_rate = rate(delta_errors);
            let measured_ths = nonces_to_ths(delta_valid, difficulty, window_secs);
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

            if confirming {
                // Confirmation also rejects a point for a below-target
                // burst or a chip that stopped (see [`TUNE_SILENT_CHIP_SHARE`]).
                let (_, share, below_target) = chip_shares(
                    &snap.chips,
                    baseline,
                    &st.chip_freqs,
                    count,
                    difficulty,
                    window_secs,
                );
                let stopped = stopped_chips(st, &share, difficulty, window_secs);
                let why = if rejected {
                    Some(format!(
                        "{ratio:.3} of nominal, duplicate rate {dupe_rate:.4}, error rate {err_rate:.4}"
                    ))
                } else if let Some(burst) = burst_reason(below_target, window_secs) {
                    Some(burst)
                } else {
                    (!stopped.is_empty()).then(|| {
                        format!(
                            "{} chips ({}) nearly silent",
                            stopped.len(),
                            chip_list(&stopped)
                        )
                    })
                };
                info!(
                    chain = snap.chain,
                    phase = if on_route { "confirm step" } else { "confirm" },
                    voltage_mv = point.0,
                    freq_mhz = point.1,
                    window_s = %format!("{window_secs:.0}"),
                    effective_ths = %format!("{effective_ths:.3}"),
                    nominal_ratio = %format!("{ratio:.3}"),
                    passed = why.is_none(),
                    "Stage 1 window measured."
                );
                let sample = WindowSample {
                    ths: effective_ths,
                    nonces: delta_valid,
                };
                confirm_window_done(config, ctx, snap.chain, st, sample, why, actions);
                return;
            }

            record_window(
                &mut st.stage1.results,
                point,
                nominal_ths,
                (!rejected).then_some(WindowSample {
                    ths: effective_ths,
                    nonces: delta_valid,
                }),
            );
            let baseline_pt = (st.stage1.baseline_voltage_mv, st.stage1.baseline_freq_mhz);
            if point == baseline_pt
                && let Some(b) = find_result(&st.stage1.results, point).filter(|b| b.usable())
            {
                st.stage1.reference_ratio = (b.ratio() + b.noise()).min(1.0);
            }
            if !rejected {
                st.latest = Some((
                    chain_dc_w(st.chip_count, point.0, f64::from(point.1)),
                    effective_ths,
                ));
            }
            let rig_j = find_result(&st.stage1.results, point)
                .filter(|p| p.usable())
                .map(|p| point_j_per_th(ctx, st.chip_count, p));
            info!(
                chain = snap.chain,
                phase = st.stage1.kind.as_str(),
                voltage_mv = point.0,
                freq_mhz = point.1,
                window_s = %format!("{window_secs:.0}"),
                chip_difficulty = difficulty,
                effective_ths = %format!("{effective_ths:.3}"),
                nominal_ratio = %format!("{ratio:.3}"),
                duplicate_rate = %format!("{dupe_rate:.4}"),
                hw_error_rate = %format!("{err_rate:.4}"),
                rig_j_per_th = %format!("{:.2}", rig_j.unwrap_or(f64::NAN)),
                rejected,
                "Stage 1 window measured."
            );
            advance_stage1(config, ctx, snap.chain, st, actions);
        }
    }
}

/// Maximum measured/nominal hashrate ratio accepted for scoring.
const MAX_NOMINAL_RATIO: f64 = 1.05;

/// Expected diff-`chip_difficulty` nonces from one chip at `freq_mhz`.
pub(super) fn expected_chip_nonces(freq_mhz: u32, chip_difficulty: u32, secs: f64) -> f64 {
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

/// Minimum expected nonces per chip before a Stage 2 decision.
const STAGE2_MIN_EXPECTED_NONCES: f64 = 40.0;

/// Chain duplicate rate above which no chip is nudged up.
const STAGE2_NUDGE_MAX_CHAIN_DUPE_RATE: f64 = 0.001;

/// Clamps the configured probe point into the tuning bounds.
fn probe_point(config: &AutotunerConfig) -> (u32, u32) {
    (
        config
            .probe_voltage_mv
            .clamp(config.min_voltage_mv, config.max_voltage_mv),
        config
            .probe_freq_mhz
            .clamp(config.min_freq_mhz, config.max_freq_mhz),
    )
}

/// Whether the chain sits at its lowest allowed voltage.
fn at_floor(config: &AutotunerConfig, st: &ChainState) -> bool {
    st.voltage_mv <= config.min_voltage_mv
}

fn step_stage2(
    config: &AutotunerConfig,
    ctx: &RigContext,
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
    request_tuning_difficulty(config, snap, st, actions);
    let count = snap.chip_count.min(EXPECTED_CHIPS_ON_CHAIN);
    let difficulty = snap.chip_difficulty.max(1);

    let s2 = st.stage2.as_mut().expect("stage2 present");
    let mut measured_done = false;
    match &mut s2.phase {
        WindowPhase::ApplyPending => {
            if s2.kind == Stage2PhaseKind::Probe {
                let (v, f) = probe_point(config);
                actions.push(TuneAction::SetChainVoltage {
                    chain: snap.chain,
                    voltage_mv: v,
                });
                actions.push(TuneAction::SetChainFreq {
                    chain: snap.chain,
                    freq_mhz: f,
                });
                st.chip_freqs = [f; EXPECTED_CHIPS_ON_CHAIN];
            }
            s2.phase = WindowPhase::Settling {
                elapsed: Duration::ZERO,
            };
        }
        WindowPhase::Settling { elapsed: settled } => {
            *settled = settled.saturating_add(elapsed);
            if *settled >= config.settle_duration {
                // Counters taken at another difficulty cannot be summed.
                if s2.difficulty != difficulty {
                    s2.reset_accum();
                    s2.difficulty = difficulty;
                }
                s2.phase = WindowPhase::Measuring {
                    elapsed: Duration::ZERO,
                    difficulty,
                    baseline: Box::new(snap.chips),
                };
            }
        }
        WindowPhase::Measuring {
            elapsed: measured,
            difficulty: window_difficulty,
            baseline,
        } => {
            if *window_difficulty != difficulty {
                s2.phase = WindowPhase::Settling {
                    elapsed: Duration::ZERO,
                };
                return;
            }
            *measured = measured.saturating_add(elapsed);
            let secs = elapsed.as_secs_f64();
            for i in 0..count {
                add_chip_delta(&mut s2.accum[i], &snap.chips[i], &baseline[i]);
                s2.accum_secs[i] += secs;
            }
            **baseline = snap.chips;
            let target = match s2.kind {
                Stage2PhaseKind::Probe => config.probe_window,
                Stage2PhaseKind::Trimming => config.stage2_window,
                Stage2PhaseKind::Verify => config.verify_window,
            };
            measured_done = *measured >= target;
        }
    }
    if !measured_done {
        return;
    }
    match s2.kind {
        Stage2PhaseKind::Probe => stage2_probe_done(config, snap, st, count, actions),
        Stage2PhaseKind::Trimming => stage2_decide(config, snap, st, count, actions),
        Stage2PhaseKind::Verify => stage2_final_guard(config, ctx, snap, st, count, actions),
    }
}

/// Finish the yield probe: a chip that lags the chain median by more than
/// `trim_z_score` sigmas even at the slow, high-voltage probe point has
/// clock-independent weak cores. Its expected yield is scaled down so
/// Stage 2 does not trim it for a shortfall a lower clock cannot fix.
/// Then restore the Stage 1 point and start trimming.
fn stage2_probe_done(
    config: &AutotunerConfig,
    snap: &ChainSnapshot,
    st: &mut ChainState,
    count: usize,
    actions: &mut Vec<TuneAction>,
) {
    let s2 = st.stage2.as_mut().expect("stage2 present");
    let rates: Vec<f64> = (0..count)
        .map(|i| s2.accum[i].valid_nonces as f64 / s2.accum_secs[i].max(1e-6))
        .collect();
    let median = median_f64(&mut rates.clone());
    let mut weak = 0usize;
    for i in 0..count {
        let lambda = median * s2.accum_secs[i];
        let valid = s2.accum[i].valid_nonces as f64;
        let z = if lambda > 0.0 {
            (valid - lambda) / lambda.sqrt()
        } else {
            0.0
        };
        s2.capacity[i] = if z < -config.trim_z_score {
            weak += 1;
            (valid / lambda).clamp(0.05, 1.0)
        } else {
            1.0
        };
    }
    info!(
        chain = snap.chain,
        weak_core_chips = weak,
        "Stage 2 yield probe done; clock-independent weak chips will not be trimmed for lag."
    );
    s2.reset_accum();
    s2.kind = Stage2PhaseKind::Trimming;
    s2.phase = WindowPhase::Settling {
        elapsed: Duration::ZERO,
    };
    st.chip_freqs = [st.base_freq_mhz; EXPECTED_CHIPS_ON_CHAIN];
    actions.push(TuneAction::SetChainVoltage {
        chain: snap.chain,
        voltage_mv: st.voltage_mv,
    });
    actions.push(TuneAction::SetChainFreq {
        chain: snap.chain,
        freq_mhz: st.base_freq_mhz,
    });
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
    let chain = snap.chain;
    let floor_nudge = if at_floor(config, st) {
        config.max_chip_nudge_up_mhz
    } else {
        config.max_chip_nudge_up_mhz.min(step)
    };
    let max_chip_freq = st
        .base_freq_mhz
        .saturating_add(floor_nudge)
        .min(config.max_freq_mhz)
        .min(*FREQ_RANGE_MHZ.end());
    let min_chip_freq = st
        .base_freq_mhz
        .saturating_sub(config.max_chip_trim_down_mhz)
        .max(*FREQ_RANGE_MHZ.start());
    let thermal_headroom = snap
        .die_temp_c
        .is_none_or(|d| d <= config.die_ceiling_c - 3.0)
        && snap
            .pcb_temp_c
            .is_none_or(|p| p <= config.pcb_ceiling_c - 3.0);
    let ChainState {
        chip_freqs,
        trimmed_down,
        base_freq_mhz,
        stage2,
        ..
    } = st;
    let base_freq = *base_freq_mhz;
    let s2 = stage2.as_mut().expect("stage2 present");

    // Per-chip statistics. `norm` is the yield per MHz-second, scaled by the
    // chip's probed capacity so weak-core chips compare as normal.
    let mut valid = [0u64; EXPECTED_CHIPS_ON_CHAIN];
    let mut dupes = [0u64; EXPECTED_CHIPS_ON_CHAIN];
    let mut errors = [0u64; EXPECTED_CHIPS_ON_CHAIN];
    let mut enough = [false; EXPECTED_CHIPS_ON_CHAIN];
    let mut norm = [0f64; EXPECTED_CHIPS_ON_CHAIN];
    let mut samples = Vec::with_capacity(count);
    for i in 0..count {
        valid[i] = s2.accum[i].valid_nonces;
        dupes[i] = s2.accum[i].duplicates;
        errors[i] = s2.accum[i].hw_errors + s2.accum[i].below_target;
        let secs = s2.accum_secs[i];
        let expected = expected_chip_nonces(chip_freqs[i], s2.difficulty, secs) * s2.capacity[i];
        enough[i] = expected >= STAGE2_MIN_EXPECTED_NONCES;
        let denom = f64::from(chip_freqs[i].max(1)) * secs.max(1e-6) * s2.capacity[i];
        norm[i] = valid[i] as f64 / denom;
        if enough[i] {
            samples.push(norm[i]);
        }
    }
    let median_norm = median_f64(&mut samples);
    let z_of = |i: usize, freq: u32, secs: f64, capacity: f64| {
        let lambda = median_norm * f64::from(freq) * secs * capacity;
        if lambda > 0.0 {
            (valid[i] as f64 - lambda) / lambda.sqrt()
        } else {
            0.0
        }
    };

    let mut changed = [false; EXPECTED_CHIPS_ON_CHAIN];
    let mut actions_count = 0usize;
    let mut set_freq = |chip_freqs: &mut [u32; EXPECTED_CHIPS_ON_CHAIN], i: usize, f: u32| {
        chip_freqs[i] = f;
        actions.push(TuneAction::SetChipFreq {
            chain,
            chip: i as u8,
            freq_mhz: f,
        });
    };

    // Step A: verify chips nudged up in the previous decision. A nudge that
    // holds may be followed by another; one that does not is rolled back
    // and the chip is capped there.
    let mut still_pending = Vec::new();
    for (chip_idx, prev_freq) in std::mem::take(&mut s2.pending_nudge_up) {
        let i = usize::from(chip_idx);
        if i >= count {
            continue;
        }
        if !enough[i] {
            still_pending.push((chip_idx, prev_freq));
            continue;
        }
        let z = z_of(i, chip_freqs[i], s2.accum_secs[i], s2.capacity[i]);
        if dupes[i] > 0 || errors[i] > 0 || z < -2.0 || !thermal_ok {
            warn!(
                chain,
                chip = chip_idx,
                z = %format!("{z:.2}"),
                "Stage 2 nudge-up did not hold; rolling that chip back."
            );
            set_freq(chip_freqs, i, prev_freq);
            changed[i] = true;
            actions_count += 1;
            s2.ceiling_reached[i] = true;
        }
    }
    s2.pending_nudge_up = still_pending;

    // Step B: judge trial trims. Keep one only when the chip's normalized
    // yield rose by more than twice the combined counting noise.
    let mut still_trial = Vec::new();
    for trial in std::mem::take(&mut s2.pending_trials) {
        let i = usize::from(trial.chip);
        if i >= count {
            continue;
        }
        if !enough[i] {
            still_trial.push(trial);
            continue;
        }
        let noise = (norm[i].powi(2) / valid[i].max(1) as f64
            + trial.prev_rate.powi(2) / trial.prev_nonces.max(1) as f64)
            .sqrt();
        if norm[i] - trial.prev_rate > 2.0 * noise && dupes[i] == 0 && errors[i] == 0 {
            info!(
                chain,
                chip = trial.chip,
                freq_mhz = chip_freqs[i],
                "Stage 2 trial trim raised the chip's yield; keeping it."
            );
        } else {
            info!(
                chain,
                chip = trial.chip,
                freq_mhz = trial.prev_freq_mhz,
                "Stage 2 trial trim did not raise the chip's yield; undoing it."
            );
            set_freq(chip_freqs, i, trial.prev_freq_mhz);
            trimmed_down[i] = trial.prev_freq_mhz < base_freq;
            s2.no_trial[i] = true;
            changed[i] = true;
            actions_count += 1;
        }
    }
    s2.pending_trials = still_trial;

    // Step C: trims. Duplicates or errors trim at once; a lag alone only
    // earns a trial trim that must prove itself next pass.
    for i in 0..count {
        let on_trial = s2.pending_trials.iter().any(|t| usize::from(t.chip) == i);
        if !enough[i] || changed[i] || on_trial || median_norm <= 0.0 {
            continue;
        }
        let z = z_of(i, chip_freqs[i], s2.accum_secs[i], s2.capacity[i]);
        let attempts = (valid[i] + dupes[i] + errors[i]).max(1) as f64;
        let dupe_rate = dupes[i] as f64 / attempts;
        let err_rate = errors[i] as f64 / attempts;
        let sustained_dupes = dupes[i] >= 3 && dupe_rate > 0.02;
        let sustained_errors = errors[i] >= 2 && err_rate > 0.005;
        let hard_erroring =
            (dupes[i] >= 5 && dupe_rate > 0.05) || (errors[i] >= 3 && err_rate > 0.02);
        let faulty = sustained_dupes || sustained_errors;
        let lagging = z < -config.trim_z_score && !s2.no_trial[i];
        if !(faulty || lagging) {
            continue;
        }
        if s2.down_steps[i] >= config.max_down_steps && !hard_erroring {
            continue;
        }
        let cur = chip_freqs[i];
        let next = cur.saturating_sub(step).max(min_chip_freq);
        if next >= cur {
            continue;
        }
        if !faulty {
            s2.pending_trials.push(TrialTrim {
                chip: i as u8,
                prev_freq_mhz: cur,
                prev_rate: norm[i],
                prev_nonces: valid[i],
            });
        }
        set_freq(chip_freqs, i, next);
        trimmed_down[i] = next < base_freq;
        s2.down_steps[i] += 1;
        changed[i] = true;
        actions_count += 1;
        info!(
            chain,
            chip = i,
            z = %format!("{z:.2}"),
            dupes = dupes[i],
            errors = errors[i],
            trial = !faulty,
            from_mhz = cur,
            to_mhz = next,
            "Stage 2 trimmed chip down."
        );
    }

    // Step D: up-trim strong, clean chips one verified step at a time, up
    // to the multi-step cap at the voltage floor (one step elsewhere). At a
    // fixed voltage a nudge only amortizes overhead, so it must never cost
    // duplicates.
    let chain_attempts: u64 = (0..count).map(|i| valid[i] + dupes[i] + errors[i]).sum();
    let chain_dupes: u64 = dupes[..count].iter().sum();
    let chain_dupe_rate = chain_dupes as f64 / chain_attempts.max(1) as f64;
    if thermal_ok
        && thermal_headroom
        && !s2.nudge_blocked
        && s2.pass < config.max_nudge_passes
        && chain_dupe_rate <= STAGE2_NUDGE_MAX_CHAIN_DUPE_RATE
        && config.max_nudge_batch > 0
        && median_norm > 0.0
    {
        let mut candidates: Vec<(usize, f64)> = (0..count)
            .filter(|&i| {
                enough[i]
                    && !changed[i]
                    && !s2.ceiling_reached[i]
                    && !trimmed_down[i]
                    && dupes[i] == 0
                    && errors[i] == 0
                    && norm[i] >= median_norm * 1.03
                    && chip_freqs[i].saturating_add(step) <= max_chip_freq
            })
            .map(|i| (i, norm[i]))
            .collect();
        candidates.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        candidates.truncate(config.max_nudge_batch);
        for (i, _) in candidates {
            let prev = chip_freqs[i];
            set_freq(chip_freqs, i, prev + step);
            changed[i] = true;
            actions_count += 1;
            s2.pending_nudge_up.push((i as u8, prev));
        }
    }

    for (i, was_changed) in changed.iter().enumerate().take(count) {
        if *was_changed {
            s2.accum[i] = ChipStats::default();
            s2.accum_secs[i] = 0.0;
        }
    }
    s2.pass += 1;
    let pending = !s2.pending_nudge_up.is_empty() || !s2.pending_trials.is_empty();
    if (actions_count == 0 && !pending) || s2.pass >= config.max_stage2_passes {
        // Never lock an unverified change: undo pending nudges and trials.
        for (chip_idx, prev_freq) in std::mem::take(&mut s2.pending_nudge_up) {
            set_freq(chip_freqs, usize::from(chip_idx), prev_freq);
        }
        for trial in std::mem::take(&mut s2.pending_trials) {
            let i = usize::from(trial.chip);
            set_freq(chip_freqs, i, trial.prev_freq_mhz);
            trimmed_down[i] = trial.prev_freq_mhz < base_freq;
        }
        // Move to the final baseline guard measurement.
        s2.kind = Stage2PhaseKind::Verify;
        s2.reset_accum();
    }
    s2.phase = WindowPhase::Settling {
        elapsed: Duration::ZERO,
    };
}

/// Maximum relative hashrate loss versus the Stage 1 winner accepted at the
/// final guard.
const FINAL_GUARD_MAX_HASHRATE_LOSS: f64 = 0.03;

/// Final guard: compare the trimmed profile with the Stage 1 winner on the
/// same conservative rig J/TH and revert to that point if Stage 2 made the
/// chain worse or lost hashrate.
fn stage2_final_guard(
    config: &AutotunerConfig,
    ctx: &RigContext,
    snap: &ChainSnapshot,
    st: &mut ChainState,
    count: usize,
    actions: &mut Vec<TuneAction>,
) {
    let s2 = st.stage2.as_ref().expect("stage2 present");
    let valid: u64 = s2.accum[..count].iter().map(|c| c.valid_nonces).sum();
    let secs = s2.accum_secs[..count].iter().copied().fold(0.0, f64::max);
    let mean_freq = st.mean_chip_freq();
    let nominal = (count as f64) * (NUM_CORES_ON_CHIP as f64) * mean_freq / 1e6;
    let measured_ths =
        nonces_to_ths(valid, s2.difficulty, secs.max(1e-6)).min(nominal * MAX_NOMINAL_RATIO);
    let final_stats = PointStats {
        voltage_mv: st.voltage_mv,
        freq_mhz: st.base_freq_mhz,
        ths_sum: measured_ths,
        windows: 1,
        nonces: valid,
        nominal_ths: nominal,
        rejected: false,
    };
    let final_dc = chain_dc_w(st.chip_count, st.voltage_mv, mean_freq);
    let final_j = ctx.j_per_th(final_dc, final_stats.lcb_ths());

    let baseline_pt = (st.stage1.baseline_voltage_mv, st.stage1.baseline_freq_mhz);
    let stage1_pt = st.stage1.winner.unwrap_or(baseline_pt);
    let reference = find_result(&st.stage1.results, stage1_pt)
        .or_else(|| find_result(&st.stage1.results, baseline_pt))
        .copied()
        .filter(PointStats::usable);

    let mut revert = false;
    let mut ref_j = f64::NAN;
    if let Some(reference) = reference
        && valid > 0
    {
        ref_j = point_j_per_th(ctx, st.chip_count, &reference);
        let worse_eff = final_j > ref_j * (1.0 + config.baseline_margin);
        let lost_hash =
            final_stats.lcb_ths() < reference.lcb_ths() * (1.0 - FINAL_GUARD_MAX_HASHRATE_LOSS);
        revert = worse_eff || lost_hash;
    }
    // A chip nearly silent over the whole final window (and not already at
    // the baseline after the tuner's restart) was stopped by a setting.
    let s2 = st.stage2.as_ref().expect("stage2 present");
    let stopped: Vec<usize> = (0..count)
        .filter(|&i| {
            let expected = expected_chip_nonces(st.chip_freqs[i], s2.difficulty, s2.accum_secs[i]);
            expected >= MIN_EXPECTED_CHIP_NONCES
                && (s2.accum[i].valid_nonces as f64) < TUNE_SILENT_CHIP_SHARE * expected
                && !st.stage1.silent_at_baseline[i]
        })
        .collect();
    if !stopped.is_empty() {
        warn!(
            chain = snap.chain,
            chips = %chip_list(&stopped),
            "Stage 2 final window: {} chips ({}) nearly silent.",
            stopped.len(),
            chip_list(&stopped)
        );
        revert = true;
    }

    let differs_from_stage1 = st.voltage_mv != stage1_pt.0
        || st.base_freq_mhz != stage1_pt.1
        || st.chip_freqs[..count].iter().any(|&f| f != stage1_pt.1);
    revert &= differs_from_stage1;
    if revert {
        warn!(
            chain = snap.chain,
            final_ths = %format!("{measured_ths:.3}"),
            final_rig_j_per_th = %format!("{final_j:.2}"),
            stage1_rig_j_per_th = %format!("{ref_j:.2}"),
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
        if let Some(r) = reference {
            st.latest = Some((
                chain_dc_w(st.chip_count, r.voltage_mv, f64::from(r.freq_mhz)),
                r.avg_ths(),
            ));
        }
    } else if valid > 0 {
        st.latest = Some((final_dc, measured_ths));
    }

    let s2 = st.stage2.as_mut().expect("stage2 present");
    s2.verified_ths = Some(measured_ths);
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
        final_ths = %format!("{measured_ths:.3}"),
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
        cfg.ascent_step_khz = 25_000;
        cfg.stage2_chip_step_mhz = 12;
        cfg.settle_duration = Duration::from_secs(10);
        cfg.stage1_window = Duration::from_secs(120);
        cfg.stage2_window = Duration::from_secs(300);
        cfg.probe_voltage_mv = 8_200;
        cfg.probe_freq_mhz = 400;
        cfg.boost_min_voltage_mv = 8_100;
        cfg.boost_max_voltage_mv = 8_200;
        cfg.max_stage2_passes = 4;
        cfg.max_ascent_steps = 0;
        cfg
    }

    fn make_snap(
        chain: u8,
        chip_difficulty: u32,
        chips: [ChipStats; EXPECTED_CHIPS_ON_CHAIN],
    ) -> ChainSnapshot {
        ChainSnapshot {
            chain,
            running: true,
            ramping: false,
            hashing: true,
            chip_count: EXPECTED_CHIPS_ON_CHAIN,
            chip_difficulty,
            die_temp_c: Some(60.0),
            pcb_temp_c: Some(45.0),
            chips,
        }
    }

    /// Expected valid nonces per chip at the tuning difficulty.
    fn clean_nonces_per_chip(freq_mhz: u32, window_secs: f64) -> f64 {
        expected_chip_nonces(freq_mhz, TUNING_CHIP_DIFFICULTY, window_secs).max(1.0)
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
        /// Every ticket difficulty the tuner asked for, in order.
        difficulties: Vec<u32>,
        /// Chip difficulty the chain ended on.
        difficulty: u32,
        /// Board restarts the tuner asked for.
        restarts: usize,
    }

    /// Drive the tuner with 2 s ticks until locked (or `max_ticks`).
    /// `behavior(v, chip_freq, in_stage2, chip, dt) -> (nonce_factor, dupes, errors)`
    /// returns the fraction of nominal nonces produced plus error counts for
    /// the elapsed tick. Nonces are emitted at the chip difficulty the tuner
    /// last asked for, starting from the normal difficulty of 64.
    fn run_sim<F>(tuner: &mut Autotuner, chain: u8, max_ticks: usize, mut behavior: F) -> SimOutcome
    where
        F: FnMut(u32, u32, bool, usize, f64) -> (f64, u64, u64),
    {
        let mut out = SimOutcome {
            voltage_mv: 0,
            chip_freqs: [0; EXPECTED_CHIPS_ON_CHAIN],
            stage1_points: Vec::new(),
            difficulties: Vec::new(),
            difficulty: 64,
            restarts: 0,
        };
        let mut down = 0;
        let mut chips = [ChipStats::default(); EXPECTED_CHIPS_ON_CHAIN];
        // Stagger chips so rounding does not line up across the chain.
        let mut frac: [f64; EXPECTED_CHIPS_ON_CHAIN] =
            std::array::from_fn(|i| i as f64 / EXPECTED_CHIPS_ON_CHAIN as f64);
        let mut emitted: [u64; EXPECTED_CHIPS_ON_CHAIN] =
            std::array::from_fn(|i| frac[i].round() as u64);
        let dt = 2.0;
        for _ in 0..max_ticks {
            if tuner.stage() == AutotunerStage::Locked {
                break;
            }
            let in_s1 = tuner.stage() == AutotunerStage::Stage1ChainSweep;
            let mut snap = make_snap(chain, out.difficulty, chips);
            snap.hashing = down == 0;
            for a in tuner.tick(Duration::from_secs(2), &[snap]) {
                match a {
                    TuneAction::SetChainVoltage { voltage_mv, .. } => out.voltage_mv = voltage_mv,
                    TuneAction::SetChainFreq { freq_mhz, .. } => {
                        out.chip_freqs = [freq_mhz; EXPECTED_CHIPS_ON_CHAIN];
                        if in_s1 {
                            out.stage1_points.push((out.voltage_mv, freq_mhz));
                        }
                    }
                    TuneAction::SetChipFreq { chip, freq_mhz, .. } => {
                        out.chip_freqs[usize::from(chip)] = freq_mhz;
                    }
                    TuneAction::SetChipDifficulty { difficulty, .. } => {
                        out.difficulty = difficulty;
                        out.difficulties.push(difficulty);
                    }
                    TuneAction::RestartChain { start_freq_mhz, .. } => {
                        // Off for 60 s, then about 10 s of bring-up, back at
                        // the configured voltage and the start clock.
                        out.restarts += 1;
                        down = 35;
                        out.voltage_mv = tuner.chains[&chain].stage1.restart_mv;
                        out.chip_freqs = [start_freq_mhz; EXPECTED_CHIPS_ON_CHAIN];
                        out.difficulty = 64;
                    }
                }
            }
            if down > 0 {
                down -= 1;
                continue;
            }
            let in_s2 = tuner.stage() == AutotunerStage::Stage2ChipTrim;
            for (idx, c) in chips.iter_mut().enumerate() {
                let f = out.chip_freqs[idx];
                let (factor, d, e) = behavior(out.voltage_mv, f, in_s2, idx, dt);
                // Emit rounded cumulative counts so each window sees close to
                // the expected nonce count (no per-tick floor bias).
                frac[idx] += expected_chip_nonces(f.max(1), out.difficulty, dt) * factor;
                let target = frac[idx].round() as u64;
                if target > emitted[idx] {
                    c.valid_nonces += target - emitted[idx];
                    emitted[idx] = target;
                }
                c.duplicates += d;
                c.hw_errors += e;
            }
        }
        out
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

    /// One chain at `(v, f)` for a single averaged window of `nonces`.
    fn point(v: u32, f: u32, ratio: f64, nonces: u64) -> PointStats {
        let nominal = nominal_chain_ths(63, f);
        PointStats {
            voltage_mv: v,
            freq_mhz: f,
            ths_sum: nominal * ratio,
            windows: 1,
            nonces,
            nominal_ths: nominal,
            rejected: false,
        }
    }

    fn start(cfg: AutotunerConfig, chain: u8, v: u32, f: u32) -> Autotuner {
        Autotuner::start_tuning(cfg, &[(chain, EXPECTED_CHIPS_ON_CHAIN, v, f)]).unwrap()
    }

    #[test]
    fn rig_power_model_is_the_shared_structured_model() {
        // The tuner scores with exactly the dashboard's power model.
        let dc = chain_dc_w(63, 8_200, 450.0);
        assert!((dc - s9_power::chain_dc_watts(8.2, 63.0, 63.0 * 450.0)).abs() < 1e-9);
        // The live wall-meter case: 8.10/450, 8.20/375, 8.10/500 MHz with
        // fans at 100 % drew about 717 W.
        let chains = chain_dc_w(63, 8_100, 450.0)
            + chain_dc_w(63, 8_200, 375.0)
            + chain_dc_w(63, 8_100, 500.0);
        let rig = s9_power::wall_watts(chains + s9_power::shared_dc_watts(100));
        assert!((710.0..=725.0).contains(&rig), "modeled rig wall {rig}");

        // Rig scoring: the shared overhead makes a slow chain less efficient
        // even when its hashrate falls exactly with its clock.
        let ctx = RigContext {
            other_dc_w: 2.0 * dc,
            other_ths: 2.0 * nominal_chain_ths(63, 450),
            shared_dc_w: s9_power::shared_dc_watts(80),
        };
        let hi = point_j_per_th(&ctx, 63, &point(8_200, 450, 1.0, 1_000_000));
        let lo = point_j_per_th(&ctx, 63, &point(8_200, 350, 1.0, 1_000_000));
        assert!(lo > hi, "low clock should cost rig J/TH: {lo} vs {hi}");
    }

    #[test]
    fn scoring_uses_lower_confidence_bound() {
        let ctx = RigContext::default();
        let j = |p: &PointStats| point_j_per_th(&ctx, 63, p);
        // ratio - 1 sigma: 1.00 with 10,000 nonces scores as 0.99 of nominal.
        let p = point(8_100, 450, 1.0, 10_000);
        assert!((p.lcb_ths() / p.nominal_ths - 0.99).abs() < 1e-9);
        // A noisier point at the same ratio scores worse, never better.
        assert!(j(&point(8_100, 450, 1.0, 2_500)) > j(&p));
        // A measured shortfall always costs.
        assert!(j(&point(8_100, 450, 0.95, 10_000)) > j(&p));
        // Clean is judged against the chain's own reference yield.
        let cfg = test_config(AutotuneMode::Efficiency, PathBuf::from("/boot/t.conf"));
        let weak = point(8_100, 450, 0.93, 10_000);
        assert!(!weak.clean(&cfg, 1.0));
        assert!(weak.clean(&cfg, 0.94));
    }

    #[test]
    fn stage1_descends_to_floor_then_ascends_and_confirms_winner() {
        let (tmp_dir, profile_path) = tmp_profile("s1-descent");
        let mut cfg = test_config(AutotuneMode::Efficiency, profile_path);
        cfg.max_ascent_steps = 4;
        let mut tuner = start(cfg, 6, 8_200, 450);
        let out = run_sim(&mut tuner, 6, 20_000, |_, _, _, _, _| (1.0, 0, 0));
        assert_eq!(
            &out.stage1_points[..3],
            &[(8_200, 450), (8_100, 450), (8_000, 450)],
            "baseline first, then a constant-frequency voltage descent"
        );
        assert!(out.stage1_points.contains(&(8_000, 475)), "ascent at floor");
        assert_eq!(tuner.stage(), AutotunerStage::Locked);
        assert_eq!(out.voltage_mv, 8_000);
        assert!(out.chip_freqs.iter().all(|&f| f == 475));
        // The winner was found last in its lane, yet it is still confirmed
        // on fresh windows after the restart before the confirmations.
        let st = &tuner.chains[&6];
        let winner = find_result(&st.stage1.results, (8_000, 475)).unwrap();
        assert!(winner.windows >= 2, "winner windows {}", winner.windows);
        assert_eq!(
            out.restarts, 2,
            "one restart before the sweep, one before confirming"
        );
        assert!(out.stage1_points.len() <= 18, "{:?}", out.stage1_points);
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn tuning_difficulty_is_lowered_then_restored_on_lock() {
        let (tmp_dir, profile_path) = tmp_profile("diff");
        let cfg = test_config(AutotuneMode::Efficiency, profile_path);
        assert_eq!(cfg.tuning_chip_difficulty, TUNING_CHIP_DIFFICULTY);
        let mut tuner = start(cfg, 6, 8_200, 450);
        let out = run_sim(&mut tuner, 6, 20_000, |_, _, _, _, _| (1.0, 0, 0));
        assert_eq!(tuner.stage(), AutotunerStage::Locked);
        // Asked again after the restart before the confirmations (a board
        // comes back at the normal difficulty).
        assert_eq!(out.difficulties, vec![16, 16, 64]);
        assert_eq!(out.difficulty, 64);
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn tuning_difficulty_is_restored_when_a_chain_stops_hashing() {
        let (tmp_dir, profile_path) = tmp_profile("diff-abort");
        let cfg = test_config(AutotuneMode::Efficiency, profile_path);
        let mut tuner = start(cfg, 6, 8_200, 450);
        let mut snap = make_snap(6, 64, [ChipStats::default(); EXPECTED_CHIPS_ON_CHAIN]);
        let mut asked = Vec::new();
        for i in 0..1_000 {
            // Back from the restart before the sweep, then it stops.
            snap.hashing = i < 10;
            for a in tuner.tick(Duration::from_secs(2), std::slice::from_ref(&snap)) {
                if let TuneAction::SetChipDifficulty { difficulty, .. } = a {
                    asked.push(difficulty);
                }
            }
            if tuner.stage() == AutotunerStage::Locked {
                break;
            }
        }
        assert_eq!(tuner.stage(), AutotunerStage::Locked);
        assert_eq!(asked, vec![16, 64], "aborted tune restores difficulty");
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn stage1_stops_descent_at_brownout_and_tries_one_fallback() {
        let (tmp_dir, profile_path) = tmp_profile("s1-brownout");
        let mut cfg = test_config(AutotuneMode::Efficiency, profile_path);
        cfg.max_ascent_steps = 4;
        let mut tuner = start(cfg, 6, 8_200, 450);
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
    fn production_tune_uses_fine_grid_and_is_time_bounded() {
        let (tmp_dir, profile_path) = tmp_profile("s-duration");
        let cfg = AutotunerConfig::for_mode(
            AutotunePolicy::Force,
            AutotuneMode::Efficiency,
            profile_path,
            crate::board::antminer_s9::thermal::DEFAULT_TARGET_C,
            64,
        );
        assert_eq!((cfg.voltage_step_mv, cfg.ascent_step_khz), (50, 12_500));
        let step1 = ascent_freq(&cfg, 450, 1);
        let mut tuner = start(cfg, 6, 8_200, 450);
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
        assert!(out.stage1_points.contains(&(8_150, 450)), "50 mV descent");
        assert!(out.stage1_points.contains(&(MIN_VOLTAGE_MV, 450)));
        assert!(
            out.stage1_points.contains(&(MIN_VOLTAGE_MV, step1)),
            "12.5 MHz ascent step"
        );
        assert_eq!(out.voltage_mv, MIN_VOLTAGE_MV);
        assert!(minutes < 90.0, "tune took {minutes:.1} min");
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn ascent_continues_through_a_regression_within_noise() {
        let (tmp_dir, profile_path) = tmp_profile("s1-noise-lane");
        let mut cfg = test_config(AutotuneMode::Efficiency, profile_path);
        cfg.max_ascent_steps = 6;
        cfg.ascent_step_khz = 12_500;
        cfg.max_freq_mhz = 500;
        let mut tuner = start(cfg, 6, 8_000, 450);
        // One step up looks 1 % short (within noise); the next is clean.
        let out = run_sim(&mut tuner, 6, 20_000, |_, f, _, _, _| {
            if f > 450 && f < 470 {
                (0.99, 0, 0)
            } else {
                (1.0, 0, 0)
            }
        });
        assert!(
            out.stage1_points.contains(&(8_000, 475)),
            "{:?}",
            out.stage1_points
        );
        assert!(out.chip_freqs[0] >= 475, "winner {}", out.chip_freqs[0]);
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn stage1_respects_rig_power_cap() {
        let (tmp_dir, profile_path) = tmp_profile("s1-cap");
        let mut cfg = test_config(AutotuneMode::Efficiency, profile_path);
        cfg.max_ascent_steps = 4;
        let wall = |f: f64| {
            s9_power::wall_watts(
                chain_dc_w(63, 8_000, f) + s9_power::shared_dc_watts(DEFAULT_FAN_DUTY_PERCENT),
            )
        };
        // Cap between the modeled 8.0 V / 450 MHz and 475 MHz draws.
        cfg.max_rig_wall_w = (wall(450.0) + wall(475.0)) / 2.0;
        let mut tuner = start(cfg, 6, 8_200, 450);
        let out = run_sim(&mut tuner, 6, 20_000, |_, _, _, _, _| (1.0, 0, 0));
        assert!(!out.stage1_points.iter().any(|&(_, f)| f > 450));
        assert_eq!((out.voltage_mv, out.chip_freqs[0]), (8_000, 450));
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn stage1_rejects_on_error_rate_not_single_stray_duplicate() {
        let (tmp_dir, profile_path) = tmp_profile("s1-rate");
        let mut cfg = test_config(AutotuneMode::Efficiency, profile_path);
        cfg.max_chip_nudge_up_mhz = 0;
        let mut tuner = start(cfg, 6, 8_200, 450);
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
        assert!(p.usable(), "single stray duplicate must not reject");
        assert_eq!(tuner.stage(), AutotunerStage::Locked);
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    /// Run a tune where chip 3 duplicates at `rate` of the chain's nonces
    /// at 8.1 V / 450 MHz, returning whether that point stayed usable.
    fn duplicate_rate_point_usable(name: &str, every_ticks: u32, dupes: u64) -> bool {
        let (tmp_dir, profile_path) = tmp_profile(name);
        let cfg = test_config(AutotuneMode::Efficiency, profile_path);
        let mut tuner = start(cfg, 6, 8_200, 450);
        let counter = std::cell::Cell::new(0u32);
        run_sim(&mut tuner, 6, 20_000, |v, f, _, idx, _| {
            if v == 8_100 && f == 450 && idx == 3 {
                let c = counter.get();
                counter.set(c + 1);
                return (1.0, u64::from(c.is_multiple_of(every_ticks)) * dupes, 0);
            }
            (1.0, 0, 0)
        });
        let usable = find_result(&tuner.chains[&6].stage1.results, (8_100, 450))
            .expect("measured")
            .usable();
        let _ = fs::remove_dir_all(&tmp_dir);
        usable
    }

    #[test]
    fn duplicate_rate_above_half_percent_rejects() {
        // About 94 chain nonces per 2 s tick at 450 MHz and difficulty 16.
        assert!(!duplicate_rate_point_usable("dupe-hi", 4, 3), "~0.8 %");
        assert!(duplicate_rate_point_usable("dupe-lo", 4, 1), "~0.27 %");
    }

    #[test]
    fn weak_chain_gets_boost_lane_when_it_improves_rig_efficiency() {
        let (tmp_dir, profile_path) = tmp_profile("s1-boost");
        let mut cfg = test_config(AutotuneMode::Efficiency, profile_path);
        cfg.max_voltage_mv = 8_300;
        cfg.boost_max_voltage_mv = 8_300;
        cfg.max_ascent_steps = 4;
        let mut tuner = start(cfg, 6, 8_100, 450);
        // Below 8.2 V the chain loses 5 % of its cores; at 8.2 V it is whole.
        let out = run_sim(&mut tuner, 6, 30_000, |v, _, _, _, _| {
            if v < 8_200 { (0.95, 0, 0) } else { (1.0, 0, 0) }
        });
        assert_eq!(tuner.stage(), AutotunerStage::Locked);
        assert!(out.stage1_points.iter().any(|&(v, _)| v == 8_200));
        assert_eq!(out.voltage_mv, 8_200, "{:?}", out.stage1_points);
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn weak_chain_boost_is_skipped_when_it_does_not_pay() {
        let (tmp_dir, profile_path) = tmp_profile("s1-boost-no");
        let mut cfg = test_config(AutotuneMode::Efficiency, profile_path);
        cfg.max_ascent_steps = 4;
        let mut tuner = start(cfg, 6, 8_100, 450);
        // Dead cores: 5 % short at every voltage.
        let out = run_sim(&mut tuner, 6, 30_000, |_, _, _, _, _| (0.95, 0, 0));
        assert_eq!(tuner.stage(), AutotunerStage::Locked);
        assert_eq!(out.voltage_mv, 8_000);
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn stage2_poisson_noise_on_healthy_chips_does_not_mass_trim() {
        let (tmp_dir, profile_path) = tmp_profile("s2-noise");
        let mut cfg = test_config(AutotuneMode::Efficiency, profile_path);
        cfg.max_chip_nudge_up_mhz = 0;
        let mut tuner = start(cfg, 6, 8_200, 450);
        let mut rng = Lcg(42);
        let out = run_sim(&mut tuner, 6, 20_000, |_, f, in_s2, _, dt| {
            if in_s2 {
                let lambda = clean_nonces_per_chip(f, dt);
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
    fn stage2_trims_faulty_chips_and_keeps_helpful_trial_trims() {
        let (tmp_dir, profile_path) = tmp_profile("s2-weak");
        let mut cfg = test_config(AutotuneMode::Efficiency, profile_path.clone());
        cfg.max_chip_nudge_up_mhz = 0;
        cfg.max_ascent_steps = 0;
        let mut tuner = start(cfg, 6, 8_000, 450);
        let out = run_sim(&mut tuner, 6, 20_000, |_, f, in_s2, idx, _| {
            if in_s2 && idx == 7 && f > 426 {
                (0.9, 2, 0) // dupes until trimmed two steps
            } else if in_s2 && idx == 19 && f >= 450 {
                (0.35, 0, 0) // weak at this clock, whole one step lower
            } else {
                (1.0, 0, 0)
            }
        });
        assert_eq!(tuner.stage(), AutotunerStage::Locked);
        assert!(
            out.chip_freqs[7] <= 426,
            "duping chip: {}",
            out.chip_freqs[7]
        );
        assert_eq!(out.chip_freqs[19], 438, "trial trim kept");
        assert_eq!(out.chip_freqs[0], 450);
        let trimmed = out.chip_freqs.iter().filter(|&&f| f < 450).count();
        assert_eq!(trimmed, 2, "only the two faulty chips trimmed");
        assert!(tuner.profile_saved());
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn stage2_probe_keeps_dead_core_chips_untrimmed() {
        let (tmp_dir, profile_path) = tmp_profile("s2-probe");
        let mut cfg = test_config(AutotuneMode::Efficiency, profile_path);
        cfg.max_chip_nudge_up_mhz = 0;
        let mut tuner = start(cfg, 6, 8_000, 450);
        let tried = std::cell::Cell::new(false);
        // Chip 5 has 40 % dead cores: low yield at every clock and voltage.
        let out = run_sim(&mut tuner, 6, 20_000, |_, f, in_s2, idx, _| {
            if in_s2 && idx == 5 {
                tried.set(tried.get() || f == 438);
                return (0.6, 0, 0);
            }
            (1.0, 0, 0)
        });
        assert_eq!(tuner.stage(), AutotunerStage::Locked);
        assert_eq!(out.chip_freqs[5], 450);
        assert!(!tried.get(), "probe-flagged chip must not even be trialled");
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn stage2_trial_trim_is_reverted_when_yield_does_not_rise() {
        let (tmp_dir, profile_path) = tmp_profile("s2-trial");
        let mut cfg = test_config(AutotuneMode::Efficiency, profile_path);
        cfg.max_chip_nudge_up_mhz = 0;
        let mut tuner = start(cfg, 6, 8_000, 450);
        let tried = std::cell::Cell::new(false);
        // Chip 5 is fine at the probe (8.2 V) but lags at the tuned voltage
        // whatever its clock, so a trim would buy nothing.
        let out = run_sim(&mut tuner, 6, 20_000, |v, f, in_s2, idx, _| {
            if in_s2 && idx == 5 && v < 8_200 {
                tried.set(tried.get() || f < 450);
                return (0.6, 0, 0);
            }
            (1.0, 0, 0)
        });
        assert_eq!(tuner.stage(), AutotunerStage::Locked);
        assert!(tried.get(), "lagging chip gets a trial trim");
        assert_eq!(out.chip_freqs[5], 450, "trial reverted");
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    /// Stage 1 behaviour pinning a chain at its start point: starving below
    /// `min_v` and short above 450 MHz.
    fn pinned_stage1(v: u32, f: u32, min_v: u32) -> f64 {
        if v < min_v {
            0.3
        } else if f > 450 {
            0.5
        } else {
            1.0
        }
    }

    #[test]
    fn stage2_nudges_strong_chips_one_step_above_the_floor() {
        let (tmp_dir, profile_path) = tmp_profile("s2-up");
        let mut cfg = test_config(AutotuneMode::Efficiency, profile_path);
        cfg.max_chip_nudge_up_mhz = 24;
        cfg.max_freq_mhz = 500;
        cfg.max_nudge_batch = 4;
        cfg.max_ascent_steps = 2;
        let mut tuner = start(cfg, 8, 8_200, 450);
        let out = run_sim(&mut tuner, 8, 20_000, |v, f, in_s2, idx, _| {
            if !in_s2 {
                return (pinned_stage1(v, f, 8_200), 0, 0);
            }
            if idx == 19 && f >= 450 {
                (0.35, 0, 0)
            } else if idx == 2 || idx == 5 {
                (1.15, 0, 0)
            } else {
                (1.0, 0, 0)
            }
        });
        assert_eq!(tuner.stage(), AutotunerStage::Locked);
        assert_eq!(out.voltage_mv, 8_200);
        assert_eq!(out.chip_freqs[19], 438);
        assert_eq!(out.chip_freqs[2], 462, "strong chip nudged one step");
        assert_eq!(out.chip_freqs[5], 462, "strong chip nudged one step");
        assert_eq!(out.chip_freqs[0], 450);
        let s2 = tuner.chains[&8].stage2.as_ref().unwrap();
        assert!(s2.pass <= 4, "bounded passes: {}", s2.pass);
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn stage2_nudges_several_verified_steps_at_the_floor() {
        let (tmp_dir, profile_path) = tmp_profile("s2-floor");
        let mut cfg = test_config(AutotuneMode::Efficiency, profile_path);
        cfg.max_chip_nudge_up_mhz = 48;
        cfg.max_freq_mhz = 500;
        cfg.max_nudge_batch = 4;
        cfg.max_stage2_passes = 8;
        cfg.max_ascent_steps = 2;
        let mut tuner = start(cfg, 8, 8_000, 450);
        let out = run_sim(&mut tuner, 8, 40_000, |v, f, in_s2, idx, _| {
            if !in_s2 {
                return (pinned_stage1(v, f, 8_000), 0, 0);
            }
            match idx {
                2 => (1.15, 0, 0),
                5 if f > 474 => (1.0, 3, 0), // fails beyond +24 MHz
                5 => (1.15, 0, 0),
                _ => (1.0, 0, 0),
            }
        });
        assert_eq!(tuner.stage(), AutotunerStage::Locked);
        assert_eq!(out.voltage_mv, 8_000);
        assert!(
            (474..=498).contains(&out.chip_freqs[2]),
            "several steps: {}",
            out.chip_freqs[2]
        );
        assert!(out.chip_freqs[2] > 462, "more than one step at the floor");
        assert_eq!(out.chip_freqs[5], 474, "failed nudge rolled back");
        assert_eq!(out.chip_freqs[0], 450);
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn final_guard_reverts_when_stage2_loses_hashrate() {
        let (tmp_dir, profile_path) = tmp_profile("s2-guard");
        let cfg = test_config(AutotuneMode::Efficiency, profile_path.clone());
        let mut tuner = start(cfg, 7, 8_000, 450);
        // Chip 19 is weak and gets trimmed, but once any chip is trimmed the
        // shared voltage domain drags every chip down by 30 %, so the trimmed
        // profile ends far below the Stage 1 winner and must be reverted.
        let trimmed = std::cell::Cell::new(false);
        let out = run_sim(&mut tuner, 7, 20_000, |_, f, in_s2, idx, _| {
            if in_s2 && idx == 19 && f < 450 {
                trimmed.set(true);
            }
            if in_s2 && trimmed.get() {
                return (0.7, 0, 0);
            }
            if in_s2 && idx == 19 && f >= 450 {
                return (0.35, 0, 0);
            }
            (1.0, 0, 0)
        });
        assert_eq!(tuner.stage(), AutotunerStage::Locked);
        assert!(trimmed.get());
        let winner = tuner.chains[&7].stage1.winner.unwrap();
        assert_eq!((out.voltage_mv, out.chip_freqs[0]), winner);
        assert!(out.chip_freqs.iter().all(|&f| f == winner.1));
        let loaded = TuneProfile::load(&profile_path).unwrap();
        assert_eq!(loaded.chains[&7].base_freq_mhz, winner.1);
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
                .tick(Duration::from_secs(30), &[make_snap(6, 64, chips)])
                .is_empty()
        );
    }

    /// A saved profile for chain 6: 7950 mV, 463 MHz, chip 3 at 475 MHz.
    fn saved_profile() -> TuneProfile {
        let mut chip_freqs = BTreeMap::new();
        chip_freqs.insert(3, 475);
        let mut chains = BTreeMap::new();
        chains.insert(
            6,
            ChainProfile {
                voltage_mv: 7_950,
                base_freq_mhz: 463,
                chip_freqs,
            },
        );
        TuneProfile {
            version: PROFILE_VERSION,
            mode: AutotuneMode::Efficiency,
            chains,
            created_unix: None,
        }
    }

    /// A mocked hashboard for saved-profile starts. Chips 10-19 can go
    /// wrong: below `fails_below_mv`, or from the start with `stuck`. Wrong
    /// chips stay wrong until a restart numbered `cure_at` or later (0:
    /// none clears them), like chips that lost their state until a power
    /// cycle. With `lost_mask` they report their nonces below the ticket
    /// target, otherwise they go silent.
    struct MockBoard {
        chain: u8,
        fails_below_mv: u32,
        stuck: bool,
        lost_mask: bool,
        cure_at: u8,
        /// Share of its expected nonces every chip gives at (tick, voltage).
        share: fn(usize, u32) -> f64,
        /// Ticks at which the chain has no work (not hashing).
        idle: fn(usize) -> bool,
        /// Chips that give only this share of their nonces (marginal or
        /// silent chips) below `shares_below_mv`, and with
        /// `shares_until_restart` only until the first restart.
        chip_shares: Vec<(usize, f64)>,
        shares_below_mv: u32,
        shares_until_restart: bool,
        /// Tick from which `chip_shares` apply (0 = from the start).
        shares_from_tick: usize,
        /// Seed for Poisson counting noise on every chip; 0 = no noise.
        noise_seed: u64,
        /// Tick from which chips 10-19 go wrong while hashing.
        stuck_from_tick: usize,
        restarts: Vec<(Duration, u32)>,
        /// Voltage a restart brings the board back at (its configured one).
        restart_mv: u32,
        /// From this restart on (counting from 1) the board never comes
        /// back; 0 = always comes back.
        never_back_from: usize,
        /// Model the hash loop's start ramp: every start and restart begins
        /// at 300 MHz and steps 50 MHz per 10 s (5 ticks) to its clock.
        ramp: bool,
        /// Clock the running ramp goes to, and ticks held at this step.
        ramp_target: Option<u32>,
        ramp_held: u32,
        v: u32,
        freqs: [u32; EXPECTED_CHIPS_ON_CHAIN],
        difficulty: u32,
        down_ticks: u32,
        chips: [ChipStats; EXPECTED_CHIPS_ON_CHAIN],
        frac: [f64; EXPECTED_CHIPS_ON_CHAIN],
        log: Vec<(usize, TuneAction)>,
    }

    fn board(chain: u8) -> MockBoard {
        MockBoard {
            chain,
            fails_below_mv: 0,
            stuck: false,
            lost_mask: false,
            cure_at: 0,
            share: |_, _| 1.0,
            idle: |_| false,
            chip_shares: Vec::new(),
            shares_below_mv: u32::MAX,
            shares_until_restart: false,
            shares_from_tick: 0,
            noise_seed: 0,
            stuck_from_tick: usize::MAX,
            restarts: Vec::new(),
            restart_mv: 8_200,
            never_back_from: 0,
            ramp: false,
            ramp_target: None,
            ramp_held: 0,
            v: 8_200,
            freqs: [450; EXPECTED_CHIPS_ON_CHAIN],
            difficulty: 64,
            down_ticks: 0,
            chips: [ChipStats::default(); EXPECTED_CHIPS_ON_CHAIN],
            frac: [0.0; EXPECTED_CHIPS_ON_CHAIN],
            log: Vec::new(),
        }
    }

    impl MockBoard {
        fn snapshot(&self, t: usize) -> ChainSnapshot {
            let mut s = make_snap(self.chain, self.difficulty, self.chips);
            s.hashing = self.down_ticks == 0 && !(self.idle)(t);
            s.ramping = self.ramp_target.is_some();
            s
        }

        fn apply(&mut self, t: usize, a: TuneAction) {
            match a {
                TuneAction::SetChainVoltage { voltage_mv, .. } => self.v = voltage_mv,
                TuneAction::SetChainFreq { freq_mhz, .. } => {
                    self.freqs = [freq_mhz; EXPECTED_CHIPS_ON_CHAIN];
                }
                TuneAction::SetChipFreq { chip, freq_mhz, .. } => {
                    self.freqs[usize::from(chip)] = freq_mhz;
                }
                TuneAction::SetChipDifficulty { difficulty, .. } => self.difficulty = difficulty,
                TuneAction::RestartChain {
                    off,
                    start_freq_mhz,
                    ..
                } => {
                    self.restarts.push((off, start_freq_mhz));
                    // Supply off, then about 10 s of bring-up.
                    self.down_ticks = (off.as_secs() / 2 + 5) as u32;
                    if self.never_back_from > 0 && self.restarts.len() >= self.never_back_from {
                        self.down_ticks = u32::MAX;
                    }
                    self.v = self.restart_mv;
                    self.freqs = [start_freq_mhz; EXPECTED_CHIPS_ON_CHAIN];
                    if self.ramp {
                        self.start_ramp(start_freq_mhz);
                    }
                    self.difficulty = 64;
                    if self.cure_at > 0 && self.restarts.len() >= usize::from(self.cure_at) {
                        self.stuck = false;
                    }
                }
            }
            self.log.push((t, a));
        }

        /// Starts the hash loop's ramp to `target` MHz.
        fn start_ramp(&mut self, target: u32) {
            let start = target.min(super::super::thread::RAMP_START_MHZ);
            self.freqs = [start; EXPECTED_CHIPS_ON_CHAIN];
            self.ramp_target = (start < target).then_some(target);
            self.ramp_held = 0;
        }

        /// One 2 s tick of hashing.
        fn hash(&mut self, t: usize) {
            if self.down_ticks > 0 {
                self.down_ticks -= 1;
                return;
            }
            if (self.idle)(t) {
                return;
            }
            if let Some(target) = self.ramp_target {
                self.ramp_held += 1;
                if self.ramp_held >= 5 {
                    let next = (self.freqs[0] + 50).min(target);
                    self.freqs = [next; EXPECTED_CHIPS_ON_CHAIN];
                    self.ramp_held = 0;
                    if next == target {
                        self.ramp_target = None;
                    }
                }
            }
            if self.v < self.fails_below_mv
                || (t == self.stuck_from_tick && self.restarts.is_empty())
            {
                self.stuck = true;
            }
            let share = (self.share)(t, self.v);
            for i in 0..EXPECTED_CHIPS_ON_CHAIN {
                let f = self.freqs[i];
                if self.stuck && (10..20).contains(&i) {
                    if self.lost_mask {
                        self.chips[i].below_target += expected_chip_nonces(f, 1, 2.0) as u64;
                    }
                    continue;
                }
                let shares_on = self.v < self.shares_below_mv
                    && t >= self.shares_from_tick
                    && !(self.shares_until_restart && !self.restarts.is_empty());
                let chip_share = self
                    .chip_shares
                    .iter()
                    .find(|&&(c, _)| shares_on && c == i)
                    .map_or(1.0, |&(_, s)| s);
                let mean = expected_chip_nonces(f, self.difficulty, 2.0) * share * chip_share;
                if self.noise_seed != 0 {
                    self.chips[i].valid_nonces += self.poisson(mean);
                    continue;
                }
                self.frac[i] += mean;
                let whole = self.frac[i].floor();
                self.chips[i].valid_nonces += whole as u64;
                self.frac[i] -= whole;
            }
        }

        /// A Poisson draw (Knuth) from a small xorshift generator, so the
        /// noise is the same on every run of the test.
        fn poisson(&mut self, mean: f64) -> u64 {
            let limit = (-mean).exp();
            let mut p = 1.0;
            let mut k = 0;
            loop {
                self.noise_seed ^= self.noise_seed << 13;
                self.noise_seed ^= self.noise_seed >> 7;
                self.noise_seed ^= self.noise_seed << 17;
                p *= (self.noise_seed >> 11) as f64 / (1u64 << 53) as f64;
                if p <= limit {
                    return k;
                }
                k += 1;
            }
        }

        fn voltages(&self) -> Vec<u32> {
            self.log
                .iter()
                .filter_map(|&(_, a)| match a {
                    TuneAction::SetChainVoltage { voltage_mv, .. } => Some(voltage_mv),
                    _ => None,
                })
                .collect()
        }
    }

    /// A board that models the start ramp, starting at program start.
    fn ramped(chain: u8, mhz: u32) -> MockBoard {
        let mut b = board(chain);
        b.ramp = true;
        b.start_ramp(mhz);
        b
    }

    /// Ticks the tuner over `boards` for `ticks` 2 s ticks from tick
    /// `from`. Returns the first tick after which the tuner was locked.
    fn drive(
        tuner: &mut Autotuner,
        boards: &mut [MockBoard],
        from: usize,
        ticks: usize,
    ) -> Option<usize> {
        let mut locked_at = None;
        for t in from..from + ticks {
            let snaps: Vec<ChainSnapshot> = boards.iter().map(|b| b.snapshot(t)).collect();
            for a in tuner.tick(Duration::from_secs(2), &snaps) {
                let chain = match a {
                    TuneAction::SetChainVoltage { chain, .. }
                    | TuneAction::SetChainFreq { chain, .. }
                    | TuneAction::SetChipFreq { chain, .. }
                    | TuneAction::SetChipDifficulty { chain, .. }
                    | TuneAction::RestartChain { chain, .. } => chain,
                };
                if let Some(b) = boards.iter_mut().find(|b| b.chain == chain) {
                    b.apply(t, a);
                }
            }
            if locked_at.is_none() && tuner.stage() == AutotunerStage::Locked {
                locked_at = Some(t);
            }
            for b in boards.iter_mut() {
                b.hash(t);
            }
        }
        locked_at
    }

    /// A saved profile for chains 6-8 (7950 mV, 463 MHz, chip 3 at 475 MHz)
    /// started from 8.2 V / 450 MHz.
    fn resume_tuner_for(name: &str, chains: &[u8]) -> (PathBuf, PathBuf, Autotuner) {
        let (dir, path) = tmp_profile(name);
        let cfg = test_config(AutotuneMode::Efficiency, path.clone());
        let mut profile = saved_profile();
        let cp = profile.chains[&6].clone();
        for &c in chains {
            profile.chains.insert(c, cp.clone());
        }
        let starts: Vec<_> = chains
            .iter()
            .map(|&c| (c, EXPECTED_CHIPS_ON_CHAIN, 8_200, 450))
            .collect();
        let tuner = Autotuner::resume_profile(cfg, &starts, &profile);
        (dir, path, tuner)
    }

    fn chain_status(tuner: &Autotuner, chain: u8) -> AutotunerChainStatus {
        tuner
            .status()
            .chains
            .into_iter()
            .find(|c| c.chain == chain)
            .expect("chain status")
    }

    fn state_of(tuner: &Autotuner, chain: u8) -> String {
        chain_status(tuner, chain).resume_state.unwrap_or_default()
    }

    #[test]
    fn healthy_start_sets_clocks_at_baseline_then_steps_down_and_holds() {
        let (_dir, path, mut tuner) = resume_tuner_for("resume-healthy", &[6]);
        let st = chain_status(&tuner, 6);
        assert_eq!(tuner.status().stage, "resuming");
        assert_eq!(st.stage, "resuming");
        assert_eq!(st.resume_state.as_deref(), Some("walking"));
        assert_eq!(st.saved_voltage_v, Some(7.95));
        assert_eq!(st.voltage_v, 8.2);

        let mut boards = [board(6)];
        drive(&mut tuner, &mut boards, 0, 450);
        let log = &boards[0].log;
        let pos =
            |f: &dyn Fn(&TuneAction) -> bool| log.iter().position(|(_, a)| f(a)).expect("action");
        // Tuning difficulty, then the saved clocks at 8.2 V, then the
        // voltage one step at a time, then the normal difficulty.
        let diff16 = pos(&|a| matches!(a, TuneAction::SetChipDifficulty { difficulty: 16, .. }));
        let clocks = pos(&|a| matches!(a, TuneAction::SetChainFreq { .. }));
        let volts = pos(&|a| matches!(a, TuneAction::SetChainVoltage { .. }));
        let diff64 = pos(&|a| matches!(a, TuneAction::SetChipDifficulty { difficulty: 64, .. }));
        assert!(diff16 < clocks && clocks < volts && volts < diff64);
        assert!(!log[volts..].iter().any(|(_, a)| matches!(
            a,
            TuneAction::SetChainFreq { .. } | TuneAction::SetChipFreq { .. }
        )));
        assert_eq!(boards[0].voltages(), vec![8_100, 8_000, 7_950]);
        assert_eq!(
            (boards[0].v, boards[0].freqs[0], boards[0].freqs[3]),
            (7_950, 463, 475)
        );
        assert!(boards[0].restarts.is_empty());
        let st = chain_status(&tuner, 6);
        assert_eq!(tuner.status().stage, "locked");
        assert!(st.locked);
        assert_eq!(st.resume_state.as_deref(), Some("held"));
        assert_eq!(st.resume_reason, None);
        assert!(!path.exists(), "the profile must not be rewritten");
    }

    /// A v4-style profile: three chains at 7.95 V with per-chip overrides.
    fn v4_style_profile_text() -> String {
        format!(
            "# Mujina Antminer S9 Autotuner Profile\nversion={PROFILE_VERSION}\nmode=efficiency\n\
             created_unix=1800000000\n\
             chain.6.voltage_mv=7950\nchain.6.freq_mhz=463\n\
             chain.6.chip.3.freq_mhz=475\nchain.6.chip.12.freq_mhz=438\n\
             chain.7.voltage_mv=7950\nchain.7.freq_mhz=375\n\
             chain.8.voltage_mv=7950\nchain.8.freq_mhz=463\nchain.8.chip.60.freq_mhz=425\n"
        )
    }

    #[test]
    fn a_v4_style_profile_walks_to_the_saved_settings_without_a_tune() {
        let profile = TuneProfile::parse(&v4_style_profile_text()).unwrap();
        let (_dir, path) = tmp_profile("resume-v4");
        profile.save_atomic(&path).unwrap();
        let before = std::fs::read_to_string(&path).unwrap();
        // autotune=auto takes this path when the profile covers every board.
        assert!(profile.covers_chains(&[6, 7, 8]));
        let cfg = test_config(AutotuneMode::Efficiency, path.clone());
        let starts = [
            (6, EXPECTED_CHIPS_ON_CHAIN, 8_200, 450),
            (7, EXPECTED_CHIPS_ON_CHAIN, 8_200, 375),
            (8, EXPECTED_CHIPS_ON_CHAIN, 8_200, 450),
        ];
        let mut tuner = Autotuner::resume_profile(cfg, &starts, &profile);
        assert_eq!(tuner.status().stage, "resuming");
        let mut boards = [board(6), board(7), board(8)];
        drive(&mut tuner, &mut boards, 0, 450).expect("locked");
        assert_eq!(tuner.stage(), AutotunerStage::Locked);
        for b in &boards {
            assert_eq!(b.v, 7_950, "J{}", b.chain);
            assert!(b.restarts.is_empty());
            assert_eq!(state_of(&tuner, b.chain), "held");
            // No tune: never a Stage 1 voltage above the configured one.
            assert!(b.voltages().iter().all(|&v| v < 8_200));
        }
        assert_eq!(
            (boards[0].freqs[0], boards[0].freqs[3], boards[0].freqs[12]),
            (463, 475, 438)
        );
        assert_eq!(boards[1].freqs[0], 375);
        assert_eq!((boards[2].freqs[0], boards[2].freqs[60]), (463, 425));
        // The profile file is never rewritten by a start.
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    }

    #[test]
    fn a_switched_off_board_keeps_its_saved_lines_in_every_profile() {
        let profile = TuneProfile::parse(&v4_style_profile_text()).unwrap();
        // J7 off: the profile still covers the boards that are on, so the
        // start walks to it instead of starting a tune.
        assert!(profile.covers_chains(&[6, 8]));
        let (_dir, path) = tmp_profile("resume-off");
        let cfg = test_config(AutotuneMode::Efficiency, path);
        let starts = [
            (6, EXPECTED_CHIPS_ON_CHAIN, 8_200, 450),
            (8, EXPECTED_CHIPS_ON_CHAIN, 8_200, 450),
        ];
        let mut tuner = Autotuner::resume_profile(cfg.clone(), &starts, &profile);
        let j7 = profile.chains[&7].clone();
        tuner.keep_chains(BTreeMap::from([(7, j7.clone())]));
        let mut boards = [board(6), board(8)];
        drive(&mut tuner, &mut boards, 0, 450).expect("locked");
        assert!(tuner.status().chains.iter().all(|c| c.chain != 7));
        assert_eq!(tuner.current_profile().chains.get(&7), Some(&j7));
        let kept = tuner.kept_profile().unwrap();
        assert_eq!(kept.chains.keys().copied().collect::<Vec<_>>(), [7]);

        // A fresh tune of the boards that are on saves J7's lines unchanged.
        let mut fresh = Autotuner::start_tuning(cfg, &starts).unwrap();
        fresh.keep_chains(kept.chains);
        assert_eq!(fresh.current_profile().chains.get(&7), Some(&j7));
        // Without switched-off boards nothing is kept.
        let plain = Autotuner::start_tuning(
            test_config(AutotuneMode::Efficiency, PathBuf::from("/unused")),
            &starts,
        )
        .unwrap();
        assert!(plain.kept_profile().is_none());
        assert!(!plain.current_profile().chains.contains_key(&7));
    }

    #[test]
    fn healthy_start_finishes_within_the_calculated_time() {
        let (_dir, _path, mut tuner) = resume_tuner_for("resume-time", &[6]);
        let cfg = test_config(AutotuneMode::Efficiency, PathBuf::from("/unused"));
        // Baseline, clocks and three voltage steps (settle + 60 s each), then
        // the settle + 300 s check, plus one 2 s tick to start each window.
        let secs = 5 * (cfg.settle_duration + RESUME_STEP_WINDOW).as_secs()
            + (cfg.settle_duration + cfg.verify_window).as_secs()
            + 6 * 2;
        let took = drive(&mut tuner, &mut [board(6)], 0, 450).expect("locked") as u64 * 2;
        assert!(
            took <= secs && took + 20 > secs,
            "took {took} s, calculated {secs} s"
        );
    }

    #[test]
    fn a_board_slow_at_baseline_restarts_before_walking_and_recovers_on_the_first() {
        let (_dir, _path, mut tuner) = resume_tuner_for("resume-first", &[6]);
        let mut b = board(6);
        b.stuck = true;
        b.lost_mask = true;
        b.cure_at = 1;
        let mut boards = [b];
        drive(&mut tuner, &mut boards, 0, 600);
        let b = &boards[0];
        // Restarted once at the configured clock with the short off time,
        // and no voltage step before that restart.
        assert_eq!(b.restarts, vec![(RESTART_OFF, 450)]);
        let restart_at = b
            .log
            .iter()
            .position(|(_, a)| matches!(a, TuneAction::RestartChain { .. }))
            .unwrap();
        assert!(
            !b.log[..restart_at]
                .iter()
                .any(|(_, a)| matches!(a, TuneAction::SetChainVoltage { .. }))
        );
        assert_eq!(b.voltages(), vec![8_100, 8_000, 7_950]);
        assert_eq!(state_of(&tuner, 6), "held");
    }

    #[test]
    fn the_restart_timeout_counts_from_when_the_supply_comes_back() {
        let (_dir, _path, mut tuner) = resume_tuner_for("resume-slow-up", &[6]);
        let mut b = board(6);
        b.stuck = true;
        b.lost_mask = true;
        b.cure_at = 1;
        let mut boards = [b];
        let mut t = 0;
        while boards[0].restarts.is_empty() {
            drive(&mut tuner, &mut boards, t, 1);
            t += 1;
        }
        // 60 s off, then a bring-up of 110 s: longer than 120 s in total,
        // but inside the bring-up limit counted after the supply is back.
        assert_eq!(RESTART_OFF, Duration::from_secs(60));
        boards[0].down_ticks = (60 + 110) / 2;
        drive(&mut tuner, &mut boards, t, 600);
        assert_eq!(boards[0].restarts.len(), 1);
        assert_eq!(state_of(&tuner, 6), "held");
    }

    /// Clocks the tuner set on `b`, in order.
    fn clock_log(b: &MockBoard) -> Vec<u32> {
        b.log
            .iter()
            .filter_map(|&(_, a)| match a {
                TuneAction::SetChainFreq { freq_mhz, .. } => Some(freq_mhz),
                _ => None,
            })
            .collect()
    }

    /// A log writer for tests: everything logged on this thread while
    /// `f` runs, without colours.
    fn capture_logs(f: impl FnOnce()) -> String {
        #[derive(Clone, Default)]
        struct Buf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buf = Buf::default();
        let writer = buf.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, f);
        let bytes = buf.0.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    /// The weak-chip lines of a log.
    fn weak_lines(log: &str) -> Vec<String> {
        log.lines()
            .filter(|l| l.contains(" weak chips at "))
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn every_checked_window_names_its_weak_chips_in_one_line() {
        let (_dir, _path, mut tuner) = resume_tuner_for("resume-weak-log", &[6]);
        // Chip 60 gives about 30 % from the start: weak at 8.20 V and on every
        // step, but one weak chip never restarts the board.
        let mut b = board(6);
        b.chip_shares = vec![(60, 0.3)];
        let mut boards = [b];
        let log = capture_logs(|| {
            drive(&mut tuner, &mut boards, 0, 450 + 2 * 155);
        });
        assert!(boards[0].restarts.is_empty());
        assert_eq!(state_of(&tuner, 6), "held");
        let lines = weak_lines(&log);
        let expected = [
            "J6 weak chips at 8.20 V / 450 MHz (configured-settings check), share of expected nonces: 60 (",
            "J6 weak chips at 8.20 V / 463 MHz (saved-clocks check), share of expected nonces: 60 (",
            "J6 weak chips at 8.10 V / 463 MHz (voltage step), share of expected nonces: 60 (",
            "J6 weak chips at 8.00 V / 463 MHz (voltage step), share of expected nonces: 60 (",
            "J6 weak chips at 7.95 V / 463 MHz (voltage step), share of expected nonces: 60 (",
            "J6 weak chips at 7.95 V / 463 MHz (final check), share of expected nonces: 60 (",
            "J6 weak chips at 7.95 V / 463 MHz (running check), share of expected nonces: 60 (",
            "J6 weak chips at 7.95 V / 463 MHz (running check), share of expected nonces: 60 (",
        ];
        assert_eq!(lines.len(), expected.len(), "{lines:#?}");
        for (line, want) in lines.iter().zip(expected) {
            assert!(line.contains(want), "{line}\nwanted: {want}");
        }
    }

    #[test]
    fn three_new_weak_chips_in_a_running_check_are_named_with_the_note_on_the_same_line() {
        let mut result = None;
        let log = capture_logs(|| {
            result = Some(watch_windows("weak-watch", &[], &[&[12, 40, 41]]));
        });
        let (_tuner, b, _) = result.unwrap();
        let lines = weak_lines(&log);
        assert_eq!(lines.len(), 1, "{lines:#?}");
        assert!(
            lines[0].contains(
                "J6 weak chips at 7.95 V / 463 MHz (running check), share of expected nonces: \
                 12 (0 %), 40 (0 %), 41 (0 %); 3 of them (12, 40, 41) were fine at the baseline: \
                 restarting only if the same chips are weak in the next window"
            ),
            "{}",
            lines[0]
        );
        assert!(b.restarts.is_empty());
    }

    #[test]
    fn a_healthy_start_logs_no_weak_chip_line() {
        let (_dir, _path, mut tuner) = resume_tuner_for("resume-weak-none", &[6]);
        let mut boards = [board(6)];
        let log = capture_logs(|| {
            drive(&mut tuner, &mut boards, 0, 600);
        });
        assert!(weak_lines(&log).is_empty(), "{log}");
    }

    #[test]
    fn the_walk_starts_no_window_until_the_start_ramp_is_done() {
        let (_dir, _path, mut tuner) = resume_tuner_for("resume-ramp", &[6]);
        let mut boards = [ramped(6, 450)];
        // 300, 350 and 400 MHz for 10 s each: the ramp ends at tick 14.
        drive(&mut tuner, &mut boards, 0, 15);
        assert!(boards[0].ramp_target.is_none());
        assert!(boards[0].log.is_empty(), "{:?}", boards[0].log);
        drive(&mut tuner, &mut boards, 15, 450).expect("locked");
        assert!(boards[0].log.iter().all(|&(t, _)| t >= 15));
        assert_eq!(boards[0].voltages(), vec![8_100, 8_000, 7_950]);
        assert_eq!(state_of(&tuner, 6), "held");
    }

    #[test]
    fn a_board_that_fails_its_baseline_twice_recovers_on_the_slow_restart_and_holds_7_95_volts() {
        // The test miner's J8: slow at 8.20 V from the start and after an
        // ordinary restart, fine after one that began at 300 MHz.
        let (_dir, _path, mut tuner) = resume_tuner_for("resume-second", &[6]);
        let mut b = ramped(6, 450);
        b.stuck = true;
        b.lost_mask = true;
        b.cure_at = 2;
        let mut boards = [b];
        drive(&mut tuner, &mut boards, 0, 800);
        let b = &boards[0];
        assert_eq!(b.restarts, vec![(RESTART_OFF, 450), (RESTART_OFF, 300)]);
        // Nothing during a restart's off time and start ramp (35 + 15 ticks).
        let first = b
            .log
            .iter()
            .position(|(_, a)| matches!(a, TuneAction::RestartChain { .. }))
            .unwrap();
        assert!(b.log[first + 1].0 >= b.log[first].0 + 50, "{:?}", b.log);
        // Checked clock steps at 8.2 V after the slow restart, then the
        // saved clocks, then the walk to the saved voltage, not the fallback.
        assert_eq!(clock_log(b), vec![350, 400, 450, 463]);
        assert_eq!(b.voltages(), vec![8_100, 8_000, 7_950]);
        assert_eq!((b.v, b.freqs[0]), (7_950, 463));
        let st = chain_status(&tuner, 6);
        assert_eq!(st.resume_state.as_deref(), Some("held"));
        assert_eq!(st.resume_reason, None);
        assert!(st.locked);
    }

    #[test]
    fn both_restart_budgets_used_up_end_at_baseline_with_the_walk_reason_and_no_more_restarts() {
        let (_dir, _path, mut tuner) = resume_tuner_for("resume-budgets", &[6]);
        // Needs the slow restart to come up, then loses chips below 8.15 V
        // every time (each later restart clears them again).
        let mut b = ramped(6, 450);
        b.stuck = true;
        b.lost_mask = true;
        b.cure_at = 2;
        b.fails_below_mv = 8_150;
        let mut boards = [b];
        drive(&mut tuner, &mut boards, 0, 1_500);
        let b = &boards[0];
        // Two baseline restarts, then two walk restarts: the second of each
        // kind is the slow one.
        assert_eq!(
            b.restarts,
            vec![
                (RESTART_OFF, 450),
                (RESTART_OFF, 300),
                (RESTART_OFF, 450),
                (RESTART_OFF, 300)
            ]
        );
        assert_eq!((b.v, b.freqs[0]), (8_200, 450));
        let st = chain_status(&tuner, 6);
        assert_eq!(st.resume_state.as_deref(), Some("baseline"));
        let reason = st.resume_reason.unwrap_or_default();
        assert!(reason.starts_with("at 8.10 V: "), "{reason}");
        assert!(!reason.contains("configured settings"), "{reason}");
        // Bounded over a long run.
        drive(&mut tuner, &mut boards, 1_500, 5_000);
        assert_eq!(boards[0].restarts.len(), 4);
        assert_eq!(tuner.stage(), AutotunerStage::Locked);
    }

    #[test]
    fn a_board_that_never_recovers_stops_after_two_restarts_while_the_others_finish() {
        let (_dir, _path, mut tuner) = resume_tuner_for("resume-never", &[6, 7, 8]);
        let mut j8 = board(8);
        j8.stuck = true;
        j8.lost_mask = true;
        let mut boards = [board(6), board(7), j8];
        drive(&mut tuner, &mut boards, 0, 700);
        for b in &boards[..2] {
            assert_eq!(b.voltages(), vec![8_100, 8_000, 7_950], "J{}", b.chain);
            assert!(b.restarts.is_empty());
            assert_eq!(state_of(&tuner, b.chain), "held");
        }
        let j8 = &boards[2];
        assert_eq!(j8.restarts.len(), 2);
        assert!(j8.voltages().is_empty());
        // Left at its configured clock, which hashes more than the low one.
        assert_eq!((j8.v, j8.freqs[0]), (8_200, 450));
        let st = chain_status(&tuner, 8);
        assert_eq!(st.resume_state.as_deref(), Some("below_expected"));
        let reason = st.resume_reason.unwrap_or_default();
        assert!(reason.contains("below the chip ticket target"), "{reason}");
        assert!(
            reason.ends_with(
                "Still below expected speed after the last restart. \
                 Turn the miner off at the wall for about a minute, then turn it back on."
            ),
            "{reason}"
        );
        // No restart loop.
        drive(&mut tuner, &mut boards, 700, 600);
        assert_eq!(boards[2].restarts.len(), 2);
        assert_eq!(tuner.stage(), AutotunerStage::Locked);
    }

    #[test]
    fn a_brownout_on_the_walk_restarts_the_board_and_settles_at_8_volts() {
        let (_dir, path, mut tuner) = resume_tuner_for("resume-8v", &[6]);
        saved_profile().save_atomic(&path).unwrap();
        let before = fs::read(&path).unwrap();
        let mut b = board(6);
        b.fails_below_mv = 8_000;
        b.cure_at = 1;
        let mut boards = [b];
        drive(&mut tuner, &mut boards, 0, 1_500);
        let b = &boards[0];
        // Down to 7.95 V, chips go silent, restart, 7.95 V again, silent
        // again, the slow restart, then the walk to 8.00 V.
        assert_eq!(
            b.voltages(),
            vec![8_100, 8_000, 7_950, 8_100, 8_000, 7_950, 8_100, 8_000]
        );
        assert_eq!(b.restarts, vec![(RESTART_OFF, 450), (RESTART_OFF, 300)]);
        let st = chain_status(&tuner, 6);
        assert_eq!(st.resume_state.as_deref(), Some("fallback"));
        assert_eq!(st.voltage_v, 8.0);
        assert!(st.resume_reason.unwrap_or_default().contains("7.95 V"));
        assert_eq!(
            fs::read(&path).unwrap(),
            before,
            "the profile must not be rewritten"
        );
    }

    #[test]
    fn when_8_volts_fails_too_the_board_ends_at_baseline_with_no_more_restarts() {
        let (_dir, _path, mut tuner) = resume_tuner_for("resume-final", &[6]);
        let mut b = board(6);
        b.fails_below_mv = 8_100;
        b.cure_at = 1;
        let mut boards = [b];
        drive(&mut tuner, &mut boards, 0, 1_200);
        let b = &boards[0];
        assert_eq!(b.restarts.len(), 2);
        assert_eq!((b.v, b.freqs[0]), (8_200, 450));
        assert_eq!(state_of(&tuner, 6), "baseline");
        assert_eq!(chain_status(&tuner, 6).voltage_v, 8.2);
        let n = b.log.len();
        drive(&mut tuner, &mut boards, 1_200, 600);
        assert_eq!(
            boards[0].log.len(),
            n,
            "no more changes after the last fallback"
        );
    }

    #[test]
    fn a_slow_chain_with_no_below_target_nonces_still_fails_the_step() {
        let (_dir, _path, mut tuner) = resume_tuner_for("resume-silent", &[6]);
        let mut b = board(6);
        // As J7 on the slow starts: a third of its hashrate below 8.1 V and
        // not one nonce below the ticket target; a restart does not help.
        b.share = |_, v| if v >= 8_100 { 1.0 } else { 0.33 };
        let mut boards = [b];
        drive(&mut tuner, &mut boards, 0, 1_200);
        assert_eq!(
            boards[0].chips.iter().map(|c| c.below_target).sum::<u64>(),
            0
        );
        assert_eq!(boards[0].restarts.len(), 2);
        let st = chain_status(&tuner, 6);
        assert_eq!(st.resume_state.as_deref(), Some("baseline"));
        assert!(st.resume_reason.unwrap_or_default().contains("expected"));
    }

    #[test]
    fn a_sustained_shortfall_after_the_walk_restarts_but_a_dip_or_idle_time_does_not() {
        // Held from about tick 335; a 40 s dip and 200 s without work later
        // change nothing.
        let (_dir, _path, mut tuner) = resume_tuner_for("resume-dip", &[6]);
        let mut b = board(6);
        b.share = |t, _| if (400..420).contains(&t) { 0.2 } else { 1.0 };
        b.idle = |t| (600..700).contains(&t);
        let mut boards = [b];
        drive(&mut tuner, &mut boards, 0, 1_000);
        assert!(boards[0].restarts.is_empty());
        assert_eq!(state_of(&tuner, 6), "held");

        // Ten chips silent from tick 400 until the board is restarted:
        // restart once, then walk again to the saved 7.95 V, which holds.
        let (_dir, _path, mut tuner) = resume_tuner_for("resume-sustained", &[6]);
        let mut b = board(6);
        b.stuck_from_tick = 400;
        b.cure_at = 1;
        let mut boards = [b];
        drive(&mut tuner, &mut boards, 0, 1_400);
        assert_eq!(boards[0].restarts, vec![(RESTART_OFF, 450)]);
        assert_eq!(state_of(&tuner, 6), "held");
    }

    #[test]
    fn a_marginal_chip_with_counting_noise_never_restarts_the_board() {
        // Chip 60 at about 55 % of normal (as J8/60 on the miner), with
        // Poisson noise on every chip, over many simulated starts.
        for seed in 1..=40u64 {
            let (_dir, _path, mut tuner) = resume_tuner_for("resume-marginal", &[8]);
            let mut b = board(8);
            b.chip_shares = vec![(60, 0.55)];
            b.noise_seed = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let mut boards = [b];
            drive(&mut tuner, &mut boards, 0, 450);
            assert!(boards[0].restarts.is_empty(), "seed {seed}");
            assert_eq!(state_of(&tuner, 8), "held", "seed {seed}");
        }
    }

    #[test]
    fn two_silent_chips_carry_on_but_three_restart_and_are_named() {
        // Two chips silent below 8.0 V: not enough to restart; holds 7.95 V.
        let (_dir, _path, mut tuner) = resume_tuner_for("resume-two", &[6]);
        let mut b = board(6);
        b.chip_shares = vec![(40, 0.0), (60, 0.0)];
        b.shares_below_mv = 8_000;
        let mut boards = [b];
        drive(&mut tuner, &mut boards, 0, 450);
        assert!(boards[0].restarts.is_empty());
        assert_eq!(state_of(&tuner, 6), "held");

        // Three: restart, 7.95 V again, restart, then 8.00 V holds.
        let (_dir, _path, mut tuner) = resume_tuner_for("resume-three", &[6]);
        let mut b = board(6);
        b.chip_shares = vec![(12, 0.0), (40, 0.0), (60, 0.0)];
        b.shares_below_mv = 8_000;
        let mut boards = [b];
        drive(&mut tuner, &mut boards, 0, 1_500);
        assert_eq!(boards[0].restarts.len(), 2);
        let st = chain_status(&tuner, 6);
        assert_eq!(st.resume_state.as_deref(), Some("fallback"));
        assert_eq!(st.voltage_v, 8.0);
        let reason = st.resume_reason.unwrap_or_default();
        assert!(
            reason.contains("3 chips (12, 40, 60) went silent or far below expected"),
            "{reason}"
        );
    }

    #[test]
    fn the_first_failure_retries_the_saved_voltage_and_holds() {
        let (_dir, _path, mut tuner) = resume_tuner_for("resume-retry", &[6]);
        let mut b = board(6);
        b.chip_shares = vec![(12, 0.0), (40, 0.0), (60, 0.0)];
        b.shares_below_mv = 8_000;
        b.shares_until_restart = true;
        let mut boards = [b];
        drive(&mut tuner, &mut boards, 0, 1_000);
        let b = &boards[0];
        assert_eq!(b.restarts, vec![(RESTART_OFF, 450)]);
        assert_eq!(b.voltages(), vec![8_100, 8_000, 7_950, 8_100, 8_000, 7_950]);
        assert_eq!(state_of(&tuner, 6), "held");
        // The saved clocks were never raised below the configured voltage.
        let mut v = 8_200;
        for (_, a) in &b.log {
            match *a {
                TuneAction::SetChainVoltage { voltage_mv, .. } => v = voltage_mv,
                TuneAction::RestartChain { .. } => v = 8_200,
                TuneAction::SetChainFreq { freq_mhz, .. } if freq_mhz > 450 => {
                    assert_eq!(v, 8_200, "clock raised at {v} mV")
                }
                _ => {}
            }
        }
    }

    #[test]
    fn below_target_nonces_never_count_as_hashrate_and_one_stray_is_ignored() {
        let w = |below_target| ResumeSample {
            ths: 3.0,
            nonces: 2_000,
            weak: [false; EXPECTED_CHIPS_ON_CHAIN],
            share: [1.0; EXPECTED_CHIPS_ON_CHAIN],
            below_target,
            secs: 60.0,
        };
        assert_eq!(below_target_burst(&w(1)), None);
        assert_eq!(below_target_burst(&w(12)), None);
        assert!(below_target_burst(&w(166)).is_some());
    }

    #[test]
    fn resume_step_never_passes_its_target() {
        assert_eq!(step_toward(8_200, 7_950, 100), 8_100);
        assert_eq!(step_toward(8_000, 7_950, 100), 7_950);
        assert_eq!(step_toward(7_950, 8_200, 100), 8_050);
        assert_eq!(step_toward(8_150, 8_200, 100), 8_200);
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

    // ---- Tuner restarts around the confirmations ----

    /// A tune of `chains` from 8.1 V / 450 MHz with a `min_mv` floor and
    /// 50 mV steps, and one mock board per chain.
    fn restart_tune(
        name: &str,
        chains: &[u8],
        min_mv: u32,
    ) -> (PathBuf, Autotuner, Vec<MockBoard>) {
        restart_tune_from(name, chains, min_mv, 8_100)
    }

    /// As [`restart_tune`], starting from `start_mv`.
    fn restart_tune_from(
        name: &str,
        chains: &[u8],
        min_mv: u32,
        start_mv: u32,
    ) -> (PathBuf, Autotuner, Vec<MockBoard>) {
        let (dir, path) = tmp_profile(name);
        let mut cfg = test_config(AutotuneMode::Efficiency, path);
        cfg.min_voltage_mv = min_mv;
        cfg.voltage_step_mv = 50;
        cfg.max_ascent_steps = 1;
        let starts: Vec<_> = chains
            .iter()
            .map(|&c| (c, EXPECTED_CHIPS_ON_CHAIN, start_mv, 450))
            .collect();
        let tuner = Autotuner::start_tuning(cfg, &starts).unwrap();
        let boards = chains
            .iter()
            .map(|&c| {
                let mut b = board(c);
                b.v = start_mv;
                b.restart_mv = start_mv;
                b
            })
            .collect();
        (dir, tuner, boards)
    }

    fn restart_ticks(b: &MockBoard) -> Vec<usize> {
        b.log
            .iter()
            .filter(|(_, a)| matches!(a, TuneAction::RestartChain { .. }))
            .map(|&(t, _)| t)
            .collect()
    }

    #[test]
    fn a_point_that_stops_a_chip_at_7_95_volts_is_rejected_and_the_next_voltage_up_wins() {
        // Chip 30 stops at 7.95 V, but only after the sweep (as on the
        // test miner, where chips held for minutes before stopping), so
        // 7.95 V is a candidate. Its confirmation rejects it, the board is
        // restarted and 8.00 V wins.
        let (dir, mut tuner, mut boards) = restart_tune_from("t-stop", &[6, 7, 8], 7_950, 8_200);
        for b in boards.iter_mut() {
            b.chip_shares = vec![(30, 0.0)];
            b.shares_below_mv = 7_951;
            b.shares_from_tick = 600;
        }
        drive(&mut tuner, &mut boards, 0, 20_000).expect("locked");
        for b in &boards {
            let st = &tuner.chains[&b.chain];
            assert_eq!(st.stage1.winner.map(|w| w.0), Some(8_000), "J{}", b.chain);
            assert!(
                st.stage1
                    .results
                    .iter()
                    .any(|r| r.voltage_mv == 7_950 && r.rejected),
                "7.95 V rejected on J{}",
                b.chain
            );
            // Before the sweep, before confirming, and after each of the two
            // 7.95 V points (450 and 475 MHz); then 8.00 V held.
            assert_eq!(b.restarts.len(), 4, "J{}", b.chain);
            assert!(b.v >= 8_000);
        }
        // Every board restarted before the sweep at once; after that only
        // one board is off at a time (35 ticks off, then its check window).
        let mut later: Vec<usize> = boards
            .iter()
            .flat_map(|b| restart_ticks(b)[1..].to_vec())
            .collect();
        assert!(boards.iter().all(|b| restart_ticks(b)[0] == 0));
        later.sort_unstable();
        assert!(later.windows(2).all(|w| w[1] - w[0] >= 35), "{later:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn when_the_restarts_run_out_the_remaining_points_are_not_tried() {
        // One chip stops below the baseline everywhere: every point tried is
        // rejected and uses a restart; once they run out nothing more is
        // tried and the board keeps its baseline.
        let (dir, mut tuner, mut boards) = restart_tune("t-limit", &[6], 7_950);
        boards[0].chip_shares = vec![(30, 0.0)];
        boards[0].shares_below_mv = 8_100;
        drive(&mut tuner, &mut boards, 0, 20_000).expect("locked");
        let st = &tuner.chains[&6];
        assert_eq!(st.stage1.restarts, TUNE_RESTARTS_PER_BOARD);
        assert_eq!(
            boards[0].restarts.len(),
            1 + TUNE_RESTARTS_PER_BOARD as usize
        );
        assert_eq!(st.stage1.winner, Some((8_100, 450)));
        let below: Vec<_> = st
            .stage1
            .results
            .iter()
            .filter(|r| r.voltage_mv < 8_100)
            .collect();
        assert_eq!(
            below.len(),
            TUNE_RESTARTS_PER_BOARD as usize - 1,
            "{below:?}"
        );
        assert!(below.iter().all(|r| r.rejected));
        assert_eq!(boards[0].v, 8_100);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_board_that_does_not_come_back_from_the_tuners_restart_keeps_its_baseline() {
        let (dir, mut tuner, mut boards) = restart_tune("t-dead", &[6, 7], 7_950);
        // J7 never comes back from the restart before its confirmations.
        boards[1].never_back_from = 2;
        drive(&mut tuner, &mut boards, 0, 20_000).expect("locked");
        assert_eq!(tuner.chains[&7].stage1.winner, Some((8_100, 450)));
        assert_eq!(boards[1].restarts.len(), 2);
        // J6 is tuned as usual.
        assert!(tuner.chains[&6].stage1.winner.unwrap().0 < 8_100);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_higher_tuner_floor_is_obeyed_in_every_stage() {
        let (dir, mut tuner, mut boards) = restart_tune("t-floor", &[6], 8_050);
        drive(&mut tuner, &mut boards, 0, 20_000).expect("locked");
        let lowest = boards[0].voltages().into_iter().min().unwrap();
        assert_eq!(lowest, 8_050);
        assert_eq!(tuner.chains[&6].voltage_mv, 8_050);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn chips_stopped_at_start_up_recover_before_the_sweep_and_take_part_in_it() {
        let (dir, mut tuner, mut boards) = restart_tune("t-presweep", &[6], 7_950);
        // Chips 10-19 lost their settings at start-up; a restart cures them.
        boards[0].stuck = true;
        boards[0].cure_at = 1;
        drive(&mut tuner, &mut boards, 0, 20_000).expect("locked");
        let b = &boards[0];
        // The restart came before any setting was changed.
        assert!(matches!(b.log[0].1, TuneAction::RestartChain { .. }));
        let st = &tuner.chains[&6];
        assert!(st.stage1.silent_at_baseline.iter().all(|&s| !s));
        assert!(
            st.stage1.winner.unwrap().0 < 8_100,
            "tuned below the baseline"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_saved_profile_start_never_restarts_before_a_sweep_even_with_a_higher_floor() {
        // A v4 profile saved at 7.95 V still walks there with the tuner
        // floor raised to 8.10 V, and nothing is restarted.
        let (dir, path) = tmp_profile("t-v4");
        let mut cfg = test_config(AutotuneMode::Efficiency, path);
        cfg.min_voltage_mv = 8_100;
        let profile = saved_profile();
        let mut tuner =
            Autotuner::resume_profile(cfg, &[(6, EXPECTED_CHIPS_ON_CHAIN, 8_200, 450)], &profile);
        let mut boards = vec![board(6)];
        drive(&mut tuner, &mut boards, 0, 1_500);
        assert!(boards[0].restarts.is_empty());
        assert_eq!(boards[0].v, 7_950);
        assert_eq!(
            tuner.chains[&6].resume.as_ref().unwrap().outcome,
            ResumeOutcome::Held
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Runs the Stage 2 final guard on a chain whose Stage 1 winner was
    /// 8.0 V / 450 MHz and whose final profile nudged chip 3 to 475 MHz,
    /// with `silent` chips giving nothing over the 300 s final window.
    /// Returns the chip clocks the guard left.
    fn final_guard_with_silent(silent: &[usize], silent_at_baseline: &[usize]) -> Vec<u32> {
        let cfg = test_config(AutotuneMode::Efficiency, PathBuf::from("/boot/t.conf"));
        let mut st = ChainState::new_stage1(EXPECTED_CHIPS_ON_CHAIN, 8_200, 450, 1);
        // A Stage 1 point slightly worse than the final profile, so only a
        // silent chip can make the guard revert.
        st.stage1.results = vec![point(8_000, 450, 0.97, 14_000)];
        st.stage1.winner = Some((8_000, 450));
        for &i in silent_at_baseline {
            st.stage1.silent_at_baseline[i] = true;
        }
        st.voltage_mv = 8_000;
        st.base_freq_mhz = 450;
        st.chip_freqs = [450; EXPECTED_CHIPS_ON_CHAIN];
        st.chip_freqs[3] = 475;
        let mut s2 = Stage2State::new(Stage2PhaseKind::Trimming, false);
        s2.difficulty = 16;
        for c in 0..EXPECTED_CHIPS_ON_CHAIN {
            s2.accum_secs[c] = 300.0;
            if !silent.contains(&c) {
                s2.accum[c].valid_nonces = expected_chip_nonces(st.chip_freqs[c], 16, 300.0) as u64;
            }
        }
        st.stage2 = Some(s2);
        let snap = make_snap(6, 16, [ChipStats::default(); EXPECTED_CHIPS_ON_CHAIN]);
        let mut actions = Vec::new();
        stage2_final_guard(
            &cfg,
            &RigContext::default(),
            &snap,
            &mut st,
            EXPECTED_CHIPS_ON_CHAIN,
            &mut actions,
        );
        st.chip_freqs.to_vec()
    }

    #[test]
    fn a_chip_that_stops_in_the_stage_2_final_window_reverts_to_the_stage_1_point() {
        // Every chip hashing: the nudged profile is kept.
        assert_eq!(final_guard_with_silent(&[], &[])[3], 475);
        // Chip 40 nearly silent over the whole window: back to Stage 1,
        // although one chip costs less than the 3 % hashrate limit.
        assert!(
            final_guard_with_silent(&[40], &[])
                .iter()
                .all(|&f| f == 450)
        );
        // A chip already silent at the baseline after the restart does not count.
        assert_eq!(final_guard_with_silent(&[40], &[40])[3], 475);
    }

    // ---- Watch: dropped chips must repeat in two windows ----

    /// Phase of J6's watch window, if the walk is watching.
    fn watch_phase(tuner: &Autotuner) -> Option<&WindowPhase> {
        match &tuner.chains[&6].resume.as_ref()?.step {
            ResumeStep::Watch(p) => Some(p),
            _ => None,
        }
    }

    /// Resumes J6's saved profile (7.95 V held) with `baseline_weak` chips at
    /// 30 % from the start, then runs one watch window per entry of
    /// `windows`, with those chips silent in that window. Stops early when
    /// the board is restarted. Returns the board and the tick reached.
    fn watch_windows(
        name: &str,
        baseline_weak: &[usize],
        windows: &[&[usize]],
    ) -> (Autotuner, MockBoard, usize) {
        let (_dir, _path, mut tuner) = resume_tuner_for(name, &[6]);
        let mut b = board(6);
        let weak: Vec<(usize, f64)> = baseline_weak.iter().map(|&c| (c, 0.3)).collect();
        b.chip_shares = weak.clone();
        let mut boards = [b];
        let mut t = 0;
        // Walk to the saved settings and start watching.
        while watch_phase(&tuner).is_none() {
            drive(&mut tuner, &mut boards, t, 1);
            t += 1;
            assert!(t < 2_000, "never started watching");
        }
        assert_eq!(boards[0].v, 7_950);
        for chips in windows {
            let mut shares = weak.clone();
            shares.extend(chips.iter().map(|&c| (c, 0.0)));
            boards[0].chip_shares = shares;
            // Through settling and measuring, to the next window.
            while !matches!(watch_phase(&tuner), Some(WindowPhase::Measuring { .. })) {
                drive(&mut tuner, &mut boards, t, 1);
                t += 1;
            }
            while matches!(watch_phase(&tuner), Some(WindowPhase::Measuring { .. })) {
                drive(&mut tuner, &mut boards, t, 1);
                t += 1;
            }
            if !boards[0].restarts.is_empty() {
                break;
            }
        }
        let [b] = boards;
        (tuner, b, t)
    }

    #[test]
    fn one_or_two_silent_chips_while_watching_never_restart_the_board() {
        // J6 on the test miner: 60, 61 and 62 weak at the baseline, then
        // chip 48 drops out, window after window.
        let many: Vec<&[usize]> = vec![&[48]; 30];
        let (tuner, b, _) = watch_windows("watch-one", &[60, 61, 62], &many);
        assert!(b.restarts.is_empty());
        assert_eq!(state_of(&tuner, 6), "held");
        let two: Vec<&[usize]> = vec![&[12, 48]; 30];
        let (tuner, b, _) = watch_windows("watch-two", &[60, 61, 62], &two);
        assert!(b.restarts.is_empty());
        assert_eq!(state_of(&tuner, 6), "held");
    }

    #[test]
    fn three_chips_in_one_watch_window_only_do_not_restart_the_board() {
        let (tuner, b, _) = watch_windows("watch-once", &[], &[&[12, 40, 48], &[], &[]]);
        assert!(b.restarts.is_empty());
        assert_eq!(state_of(&tuner, 6), "held");
        // Three different chips in the next window: still no restart.
        let (tuner, b, _) = watch_windows("watch-other", &[], &[&[12, 40, 48], &[13, 41, 49], &[]]);
        assert!(b.restarts.is_empty());
        assert_eq!(state_of(&tuner, 6), "held");
    }

    #[test]
    fn the_same_three_chips_in_two_watch_windows_restart_and_walk_back_to_7_95_volts() {
        let (mut tuner, b, t) =
            watch_windows("watch-twice", &[], &[&[12, 40, 48], &[12, 40, 48, 50]]);
        assert_eq!(b.restarts, vec![(RESTART_OFF, 450)]);
        let reason = chain_status(&tuner, 6).resume_reason.unwrap_or_default();
        assert!(
            reason.contains(
                "3 chips (12, 40, 48) went silent or far below expected in two windows in a row"
            ),
            "{reason}"
        );
        // The restart cures the chips: the walk goes back to 7.95 V and holds.
        let mut b = b;
        b.chip_shares.clear();
        let mut boards = [b];
        drive(&mut tuner, &mut boards, t, 1_000);
        assert_eq!(boards[0].v, 7_950);
        assert_eq!(state_of(&tuner, 6), "held");
    }
}
