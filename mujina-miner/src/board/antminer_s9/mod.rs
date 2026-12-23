// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2019 Braiins Systems s.r.o. (portions adapted from
//   bosminer-am1-s9 and the zynq-io-am1-s9 s9io documentation)
// Copyright (C) 2026 RealBusinessCat and Mujina contributors

// Numbers 6:24-26 (KJV)
// The LORD bless thee, and keep thee:
// The LORD make his face shine upon thee, and be gracious unto thee:
// The LORD lift up his countenance upon thee, and give thee peace.

//! Antminer S9 support (experimental).
//!
//! Runs on the S9 control board (Zynq-7010) under a Linux image that loads
//! an s9io bitstream and exposes its register windows as UIO devices, such
//! as Braiins OS. Each hashboard connector JN (N = 6, 7, 8 on the S9) has:
//!
//! - an s9io FPGA core reached through `chainN-*` UIO windows ([`s9io`]),
//! - a PIC voltage controller on `/dev/i2c-0` at 0x50 + N - 1 ([`pic`]),
//! - a reset GPIO and a plug-detect GPIO ([`gpio`]),
//! - a temperature sensor behind the I2C master of one of its last BM1387
//!   chips ([`sensor`]).
//!
//! The fans are driven by the `fan-control` UIO window ([`fan`]).
//!
//! # Bring-up
//!
//! With no settings at all the board finds the plugged hashboards itself
//! (plug-detect GPIOs on J6, J7 and J8), and for each one:
//!
//! 1. checks the s9io core, the PIC firmware and the fans,
//! 2. powers the board at a conservative 8.60 V and enumerates and
//!    addresses its 63 BM1387 chips,
//! 3. sets the chip PLLs (250 MHz by default), switches the chips and the
//!    FPGA from 115,740 to 1,562,500 baud and checks every chip still
//!    answers,
//! 4. sets the ticket mask (chip share difficulty), the FPGA work timer and
//!    the midstate count, and sends one "open core" job per core,
//! 5. finds the temperature sensor and refuses to hash without one,
//!
//! and then hands the chain to a [`thread::S9HashThread`], which the
//! scheduler feeds with jobs from the configured pool.
//! Setting `MUJINA_S9_PROBE_ONLY=1` stops after step 2 (probe mode).
//!
//! # Safety
//!
//! - Fans are set before any hashboard is powered, and power-up is refused
//!   unless enough fans report a tachometer reading. While hashing, the fan
//!   duty follows the hottest chain temperature (PI loop toward
//!   [`thermal::DEFAULT_TARGET_C`]) and never drops below
//!   [`MIN_FAN_SPEED`]; losing fans stops all chains.
//! - Each hash loop reads its temperature sensor every few seconds and
//!   trips (stops work, DC-DC off, fans 100 %) at 85 °C die, 75 °C PCB, or
//!   after five failed reads in a row; one trip stops every chain.
//! - Each powered hashboard is owned by a [`power::PowerGuard`] that keeps
//!   the PIC heartbeat going and disables the DC-DC converter on shutdown,
//!   on error, and on drop. SIGINT/SIGTERM during bring-up aborts it.
//! - Dropping the fan controller leaves the fans at 100 %.
//! - Voltages are limited to 7.95-9.2 V, frequencies to 100-650 MHz, and the
//!   PIC firmware version must match the one the protocol was verified
//!   against; the PIC is never reflashed.

pub mod autotuner;
pub mod chain;
pub mod fan;
pub mod gpio;
pub mod i2c;
pub mod pic;
pub mod power;
pub mod s9io;
pub mod sensor;
pub mod thermal;
pub mod thread;
pub mod uio;
pub mod work;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread as std_thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use parking_lot::Mutex;
use tokio::sync::watch;
use tracing::{debug, error, info, warn};

use super::{BackplaneConnector, BoardInfo, VirtualBoardDescriptor};
use crate::api::fan_control::{self, FanModeRequest};
use crate::api_client::types::{
    BoardTelemetry, ChainChipsTelemetry, ChipTelemetry, Fan, FanControlStatus, PowerMeasurement,
    TemperatureSensor,
};
use crate::asic::bm1387::work::{MidstateCount, WorkFrame, work_time_ticks};
use crate::asic::bm1387::{
    self, CHIP_OSC_CLK_HZ, ChipAddress, Command as ChipCommand, EXPECTED_CHIPS_ON_CHAIN,
    INIT_BAUD_RATE, MiscControl, NUM_CORES_ON_CHIP, PllConfig, TARGET_BAUD_RATE,
};
use crate::asic::hash_thread::HashThread;
use crate::types::Temperature as ApiTemperature;

use autotuner::{
    AutotuneMode, AutotunePolicy, Autotuner, AutotunerConfig, ChainProfile, ChainSnapshot,
    DEFAULT_PROFILE_PATH, TuneAction, TuneProfile, validate_profile_path,
};
use fan::FanControl;
use gpio::Gpio;
use i2c::I2cBus;
use pic::{EXPECTED_PIC_VERSION, Pic, Voltage};
use power::{PicI2c, PowerGuard};
use s9io::S9ioChain;
use sensor::{NCT218_DIE_ESTIMATE_OFFSET_C, SensorModel, TempPoller, TempSensor, Temperature};
use thermal::{FanController, FanCurve, ThermalGuard, ThermalLimits, ThermalVerdict};
use thread::{
    ChainHardware, ChainParams, ChainTelemetry, ChainTuneHandle, ChipStats, Restarted,
    S9HashThread, TuneCommand,
};

/// Device type used to register and look up this board.
pub const DEVICE_TYPE: &str = "antminer_s9";

/// Human-readable board name.
const BOARD_NAME: &str = "Antminer S9";

inventory::submit! {
    VirtualBoardDescriptor {
        device_type: DEVICE_TYPE,
        name: BOARD_NAME,
        create_fn: || Box::pin(create_board()),
    }
}

/// Environment variable names. Everything is optional except
/// [`ENABLE`](env::ENABLE); the defaults are chosen to be safe on a stock S9.
pub mod env {
    /// Switch S9 support on (`1`).
    pub const ENABLE: &str = "MUJINA_S9_ENABLE";
    /// Comma-separated connectors to use (default: auto-detect J6-J8).
    pub const CHAINS: &str = "MUJINA_S9_CHAINS";
    /// Comma-separated connectors switched off from the web UI (default:
    /// none). Read at start only; an off board stays unpowered.
    pub const CHAINS_OFF: &str = "MUJINA_S9_CHAINS_OFF";
    /// Fixed fan duty in percent; disables closed-loop fan control.
    pub const FAN_SPEED: &str = "MUJINA_S9_FAN_SPEED";
    /// Closed-loop fan target temperature in °C (default 70).
    pub const TARGET_TEMP_C: &str = "MUJINA_S9_TARGET_TEMP_C";
    /// Hashboard voltage in volts (legacy spelling of [`VOLTAGE_MV`]).
    pub const VOLTAGE: &str = "MUJINA_S9_VOLTAGE";
    /// Hashboard voltage in millivolts (default 8600).
    pub const VOLTAGE_MV: &str = "MUJINA_S9_VOLTAGE_MV";
    /// Chip frequency in MHz (default 250).
    pub const FREQ_MHZ: &str = "MUJINA_S9_FREQ_MHZ";
    /// Per-chain voltage overrides in volts, e.g. `6:8.15,7:8.30,8:8.15`.
    pub const CHAIN_VOLTAGES: &str = "MUJINA_S9_CHAIN_VOLTAGES";
    /// Per-chain frequency overrides in MHz, e.g. `6:450,7:425,8:450`.
    pub const CHAIN_FREQS: &str = "MUJINA_S9_CHAIN_FREQS";
    /// Per-chip frequency overrides in MHz, e.g. `6:0=425,7:5-10=400`.
    pub const CHIP_FREQS: &str = "MUJINA_S9_CHIP_FREQS";
    /// Midstates per work frame: 1, 2 or 4 (AsicBoost; default 4).
    /// AsicBoost midstates per work item: 1, 2 or 4.
    pub const MIDSTATES: &str = "MUJINA_S9_MIDSTATES";
    /// Chip ticket difficulty, a power of two (default 64).
    pub const CHIP_DIFFICULTY: &str = "MUJINA_S9_CHIP_DIFFICULTY";
    /// Enumerates and holds the chains without hashing (probe mode).
    pub const PROBE_ONLY: &str = "MUJINA_S9_PROBE_ONLY";
    /// How long probe mode keeps the chains powered.
    pub const PROBE_HOLD_SECS: &str = "MUJINA_S9_PROBE_HOLD_SECS";
    /// Fans that must spin before and while hashboards are powered.
    pub const MIN_FANS: &str = "MUJINA_S9_MIN_FANS";
    /// Extra enumeration attempts when fewer than 63 chips answer.
    pub const ENUM_RETRIES: &str = "MUJINA_S9_ENUM_RETRIES";
    /// I2C bus of the PIC voltage controllers.
    pub const I2C_BUS: &str = "MUJINA_S9_I2C_BUS";
    /// Allow hashing chains with fewer than 63 BM1387 chips (repair boards).
    pub const ALLOW_PARTIAL_CHAIN: &str = "MUJINA_S9_ALLOW_PARTIAL_CHAIN";
    /// Reads and logs factory calibration from PIC flash at startup (read-only).
    pub const DUMP_PIC_CAL: &str = "MUJINA_S9_DUMP_PIC_CAL";
    /// Two-stage autotuner policy: `off` (default), `auto`, or `force`.
    pub const AUTOTUNE: &str = "MUJINA_S9_AUTOTUNE";
    /// Autotuner objective: `efficiency` (default) or `balanced`.
    pub const AUTOTUNE_MODE: &str = "MUJINA_S9_AUTOTUNE_MODE";
    /// Persisted autotuner profile path (default `/boot/mujina-tune.conf`).
    pub const TUNE_PROFILE: &str = "MUJINA_S9_TUNE_PROFILE";
    /// Lowest voltage the autotuner may try, in volts (default 7.95).
    pub const TUNE_MIN_VOLTAGE: &str = "MUJINA_S9_TUNE_MIN_VOLTAGE";
}

/// Lowest fan duty cycle accepted while hashboards may be powered.
pub const MIN_FAN_SPEED: u8 = 50;
/// Fan duty while chains are brought up and before the first reading.
pub const BRING_UP_FAN_SPEED: u8 = 70;
/// Connectors an S9 control board has.
pub const S9_CONNECTORS: [u8; 3] = [6, 7, 8];
/// Highest accepted `MUJINA_S9_TUNE_MIN_VOLTAGE`, in millivolts: the top
/// of the Efficiency search, so the floor is below every mode's ceiling.
pub const TUNE_MIN_VOLTAGE_MAX_MV: u32 = 8_600;
/// Default hashboard voltage, in millivolts.
pub const DEFAULT_VOLTAGE_MV: u32 = 8_600;
/// Default chip frequency, in MHz. Low and safe on every S9 board.
pub const DEFAULT_FREQ_MHZ: u32 = 250;
/// Accepted chip frequencies, in MHz.
pub const FREQ_RANGE_MHZ: std::ops::RangeInclusive<u32> = 100..=650;
/// Default chip ticket difficulty. With 63 chips at 250 MHz (~1.8 TH/s)
/// this gives roughly 6-7 verified nonces per second per chain: plenty of
/// signal for hashrate and health, little CPU.
pub const DEFAULT_CHIP_DIFFICULTY: u32 = 64;

/// How the fans are driven.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FanMode {
    /// PI loop toward this hottest-chain temperature (°C).
    Auto { target_c: f32 },
    /// Fixed duty in percent (manual override).
    Fixed(u8),
}

/// Settings read from the environment.
#[derive(Debug, Clone, PartialEq)]
pub struct S9Config {
    /// Hashboard connectors to look at.
    pub chains: Vec<u8>,
    /// Whether [`Self::chains`] came from [`env::CHAINS`]: a missing board is
    /// then worth a warning rather than a note.
    pub chains_explicit: bool,
    /// Connectors switched off ([`env::CHAINS_OFF`]): held unpowered at start,
    /// given no work, and left out of the autotuner (their saved tuning is kept).
    pub chains_off: Vec<u8>,
    pub fan: FanMode,
    /// Default hashboard voltage.
    pub voltage: Voltage,
    /// Per-chain voltage overrides keyed by connector number (1-8).
    pub chain_voltages: BTreeMap<u8, Voltage>,
    /// Default chip PLL target frequency in Hz.
    pub pll_hz: u32,
    /// Per-chain chip PLL target frequency overrides in Hz, keyed by connector (1-8).
    pub chain_pll_hz: BTreeMap<u8, u32>,
    /// Per-chip PLL target frequency overrides in Hz, keyed by `(chain, chip_index)`.
    pub chip_pll_hz: BTreeMap<(u8, u8), u32>,
    pub midstates: MidstateCount,
    pub chip_difficulty: u32,
    /// Enumerate and hold only.
    pub probe_only: bool,
    /// How long probed chains stay powered before the DC-DC is turned off.
    pub probe_hold: Duration,
    /// Fans that must report RPM while any hashboard is powered.
    pub min_fans: usize,
    /// Extra enumeration attempts when fewer than 63 chips answer.
    pub enum_retries: usize,
    /// I2C bus of the PIC voltage controllers.
    pub i2c_bus: PathBuf,
    /// Allow hashing chains with fewer than 63 chips (repair boards).
    pub allow_partial_chain: bool,
    /// Reads and logs factory calibration from PIC flash at startup (read-only).
    pub dump_pic_cal: bool,
    /// Two-stage autotuner policy (`off`, `auto`, or `force`).
    pub autotune_policy: AutotunePolicy,
    /// Autotuner optimization objective (`efficiency` or `balanced`).
    pub autotune_mode: AutotuneMode,
    /// Persisted autotuner profile path.
    pub tune_profile_path: PathBuf,
    /// Tuner voltage floor from `MUJINA_S9_TUNE_MIN_VOLTAGE`, in millivolts.
    pub tune_min_voltage_mv: Option<u32>,
}

/// Diagnostic hint included when expected S9 control-board devices are absent.
const EXPECTED_S9_LAYOUT_HINT: &str = "expected Antminer S9 Zynq-7010 layout \
    (s9io FPGA UIO devices fan-control + chain6..8, I2C /dev/i2c-0, \
    plug-detect GPIOs 902..904, reset GPIOs 893..895)";

fn truthy(value: &str) -> bool {
    !matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "" | "0" | "false" | "no" | "off"
    )
}

/// Parses a strict boolean env var (`0`/`1`/`true`/`false`/`yes`/`no`/`on`/`off`).
fn parse_bool(name: &str, value: &str) -> Result<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => bail!("{name}: expected boolean (0/1/true/false), got {value:?}"),
    }
}

/// Parses `MemTotal:` in MiB from `/proc/meminfo` text.
fn parse_meminfo_mib(contents: &str) -> Option<u64> {
    for line in contents.lines().take(32) {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some(kb / 1024);
        }
    }
    None
}

fn read_system_ram_mib() -> Option<u64> {
    std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|s| parse_meminfo_mib(&s))
}

/// Parses a comma-separated list of connectors 1-8 (duplicates dropped).
fn parse_connector_list(name: &str, raw: &str) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    for part in raw.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let n: u8 = parse_num(name, part)?;
        if !(1..=8).contains(&n) {
            bail!("{name}: connector {n} out of range (1-8)");
        }
        if !out.contains(&n) {
            out.push(n);
        }
    }
    Ok(out)
}

fn parse_num<T: std::str::FromStr>(name: &str, value: &str) -> Result<T> {
    value
        .trim()
        .parse()
        .map_err(|_| anyhow!("{name}: cannot parse {value:?}"))
}

