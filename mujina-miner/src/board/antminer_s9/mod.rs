// SPDX-License-Identifier: GPL-3.0-or-later

//! Antminer S9 support (experimental).
//!
//! Runs on the S9 control board (Zynq-7010) under a Linux image that loads
//! an s9io bitstream and exposes its register windows as UIO devices, such
//! as Braiins OS. Each hashboard connector JN (N = 6, 7, 8 on the S9) has:
//!
//! - an s9io FPGA core reached through `chainN-*` UIO windows ([`s9io`]),
//! - a PIC voltage controller on `/dev/i2c-0` at 0x50 + N - 1 ([`pic`]),
//! - a reset GPIO and a plug-detect GPIO ([`gpio`]).
//!
//! The fans are driven by the `fan-control` UIO window ([`fan`]).
//!
//! This stage brings chains up far enough to enumerate their BM1387 chips
//! and then holds them idle (probe mode). Work dispatch comes later.
//!
//! # Safety
//!
//! - Fans are set before any hashboard is powered, and power-up is refused
//!   unless enough fans report a tachometer reading.
//! - Each powered hashboard is owned by a [`power::PowerGuard`] that keeps
//!   the PIC heartbeat going and disables the DC-DC converter on shutdown,
//!   on error, and on drop. SIGINT/SIGTERM during bring-up aborts it.
//! - Dropping the fan controller leaves the fans at 100 %.
//! - Voltages are limited to 8.0-9.2 V and the PIC firmware version must
//!   match the one the protocol was verified against; the PIC is never
//!   reflashed.

pub mod chain;
pub mod fan;
pub mod gpio;
pub mod i2c;
pub mod pic;
pub mod power;
pub mod s9io;
pub mod uio;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use parking_lot::Mutex;
use tokio::sync::watch;
use tracing::{debug, error, info, warn};

use super::{BackplaneConnector, BoardInfo, VirtualBoardDescriptor};
use crate::api_client::types::{BoardTelemetry, Fan};
use crate::asic::bm1387::{self, EXPECTED_CHIPS_ON_CHAIN, INIT_BAUD_RATE};

use fan::FanControl;
use gpio::Gpio;
use i2c::I2cBus;
use pic::{EXPECTED_PIC_VERSION, Pic, Voltage};
use power::{PicI2c, PowerGuard};
use s9io::S9ioChain;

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

/// Environment variable names.
pub mod env {
    pub const ENABLE: &str = "MUJINA_S9_ENABLE";
    pub const CHAINS: &str = "MUJINA_S9_CHAINS";
    pub const FAN_SPEED: &str = "MUJINA_S9_FAN_SPEED";
    pub const VOLTAGE: &str = "MUJINA_S9_VOLTAGE";
    pub const PROBE_ONLY: &str = "MUJINA_S9_PROBE_ONLY";
    pub const PROBE_HOLD_SECS: &str = "MUJINA_S9_PROBE_HOLD_SECS";
    pub const MIN_FANS: &str = "MUJINA_S9_MIN_FANS";
    pub const ENUM_RETRIES: &str = "MUJINA_S9_ENUM_RETRIES";
    pub const I2C_BUS: &str = "MUJINA_S9_I2C_BUS";
}

/// Lowest fan duty cycle accepted while hashboards may be powered.
pub const MIN_FAN_SPEED: u8 = 50;

/// Settings read from the environment.
#[derive(Debug, Clone, PartialEq)]
pub struct S9Config {
    /// Hashboard connectors to bring up.
    pub chains: Vec<u8>,
    /// Fan duty cycle in percent.
    pub fan_speed: u8,
    /// Hashboard voltage during enumeration.
    pub voltage: Voltage,
    /// Enumerate and hold only (the only mode implemented so far).
    pub probe_only: bool,
    /// How long probed chains stay powered before the DC-DC is turned off.
    pub probe_hold: Duration,
    /// Fans that must report RPM before any hashboard is powered.
    pub min_fans: usize,
    /// Extra enumeration attempts when fewer than 63 chips answer.
    pub enum_retries: usize,
    /// I2C bus of the PIC voltage controllers.
    pub i2c_bus: PathBuf,
}

fn truthy(value: &str) -> bool {
    !matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "" | "0" | "false" | "no" | "off"
    )
}