/// Parses a comma-separated list of `chain:value` pairs (connector 1-8).
fn parse_chain_map<T>(
    name: &str,
    raw: &str,
    parse_value: impl Fn(&str) -> Result<T>,
) -> Result<BTreeMap<u8, T>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("{name}: expected comma-separated chain:value pairs");
    }
    let mut map = BTreeMap::new();
    for entry in trimmed.split(',') {
        let entry = entry.trim();
        let Some((chain_str, val_str)) = entry.split_once(':') else {
            bail!("{name}: expected chain:value pair, got {entry:?}");
        };
        if val_str.contains(':') {
            bail!("{name}: expected chain:value pair, got {entry:?}");
        }
        let chain: u8 = parse_num(name, chain_str)?;
        if !(1..=8).contains(&chain) {
            bail!("{name}: connector {chain} out of range (1-8)");
        }
        if map.contains_key(&chain) {
            bail!("{name}: duplicate connector {chain}");
        }
        let val = parse_value(val_str.trim())?;
        map.insert(chain, val);
    }
    Ok(map)
}

/// Maximum raw byte length accepted for `MUJINA_S9_CHIP_FREQS`.
const MAX_CHIP_FREQS_LEN: usize = 4096;
/// Maximum total chip overrides accepted (3 S9 chains x 63 chips).
const MAX_CHIP_FREQ_ENTRIES: usize = S9_CONNECTORS.len() * EXPECTED_CHIPS_ON_CHAIN;

/// Parses a comma-separated list of `<chain>:<chip-or-range>=<mhz>` overrides.
///
/// Accepts connector numbers `6`, `7`, or `8`, linear chip indices `0..=62`
/// (or inclusive ranges `start-end`), and frequencies in [`FREQ_RANGE_MHZ`].
/// Rejects oversized strings, malformed syntax, out-of-range values, and
/// duplicate `(chain, chip)` entries.
fn parse_chip_freq_map(name: &str, raw: &str) -> Result<BTreeMap<(u8, u8), u32>> {
    if raw.len() > MAX_CHIP_FREQS_LEN {
        bail!("{name}: exceeds maximum length of {MAX_CHIP_FREQS_LEN} bytes");
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("{name}: expected comma-separated chain:chip=mhz pairs");
    }
    let mut map = BTreeMap::new();
    for (count, entry) in trimmed.split(',').enumerate() {
        if count >= MAX_CHIP_FREQ_ENTRIES {
            bail!("{name}: exceeds maximum of {MAX_CHIP_FREQ_ENTRIES} entries");
        }
        let entry = entry.trim();
        let Some((target, mhz_str)) = entry.split_once('=') else {
            bail!("{name}: expected chain:chip=mhz, got {entry:?}");
        };
        if mhz_str.contains('=') {
            bail!("{name}: expected chain:chip=mhz, got {entry:?}");
        }
        let Some((chain_str, chip_spec)) = target.split_once(':') else {
            bail!("{name}: expected chain:chip=mhz, got {entry:?}");
        };
        if chip_spec.contains(':') {
            bail!("{name}: expected chain:chip=mhz, got {entry:?}");
        }
        let chain: u8 = parse_num(name, chain_str)?;
        if !S9_CONNECTORS.contains(&chain) {
            bail!("{name}: connector {chain} out of range (6-8)");
        }
        let mhz: u32 = parse_num(name, mhz_str)?;
        if !FREQ_RANGE_MHZ.contains(&mhz) {
            bail!(
                "{name}: {mhz} MHz outside {}-{} MHz",
                FREQ_RANGE_MHZ.start(),
                FREQ_RANGE_MHZ.end()
            );
        }
        let (start, end): (u8, u8) = match chip_spec.split_once('-') {
            Some((s, e)) => {
                if e.contains('-') {
                    bail!("{name}: invalid chip range {chip_spec:?}");
                }
                let start: u8 = parse_num(name, s)?;
                let end: u8 = parse_num(name, e)?;
                if start > end {
                    bail!("{name}: chip range {start}-{end} is reversed");
                }
                (start, end)
            }
            None => {
                let idx: u8 = parse_num(name, chip_spec)?;
                (idx, idx)
            }
        };
        let max_chip = (EXPECTED_CHIPS_ON_CHAIN - 1) as u8;
        if end > max_chip {
            bail!("{name}: chip index {end} out of range (0-{max_chip})");
        }
        let hz = mhz * 1_000_000;
        for chip in start..=end {
            if map.len() >= MAX_CHIP_FREQ_ENTRIES {
                bail!("{name}: exceeds maximum of {MAX_CHIP_FREQ_ENTRIES} chip overrides");
            }
            if map.insert((chain, chip), hz).is_some() {
                bail!("{name}: duplicate override for chain {chain} chip {chip}");
            }
        }
    }
    Ok(map)
}

impl S9Config {
    /// Whether S9 support is switched on in the environment.
    pub fn enabled_in_env() -> bool {
        std::env::var(env::ENABLE).is_ok_and(|v| truthy(&v))
    }

    /// Whether probe mode (`MUJINA_S9_PROBE_ONLY`) is switched on. Probe
    /// mode never hashes, so the board may start without a pool.
    pub fn probe_only_in_env() -> bool {
        std::env::var(env::PROBE_ONLY).is_ok_and(|v| truthy(&v))
    }

    pub fn from_env() -> Result<Self> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// Parses settings from `get`. Unsafe or malformed values are errors
    /// rather than being silently clamped, so a typo never runs hotter
    /// than intended.
    fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let (chains, chains_explicit) = match get(env::CHAINS) {
            Some(v) => {
                let chains = parse_connector_list(env::CHAINS, &v)?;
                if chains.is_empty() {
                    bail!("{}: no connectors listed", env::CHAINS);
                }
                (chains, true)
            }
            None => (S9_CONNECTORS.to_vec(), false),
        };
        // Unset or empty: every board is on, as before this setting existed.
        let chains_off = match get(env::CHAINS_OFF) {
            Some(v) => parse_connector_list(env::CHAINS_OFF, &v)?,
            None => Vec::new(),
        };

        let fan = match get(env::FAN_SPEED) {
            Some(v) => {
                let pwm = parse_num::<u8>(env::FAN_SPEED, &v)?;
                if !(MIN_FAN_SPEED..=100).contains(&pwm) {
                    bail!(
                        "{}: {pwm}% outside the allowed {MIN_FAN_SPEED}-100% range",
                        env::FAN_SPEED
                    );
                }
                FanMode::Fixed(pwm)
            }
            None => {
                let target_c = match get(env::TARGET_TEMP_C) {
                    Some(v) => parse_num::<f32>(env::TARGET_TEMP_C, &v)?,
                    None => thermal::DEFAULT_TARGET_C,
                };
                // Keep a clear margin below the 75 °C PCB cutoff.
                if !target_c.is_finite() || !(50.0..=72.0).contains(&target_c) {
                    bail!("{}: {target_c} °C outside 50-72 °C", env::TARGET_TEMP_C);
                }
                FanMode::Auto { target_c }
            }
        };

        let voltage = match (get(env::VOLTAGE_MV), get(env::VOLTAGE)) {
            (Some(_), Some(_)) => bail!("set only one of {} and {}", env::VOLTAGE_MV, env::VOLTAGE),
            (Some(mv), None) => {
                let mv: u32 = parse_num(env::VOLTAGE_MV, &mv)?;
                Voltage::new(mv as f32 / 1000.0)
                    .with_context(|| format!("{} rejected", env::VOLTAGE_MV))?
            }
            (None, Some(v)) => {
                let volts: f32 = parse_num(env::VOLTAGE, &v)?;
                if !volts.is_finite() {
                    bail!("{}: voltage must be finite", env::VOLTAGE);
                }
                Voltage::new(volts).with_context(|| format!("{} rejected", env::VOLTAGE))?
            }
            (None, None) => Voltage::new(DEFAULT_VOLTAGE_MV as f32 / 1000.0)?,
        };

        let freq_mhz: u32 = match get(env::FREQ_MHZ) {
            Some(v) => parse_num(env::FREQ_MHZ, &v)?,
            None => DEFAULT_FREQ_MHZ,
        };
        if !FREQ_RANGE_MHZ.contains(&freq_mhz) {
            bail!(
                "{}: {freq_mhz} MHz outside {}-{} MHz",
                env::FREQ_MHZ,
                FREQ_RANGE_MHZ.start(),
                FREQ_RANGE_MHZ.end()
            );
        }

        let chain_voltages = match get(env::CHAIN_VOLTAGES) {
            Some(v) => parse_chain_map(env::CHAIN_VOLTAGES, &v, |raw| {
                let volts: f32 = parse_num(env::CHAIN_VOLTAGES, raw)?;
                if !volts.is_finite() {
                    bail!("{}: voltage must be finite", env::CHAIN_VOLTAGES);
                }
                Voltage::new(volts).with_context(|| format!("{} rejected", env::CHAIN_VOLTAGES))
            })?,
            None => BTreeMap::new(),
        };

        let chain_pll_hz = match get(env::CHAIN_FREQS) {
            Some(v) => parse_chain_map(env::CHAIN_FREQS, &v, |raw| {
                let mhz: u32 = parse_num(env::CHAIN_FREQS, raw)?;
                if !FREQ_RANGE_MHZ.contains(&mhz) {
                    bail!(
                        "{}: {mhz} MHz outside {}-{} MHz",
                        env::CHAIN_FREQS,
                        FREQ_RANGE_MHZ.start(),
                        FREQ_RANGE_MHZ.end()
                    );
                }
                Ok(mhz * 1_000_000)
            })?,
            None => BTreeMap::new(),
        };

        let chip_pll_hz = match get(env::CHIP_FREQS) {
            Some(v) => parse_chip_freq_map(env::CHIP_FREQS, &v)?,
            None => BTreeMap::new(),
        };

        let midstates = match get(env::MIDSTATES) {
            Some(v) => MidstateCount::new(parse_num(env::MIDSTATES, &v)?)
                .map_err(|e| anyhow!("{}: {e}", env::MIDSTATES))?,
            None => MidstateCount::FOUR,
        };

        let chip_difficulty: u32 = match get(env::CHIP_DIFFICULTY) {
            Some(v) => parse_num(env::CHIP_DIFFICULTY, &v)?,
            None => DEFAULT_CHIP_DIFFICULTY,
        };
        bm1387::ticket_mask(chip_difficulty)
            .map_err(|e| anyhow!("{}: {e}", env::CHIP_DIFFICULTY))?;

        let probe_only = get(env::PROBE_ONLY).is_some_and(|v| truthy(&v));

        let hold_secs: u64 = match get(env::PROBE_HOLD_SECS) {
            Some(v) => parse_num(env::PROBE_HOLD_SECS, &v)?,
            None => 10,
        };
        if hold_secs > 600 {
            bail!("{}: at most 600 seconds", env::PROBE_HOLD_SECS);
        }

        let min_fans: usize = match get(env::MIN_FANS) {
            Some(v) => parse_num(env::MIN_FANS, &v)?,
            None => 2,
        };
        if !(1..=fan::FAN_RPS_COUNT).contains(&min_fans) {
            bail!("{}: between 1 and {}", env::MIN_FANS, fan::FAN_RPS_COUNT);
        }

        let enum_retries: usize = match get(env::ENUM_RETRIES) {
            Some(v) => parse_num(env::ENUM_RETRIES, &v)?,
            None => 3,
        };
        if enum_retries > 6 {
            bail!("{}: at most 6", env::ENUM_RETRIES);
        }

        let i2c_bus = match get(env::I2C_BUS) {
            Some(raw) => {
                let path = PathBuf::from(raw.trim());
                let valid = path.starts_with("/dev")
                    && path != Path::new("/dev")
                    && !path
                        .components()
                        .any(|c| matches!(c, std::path::Component::ParentDir))
                    && path.file_name().is_some();
                if !valid {
                    bail!("{}: must be a device path under /dev", env::I2C_BUS);
                }
                path
            }
            None => PathBuf::from("/dev/i2c-0"),
        };

        let allow_partial_chain = match get(env::ALLOW_PARTIAL_CHAIN) {
            Some(v) => parse_bool(env::ALLOW_PARTIAL_CHAIN, &v)?,
            None => false,
        };
        let dump_pic_cal = match get(env::DUMP_PIC_CAL) {
            Some(v) => parse_bool(env::DUMP_PIC_CAL, &v)?,
            None => false,
        };
        let autotune_policy = match get(env::AUTOTUNE) {
            Some(v) => AutotunePolicy::parse(&v).map_err(|e| anyhow!("{}: {e}", env::AUTOTUNE))?,
            None => AutotunePolicy::Off,
        };
        let autotune_mode = match get(env::AUTOTUNE_MODE) {
            Some(v) => {
                AutotuneMode::parse(&v).map_err(|e| anyhow!("{}: {e}", env::AUTOTUNE_MODE))?
            }
            None => AutotuneMode::Efficiency,
        };
        let tune_profile_path = match get(env::TUNE_PROFILE) {
            Some(v) => {
                let p = PathBuf::from(v.trim());
                validate_profile_path(&p).map_err(|e| anyhow!("{}: {e}", env::TUNE_PROFILE))?;
                p
            }
            None => PathBuf::from(DEFAULT_PROFILE_PATH),
        };

        // A floor for every tuning stage; a saved profile below it still
        // loads and runs as saved (the floor applies to the next tune).
        let tune_min_voltage_mv = match get(env::TUNE_MIN_VOLTAGE) {
            Some(v) => {
                let volts: f64 = parse_num(env::TUNE_MIN_VOLTAGE, &v)?;
                let mv = (volts * 1000.0).round();
                let range =
                    f64::from(autotuner::MIN_VOLTAGE_MV)..=f64::from(TUNE_MIN_VOLTAGE_MAX_MV);
                if !volts.is_finite() || !range.contains(&mv) {
                    bail!(
                        "{}: must be {:.2}-{:.2} V",
                        env::TUNE_MIN_VOLTAGE,
                        f64::from(autotuner::MIN_VOLTAGE_MV) / 1000.0,
                        f64::from(TUNE_MIN_VOLTAGE_MAX_MV) / 1000.0
                    );
                }
                Some(mv as u32)
            }
            None => None,
        };

        Ok(Self {
            chains,
            chains_explicit,
            chains_off,
            fan,
            voltage,
            chain_voltages,
            pll_hz: freq_mhz * 1_000_000,
            chain_pll_hz,
            chip_pll_hz,
            midstates,
            chip_difficulty,
            probe_only,
            probe_hold: Duration::from_secs(hold_secs),
            min_fans,
            enum_retries,
            i2c_bus,
            allow_partial_chain,
            dump_pic_cal,
            autotune_policy,
            autotune_mode,
            tune_profile_path,
            tune_min_voltage_mv,
        })
    }

    /// Effective supply voltage for `chain`, applying any per-chain override.
    pub fn voltage_for(&self, chain: u8) -> Voltage {
        self.chain_voltages
            .get(&chain)
            .copied()
            .unwrap_or(self.voltage)
    }

    /// Effective chip PLL target frequency in Hz for `chain`, applying any per-chain override.
    pub fn pll_hz_for(&self, chain: u8) -> u32 {
        self.chain_pll_hz
            .get(&chain)
            .copied()
            .unwrap_or(self.pll_hz)
    }

    /// Per-chip clocks in MHz of `chain` at the broadcast clock `pll_hz`:
    /// the configured per-chip overrides apply only at its configured clock.
    pub fn chip_freqs_at(&self, chain: u8, pll_hz: u32) -> [u32; EXPECTED_CHIPS_ON_CHAIN] {
        let mut freqs = [pll_hz / 1_000_000; EXPECTED_CHIPS_ON_CHAIN];
        if pll_hz == self.pll_hz_for(chain) {
            for (chip, hz) in self.chip_pll_overrides_for(chain) {
                if let Some(slot) = freqs.get_mut(usize::from(chip)) {
                    *slot = hz / 1_000_000;
                }
            }
        }
        freqs
    }

    /// Per-chip PLL overrides `(chip_index, target_hz)` configured for `chain`.
    pub fn chip_pll_overrides_for(&self, chain: u8) -> Vec<(u8, u32)> {
        self.chip_pll_hz
            .range((chain, 0)..=(chain, u8::MAX))
            .map(|(&(_, chip), &hz)| (chip, hz))
            .collect()
    }

    /// Stage 1 starting points `(chain, chips, mV, MHz)` for `chains`
    /// `(chain, chips)`, taken from this config's per-chain settings.
    fn tune_starts(&self, chains: &[(u8, usize)]) -> Vec<(u8, usize, u32, u32)> {
        chains
            .iter()
            .map(|&(c, n)| {
                let mv = (self.voltage_for(c).volts() * 1000.0).round() as u32;
                (c, n, mv, self.pll_hz_for(c) / 1_000_000)
            })
            .collect()
    }

    /// Builds the autotuner configuration derived from this board config.
    pub fn autotuner_config(&self) -> AutotunerConfig {
        let target_c = match self.fan {
            FanMode::Auto { target_c } => target_c,
            FanMode::Fixed(_) => thermal::DEFAULT_TARGET_C,
        };
        let mut config = AutotunerConfig::for_mode(
            self.autotune_policy,
            self.autotune_mode,
            self.tune_profile_path.clone(),
            target_c,
            self.chip_difficulty,
        );
        // Only ever raises a mode's own floor (Balanced keeps 8.10 V).
        if let Some(mv) = self.tune_min_voltage_mv {
            config.min_voltage_mv = config.min_voltage_mv.max(mv);
        }
        config
    }

    /// Fan duty while bringing chains up.
    fn bring_up_fan_speed(&self) -> u8 {
        match self.fan {
            FanMode::Fixed(pwm) => pwm,
            FanMode::Auto { .. } => BRING_UP_FAN_SPEED,
        }
    }
}

/// Timeout for command responses (also the quiet period that ends a
/// broadcast read).
const CMD_TIMEOUT: Duration = Duration::from_millis(100);
/// Delay between CHAIN_INACTIVE repeats.
const INACTIVE_DELAY: Duration = Duration::from_millis(100);
/// Settle time after each SET_ADDRESS.
const SET_ADDRESS_DELAY: Duration = Duration::from_millis(2);
/// Settle time between the last SET_ADDRESS and the verification read.
const POST_ADDRESS_DELAY: Duration = Duration::from_millis(50);
/// Base delay quantum during hashboard reset.
const INIT_DELAY: Duration = Duration::from_secs(1);
/// Delay between enumeration attempts.
const ENUM_RETRY_DELAY: Duration = Duration::from_secs(2);
/// How long to wait for the fans to report RPM.
const FAN_SPINUP_TIMEOUT: Duration = Duration::from_secs(10);
/// Interval of the board monitor (fan loop, fan check, telemetry).
const MONITOR_INTERVAL: Duration = Duration::from_secs(2);
/// Monitor ticks between "Board status." log lines (about 10 s).
const STATUS_LOG_TICKS: u32 = 5;
/// Monitor ticks with too few spinning fans before every chain stops.
const FAN_FAILURE_TICKS: u32 = 3;
/// Settle time after the PLL write (the PLLs relock in well under 1 ms).
const PLL_SETTLE_DELAY: Duration = Duration::from_millis(50);
/// Settle time after switching the chips' UART, before the FPGA follows.
const BAUD_SWITCH_DELAY: Duration = Duration::from_millis(20);
/// Work frames kept queued in the 2,048-word FPGA work-tx FIFO (32 frames =
/// 1,152 words at 4 midstates, ~134 ms cushion at 450 MHz). A new block
/// (`Command::Replace`) flushes the FIFO immediately via `CTRL_RST_TX_FIFO`,
/// so a deep cushion prevents starvation without delaying block switches.
const WORK_TX_THRESHOLD_FRAMES: usize = 32;
/// Opencore nonces are drained until none arrives for this long.
const OPENCORE_QUIET: Duration = Duration::from_millis(300);
/// Longest time spent draining opencore nonces.
const OPENCORE_DRAIN_LIMIT: Duration = Duration::from_secs(3);
/// Longest wait for the work-tx FIFO to drain during bring-up.
const WORK_TX_TIMEOUT: Duration = Duration::from_secs(3);
/// Temperature read interval of the hash loop.
const TEMP_INTERVAL: Duration = Duration::from_secs(2);
/// Status (hashrate, shares) log interval of the hash loop.
const HASH_STATUS_INTERVAL: Duration = Duration::from_secs(30);

/// Sleep, returning early with an error if shutdown was requested.
fn sleep_or_abort(duration: Duration, abort: &AtomicBool) -> Result<()> {
    let end = Instant::now() + duration;
    loop {
        if abort.load(Ordering::SeqCst) {
            bail!("aborted by shutdown request");
        }
        let now = Instant::now();
        if now >= end {
            return Ok(());
        }
        std_thread::sleep((end - now).min(Duration::from_millis(50)));
    }
}

fn check_abort(abort: &AtomicBool) -> Result<()> {
    sleep_or_abort(Duration::ZERO, abort)
}

/// A powered, enumerated chain.
struct ChainState {
    chain: u8,
    chips: usize,
    chip_id: u16,
    fpga_version: String,
    fpga_build_id: u32,
    /// Current FPGA baud divisor, re-applied whenever the core is re-enabled.
    baud_divisor: u32,
    /// Divisor for the 115,740 baud the chips start at after a reset.
    init_baud_divisor: u32,
    /// Base divisor of this s9io version (4 on 1.x, 16 on 0.x).
    base_baud_div: u32,
    /// Clock driving the s9io `WORK_TIME` counter (100 MHz on 1.x, 50 MHz on 0.x).
    work_time_clk_hz: u32,
    pic_version: u8,
    power: PowerGuard<PicI2c>,
    reset: Gpio,
    io: S9ioChain,
}

impl ChainState {
    /// Holds the chips in reset, power-cycles them, and releases reset.
    fn reset_and_power_cycle(&mut self, abort: &AtomicBool) -> Result<()> {
        info!(chain = self.chain, "Resetting hashboard.");
        self.io.disable();
        self.reset.set(false)?;
        self.power.set_output(false)?;
        sleep_or_abort(INIT_DELAY, abort)?;
        self.power.set_output(true)?;
        sleep_or_abort(INIT_DELAY * 2, abort)?;
        self.reset.set(true)?;
        self.io.enable();
        // Disabling the core hard-resets its buffers. Restore the baud
        // divisor and clear the FIFOs in case anything else was reset.
        self.io.set_baud_divisor(self.baud_divisor);
        self.io.reset_fifos();
        sleep_or_abort(INIT_DELAY, abort)?;
        let stale = self.io.flush_responses()?;
        if stale > 0 {
            debug!(chain = self.chain, stale, "Discarded stale responses.");
        }
        Ok(())
    }
}

impl Drop for ChainState {
    fn drop(&mut self) {
        // Power goes first; the reset line and IP core follow.
        let _ = self.power.shutdown();
        if let Err(e) = self.reset.set(false) {
            warn!(chain = self.chain, error = %e, "Failed to assert hashboard reset.");
        }
    }
}

/// Error returned when the s9io work-tx FIFO stalls during open-core drain.
const WORK_TX_OPEN_CORES_DRAIN_ERR: &str = "s9io work-tx FIFO did not drain after opening cores";

fn is_work_tx_drain_error(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|cause| cause.to_string().contains(WORK_TX_OPEN_CORES_DRAIN_ERR))
}

/// Runs a chain bring-up closure, retrying at most once if the s9io work-tx
/// FIFO fails to drain after opening cores (seen occasionally on rapid
/// restarts). The failed attempt drops its `ChainState` first, power-cycling
/// the board before the retry.
fn run_with_single_drain_retry<T>(
    chain: u8,
    abort: &AtomicBool,
    retry_delay: Duration,
    mut attempt: impl FnMut() -> Result<T>,
) -> Result<T> {
    match attempt() {
        Ok(v) => Ok(v),
        Err(e) if is_work_tx_drain_error(&e) && !abort.load(Ordering::SeqCst) => {
            warn!(
                chain,
                error = format!("{e:#}"),
                "Work-tx FIFO stall during bring-up; power-cycling and retrying chain once."
            );
            sleep_or_abort(retry_delay, abort)?;
            attempt()
        }
        Err(e) => Err(e),
    }
}

/// Holds a switched-off hashboard unpowered: chips in reset and the PIC
/// reset into its bootloader, which turns its DC-DC converter off. Errors
/// are logged, not fatal: without the PIC heartbeat the converter also
/// turns itself off about 10 s after the last run stopped.
fn hold_chain_off(chain: u8, i2c: &Arc<Mutex<I2cBus>>) {
    let result = (|| -> Result<()> {
        // No Drop for Gpio: the line stays low after this returns.
        Gpio::output(gpio::reset_gpio(chain)?, false)?;
        Pic::new(PicI2c::new(Arc::clone(i2c), chain)?, chain).reset()
    })();
    match result {
        Ok(()) => info!(chain, "Hashboard switched off: supply off, no work."),
        Err(e) => warn!(
            chain,
            error = format!("{e:#}"),
            "Hashboard switched off, but turning its supply off failed; the PIC \
             turns it off about 10 s after the last heartbeat."
        ),
    }
}

fn bring_up_chain(
    chain: u8,
    config: &S9Config,
    devices: &[uio::UioDeviceInfo],
    i2c: &Arc<Mutex<I2cBus>>,
    abort: &AtomicBool,
) -> Result<ChainState> {
    let io = S9ioChain::open(devices, chain).with_context(|| {
        format!("chain {chain} s9io FPGA UIO device missing ({EXPECTED_S9_LAYOUT_HINT})")
    })?;
    // Cycling the enable bit hard-resets the core's buffers.
    io.disable();
    io.enable();
    let version = io.version();
    let build_id = io.build_id();
    if !s9io::build_id_is_plausible(build_id) || !version.is_antminer_s9() {
        bail!(
            "no s9io core answered (version {version}, build id {build_id:#010x}; {EXPECTED_S9_LAYOUT_HINT})"
        );
    }
    info!(chain, version = %version, build_id, "s9io IP core found.");
    if !version.is_known_register_map() {
        warn!(
            chain,
            version = %version,
            "s9io version is not a known register map (0.2 or 1.0)."
        );
    }
    io.reset_fifos();
    let base_div = version.base_baud_div();
    let (divisor, baud) = bm1387::uart_divisor(INIT_BAUD_RATE, s9io::IP_CORE_CLK_HZ, base_div)?;
    io.set_baud_divisor(divisor);
    io.set_midstate_count_log2(0);
    info!(chain, baud, divisor, base_div, "IP core baud rate set.");

    // Hold the chips in reset until the supply is up.
    let reset = Gpio::output(gpio::reset_gpio(chain)?, false).with_context(|| {
        format!("chain {chain} reset GPIO unavailable ({EXPECTED_S9_LAYOUT_HINT})")
    })?;

    let pic_addr = pic::i2c_address(chain)?;
    let mut pic = Pic::new(PicI2c::new(Arc::clone(i2c), chain)?, chain);
    // The flash read commands only work while the PIC sits in its
    // bootloader, so read them between reset and jump-to-app. A failed
    // read resets the PIC again so the parser is idle before the jump,
    // and the jump then runs so no chain is left in the bootloader. If an
    // I2C transfer itself fails, the sequence stops there: the chain is
    // refused and stays unpowered, with its DC-DC off after the reset.
    let mut flash_sections = None;
    let pic_version = (|| -> Result<u8> {
        pic.reset()?;
        if config.dump_pic_cal {
            let sections = pic.read_flash_sections();
            if sections.is_err() {
                pic.reset()?;
            }
            flash_sections = Some(sections);
        }
        pic.jump_to_app()?;
        pic.software_version()
    })()
    .with_context(|| {
        format!(
            "no PIC answered on chain {chain} (I2C {pic_addr:#04x}): early batch 1-5 / \
             unregulated C5 hashboards and unpowered chains are unsupported; refusing to \
             power the hashboard"
        )
    })?;
    info!(chain, pic_version = %format!("{pic_version:#04x}"), "PIC voltage controller running.");
    if pic_version != EXPECTED_PIC_VERSION {
        bail!(
            "PIC version mismatch on chain {chain}: reported {pic_version:#04x}, expected \
             {EXPECTED_PIC_VERSION:#04x} (non-S9/S9i/S9j voltage controller or unexpected PIC \
             firmware); refusing to power the hashboard"
        );
    }
    if let Some(flash_sections) = flash_sections {
        // Strictly read-only calibration dump; never writes or erases PIC flash.
        // The temperature offset is an application command, read after the jump.
        let result = flash_sections.map(|sections| {
            let temp_offset = pic.read_temp_offset().unwrap_or_else(|e| {
                warn!(
                    chain,
                    error = format!("{e:#}"),
                    "PIC temperature offset read failed."
                );
                [0xff; 8]
            });
            (sections, temp_offset)
        });
        match result.map(|((freq_raw, badcore_raw), temp_offset)| {
            pic::PicCalibration::parse(&freq_raw, &badcore_raw, temp_offset)
        }) {
            Ok(cal) => {
                let freq_summary = match &cal.chip_freq_indices {
                    Some(indices) => format!(
                        "present(min_idx={},max_idx={})",
                        indices.iter().copied().min().unwrap_or(0),
                        indices.iter().copied().max().unwrap_or(0)
                    ),
                    None => "absent".to_string(),
                };
                info!(
                    chain,
                    bad_cores = %cal.bad_core_summary(),
                    freq_table = %freq_summary,
                    backup_voltage_mv = ?cal.backup_voltage_mv,
                    test_ok_temp_c = ?cal.test_ok_temp_c,
                    temp_offset_raw = ?cal.temp_offset_raw,
                    "PIC flash calibration dump (read-only)."
                );
            }
            Err(e) => warn!(
                chain,
                error = format!("{e:#}"),
                "Read-only PIC flash calibration dump failed; continuing bring-up."
            ),
        }
    }
    check_abort(abort)?;

    let chain_voltage = config.voltage_for(chain);
    let chain_target_mhz = config.pll_hz_for(chain) / 1_000_000;
    info!(
        chain,
        voltage_v = %format!("{:.2}", chain_voltage.volts()),
        target_mhz = chain_target_mhz,
        "Powering chain with effective tuning."
    );
    let power = PowerGuard::enable(pic, chain_voltage)?;
    let mut state = ChainState {
        chain,
        chips: 0,
        chip_id: 0x1387,
        fpga_version: version.to_string(),
        fpga_build_id: build_id,
        baud_divisor: divisor,
        init_baud_divisor: divisor,
        base_baud_div: base_div,
        work_time_clk_hz: version.work_time_clk_hz(),
        pic_version,
        power,
        reset,
        io,
    };

    enumerate_chain(&mut state, config, abort)?;
    Ok(state)
}