fn parse_num<T: std::str::FromStr>(name: &str, value: &str) -> Result<T> {
    value
        .trim()
        .parse()
        .map_err(|_| anyhow!("{name}: cannot parse {value:?}"))
}

impl S9Config {
    /// Whether S9 support is switched on in the environment.
    pub fn enabled_in_env() -> bool {
        std::env::var(env::ENABLE).is_ok_and(|v| truthy(&v))
    }

    pub fn from_env() -> Result<Self> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let chains = match get(env::CHAINS) {
            Some(v) => {
                let mut chains = Vec::new();
                for part in v.split(',').map(str::trim).filter(|p| !p.is_empty()) {
                    let n: u8 = parse_num(env::CHAINS, part)?;
                    if !(1..=8).contains(&n) {
                        bail!("{}: connector {n} out of range (1-8)", env::CHAINS);
                    }
                    if !chains.contains(&n) {
                        chains.push(n);
                    }
                }
                if chains.is_empty() {
                    bail!("{}: no connectors listed", env::CHAINS);
                }
                chains
            }
            None => vec![6, 7, 8],
        };

        let fan_speed = match get(env::FAN_SPEED) {
            Some(v) => parse_num::<u8>(env::FAN_SPEED, &v)?,
            None => 70,
        };
        if !(MIN_FAN_SPEED..=100).contains(&fan_speed) {
            bail!(
                "{}: {fan_speed}% outside the allowed {MIN_FAN_SPEED}-100% range",
                env::FAN_SPEED
            );
        }

        let voltage = match get(env::VOLTAGE) {
            Some(v) => Voltage::new(parse_num(env::VOLTAGE, &v)?)
                .with_context(|| format!("{} rejected", env::VOLTAGE))?,
            None => Voltage::new(8.6)?,
        };

        let probe_only = get(env::PROBE_ONLY).is_none_or(|v| truthy(&v));
        if !probe_only {
            bail!(
                "{}=0 requested, but hashing on the S9 is not implemented yet",
                env::PROBE_ONLY
            );
        }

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
        if min_fans > fan::FAN_RPS_COUNT {
            bail!("{}: at most {}", env::MIN_FANS, fan::FAN_RPS_COUNT);
        }

        let enum_retries: usize = match get(env::ENUM_RETRIES) {
            Some(v) => parse_num(env::ENUM_RETRIES, &v)?,
            None => 3,
        };
        if enum_retries > 6 {
            bail!("{}: at most 6", env::ENUM_RETRIES);
        }

        let i2c_bus = get(env::I2C_BUS)
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/dev/i2c-0"));

        Ok(Self {
            chains,
            fan_speed,
            voltage,
            probe_only,
            probe_hold: Duration::from_secs(hold_secs),
            min_fans,
            enum_retries,
            i2c_bus,
        })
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
/// Interval of fan telemetry while the board is up.
const MONITOR_INTERVAL: Duration = Duration::from_secs(5);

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
        thread::sleep((end - now).min(Duration::from_millis(50)));
    }
}

fn check_abort(abort: &AtomicBool) -> Result<()> {
    sleep_or_abort(Duration::ZERO, abort)
}

/// A powered, enumerated chain.
struct ChainState {
    chain: u8,
    chips: usize,
    /// Initial baud divisor, re-applied whenever the core is re-enabled.
    baud_divisor: u32,
    pic_version: u8,
    power: PowerGuard<PicI2c>,
    reset: Gpio,
    io: S9ioChain,
}