/// Power-cycles and resets a powered chain, then enumerates its chips and
/// assigns and verifies their addresses at the start-up baud rate. Used at
/// bring-up and again when one hashboard is restarted.
fn enumerate_chain(state: &mut ChainState, config: &S9Config, abort: &AtomicBool) -> Result<()> {
    let chain = state.chain;
    let mut found = Vec::new();
    for attempt in 0..=config.enum_retries {
        let last = attempt == config.enum_retries;
        state.reset_and_power_cycle(abort)?;
        debug!(
            chain,
            ctrl = %format!("{:#010x}", state.io.ctrl()),
            baud = %format!("{:#010x}", state.io.baud_divisor()),
            cmd_stat = %format!("{:#010x}", state.io.cmd_stat()),
            err_cnt = state.io.crc_errors(),
            "s9io registers before enumeration."
        );
        info!(chain, attempt = attempt + 1, "Enumerating chips.");
        match chain::detect_chips(&mut state.io, CMD_TIMEOUT) {
            Ok(chips) if chips.len() >= EXPECTED_CHIPS_ON_CHAIN || last => {
                found = chips;
                break;
            }
            Ok(chips) => warn!(
                chain,
                found = chips.len(),
                expected = EXPECTED_CHIPS_ON_CHAIN,
                "Fewer chips than expected, retrying."
            ),
            Err(e) if !last => warn!(chain, error = %e, "Enumeration failed, retrying."),
            Err(e) => return Err(e),
        }
        sleep_or_abort(ENUM_RETRY_DELAY, abort)?;
    }
    if found.len() != EXPECTED_CHIPS_ON_CHAIN {
        if !config.allow_partial_chain {
            bail!(
                "unsupported hashboard layout on chain {chain}: enumerated {} BM1387 chips, \
                 expected {EXPECTED_CHIPS_ON_CHAIN} (non-S9/S9i/S9j board such as S9k/S9 SE/\
                 S9 Hydro/T9/T9+, or a board with dead chips; set {}=1 to override for a \
                 repair board)",
                found.len(),
                env::ALLOW_PARTIAL_CHAIN
            );
        }
        warn!(
            chain,
            found = found.len(),
            expected = EXPECTED_CHIPS_ON_CHAIN,
            "Allowing partial chain because {}=1 is set.",
            env::ALLOW_PARTIAL_CHAIN
        );
    }
    state.chip_id = found.first().map_or(0x1387, |c| c.chip_id);
    info!(
        chain,
        chips = found.len(),
        chip_id = "0x1387",
        "BM1387 chips detected."
    );

    chain::assign_addresses(
        &mut state.io,
        found.len(),
        INACTIVE_DELAY,
        SET_ADDRESS_DELAY,
    )?;
    sleep_or_abort(POST_ADDRESS_DELAY, abort)?;
    debug!(
        chain,
        cmd_stat = %format!("{:#010x}", state.io.cmd_stat()),
        err_cnt = state.io.crc_errors(),
        "s9io registers after addressing."
    );
    let verified = match chain::verify_addresses(&mut state.io, found.len(), CMD_TIMEOUT) {
        Ok(verified) => verified,
        Err(e) => {
            // Diagnostic: did chip 0 take its address?
            match chain::query_chip0_address(&mut state.io, CMD_TIMEOUT) {
                Ok(replies) => debug!(
                    chain,
                    responses = replies.len(),
                    values = %replies
                        .iter()
                        .map(|r| format!("{:#010x}", r.value))
                        .collect::<Vec<_>>()
                        .join(","),
                    cmd_stat = %format!("{:#010x}", state.io.cmd_stat()),
                    err_cnt = state.io.crc_errors(),
                    "Unicast CHIP_ADDRESS query to chip 0 after failed verification."
                ),
                Err(qe) => debug!(
                    chain,
                    error = %qe,
                    cmd_stat = %format!("{:#010x}", state.io.cmd_stat()),
                    err_cnt = state.io.crc_errors(),
                    "Unicast CHIP_ADDRESS query to chip 0 failed."
                ),
            }
            return Err(e);
        }
    };
    let last_addr = verified.last().map(|c| c.address).unwrap_or(0);
    info!(
        chain,
        chips = verified.len(),
        first_address = "0x00",
        last_address = %format!("{last_addr:#04x}"),
        "Chip addresses assigned and verified."
    );
    for (i, chip) in verified.iter().enumerate() {
        debug!(chain, index = i, chip = %chip, "Chip.");
    }
    let crc_errors = state.io.crc_errors();
    if crc_errors > 0 {
        warn!(chain, crc_errors, "s9io dropped responses with bad CRC.");
    }
    state.chips = verified.len();
    Ok(())
}

/// Plug-detect a connector. Errors (missing GPIO) count as "not present".
fn hashboard_present(chain: u8) -> Result<bool> {
    let plug = Gpio::input(gpio::plug_gpio(chain)?)?;
    plug.get()
}

/// Takes an enumerated chain from 115,740 baud idle to ready-to-hash.
///
/// Follows the order of Braiins' `bosminer-am1-s9` init: PLL, UART speed,
/// ticket mask, FPGA work timer and midstate mode, "open core" work, and
/// finally the temperature sensor. Any failure drops `state`, which turns
/// the hashboard off.
fn init_hashing(
    mut state: ChainState,
    config: &S9Config,
    abort: &AtomicBool,
) -> Result<HashingChain> {
    // Work starts at the bottom of the start ramp; the hash loop steps the
    // clock up to the configured one (see `thread::RAMP_START_MHZ`).
    let pll_hz = thread::ramp_start_hz(config.pll_hz_for(state.chain));
    let init = init_chain(&mut state, config, abort, pll_hz)?;
    Ok(HashingChain {
        state,
        temp_poller: init.temp_poller,
        midstates: config.midstates,
        pll_hz: init.pll_hz,
        chip_freq_mhz: init.chip_freq_mhz,
        first_reading: init.first_reading,
        config: Arc::new(config.clone()),
    })
}

/// What [`init_chain`] set up on an enumerated chain.
struct ChainInit {
    temp_poller: TempPoller,
    pll_hz: u32,
    chip_freq_mhz: [u32; EXPECTED_CHIPS_ON_CHAIN],
    first_reading: Temperature,
}

/// The steps of [`init_hashing`] on a chain it does not own, so one
/// hashboard can be restarted in place.
/// `pll_hz` is the broadcast clock to start at; per-chip overrides are
/// applied only when it is the configured clock.
fn init_chain(
    state: &mut ChainState,
    config: &S9Config,
    abort: &AtomicBool,
    pll_hz: u32,
) -> Result<ChainInit> {
    let start_pll_hz = pll_hz;
    let chain = state.chain;
    let chips = state.chips;

    // 1. PLL. Every chip derives its core clock from the 25 MHz chain
    //    oscillator through this PLL; a broadcast sets them all.
    let pll = PllConfig::from_frequency(CHIP_OSC_CLK_HZ, start_pll_hz)?;
    let pll_hz = pll.frequency_hz(CHIP_OSC_CLK_HZ);
    state
        .io
        .write_register(ChipAddress::All, bm1387::reg::PLL, pll.to_value())?;
    sleep_or_abort(PLL_SETTLE_DELAY, abort)?;
    let replies = state.io.query(
        &ChipCommand::GetStatus {
            address: ChipAddress::All,
            register: bm1387::reg::PLL,
        },
        CMD_TIMEOUT,
    )?;
    if replies.len() != chips {
        bail!(
            "after setting the PLL only {} of {chips} chips answered; the chain is unstable",
            replies.len()
        );
    }
    // Bit 31 of the readback is the PLL lock flag, not part of the setting.
    if let Some(r) = replies
        .iter()
        .find(|r| !PllConfig::readback_matches(pll.to_value(), r.value))
    {
        warn!(
            chain,
            expected = %format!("{:#010x}", pll.to_value()),
            read = %format!("{:#010x}", r.value),
            "A chip reports a different or unlocked PLL."
        );
    }
    info!(
        chain,
        mhz = %format!("{:.2}", f64::from(pll_hz) / 1e6),
        pll = %format!("{:#010x}", pll.to_value()),
        "Chip PLLs set."
    );

    // 1b. Optional per-chip PLL overrides via unicast register writes.
    // Track each chip's effective MHz for telemetry and pace FPGA work
    // using the fastest chip on the chain so no core starves.
    let base_mhz = (pll_hz + 500_000) / 1_000_000;
    let mut chip_freq_mhz = [base_mhz; EXPECTED_CHIPS_ON_CHAIN];
    let mut max_pll_hz = pll_hz;
    let overrides = if start_pll_hz == config.pll_hz_for(chain) {
        config.chip_pll_overrides_for(chain)
    } else {
        Vec::new()
    };
    if !overrides.is_empty() {
        let mut applied: Vec<(u8, PllConfig, u32)> = Vec::with_capacity(overrides.len());
        for (chip_idx, target_hz) in overrides {
            if usize::from(chip_idx) >= chips {
                warn!(
                    chain,
                    chip = chip_idx,
                    chips,
                    "Ignoring per-chip frequency override beyond enumerated chip count."
                );
                continue;
            }
            let chip_pll = PllConfig::from_frequency(CHIP_OSC_CLK_HZ, target_hz)?;
            let chip_hz = chip_pll.frequency_hz(CHIP_OSC_CLK_HZ);
            let chip_addr = ChipAddress::chip(usize::from(chip_idx))?;
            state
                .io
                .write_register(chip_addr, bm1387::reg::PLL, chip_pll.to_value())?;
            if let Some(slot) = chip_freq_mhz.get_mut(usize::from(chip_idx)) {
                *slot = (chip_hz + 500_000) / 1_000_000;
            }
            max_pll_hz = max_pll_hz.max(chip_hz);
            applied.push((chip_idx, chip_pll, chip_hz));
        }
        if !applied.is_empty() {
            sleep_or_abort(PLL_SETTLE_DELAY, abort)?;
            for &(chip_idx, chip_pll, chip_hz) in &applied {
                let chip_addr = ChipAddress::chip(usize::from(chip_idx))?;
                let readback = state
                    .io
                    .read_register(chip_addr, bm1387::reg::PLL, CMD_TIMEOUT)?;
                if !PllConfig::readback_matches(chip_pll.to_value(), readback) {
                    warn!(
                        chain,
                        chip = chip_idx,
                        expected = %format!("{:#010x}", chip_pll.to_value()),
                        read = %format!("{:#010x}", readback),
                        "Overridden chip reports a different or unlocked PLL."
                    );
                }
                debug!(
                    chain,
                    chip = chip_idx,
                    mhz = %format!("{:.2}", f64::from(chip_hz) / 1e6),
                    pll = %format!("{:#010x}", chip_pll.to_value()),
                    "Per-chip PLL override applied."
                );
            }
            info!(
                chain,
                overrides = applied.len(),
                max_mhz = %format!("{:.2}", f64::from(max_pll_hz) / 1e6),
                "Per-chip PLL overrides applied."
            );
        }
    }

    // 2. UART speed. The chips switch as soon as they take the
    //    MISC_CONTROL write, so the FPGA must follow right after; until it
    //    does, nothing on the chain can be read. `gate_block` lets the
    //    chips start hashing, `mmen` enables multi-midstate (AsicBoost).
    let (chip_div, chip_baud) = bm1387::chip_baud_divisor(TARGET_BAUD_RATE)?;
    let (fpga_div, fpga_baud) =
        bm1387::uart_divisor(TARGET_BAUD_RATE, s9io::IP_CORE_CLK_HZ, state.base_baud_div)?;
    if chip_baud != fpga_baud {
        bail!("chip ({chip_baud} Bd) and FPGA ({fpga_baud} Bd) cannot agree on a baud rate");
    }
    let misc = MiscControl::for_baud(chip_div, true, config.midstates.count() > 1);
    state.io.write_register(
        ChipAddress::All,
        bm1387::reg::MISC_CONTROL,
        misc.to_value()?,
    )?;
    std_thread::sleep(BAUD_SWITCH_DELAY);
    state.io.set_baud_divisor(fpga_div);
    state.baud_divisor = fpga_div;
    state.io.flush_responses()?;
    state.io.clear_crc_errors();
    info!(
        chain,
        baud = fpga_baud,
        chip_divisor = chip_div,
        fpga_divisor = fpga_div,
        base_div = state.base_baud_div,
        "Chain switched to the hashing baud rate."
    );

    // 3. Ticket mask: chips only report nonces whose hash has at least
    //    log2(chip_difficulty) more zero bits than difficulty 1. The
    //    broadcast readback doubles as the post-baud-switch check that all
    //    chips still talk.
    let mask = bm1387::ticket_mask(config.chip_difficulty)?;
    state
        .io
        .write_register(ChipAddress::All, bm1387::reg::TICKET_MASK, mask)?;
    let replies = state.io.query(
        &ChipCommand::GetStatus {
            address: ChipAddress::All,
            register: bm1387::reg::TICKET_MASK,
        },
        CMD_TIMEOUT,
    )?;
    if replies.len() != chips {
        bail!(
            "after switching to {fpga_baud} baud only {} of {chips} chips answered \
             (CRC errors: {}); check the s9io base divisor and the chain's signal integrity",
            replies.len(),
            state.io.crc_errors()
        );
    }
    if let Some(r) = replies.iter().find(|r| r.value != mask) {
        bail!(
            "a chip reads back ticket mask {:#010x}, expected {mask:#010x}",
            r.value
        );
    }
    info!(
        chain,
        chips,
        chip_difficulty = config.chip_difficulty,
        mask = %format!("{mask:#010x}"),
        "All chips answer at the new baud rate; ticket mask set."
    );

    // 4. FPGA work pacing. The FPGA sends one work frame per WORK_TIME
    //    ticks, slightly faster than the cores finish one (see
    //    `work_time_ticks`), and tags work with log2(midstates) bits.
    let mc = config.midstates;
    let ticks = work_time_ticks(mc, max_pll_hz, state.work_time_clk_hz);
    state.io.set_work_time(ticks);
    state.io.set_midstate_count_log2(mc.log2());
    state.io.reset_work_fifos();
    state
        .io
        .set_work_tx_threshold((WORK_TX_THRESHOLD_FRAMES * mc.words_per_work()) as u32);
    debug!(
        chain,
        work_time = ticks,
        midstates = mc.count(),
        "s9io work engine configured."
    );

    // 5. "Open core": the BM1387 only starts its cores after each has
    //    received one work, so send NUM_CORES_ON_CHIP zero jobs. Their
    //    nonces are meaningless and discarded below.
    for id in 0..NUM_CORES_ON_CHIP as u32 {
        let start = Instant::now();
        while !state.io.work_tx_wants_work() {
            if start.elapsed() > WORK_TX_TIMEOUT {
                bail!(
                    "s9io work-tx FIFO stopped draining while opening cores; is the core enabled?"
                );
            }
            std_thread::sleep(Duration::from_millis(1));
        }
        state
            .io
            .push_work(&WorkFrame::opencore(id, mc).to_fifo_words(mc)?)?;
    }
    let start = Instant::now();
    while !state.io.work_tx_empty() {
        if start.elapsed() > WORK_TX_TIMEOUT {
            bail!("{WORK_TX_OPEN_CORES_DRAIN_ERR}");
        }
        sleep_or_abort(Duration::from_millis(5), abort)?;
    }
    // The opencore jobs carry an easy target, so the cores keep
    // reporting their nonces for a while. Discard them until none has
    // arrived for OPENCORE_QUIET, so they are not mistaken for replies
    // to real work later.
    let mut discarded = 0u32;
    let start = Instant::now();
    let mut quiet_since = Instant::now();
    while quiet_since.elapsed() < OPENCORE_QUIET && start.elapsed() < OPENCORE_DRAIN_LIMIT {
        if state.io.pop_nonce()?.is_some() {
            discarded += 1;
            quiet_since = Instant::now();
        } else {
            sleep_or_abort(Duration::from_millis(5), abort)?;
        }
    }
    state.io.reset_work_fifos();
    debug!(chain, cores = NUM_CORES_ON_CHIP, discarded, "Cores opened.");

    // 6. Temperature sensor. No sensor means no thermal protection, so no
    //    hashing.
    let Some(mut sensor) = TempSensor::probe(&mut state.io, chips)? else {
        bail!(
            "no temperature sensor answered behind chips 58..=62; refusing to hash \
             without thermal protection (the chain can still be probed with {}=1)",
            env::PROBE_ONLY
        );
    };
    if sensor.model() == SensorModel::Nct218 {
        warn!(
            chain,
            chip = sensor.chip(),
            addr = %format!("{:#04x}", sensor.i2c_address()),
            offset_c = NCT218_DIE_ESTIMATE_OFFSET_C,
            "NCT218 sensor has no remote die channel; using estimated die temperature \
             (PCB + 15 C) for fan control and thermal cutoff."
        );
    }
    let reading = sensor
        .read(&mut state.io)
        .context("first temperature read failed")?;
    let mut guard = ThermalGuard::new(ThermalLimits::default());
    if let ThermalVerdict::Trip(reason) = guard.observe(Some(&reading)) {
        bail!("refusing to hash: {reason}");
    }
    info!(
        chain,
        sensor = sensor.model().name(),
        chip = sensor.chip(),
        i2c_address = %format!("{:#04x}", sensor.i2c_address()),
        pcb_c = ?reading.pcb_c(),
        die_c = ?reading.die_c(),
        "Temperature sensor found."
    );

    let cmd = state
        .io
        .take_cmd()
        .context("s9io command window already detached")?;
    let temp_poller = TempPoller::spawn(chain, sensor, cmd, reading, TEMP_INTERVAL)?;

    Ok(ChainInit {
        temp_poller,
        pll_hz,
        chip_freq_mhz,
        first_reading: reading,
    })
}

/// A chain ready to hash, driven by its [`S9HashThread`].
struct HashingChain {
    state: ChainState,
    temp_poller: TempPoller,
    midstates: MidstateCount,
    /// Actual broadcast PLL frequency (the nearest the PLL can make).
    pll_hz: u32,
    /// Effective per-chip PLL frequencies in MHz after any unicast overrides.
    chip_freq_mhz: [u32; EXPECTED_CHIPS_ON_CHAIN],
    first_reading: Temperature,
    /// Settings a restart brings the chain up at (the configured ones).
    config: Arc<S9Config>,
}

impl HashingChain {
    fn params(&self, config: &S9Config) -> ChainParams {
        ChainParams {
            chain: self.state.chain,
            chips: self.state.chips,
            pll_hz: self.pll_hz,
            configured_pll_hz: config.pll_hz_for(self.state.chain),
            chip_overrides: config.chip_pll_overrides_for(self.state.chain),
            ramp_hold: thread::RAMP_HOLD,
            midstates: config.midstates,
            chip_difficulty: config.chip_difficulty,
            // The open-core jobs used IDs below this.
            first_work_id: NUM_CORES_ON_CHIP as u32,
            thermal: ThermalLimits::default(),
            temp_interval: TEMP_INTERVAL,
            status_interval: HASH_STATUS_INTERVAL,
        }
    }
}

impl ChainHardware for HashingChain {
    fn wants_work(&mut self) -> bool {
        self.state.io.work_tx_wants_work()
    }

    fn push_work(&mut self, words: &[u32]) -> Result<()> {
        self.state.io.push_work(words)
    }

    fn pop_nonce(&mut self) -> Result<Option<(u32, u32)>> {
        self.state.io.pop_nonce()
    }

    fn flush_work(&mut self) {
        self.state.io.reset_work_fifos();
    }

    fn read_temperature(&mut self) -> Result<Temperature> {
        self.temp_poller.latest()
    }

    fn crc_errors(&mut self) -> u32 {
        self.state.io.crc_errors()
    }

    fn set_voltage(&mut self, voltage: Voltage) -> Result<()> {
        self.state.power.set_voltage(voltage)
    }

    fn set_chain_freq(&mut self, pll_hz: u32) -> Result<u32> {
        let pll = PllConfig::from_frequency(CHIP_OSC_CLK_HZ, pll_hz)?;
        let actual_hz = pll.frequency_hz(CHIP_OSC_CLK_HZ);
        self.temp_poller
            .write_register(ChipAddress::All, bm1387::reg::PLL, pll.to_value())?;
        let ticks = work_time_ticks(self.midstates, actual_hz, self.state.work_time_clk_hz);
        self.state.io.set_work_time(ticks);
        self.pll_hz = actual_hz;
        let mhz = (actual_hz + 500_000) / 1_000_000;
        self.chip_freq_mhz = [mhz; EXPECTED_CHIPS_ON_CHAIN];
        Ok(actual_hz)
    }

    fn set_chip_freq(&mut self, chip: u8, pll_hz: u32, max_chain_pll_hz: u32) -> Result<u32> {
        let chip_addr = ChipAddress::chip(usize::from(chip))?;
        let pll = PllConfig::from_frequency(CHIP_OSC_CLK_HZ, pll_hz)?;
        let actual_hz = pll.frequency_hz(CHIP_OSC_CLK_HZ);
        self.temp_poller
            .write_register(chip_addr, bm1387::reg::PLL, pll.to_value())?;
        let pace_hz = actual_hz.max(max_chain_pll_hz);
        let ticks = work_time_ticks(self.midstates, pace_hz, self.state.work_time_clk_hz);
        self.state.io.set_work_time(ticks);
        if let Some(slot) = self.chip_freq_mhz.get_mut(usize::from(chip)) {
            *slot = (actual_hz + 500_000) / 1_000_000;
        }
        Ok(actual_hz)
    }

    fn set_ticket_mask(&mut self, mask: u32) -> Result<()> {
        self.temp_poller
            .write_register(ChipAddress::All, bm1387::reg::TICKET_MASK, mask)
    }

    fn restart(&mut self, abort: &AtomicBool, off: Duration, pll_hz: u32) -> Result<Restarted> {
        let chain = self.state.chain;
        let config = Arc::clone(&self.config);
        let chips_before = self.state.chips;
        // Never start above the configured clock.
        let pll_hz = pll_hz.min(config.pll_hz_for(chain));
        // The temperature poller owns the command window: stop it (this
        // unmaps the window) before anything else talks to the chips.
        self.temp_poller.stop();
        self.state.io.reset_work_fifos();
        // Supply off for `off`, then back at the configured voltage and at
        // the baud rate the chips start at after their reset.
        self.state.io.disable();
        self.state.reset.set(false)?;
        self.state.power.set_output(false)?;
        sleep_or_abort(off, abort)?;
        self.state.power.set_voltage(config.voltage_for(chain))?;
        self.state.baud_divisor = self.state.init_baud_divisor;
        let devices = uio::scan(Path::new(uio::SYSFS_UIO_ROOT))
            .context("cannot list the s9io UIO devices for the restart")?;
        self.state.io.reattach_cmd(&devices)?;
        enumerate_chain(&mut self.state, &config, abort)?;
        if self.state.chips != chips_before {
            bail!(
                "chain {chain} came back with {} chips instead of {chips_before}",
                self.state.chips
            );
        }
        let init = init_chain(&mut self.state, &config, abort, pll_hz)?;
        self.temp_poller = init.temp_poller;
        self.pll_hz = init.pll_hz;
        self.chip_freq_mhz = init.chip_freq_mhz;
        Ok(Restarted {
            pll_hz: init.pll_hz,
            chip_difficulty: config.chip_difficulty,
            reading: init.first_reading,
        })
    }

    fn power_off(&mut self) {
        // Stop the background temperature poller before disabling the chain
        // or its s9io IP core so it never touches cmd-rx during teardown.
        self.temp_poller.stop();
        self.state.io.reset_work_fifos();
        if let Err(e) = self.state.power.shutdown() {
            error!(
                chain = self.state.chain,
                error = format!("{e:#}"),
                "Failed to disable DC-DC."
            );
        }
        if let Err(e) = self.state.reset.set(false) {
            warn!(chain = self.state.chain, error = %e, "Failed to assert hashboard reset.");
        }
    }
}

/// A running hash loop as the board sees it.
struct ChainLoop {
    chain: u8,
    volts: f32,
    chips: usize,
    freq_mhz: u32,
    chip_freq_mhz: [u32; EXPECTED_CHIPS_ON_CHAIN],
    tune: ChainTuneHandle,
    telemetry: Arc<Mutex<ChainTelemetry>>,
    join: Option<std_thread::JoinHandle<()>>,
    /// Per-chip duplicate counts when the autotuner last locked: the chip
    /// health matrix counts duplicates from here on, so the ones autotune
    /// sweeps provoke do not stick to chips that are healthy now.
    dup_baseline: [u64; EXPECTED_CHIPS_ON_CHAIN],
    /// Per-chip expected nonces, accumulated with `valid_nonces` (see
    /// [`accumulate_expected_nonces`]).
    expected_nonces: [f64; EXPECTED_CHIPS_ON_CHAIN],
    /// Sum of the chain's valid nonces at the last tick, to notice when the
    /// hash thread's counters start again from zero.
    last_valid_nonces: u64,
}

/// Adds each chip's expected nonces for `dt_secs` of hashing at its clock
/// `freqs` and the ticket difficulty in force, so `expected` stays
/// comparable with the chips' cumulative `valid_nonces`: nothing is added
/// while the chain is idle, and both start again from zero together when
/// the counters restart. `last_valid` tracks the counters' sum.
fn accumulate_expected_nonces(
    expected: &mut [f64; EXPECTED_CHIPS_ON_CHAIN],
    last_valid: &mut u64,
    chips: &[ChipStats; EXPECTED_CHIPS_ON_CHAIN],
    freqs: &[u32; EXPECTED_CHIPS_ON_CHAIN],
    chip_difficulty: u32,
    hashing: bool,
    dt_secs: f64,
) {
    let valid: u64 = chips.iter().map(|c| c.valid_nonces).sum();
    if valid < *last_valid {
        *expected = [0.0; EXPECTED_CHIPS_ON_CHAIN];
    }
    *last_valid = valid;
    if hashing && dt_secs > 0.0 {
        for (e, &f) in expected.iter_mut().zip(freqs) {
            *e += autotuner::expected_chip_nonces(f, chip_difficulty, dt_secs);
        }
    }
}

/// The broadcast and per-chip clocks in MHz a board really runs, for its
/// expected nonces and the page: the ramp clock on every chip while the
/// start ramp runs (`ramp_mhz`), otherwise the clocks set.
fn running_clocks(
    ramp_mhz: Option<u32>,
    freq_mhz: u32,
    chip_freqs: &[u32; EXPECTED_CHIPS_ON_CHAIN],
) -> (u32, [u32; EXPECTED_CHIPS_ON_CHAIN]) {
    match ramp_mhz {
        Some(mhz) => (mhz, [mhz; EXPECTED_CHIPS_ON_CHAIN]),
        None => (freq_mhz, *chip_freqs),
    }
}

/// Everything the board owns while it runs.
struct S9Board {
    // Dropped before the fans (see Drop).
    /// Probe mode: enumerated chains held idle.
    probe_chains: Vec<ChainState>,
    /// Hashing mode: one loop per chain. Each loop owns its chain.
    loops: Vec<ChainLoop>,
    /// Tells every hash loop to stop (shutdown, fan or thermal fault).
    stop: Arc<AtomicBool>,
    /// Latched by a thermal trip or fan failure: fans stay at 100 %.
    fault: Arc<AtomicBool>,
    fan: Arc<Mutex<FanControl>>,
    fan_loop: Option<FanController>,
    min_fans: usize,
    low_fan_ticks: u32,
    /// Fan channels that were spinning at bring-up; warns if any drop to 0 RPM while PWM is high.
    active_fan_channels: [bool; fan::FAN_RPS_COUNT],
    /// Two-stage chain-then-chip autotuner state machine.
    autotuner: Autotuner,
    /// Board configuration from the environment, before any saved profile
    /// is applied, so a fresh autotune starts from the configured seeds
    /// and not from the last winner.
    autotune_config: S9Config,
    /// Sequence number of the last fresh autotune request handled.
    autotune_reset_seq: u64,
    /// Closed-loop target used when switching back to automatic fan control.
    auto_target_c: f32,
    /// Sequence number of the last live fan mode request applied.
    fan_request_seq: u64,
    /// True while manual mode is overridden to 100 % by over-temperature.
    manual_safety_override: bool,
    /// Fixed duty requested in manual mode.
    manual_percent: Option<u8>,
    /// Boards present but switched off (`MUJINA_S9_CHAINS_OFF`), held
    /// unpowered for this run.
    switched_off: Vec<u8>,
}