impl ChainState {
    /// Hold the chips in reset, power-cycle them, and release reset.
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

fn bring_up_chain(
    chain: u8,
    config: &S9Config,
    devices: &[uio::UioDeviceInfo],
    i2c: &Arc<Mutex<I2cBus>>,
    abort: &AtomicBool,
) -> Result<ChainState> {
    let plug = Gpio::input(gpio::plug_gpio(chain)?)?;
    if !plug.get()? {
        bail!("no hashboard detected (plug GPIO {} low)", plug.number());
    }
    info!(chain, "Hashboard present.");

    let io = S9ioChain::open(devices, chain)?;
    // Cycling the enable bit hard-resets the core's buffers.
    io.disable();
    io.enable();
    let version = io.version();
    let build_id = io.build_id();
    if !s9io::build_id_is_plausible(build_id) || !version.is_antminer_s9() {
        bail!("no s9io core answered (version {version}, build id {build_id:#010x})");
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
    let reset = Gpio::output(gpio::reset_gpio(chain)?, false)?;

    let mut pic = Pic::new(PicI2c::new(Arc::clone(i2c), chain)?, chain);
    pic.reset()?;
    pic.jump_to_app()?;
    let pic_version = pic.software_version()?;
    info!(chain, pic_version = %format!("{pic_version:#04x}"), "PIC voltage controller running.");
    if pic_version != EXPECTED_PIC_VERSION {
        bail!(
            "PIC firmware version {pic_version:#04x} is not the verified \
             {EXPECTED_PIC_VERSION:#04x}; refusing to power the hashboard"
        );
    }
    check_abort(abort)?;

    let power = PowerGuard::enable(pic, config.voltage)?;
    let mut state = ChainState {
        chain,
        chips: 0,
        baud_divisor: divisor,
        pic_version,
        power,
        reset,
        io,
    };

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
    if found.len() < EXPECTED_CHIPS_ON_CHAIN {
        warn!(
            chain,
            found = found.len(),
            expected = EXPECTED_CHIPS_ON_CHAIN,
            "Continuing with fewer chips than expected."
        );
    }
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
    Ok(state)
}

/// Everything the board owns while it runs.
struct S9Board {
    // Dropped before the fans (see Drop).
    chains: Vec<ChainState>,
    fan: FanControl,
}

impl S9Board {
    fn bring_up(config: &S9Config, abort: &AtomicBool) -> Result<Self> {
        let devices = uio::scan(Path::new(uio::SYSFS_UIO_ROOT))?;
        debug!(count = devices.len(), "UIO devices found.");

        let mut fan = FanControl::open(&devices)?;
        fan.set_pwm(config.fan_speed)?;
        info!(pwm = config.fan_speed, "Fan speed set.");

        let start = Instant::now();
        loop {
            let spinning = fan.spinning();
            if spinning >= config.min_fans {
                info!(rpm = ?fan.rpm(), spinning, "Fans running.");
                break;
            }
            if start.elapsed() > FAN_SPINUP_TIMEOUT {
                bail!(
                    "only {spinning} fan(s) report RPM (need {}); not powering hashboards",
                    config.min_fans
                );
            }
            sleep_or_abort(Duration::from_millis(500), abort)?;
        }

        let i2c = Arc::new(Mutex::new(I2cBus::open(&config.i2c_bus)?));
        let mut board = Self {
            chains: Vec::new(),
            fan,
        };
        for &chain in &config.chains {
            check_abort(abort)?;
            match bring_up_chain(chain, config, &devices, &i2c, abort) {
                Ok(state) => {
                    info!(
                        chain,
                        chips = state.chips,
                        pic_version = %format!("{:#04x}", state.pic_version),
                        "Chain ready (probe mode)."
                    );
                    board.chains.push(state);
                }
                Err(e) => {
                    error!(chain, error = format!("{e:#}"), "Chain bring-up failed.");
                    check_abort(abort)?;
                }
            }
        }
        if board.chains.is_empty() {
            bail!("no chain came up");
        }
        Ok(board)
    }

    fn telemetry(&self, base: &BoardTelemetry) -> BoardTelemetry {
        let pwm = self.fan.pwm();
        let fans = self
            .fan
            .rpm()
            .iter()
            .enumerate()
            .map(|(i, &rpm)| Fan {
                name: format!("fan{i}"),
                rpm: Some(rpm),
                percent: Some(pwm),
                target_percent: Some(pwm),
            })
            .collect();
        BoardTelemetry {
            fans,
            ..base.clone()
        }
    }
}

impl Drop for S9Board {
    fn drop(&mut self) {
        // Turn every hashboard off while the fans are still running.
        self.chains.clear();
        // The fan controller drops next and goes to its fail-safe speed.
    }
}

/// Set `abort` when SIGINT or SIGTERM arrives.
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
    info!(
        chains = ?config.chains,
        fan_speed = config.fan_speed,
        volts = %format!("{:.2}", config.voltage.volts()),
        probe_hold_secs = config.probe_hold.as_secs(),
        "Starting Antminer S9 bring-up (probe mode)."
    );

    let abort = Arc::new(AtomicBool::new(false));
    let signal_task = spawn_abort_on_signal(Arc::clone(&abort))?;
    let bring_up = {
        let config = config.clone();
        let abort = Arc::clone(&abort);
        tokio::task::spawn_blocking(move || S9Board::bring_up(&config, &abort))
    };
    let result = bring_up.await;
    signal_task.abort();
    let board = result.context("S9 bring-up task panicked")??;

    let summary: Vec<String> = board
        .chains
        .iter()
        .map(|c| format!("J{}:{}", c.chain, c.chips))
        .collect();
    info!(chains = ?summary, "Antminer S9 probe complete.");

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
    let (telemetry_tx, telemetry_rx) = watch::channel(board.telemetry(&base));

    let board = Arc::new(Mutex::new(Some(board)));
    tokio::spawn(monitor(
        Arc::clone(&board),
        telemetry_tx,
        base,
        config.probe_hold,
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
        threads: Vec::new(),
        telemetry_rx,
        shutdown: Some(shutdown),
    })
}

/// Log fan speed periodically and end the probe hold.
async fn monitor(
    board: Arc<Mutex<Option<S9Board>>>,
    telemetry_tx: watch::Sender<BoardTelemetry>,
    base: BoardTelemetry,
    probe_hold: Duration,
) {
    let hold_until = tokio::time::Instant::now() + probe_hold;
    let mut held = true;
    let mut interval = tokio::time::interval(MONITOR_INTERVAL);
    loop {
        tokio::select! {
            _ = interval.tick() => {}
            _ = tokio::time::sleep_until(hold_until), if held => {}
        }
        let chains_to_drop = {
            let mut guard = board.lock();
            let Some(b) = guard.as_mut() else {
                return;
            };
            let telemetry = b.telemetry(&base);
            let rpm: Vec<u32> = telemetry.fans.iter().filter_map(|f| f.rpm).collect();
            info!(rpm = ?rpm, pwm = b.fan.pwm(), powered_chains = b.chains.len(), "Fan status.");
            telemetry_tx.send_replace(telemetry);
            if held && tokio::time::Instant::now() >= hold_until {
                held = false;
                std::mem::take(&mut b.chains)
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
    fn defaults() {
        let c = cfg(&[]).unwrap();
        assert_eq!(c.chains, [6, 7, 8]);
        assert_eq!(c.fan_speed, 70);
        assert_eq!(c.voltage, Voltage::new(8.6).unwrap());
        assert!(c.probe_only);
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
            (env::PROBE_HOLD_SECS, "20"),
            (env::MIN_FANS, "1"),
            (env::ENUM_RETRIES, "0"),
        ])
        .unwrap();
        assert_eq!(c.chains, [7]);
        assert_eq!(c.fan_speed, 80);
        assert_eq!(c.voltage, Voltage::new(8.7).unwrap());
        assert_eq!(c.probe_hold, Duration::from_secs(20));
        assert_eq!(c.min_fans, 1);
        assert_eq!(c.enum_retries, 0);
        assert_eq!(cfg(&[(env::CHAINS, " 8, 6,8 ")]).unwrap().chains, [8, 6]);
    }

    #[test]
    fn rejects_unsafe_values() {
        assert!(cfg(&[(env::FAN_SPEED, "30")]).is_err());
        assert!(cfg(&[(env::FAN_SPEED, "101")]).is_err());
        assert!(cfg(&[(env::VOLTAGE, "9.4")]).is_err());
        assert!(cfg(&[(env::VOLTAGE, "7.5")]).is_err());
        assert!(cfg(&[(env::VOLTAGE, "abc")]).is_err());
        assert!(cfg(&[(env::CHAINS, "9")]).is_err());
        assert!(cfg(&[(env::CHAINS, ",")]).is_err());
        assert!(cfg(&[(env::PROBE_ONLY, "0")]).is_err());
        assert!(cfg(&[(env::PROBE_HOLD_SECS, "601")]).is_err());
        assert!(cfg(&[(env::MIN_FANS, "5")]).is_err());
        assert!(cfg(&[(env::ENUM_RETRIES, "7")]).is_err());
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
}