impl S9Board {
    fn bring_up(config: &S9Config, abort: &AtomicBool) -> Result<(Self, Vec<Box<dyn HashThread>>)> {
        let devices = uio::scan(Path::new(uio::SYSFS_UIO_ROOT))
            .with_context(|| format!("failed to scan UIO devices ({EXPECTED_S9_LAYOUT_HINT})"))?;
        debug!(count = devices.len(), "UIO devices found.");

        let mut fan = FanControl::open(&devices).with_context(|| {
            format!("FPGA fan-control UIO device missing ({EXPECTED_S9_LAYOUT_HINT})")
        })?;
        let pwm = config.bring_up_fan_speed();
        fan.set_pwm(pwm)?;
        info!(pwm, "Fan speed set.");

        let start = Instant::now();
        let initial_fan_rpm: [u32; fan::FAN_RPS_COUNT];
        loop {
            let rpm = fan.rpm();
            let spinning = rpm.iter().filter(|&&r| r > 0).count();
            if spinning >= config.min_fans {
                info!(rpm = ?rpm, spinning, "Fans running.");
                if spinning < 2 {
                    warn!(
                        pwm,
                        rpm = ?rpm,
                        spinning,
                        "Only {spinning} fan reports RPM while PWM is active; \
                         if this is not a single-fan conversion, check fan cabling or tach signal."
                    );
                }
                initial_fan_rpm = rpm;
                break;
            }
            if start.elapsed() > FAN_SPINUP_TIMEOUT {
                bail!(
                    "only {spinning} fan(s) report RPM (need {}); not powering hashboards. \
                     Check the fan cables, or lower {} if fewer fans are fitted",
                    config.min_fans,
                    env::MIN_FANS
                );
            }
            sleep_or_abort(Duration::from_millis(500), abort)?;
        }

        let fan_loop = match config.fan {
            FanMode::Auto { target_c } => Some(FanController::new(
                FanCurve::new(target_c, MIN_FAN_SPEED),
                pwm,
            )),
            FanMode::Fixed(_) => None,
        };
        let loaded_profile = if !config.probe_only && config.autotune_policy == AutotunePolicy::Auto
        {
            match TuneProfile::load(&config.tune_profile_path) {
                Ok(profile) => {
                    info!(
                        path = %config.tune_profile_path.display(),
                        chains = profile.chains.len(),
                        mode = profile.mode.as_str(),
                        "Loaded saved autotuner profile."
                    );
                    Some(profile)
                }
                Err(e) => {
                    info!(
                        path = %config.tune_profile_path.display(),
                        reason = format!("{e:#}"),
                        "No valid saved autotuner profile; will run two-stage autotune."
                    );
                    None
                }
            }
        } else {
            None
        };

        // The chains always come up at the environment settings, even with a
        // saved profile: powering up straight at a low saved voltage could
        // leave a chain at about a third of its hashrate. The autotuner walks
        // the chains to the saved settings once they are hashing.
        let mut board = Self {
            probe_chains: Vec::new(),
            loops: Vec::new(),
            switched_off: Vec::new(),
            stop: Arc::new(AtomicBool::new(false)),
            fault: Arc::new(AtomicBool::new(false)),
            fan: Arc::new(Mutex::new(fan)),
            fan_loop,
            auto_target_c: match config.fan {
                FanMode::Auto { target_c } => target_c,
                FanMode::Fixed(_) => thermal::DEFAULT_TARGET_C,
            },
            // Ignore requests made before this board came up.
            fan_request_seq: fan_control::latest_seq(),
            manual_safety_override: false,
            manual_percent: match config.fan {
                FanMode::Fixed(pwm) => Some(pwm),
                FanMode::Auto { .. } => None,
            },
            min_fans: config.min_fans,
            low_fan_ticks: 0,
            active_fan_channels: initial_fan_rpm.map(|r| r > 0),
            autotuner: Autotuner::disabled(config.autotuner_config()),
            autotune_config: config.clone(),
            // Ignore reset requests made before this board came up.
            autotune_reset_seq: crate::api::autotune_reset::latest_seq(),
        };

        let i2c = Arc::new(Mutex::new(I2cBus::open(&config.i2c_bus).with_context(
            || {
                format!(
                    "PIC I2C bus {} unavailable ({EXPECTED_S9_LAYOUT_HINT})",
                    config.i2c_bus.display()
                )
            },
        )?));
        let mut ready = Vec::new();
        for &chain in &config.chains {
            check_abort(abort)?;
            match hashboard_present(chain) {
                Ok(true) => info!(chain, "Hashboard present."),
                Ok(false) | Err(_) if !config.chains_explicit => {
                    info!(chain, "No hashboard on this connector.");
                    continue;
                }
                Ok(false) => {
                    warn!(
                        chain,
                        "No hashboard detected on a connector listed in {}.",
                        env::CHAINS
                    );
                    continue;
                }
                Err(e) => {
                    warn!(
                        chain,
                        error = format!("{e:#}"),
                        expected_layout = EXPECTED_S9_LAYOUT_HINT,
                        "Cannot read the plug-detect GPIO."
                    );
                    continue;
                }
            }
            if config.chains_off.contains(&chain) {
                // Switched off: keep it unpowered and give it no work. A
                // program restart may find it still on from the last run,
                // so turn it off explicitly.
                hold_chain_off(chain, &i2c);
                board.switched_off.push(chain);
                continue;
            }
            let result = run_with_single_drain_retry(chain, abort, INIT_DELAY, || {
                let state = bring_up_chain(chain, config, &devices, &i2c, abort)?;
                info!(
                    chain,
                    chips = state.chips,
                    pic_version = %format!("{:#04x}", state.pic_version),
                    "Chain enumerated."
                );
                if config.probe_only {
                    Ok(Err(state))
                } else {
                    Ok(Ok(init_hashing(state, config, abort)?))
                }
            });
            match result {
                Ok(Ok(hw)) => ready.push(hw),
                Ok(Err(state)) => board.probe_chains.push(state),
                Err(e) => {
                    error!(
                        chain,
                        error = format!("{e:#}"),
                        "Chain bring-up failed; it stays off."
                    );
                    check_abort(abort)?;
                }
            }
        }
        if board.probe_chains.is_empty() && ready.is_empty() {
            if board.switched_off.is_empty() {
                bail!("no hashboard came up (see the errors above)");
            }
            // Every board that came up is switched off: keep running for
            // the web UI and the fans, so one can be switched back on.
            info!(off = ?board.switched_off, "All hashboards are switched off.");
        }

        let fpga_info = ready
            .first()
            .map(|h| (h.state.fpga_version.as_str(), h.state.fpga_build_id))
            .or_else(|| {
                board
                    .probe_chains
                    .first()
                    .map(|s| (s.fpga_version.as_str(), s.fpga_build_id))
            });
        let chain_identities: Vec<String> = ready
            .iter()
            .map(|h| {
                format!(
                    "J{}:pic={:#04x},chips={},chip_id={:#06x},sensor={}@chip{}/{:#04x}",
                    h.state.chain,
                    h.state.pic_version,
                    h.state.chips,
                    h.state.chip_id,
                    h.temp_poller.model().name(),
                    h.temp_poller.chip(),
                    h.temp_poller.i2c_address()
                )
            })
            .chain(board.probe_chains.iter().map(|s| {
                format!(
                    "J{}:pic={:#04x},chips={},chip_id={:#06x},sensor=probe-only",
                    s.chain, s.pic_version, s.chips, s.chip_id
                )
            }))
            .collect();
        info!(
            fpga_version = %fpga_info.map_or("none", |(v, _)| v),
            fpga_build_id = %fpga_info.map_or_else(|| "none".to_string(), |(_, b)| format!("{b:#010x}")),
            ram_mib = %read_system_ram_mib().map_or_else(|| "unknown".to_string(), |m| m.to_string()),
            fan_rpm = ?initial_fan_rpm,
            chains = ?chain_identities,
            "Antminer S9 hardware identity."
        );

        let mut threads: Vec<Box<dyn HashThread>> = Vec::with_capacity(ready.len());
        for hw in ready {
            let params = hw.params(config);
            let chain = params.chain;
            let volts = config.voltage_for(chain).volts();
            info!(
                chain,
                voltage_v = %format!("{volts:.2}"),
                mhz = %format!("{:.2}", f64::from(params.pll_hz) / 1e6),
                "Chain ready with effective tuning."
            );
            let telemetry = Arc::new(Mutex::new(ChainTelemetry {
                temperature: Some(hw.first_reading),
                ..Default::default()
            }));
            let on_fault = {
                let fan = Arc::clone(&board.fan);
                let fault = Arc::clone(&board.fault);
                let stop = Arc::clone(&board.stop);
                Box::new(move |chain: u8, reason: &str| {
                    // One board overheating usually means poor airflow
                    // for all of them: stop everything, fans to full.
                    fault.store(true, Ordering::SeqCst);
                    stop.store(true, Ordering::SeqCst);
                    if let Err(e) = fan.lock().set_pwm(100) {
                        error!(error = %e, "Failed to set fans to 100 %.");
                    }
                    error!(
                        chain,
                        reason, "Chain fault: stopping all chains, fans at 100 %."
                    );
                })
            };
            info!(
                chain,
                nominal_ths = %format!("{:.2}", u64::from(params.nominal_hashrate()) as f64 / 1e12),
                "Starting hash loop."
            );
            let chips_count = params.chips;
            // What the board runs once its start ramp is done; while it
            // runs, the hash loop reports the ramp clock.
            let freq_mhz = params.configured_pll_hz / 1_000_000;
            let chip_freq_mhz = config.chip_freqs_at(chain, params.configured_pll_hz);
            let (thread, join) = S9HashThread::spawn(
                params,
                hw,
                Arc::clone(&telemetry),
                Arc::clone(&board.stop),
                on_fault,
            )?;
            let tune = thread.tune_handle();
            threads.push(Box::new(thread));
            board.loops.push(ChainLoop {
                chain,
                volts,
                chips: chips_count,
                freq_mhz,
                chip_freq_mhz,
                tune,
                telemetry,
                join: Some(join),
                dup_baseline: [0; EXPECTED_CHIPS_ON_CHAIN],
                expected_nonces: [0.0; EXPECTED_CHIPS_ON_CHAIN],
                last_valid_nonces: 0,
            });
        }

        if !config.probe_only && !board.loops.is_empty() {
            let active_chains: Vec<(u8, usize)> =
                board.loops.iter().map(|l| (l.chain, l.chips)).collect();
            let active_ids: Vec<u8> = active_chains.iter().map(|&(c, _)| c).collect();
            // Starting operating point per chain, measured first as the
            // autotuner's baseline reference. It comes from the environment
            // settings, never from a saved profile, so a new tune is fresh.
            let tune_starts = config.tune_starts(&active_chains);
            let at_cfg = config.autotuner_config();
            // Switched-off boards keep their saved tuning in every profile
            // this run saves (a forced tune too), for when they are on again.
            let kept: BTreeMap<u8, ChainProfile> = if board.switched_off.is_empty() {
                BTreeMap::new()
            } else {
                loaded_profile
                    .clone()
                    .or_else(|| TuneProfile::load(&config.tune_profile_path).ok())
                    .map(|p| {
                        p.chains
                            .into_iter()
                            .filter(|(c, _)| board.switched_off.contains(c))
                            .collect()
                    })
                    .unwrap_or_default()
            };
            board.autotuner = match config.autotune_policy {
                AutotunePolicy::Off => Autotuner::disabled(at_cfg),
                AutotunePolicy::Auto => match loaded_profile {
                    Some(ref profile) if profile.covers_chains(&active_ids) => {
                        info!(
                            path = %config.tune_profile_path.display(),
                            chains = ?active_ids,
                            "Walking chains to the saved autotuner profile."
                        );
                        Autotuner::resume_profile(at_cfg, &tune_starts, profile)
                            .with_profile_created(profile.created_unix)
                    }
                    _ => {
                        info!(
                            mode = config.autotune_mode.as_str(),
                            chains = ?active_ids,
                            "Starting two-stage chain-then-chip autotuner."
                        );
                        Autotuner::start_tuning(at_cfg, &tune_starts)?
                    }
                },
                AutotunePolicy::Force => {
                    info!(
                        mode = config.autotune_mode.as_str(),
                        chains = ?active_ids,
                        "Forcing fresh two-stage chain-then-chip autotune."
                    );
                    Autotuner::start_tuning(at_cfg, &tune_starts)?
                }
            };
            board.autotuner.keep_chains(kept);
        }

        // Tell the API whether a fresh autotune request would be acted on,
        // so it can refuse one that handle_autotune_reset would ignore.
        use crate::api::autotune_reset::{ResetAvailability, set_availability};
        set_availability(if config.probe_only || board.loops.is_empty() {
            ResetAvailability::NoBoard
        } else if config.autotune_policy == AutotunePolicy::Off {
            ResetAvailability::AutotuneOff
        } else {
            ResetAvailability::Ready
        });

        Ok((board, threads))
    }

    /// Handles a fresh autotune request from the web UI: deletes the saved
    /// profile and restarts the autotuner from Stage 1. Does nothing when
    /// autotuning is off or no chains are hashing; the API already refuses
    /// those requests (see `autotune_reset::availability`).
    fn handle_autotune_reset(&mut self) {
        let seq = crate::api::autotune_reset::latest_seq();
        if seq == self.autotune_reset_seq {
            return;
        }
        self.autotune_reset_seq = seq;
        let config = &self.autotune_config;
        if config.autotune_policy == AutotunePolicy::Off || self.loops.is_empty() {
            info!("Fresh autotune requested, but autotuning is off; ignoring.");
            return;
        }
        // Switched-off boards keep their saved lines: rewrite the profile
        // with only those, so the boards that are on tune afresh.
        let kept = self.autotuner.kept_profile();
        match &kept {
            Some(profile) => match profile.save_atomic(&config.tune_profile_path) {
                Ok(()) => info!(
                    path = %config.tune_profile_path.display(),
                    kept = ?profile.chains.keys().collect::<Vec<_>>(),
                    "Cleared saved autotune profile except switched-off hashboards."
                ),
                Err(e) => warn!(error = %e, "Could not rewrite saved autotune profile."),
            },
            None => match std::fs::remove_file(&config.tune_profile_path) {
                Ok(()) => info!(
                    path = %config.tune_profile_path.display(),
                    "Deleted saved autotune profile."
                ),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => warn!(error = %e, "Could not delete saved autotune profile."),
            },
        }
        let chains: Vec<(u8, usize)> = self.loops.iter().map(|l| (l.chain, l.chips)).collect();
        let starts = config.tune_starts(&chains);
        match Autotuner::start_tuning(config.autotuner_config(), &starts) {
            Ok(fresh) => {
                self.autotuner = fresh;
                self.autotuner
                    .keep_chains(kept.map(|p| p.chains).unwrap_or_default());
                info!("Fresh autotune started from Stage 1.");
            }
            Err(e) => warn!(error = %e, "Could not restart the autotuner."),
        }
    }

    /// One monitor step: fan loop, fan health, telemetry.
    fn tick(&mut self, base: &BoardTelemetry, dt_secs: f32, log_status: bool) -> BoardTelemetry {
        let chains: Vec<ChainTelemetry> = self
            .loops
            .iter()
            .map(|l| l.telemetry.lock().clone())
            .collect();
        let running = chains.iter().filter(|c| c.running).count();
        let hottest = chains
            .iter()
            .filter(|c| c.running)
            .filter_map(|c| c.temperature.as_ref())
            .filter_map(|t| t.die_c().or(t.pcb_c()))
            .reduce(f32::max);

        let mut fan = self.fan.lock();
        let spinning = fan.spinning();
        let powered = running > 0 || !self.probe_chains.is_empty();
        if powered && spinning < self.min_fans {
            self.low_fan_ticks += 1;
            warn!(spinning, "Too few fans report RPM.");
            if self.low_fan_ticks >= FAN_FAILURE_TICKS && !self.fault.swap(true, Ordering::SeqCst) {
                error!(spinning, "Fan failure: stopping all chains.");
                self.stop.store(true, Ordering::SeqCst);
                self.probe_chains.clear();
            }
        } else {
            self.low_fan_ticks = 0;
        }

        if let Some(request) = fan_control::take_new(&mut self.fan_request_seq) {
            match request {
                FanModeRequest::Auto => {
                    if self.fan_loop.is_none() {
                        self.fan_loop = Some(FanController::new(
                            FanCurve::new(self.auto_target_c, MIN_FAN_SPEED),
                            fan.pwm(),
                        ));
                    }
                    self.manual_percent = None;
                    self.manual_safety_override = false;
                    info!("Fan control switched to automatic (closed loop).");
                }
                FanModeRequest::Manual(percent) => {
                    self.fan_loop = None;
                    self.manual_percent = Some(percent);
                    self.manual_safety_override = false;
                    info!(percent, "Fan control switched to manual fixed duty.");
                }
            }
        }

        let faulted = self.fault.load(Ordering::SeqCst);
        let target = if faulted {
            Some(100)
        } else if let Some(manual) = self.manual_percent {
            // Safety: manual mode never keeps the fans slow when a board
            // runs well above the closed-loop target; release with 2 C of
            // hysteresis. The per-chain thermal cutoff stays active.
            let margin =
                thermal::FanCurve::new(self.auto_target_c, MIN_FAN_SPEED).full_speed_margin_c;
            if let Some(t) = hottest {
                if t >= self.auto_target_c + margin {
                    if !self.manual_safety_override {
                        warn!(
                            hottest_c = t,
                            manual, "Manual fan speed overridden: board too hot, fans to 100 %."
                        );
                    }
                    self.manual_safety_override = true;
                } else if t < self.auto_target_c + margin - 2.0 {
                    self.manual_safety_override = false;
                }
            }
            Some(if self.manual_safety_override {
                100
            } else {
                manual
            })
        } else {
            self.fan_loop.as_mut().map(|l| l.update(hottest, dt_secs))
        };
        if let Some(pwm) = target
            && pwm != fan.pwm()
        {
            if let Err(e) = fan.set_pwm(pwm) {
                error!(error = %e, "Failed to set fan speed.");
            } else {
                debug!(pwm, hottest_c = ?hottest, "Fan speed adjusted.");
            }
        }

        let pwm = fan.pwm();
        let rpm = fan.rpm();
        drop(fan);
        if powered && pwm >= MIN_FAN_SPEED {
            let stalled: Vec<usize> = rpm
                .iter()
                .enumerate()
                .filter(|&(i, &r)| self.active_fan_channels[i] && r == 0)
                .map(|(i, _)| i)
                .collect();
            if !stalled.is_empty() {
                warn!(
                    pwm,
                    rpm = ?rpm,
                    stalled_channels = ?stalled,
                    "Fan channel(s) reading 0 RPM while PWM is active; check fan cabling or tach signal."
                );
            }
        }
        if log_status {
            let hashrate: u64 = chains.iter().map(|c| u64::from(c.hashrate)).sum();
            info!(
                rpm = ?rpm,
                pwm,
                hottest_c = ?hottest,
                running_chains = running,
                probe_chains = self.probe_chains.len(),
                ths = %format!("{:.3}", hashrate as f64 / 1e12),
                fault = self.fault.load(Ordering::SeqCst),
                "Board status."
            );
        }

        if !self.fault.load(Ordering::SeqCst) && !self.loops.is_empty() {
            let snapshots: Vec<ChainSnapshot> = self
                .loops
                .iter()
                .zip(&chains)
                .map(|(l, c)| ChainSnapshot {
                    chain: l.chain,
                    running: c.running,
                    hashing: c.hashing,
                    chip_count: l.chips,
                    die_temp_c: c.temperature.as_ref().and_then(Temperature::die_c),
                    pcb_temp_c: c.temperature.as_ref().and_then(Temperature::pcb_c),
                    chip_difficulty: c.chip_difficulty,
                    chips: c.chips,
                    ramping: c.ramp_mhz.is_some(),
                })
                .collect();
            self.handle_autotune_reset();
            self.autotuner.set_fan_duty(pwm);
            let actions = self
                .autotuner
                .tick(Duration::from_secs_f32(dt_secs.max(0.0)), &snapshots);
            for action in actions {
                self.apply_tune_action(action);
            }
        }

        let automatic = self.fan_loop.is_some() && !self.fault.load(Ordering::SeqCst);
        // Remember every tach channel that has reported a spinning fan, so a
        // fan that later stalls is still reported (at 0 RPM) while headers
        // with nothing plugged in stay hidden.
        for (i, &r) in rpm.iter().enumerate() {
            if r > 0 {
                self.active_fan_channels[i] = true;
            }
        }
        let fans: Vec<Fan> = rpm
            .iter()
            .enumerate()
            .filter(|&(i, _)| self.active_fan_channels[i])
            .map(|(i, &rpm)| Fan {
                name: format!("fan{i}"),
                rpm: Some(rpm),
                percent: Some(pwm),
                target_percent: (!automatic).then_some(pwm),
            })
            .collect();
        let mut temperatures = Vec::new();
        let mut powers = Vec::new();
        let mut chip_telemetry = Vec::with_capacity(self.loops.len());
        let tuning = self.autotuner.is_tuning();
        for (l, c) in self.loops.iter_mut().zip(&chains) {
            for (base, st) in l.dup_baseline.iter_mut().zip(&c.chips) {
                if tuning {
                    // While tuning, the post-lock baseline follows the counters.
                    *base = st.duplicates;
                } else if st.duplicates < *base {
                    // The chain restarted and its counters began again at zero.
                    *base = 0;
                }
            }
            let t = c.temperature.as_ref();
            temperatures.push(TemperatureSensor {
                name: format!("j{}-pcb", l.chain),
                temperature: t
                    .and_then(Temperature::pcb_c)
                    .map(ApiTemperature::from_celsius),
            });
            temperatures.push(TemperatureSensor {
                name: format!("j{}-die", l.chain),
                temperature: t
                    .and_then(Temperature::die_c)
                    .map(ApiTemperature::from_celsius),
            });
            let voltage_v = if c.running { l.volts } else { 0.0 };
            powers.push(PowerMeasurement {
                name: format!("j{}", l.chain),
                voltage_v: Some(voltage_v),
                current_a: None,
                power_w: None,
            });
            let (freq_mhz, chip_freqs) = running_clocks(c.ramp_mhz, l.freq_mhz, &l.chip_freq_mhz);
            accumulate_expected_nonces(
                &mut l.expected_nonces,
                &mut l.last_valid_nonces,
                &c.chips,
                &chip_freqs,
                c.chip_difficulty,
                c.running && c.hashing,
                f64::from(dt_secs.max(0.0)),
            );
            let chip_count = l.chips.min(EXPECTED_CHIPS_ON_CHAIN);
            let chips = (0..chip_count)
                .map(|idx| {
                    let st = c.chips[idx];
                    ChipTelemetry {
                        chip: idx as u8,
                        freq_mhz: chip_freqs[idx],
                        valid_nonces: st.valid_nonces,
                        duplicates: st.duplicates,
                        recent_duplicates: st.duplicates.saturating_sub(l.dup_baseline[idx]),
                        hw_errors: st.hw_errors,
                        below_target: st.below_target,
                        expected_nonces: l.expected_nonces[idx].round() as u64,
                    }
                })
                .collect();
            chip_telemetry.push(ChainChipsTelemetry {
                chain: l.chain,
                running: c.running,
                freq_mhz,
                ramping: c.ramp_mhz.is_some(),
                voltage_v,
                hashrate_hs: c.measured_hashrate.filter(|_| c.running).map(u64::from),
                valid_work: Some(c.valid_work),
                below_target: c.chips[..chip_count].iter().map(|s| s.below_target).sum(),
                chips,
            });
        }
        // Every board list in connector order (J6, J7, J8).
        chip_telemetry.sort_by_key(|c| c.chain);
        let mut autotuner = self.autotuner.status();
        autotuner.chains.sort_by_key(|c| c.chain);
        let mut chains_off = self.switched_off.clone();
        chains_off.sort_unstable();
        BoardTelemetry {
            fans,
            temperatures,
            powers,
            chip_telemetry,
            autotuner: Some(autotuner),
            chains_off,
            fan_control: Some(FanControlStatus {
                mode: if self.manual_percent.is_some() {
                    "manual".into()
                } else {
                    "auto".into()
                },
                manual_percent: self.manual_percent,
                pwm_percent: pwm,
                safety_override: faulted
                    || (self.manual_percent.is_some() && self.manual_safety_override),
                min_manual_percent: fan_control::MIN_MANUAL_PERCENT,
                max_manual_percent: fan_control::MAX_MANUAL_PERCENT,
            }),
            ..base.clone()
        }
    }

    fn apply_tune_action(&mut self, action: TuneAction) {
        match action {
            TuneAction::SetChainVoltage { chain, voltage_mv } => {
                let Ok(voltage) = Voltage::new(voltage_mv as f32 / 1000.0) else {
                    warn!(
                        chain,
                        voltage_mv, "Autotuner produced out-of-range voltage."
                    );
                    return;
                };
                if let Some(l) = self.loops.iter_mut().find(|l| l.chain == chain) {
                    if let Err(e) = l.tune.send(TuneCommand::SetVoltage(voltage)) {
                        warn!(chain, error = %e, "Failed to dispatch live voltage update.");
                    } else {
                        l.volts = voltage.volts();
                    }
                }
            }
            TuneAction::SetChainFreq { chain, freq_mhz } => {
                if let Some(l) = self.loops.iter_mut().find(|l| l.chain == chain) {
                    let pll_hz = freq_mhz * 1_000_000;
                    if let Err(e) = l.tune.send(TuneCommand::SetChainFreq { pll_hz }) {
                        warn!(chain, error = %e, "Failed to dispatch live chain frequency update.");
                    } else {
                        l.freq_mhz = freq_mhz;
                        l.chip_freq_mhz = [freq_mhz; EXPECTED_CHIPS_ON_CHAIN];
                    }
                }
            }
            TuneAction::RestartChain {
                chain,
                off,
                start_freq_mhz,
            } => {
                let config = &self.autotune_config;
                if let Some(l) = self.loops.iter_mut().find(|l| l.chain == chain) {
                    let base_hz = config.pll_hz_for(chain);
                    let pll_hz = (start_freq_mhz * 1_000_000).min(base_hz);
                    if let Err(e) = l.tune.send(TuneCommand::Restart { off, pll_hz }) {
                        warn!(chain, error = %e, "Failed to dispatch hashboard restart.");
                    } else {
                        // The board comes back at the configured voltage and
                        // ramps to the start clock (per-chip overrides only at
                        // the configured clock); during the ramp the hash
                        // loop reports the clock it runs (`ramp_mhz`).
                        l.volts = config.voltage_for(chain).volts();
                        l.freq_mhz = pll_hz / 1_000_000;
                        l.chip_freq_mhz = config.chip_freqs_at(chain, pll_hz);
                    }
                }
            }
            TuneAction::SetChipDifficulty { chain, difficulty } => {
                if let Some(l) = self.loops.iter().find(|l| l.chain == chain)
                    && let Err(e) = l.tune.send(TuneCommand::SetChipDifficulty(difficulty))
                {
                    warn!(chain, error = %e, "Failed to dispatch chip difficulty update.");
                }
            }
            TuneAction::SetChipFreq {
                chain,
                chip,
                freq_mhz,
            } => {
                if let Some(l) = self.loops.iter_mut().find(|l| l.chain == chain) {
                    let idx = usize::from(chip);
                    if idx < EXPECTED_CHIPS_ON_CHAIN {
                        l.chip_freq_mhz[idx] = freq_mhz;
                    }
                    let max_mhz = l.chip_freq_mhz.iter().copied().max().unwrap_or(freq_mhz);
                    let cmd = TuneCommand::SetChipFreq {
                        chip,
                        pll_hz: freq_mhz * 1_000_000,
                        max_chain_pll_hz: max_mhz * 1_000_000,
                    };
                    if let Err(e) = l.tune.send(cmd) {
                        warn!(chain, chip, error = %e, "Failed to dispatch live chip frequency update.");
                    }
                }
            }
        }
    }
}

impl Drop for S9Board {
    fn drop(&mut self) {
        // Stop every hash loop; each powers its chain off as it exits.
        self.stop.store(true, Ordering::SeqCst);
        for l in &mut self.loops {
            if let Some(join) = l.join.take()
                && join.join().is_err()
            {
                error!(
                    chain = l.chain,
                    "Hash loop panicked; its chain is off (dropped)."
                );
            }
        }
        // Turn every probed hashboard off while the fans are still running.
        self.probe_chains.clear();
        // The fan controller drops last (once the hash loops' fault hooks
        // have released it) and goes to its fail-safe speed.
    }
}

/// Sets `abort` when SIGINT or SIGTERM arrives.
fn spawn_abort_on_signal(abort: Arc<AtomicBool>) -> Result<tokio::task::JoinHandle<()>> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut sigint = signal(SignalKind::interrupt())?;
    let mut sigterm = signal(SignalKind::terminate())?;
    Ok(tokio::spawn(async move {
        tokio::select! {
            _ = sigint.recv() => {}
            _ = sigterm.recv() => {}
        }
        abort.store(true, Ordering::SeqCst);
    }))
}

async fn create_board() -> Result<BackplaneConnector> {
    let config = S9Config::from_env()?;
    let mode = if config.probe_only {
        "probe"
    } else {
        "hashing"
    };
    info!(
        mode,
        chains = ?config.chains,
        auto_detect = !config.chains_explicit,
        fan = ?config.fan,
        volts = %format!("{:.2}", config.voltage.volts()),
        mhz = config.pll_hz / 1_000_000,
        midstates = config.midstates.count(),
        chip_difficulty = config.chip_difficulty,
        "Starting Antminer S9 bring-up."
    );
    if let FanMode::Fixed(pwm) = config.fan {
        warn!(
            pwm,
            "Fixed fan speed requested: closed-loop fan control is off (thermal cutoff stays on)."
        );
    }

    let abort = Arc::new(AtomicBool::new(false));
    let signal_task = spawn_abort_on_signal(Arc::clone(&abort))?;
    let bring_up = {
        let config = config.clone();
        let abort = Arc::clone(&abort);
        tokio::task::spawn_blocking(move || S9Board::bring_up(&config, &abort))
    };
    let result = bring_up.await;
    signal_task.abort();
    let (board, threads) = result.context("S9 bring-up task panicked")??;

    let summary: Vec<String> = board
        .probe_chains
        .iter()
        .map(|c| format!("J{}:{} chips", c.chain, c.chips))
        .chain(board.loops.iter().map(|l| format!("J{}:hashing", l.chain)))
        .collect();
    info!(mode, chains = ?summary, "Antminer S9 ready.");

    let info = BoardInfo {
        model: BOARD_NAME.into(),
        firmware_version: None,
        serial_number: Some("antminer-s9".into()),
    };
    let base = BoardTelemetry {
        name: "antminer-s9".into(),
        model: info.model.clone(),
        serial: info.serial_number.clone(),
        ..Default::default()
    };
    let mut board = board;
    let (telemetry_tx, telemetry_rx) = watch::channel(board.tick(&base, 0.0, true));

    let board = Arc::new(Mutex::new(Some(board)));
    tokio::spawn(monitor(
        Arc::clone(&board),
        telemetry_tx,
        base,
        config.probe_only.then_some(config.probe_hold),
    ));

    let shutdown_board = Arc::clone(&board);
    let shutdown = Box::pin(async move {
        let taken = shutdown_board.lock().take();
        if let Some(b) = taken
            && let Err(e) = tokio::task::spawn_blocking(move || drop(b)).await
        {
            error!(error = %e, "S9 shutdown task panicked.");
        }
        info!("Antminer S9 shut down: hashboards off, fans at fail-safe speed.");
    });

    Ok(BackplaneConnector {
        info,
        threads,
        telemetry_rx,
        shutdown: Some(shutdown),
    })
}

/// Runs the fan loop and fan check, publish telemetry, and end the probe
/// hold (probe mode only).
async fn monitor(
    board: Arc<Mutex<Option<S9Board>>>,
    telemetry_tx: watch::Sender<BoardTelemetry>,
    base: BoardTelemetry,
    probe_hold: Option<Duration>,
) {
    let start = tokio::time::Instant::now();
    let mut held = probe_hold.is_some();
    let hold_until = start + probe_hold.unwrap_or_default();
    let mut interval = tokio::time::interval(MONITOR_INTERVAL);
    let mut last = start;
    let mut ticks: u32 = 0;
    loop {
        tokio::select! {
            _ = interval.tick() => {}
            _ = tokio::time::sleep_until(hold_until), if held => {}
        }
        let now = tokio::time::Instant::now();
        let dt = (now - last).as_secs_f32();
        last = now;
        ticks = ticks.wrapping_add(1);
        let chains_to_drop = {
            let mut guard = board.lock();
            let Some(b) = guard.as_mut() else {
                return;
            };
            telemetry_tx.send_replace(b.tick(&base, dt, ticks.is_multiple_of(STATUS_LOG_TICKS)));
            if held && now >= hold_until {
                held = false;
                std::mem::take(&mut b.probe_chains)
            } else {
                Vec::new()
            }
        };
        if !chains_to_drop.is_empty() {
            let _ = tokio::task::spawn_blocking(move || drop(chains_to_drop)).await;
            info!("Probe hold finished: DC-DC disabled on all chains; fans stay on until exit.");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn cfg(pairs: &[(&str, &str)]) -> Result<S9Config> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        S9Config::from_lookup(|k| map.get(k).cloned())
    }

    #[test]
    fn hashboard_switches_parse_strictly_and_unset_means_all_on() {
        // Unset or empty: every board on, exactly as before the setting.
        assert!(cfg(&[]).unwrap().chains_off.is_empty());
        assert!(cfg(&[(env::CHAINS_OFF, "")]).unwrap().chains_off.is_empty());
        assert_eq!(cfg(&[]).unwrap().chains, [6, 7, 8]);
        assert_eq!(cfg(&[(env::CHAINS_OFF, "7")]).unwrap().chains_off, [7]);
        assert_eq!(
            cfg(&[(env::CHAINS_OFF, " 8, 6,8 ")]).unwrap().chains_off,
            [8, 6]
        );
        // Switching a board off never changes which connectors are looked at.
        let c = cfg(&[(env::CHAINS_OFF, "6,7,8")]).unwrap();
        assert_eq!(
            (c.chains.as_slice(), c.chains_explicit),
            ([6, 7, 8].as_slice(), false)
        );
        for bad in ["9", "0", "J7", "7;8", "-1"] {
            assert!(cfg(&[(env::CHAINS_OFF, bad)]).is_err(), "{bad}");
        }
    }

    #[test]
    fn defaults_hash_safely_on_detected_boards() {
        let c = cfg(&[]).unwrap();
        assert_eq!(c.chains, [6, 7, 8]);
        assert!(!c.chains_explicit);
        assert_eq!(
            c.fan,
            FanMode::Auto {
                target_c: thermal::DEFAULT_TARGET_C
            }
        );
        assert_eq!(c.bring_up_fan_speed(), BRING_UP_FAN_SPEED);
        assert_eq!(c.voltage, Voltage::new(8.6).unwrap());
        assert_eq!(c.pll_hz, 250_000_000);
        assert_eq!(c.midstates, MidstateCount::FOUR);
        assert_eq!(c.chip_difficulty, 64);
        assert!(!c.probe_only);
        assert_eq!(c.probe_hold, Duration::from_secs(10));
        assert_eq!(c.min_fans, 2);
        assert_eq!(c.enum_retries, 3);
        assert_eq!(c.i2c_bus, PathBuf::from("/dev/i2c-0"));
    }

    #[test]
    fn overrides() {
        let c = cfg(&[
            (env::CHAINS, "7"),
            (env::FAN_SPEED, "80"),
            (env::VOLTAGE, "8.7"),
            (env::FREQ_MHZ, "400"),
            (env::MIDSTATES, "1"),
            (env::CHIP_DIFFICULTY, "256"),
            (env::PROBE_ONLY, "1"),
            (env::PROBE_HOLD_SECS, "20"),
            (env::MIN_FANS, "1"),
            (env::ENUM_RETRIES, "0"),
        ])
        .unwrap();
        assert_eq!(c.chains, [7]);
        assert!(c.chains_explicit);
        assert_eq!(c.fan, FanMode::Fixed(80));
        assert_eq!(c.bring_up_fan_speed(), 80);
        assert_eq!(c.voltage, Voltage::new(8.7).unwrap());
        assert_eq!(c.pll_hz, 400_000_000);
        assert_eq!(c.midstates, MidstateCount::ONE);
        assert_eq!(c.chip_difficulty, 256);
        assert!(c.probe_only);
        assert_eq!(c.probe_hold, Duration::from_secs(20));
        assert_eq!(c.min_fans, 1);
        assert_eq!(c.enum_retries, 0);
        assert_eq!(cfg(&[(env::CHAINS, " 8, 6,8 ")]).unwrap().chains, [8, 6]);
        assert_eq!(
            cfg(&[(env::VOLTAGE_MV, "8800")]).unwrap().voltage,
            Voltage::new(8.8).unwrap()
        );
        assert_eq!(
            cfg(&[(env::TARGET_TEMP_C, "60")]).unwrap().fan,
            FanMode::Auto { target_c: 60.0 }
        );
        assert!(!cfg(&[(env::PROBE_ONLY, "0")]).unwrap().probe_only);
    }

    #[test]
    fn rejects_unsafe_values() {
        for bad in [
            (env::FAN_SPEED, "30"),
            (env::FAN_SPEED, "101"),
            (env::TARGET_TEMP_C, "80"),
            (env::TARGET_TEMP_C, "40"),
            (env::VOLTAGE, "9.4"),
            (env::VOLTAGE, "7.5"),
            (env::VOLTAGE, "abc"),
            (env::VOLTAGE_MV, "9300"),
            (env::VOLTAGE_MV, "7900"),
            (env::FREQ_MHZ, "99"),
            (env::FREQ_MHZ, "651"),
            (env::MIDSTATES, "3"),
            (env::MIDSTATES, "8"),
            (env::CHIP_DIFFICULTY, "0"),
            (env::CHIP_DIFFICULTY, "100"),
            (env::CHAINS, "9"),
            (env::CHAINS, ","),
            (env::PROBE_HOLD_SECS, "601"),
            (env::MIN_FANS, "0"),
            (env::MIN_FANS, "5"),
            (env::ENUM_RETRIES, "7"),
            (env::TARGET_TEMP_C, "NaN"),
            (env::TARGET_TEMP_C, "inf"),
            (env::TARGET_TEMP_C, "-inf"),
            (env::VOLTAGE, "NaN"),
            (env::VOLTAGE, "inf"),
            (env::I2C_BUS, "i2c-0"),
            (env::I2C_BUS, "/etc/passwd"),
            (env::I2C_BUS, "/dev/../etc/passwd"),
            (env::I2C_BUS, "/dev"),
        ] {
            assert!(cfg(&[bad]).is_err(), "{bad:?} should be rejected");
        }
        assert!(cfg(&[(env::VOLTAGE, "8.6"), (env::VOLTAGE_MV, "8600")]).is_err());
    }

    #[test]
    fn default_frequency_is_reachable() {
        let pll = PllConfig::from_frequency(CHIP_OSC_CLK_HZ, DEFAULT_FREQ_MHZ * 1_000_000).unwrap();
        assert_eq!(pll.frequency_hz(CHIP_OSC_CLK_HZ), 250_000_000);
    }

    #[test]
    fn truthiness() {
        assert!(truthy("1"));
        assert!(truthy("yes"));
        assert!(!truthy("0"));
        assert!(!truthy("False"));
        assert!(!truthy(""));
    }

    #[test]
    fn abortable_sleep() {
        let abort = AtomicBool::new(false);
        assert!(sleep_or_abort(Duration::from_millis(1), &abort).is_ok());
        abort.store(true, Ordering::SeqCst);
        assert!(sleep_or_abort(Duration::from_secs(60), &abort).is_err());
    }

    #[test]
    fn per_chain_voltage_and_freq_overrides() {
        let c = cfg(&[
            (env::VOLTAGE, "8.30"),
            (env::FREQ_MHZ, "350"),
            (env::CHAIN_VOLTAGES, "6:8.15, 8:8.25"),
            (env::CHAIN_FREQS, "6:450, 7:425"),
        ])
        .unwrap();
        assert_eq!(c.voltage_for(6), Voltage::new(8.15).unwrap());
        assert_eq!(c.voltage_for(7), Voltage::new(8.30).unwrap());
        assert_eq!(c.voltage_for(8), Voltage::new(8.25).unwrap());
        assert_eq!(c.pll_hz_for(6), 450_000_000);
        assert_eq!(c.pll_hz_for(7), 425_000_000);
        assert_eq!(c.pll_hz_for(8), 350_000_000);
    }

    #[test]
    fn expected_nonces_use_the_ramp_clock_during_the_start_ramp() {
        let mut set = [450; EXPECTED_CHIPS_ON_CHAIN];
        set[5] = 475;
        assert_eq!(
            running_clocks(Some(350), 450, &set),
            (350, [350; EXPECTED_CHIPS_ON_CHAIN])
        );
        assert_eq!(running_clocks(None, 450, &set), (450, set));
        // Overrides only at the configured clock.
        let c = cfg(&[(env::FREQ_MHZ, "400"), (env::CHIP_FREQS, "6:5=425")]).unwrap();
        assert_eq!(c.chip_freqs_at(6, 400_000_000)[5], 425);
        assert_eq!(
            c.chip_freqs_at(6, 300_000_000),
            [300; EXPECTED_CHIPS_ON_CHAIN]
        );
        assert_eq!(thread::ramp_start_hz(450_000_000), 300_000_000);
        assert_eq!(thread::ramp_start_hz(250_000_000), 250_000_000);
    }

    #[test]
    fn expected_nonces_follow_clock_difficulty_idle_and_restart() {
        let mut expected = [0.0; EXPECTED_CHIPS_ON_CHAIN];
        let mut last = 0;
        let mut chips = [ChipStats::default(); EXPECTED_CHIPS_ON_CHAIN];
        let mut freqs = [450; EXPECTED_CHIPS_ON_CHAIN];
        let one = |f, d, s| autotuner::expected_chip_nonces(f, d, s);
        // 60 s at 450 MHz, difficulty 64.
        accumulate_expected_nonces(&mut expected, &mut last, &chips, &freqs, 64, true, 60.0);
        let a = one(450, 64, 60.0);
        assert!((expected[0] - a).abs() < 1e-9);
        // Clock change on chip 3 only: it accrues at its new clock.
        freqs[3] = 475;
        chips[0].valid_nonces = 10;
        accumulate_expected_nonces(&mut expected, &mut last, &chips, &freqs, 64, true, 60.0);
        assert!((expected[0] - 2.0 * a).abs() < 1e-9);
        assert!((expected[3] - (a + one(475, 64, 60.0))).abs() < 1e-9);
        // Difficulty 16 gives four times the nonces for the same time.
        accumulate_expected_nonces(&mut expected, &mut last, &chips, &freqs, 16, true, 60.0);
        assert!((expected[0] - (2.0 * a + one(450, 16, 60.0))).abs() < 1e-9);
        assert!((one(450, 16, 60.0) - 4.0 * a).abs() < 1e-9);
        // Idle adds nothing.
        let before = expected;
        accumulate_expected_nonces(&mut expected, &mut last, &chips, &freqs, 16, false, 600.0);
        assert_eq!(expected, before);
        // Counters restarting (a board restart) start both again from zero.
        chips[0].valid_nonces = 0;
        accumulate_expected_nonces(&mut expected, &mut last, &chips, &freqs, 64, true, 60.0);
        assert!((expected[0] - a).abs() < 1e-9);
    }

    #[test]
    fn fresh_tune_starts_from_env_settings_not_the_saved_profile() {
        let env_cfg = cfg(&[
            (env::VOLTAGE, "8.30"),
            (env::FREQ_MHZ, "350"),
            (env::CHAIN_FREQS, "6:450"),
        ])
        .unwrap();
        let profile = TuneProfile {
            version: autotuner::PROFILE_VERSION,
            mode: AutotuneMode::Efficiency,
            chains: BTreeMap::from([(
                6,
                autotuner::ChainProfile {
                    voltage_mv: 7950,
                    base_freq_mhz: 375,
                    chip_freqs: BTreeMap::new(),
                },
            )]),
            created_unix: None,
        };
        // Bring-up and the tune starts use the configured settings; the
        // saved profile is reached later, under load, by the autotuner.
        let starts = env_cfg.tune_starts(&[(6, 63), (7, 63)]);
        assert_eq!(starts, vec![(6, 63, 8300, 450), (7, 63, 8300, 350)]);
        let tuner = Autotuner::resume_profile(env_cfg.autotuner_config(), &starts, &profile);
        let st = tuner.status();
        assert_eq!(st.stage, "resuming");
        assert_eq!(st.chains[0].voltage_v, 8.3);
        assert_eq!(st.chains[0].base_freq_mhz, 450);
    }

    #[test]
    fn rejects_invalid_per_chain_overrides() {
        for bad in [
            (env::CHAIN_VOLTAGES, ""),
            (env::CHAIN_VOLTAGES, "6"),
            (env::CHAIN_VOLTAGES, "6:8.15:extra"),
            (env::CHAIN_VOLTAGES, "0:8.15"),
            (env::CHAIN_VOLTAGES, "9:8.15"),
            (env::CHAIN_VOLTAGES, "6:8.15,6:8.20"),
            (env::CHAIN_VOLTAGES, "6:7.50"),
            (env::CHAIN_VOLTAGES, "6:9.50"),
            (env::CHAIN_VOLTAGES, "6:NaN"),
            (env::CHAIN_VOLTAGES, "6:inf"),
            (env::CHAIN_FREQS, ""),
            (env::CHAIN_FREQS, "6"),
            (env::CHAIN_FREQS, "6:450:extra"),
            (env::CHAIN_FREQS, "0:450"),
            (env::CHAIN_FREQS, "9:450"),
            (env::CHAIN_FREQS, "6:450,6:425"),
            (env::CHAIN_FREQS, "6:99"),
            (env::CHAIN_FREQS, "6:651"),
            (env::CHAIN_FREQS, "6:abc"),
        ] {
            assert!(cfg(&[bad]).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn drain_retry_retries_once_only_on_fifo_drain_error() {
        let abort = AtomicBool::new(false);
        let delay = Duration::from_millis(1);

        // Recovers on the single retry.
        let mut calls = 0;
        let ok = run_with_single_drain_retry(6, &abort, delay, || {
            calls += 1;
            if calls == 1 {
                bail!("{WORK_TX_OPEN_CORES_DRAIN_ERR}");
            }
            Ok(42)
        })
        .unwrap();
        assert_eq!(ok, 42);
        assert_eq!(calls, 2);

        // Bounded strictly to 1 retry (2 total attempts).
        let mut calls = 0;
        let err = run_with_single_drain_retry::<()>(6, &abort, delay, || {
            calls += 1;
            bail!("{WORK_TX_OPEN_CORES_DRAIN_ERR}");
        });
        assert!(err.is_err());
        assert_eq!(calls, 2);

        // Does not retry unrelated bring-up errors.
        let mut calls = 0;
        let err = run_with_single_drain_retry::<()>(6, &abort, delay, || {
            calls += 1;
            bail!("PIC firmware mismatch");
        });
        assert!(err.is_err());
        assert_eq!(calls, 1);

        // Does not retry when abort is set.
        abort.store(true, Ordering::SeqCst);
        let mut calls = 0;
        let err = run_with_single_drain_retry::<()>(6, &abort, delay, || {
            calls += 1;
            bail!("{WORK_TX_OPEN_CORES_DRAIN_ERR}");
        });
        assert!(err.is_err());
        assert_eq!(calls, 1);
    }

    #[test]
    fn parses_per_chip_freq_overrides() {
        let c = cfg(&[(env::CHIP_FREQS, "6:0=425, 6:12=400, 7:5-7=425, 8:62=650")]).unwrap();
        assert_eq!(
            c.chip_pll_overrides_for(6),
            vec![(0, 425_000_000), (12, 400_000_000)]
        );
        assert_eq!(
            c.chip_pll_overrides_for(7),
            vec![(5, 425_000_000), (6, 425_000_000), (7, 425_000_000)]
        );
        assert_eq!(c.chip_pll_overrides_for(8), vec![(62, 650_000_000)]);
    }

    #[test]
    fn rejects_invalid_per_chip_freq_overrides() {
        let huge = "6:0=400,".repeat(600);
        for bad in [
            "",
            "5:0=400",
            "9:0=400",
            "6:63=400",
            "6:10-5=400",
            "6:0=99",
            "6:0=651",
            "6:0=400,6:0=425",
            "6:5=400,6:3-7=425",
            "6:0:1=400",
            "6:0=400=425",
            "6:0",
            huge.as_str(),
        ] {
            assert!(
                cfg(&[(env::CHIP_FREQS, bad)]).is_err(),
                "expected {bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn parses_allow_partial_chain_and_dump_pic_cal() {
        let def = cfg(&[]).unwrap();
        assert!(!def.allow_partial_chain);
        assert!(!def.dump_pic_cal);

        let on = cfg(&[(env::ALLOW_PARTIAL_CHAIN, "1"), (env::DUMP_PIC_CAL, "true")]).unwrap();
        assert!(on.allow_partial_chain);
        assert!(on.dump_pic_cal);

        assert!(cfg(&[(env::ALLOW_PARTIAL_CHAIN, "maybe")]).is_err());
        assert!(cfg(&[(env::DUMP_PIC_CAL, "2")]).is_err());
    }

    #[test]
    fn parses_proc_meminfo_total_mib() {
        let sample = "MemTotal:         510976 kB
MemFree:          312000 kB
";
        assert_eq!(parse_meminfo_mib(sample), Some(499));
        assert_eq!(
            parse_meminfo_mib(
                "MemFree: 1000 kB
"
            ),
            None
        );
    }

    #[test]
    fn autotuner_env_config_parsing() {
        let from_pairs = |pairs: &[(&str, &str)]| {
            S9Config::from_lookup(|k| {
                pairs
                    .iter()
                    .find(|&&(pk, _)| pk == k)
                    .map(|&(_, v)| v.to_string())
            })
        };
        let cfg = from_pairs(&[]).unwrap();
        assert_eq!(cfg.autotune_policy, AutotunePolicy::Off);
        assert_eq!(cfg.autotune_mode, AutotuneMode::Efficiency);
        assert_eq!(cfg.tune_profile_path, PathBuf::from(DEFAULT_PROFILE_PATH));

        let cfg = from_pairs(&[
            (env::AUTOTUNE, "auto"),
            (env::AUTOTUNE_MODE, "balanced"),
            (env::TUNE_PROFILE, "/tmp/custom-tune.conf"),
        ])
        .unwrap();
        assert_eq!(cfg.autotune_policy, AutotunePolicy::Auto);
        assert_eq!(cfg.autotune_mode, AutotuneMode::Balanced);
        assert_eq!(
            cfg.tune_profile_path,
            PathBuf::from("/tmp/custom-tune.conf")
        );

        let cfg = from_pairs(&[(env::AUTOTUNE, "force")]).unwrap();
        assert_eq!(cfg.autotune_policy, AutotunePolicy::Force);

        assert!(from_pairs(&[(env::AUTOTUNE, "bogus")]).is_err());
        assert!(from_pairs(&[(env::AUTOTUNE_MODE, "max")]).is_err());
        assert!(from_pairs(&[(env::TUNE_PROFILE, "/boot/../etc/passwd")]).is_err());
    }

    #[test]
    fn tune_min_voltage_is_range_checked_and_only_raises_the_floor() {
        let from_pairs = |pairs: &[(&str, &str)]| {
            S9Config::from_lookup(|k| {
                pairs
                    .iter()
                    .find(|&&(pk, _)| pk == k)
                    .map(|&(_, v)| v.to_string())
            })
        };
        let floor =
            |pairs: &[(&str, &str)]| from_pairs(pairs).unwrap().autotuner_config().min_voltage_mv;
        assert_eq!(floor(&[]), 7_950);
        assert_eq!(floor(&[(env::TUNE_MIN_VOLTAGE, "8.05")]), 8_050);
        assert_eq!(floor(&[(env::TUNE_MIN_VOLTAGE, "8.6")]), 8_600);
        // Balanced keeps its own higher floor.
        let balanced = [
            (env::AUTOTUNE_MODE, "balanced"),
            (env::TUNE_MIN_VOLTAGE, "7.95"),
        ];
        assert_eq!(floor(&balanced), 8_100);
        for bad in ["7.9", "8.65", "NaN", "inf", "8,1", ""] {
            assert!(
                from_pairs(&[(env::TUNE_MIN_VOLTAGE, bad)]).is_err(),
                "{bad}"
            );
        }
        // The configuration it gives is valid in both modes.
        for mode in ["efficiency", "balanced"] {
            let cfg =
                from_pairs(&[(env::AUTOTUNE_MODE, mode), (env::TUNE_MIN_VOLTAGE, "8.6")]).unwrap();
            assert!(cfg.autotuner_config().validate().is_ok(), "{mode}");
        }
    }
}
