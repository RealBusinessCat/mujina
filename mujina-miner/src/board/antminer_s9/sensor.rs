// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2019 Braiins Systems s.r.o. (portions adapted from
//   bosminer-am1-s9 and the zynq-io-am1-s9 s9io documentation)
// Copyright (C) 2026 RealBusinessCat and Mujina contributors

//! Hashboard temperature sensor, read through a BM1387's I2C master.
//!
//! The S9 hashboard has no I2C line to the control board for its
//! temperature sensor. Instead the sensor hangs off the I2C master built
//! into one of the BM1387 chips (chip 61 on S9 boards), and the host
//! drives that master with ordinary chip register commands:
//!
//! 1. Read the chip's `MISC_CONTROL` register, switch its TF/RF pins to
//!    I2C SCL/SDA ([`MiscControl::with_i2c`]) and write it back. The read
//!    -modify-write keeps the chip's baud and AsicBoost settings.
//! 2. Every sensor register access is one `I2C_CONTROL` transaction (see
//!    [`I2cControl`]): wait until not busy, write the request, wait until
//!    not busy, check the reply echoes the address and register.
//!
//! Probing follows Braiins' `sensor.rs`: try the 8-bit I2C addresses
//! 0x98, 0x9a and 0x9c, read the SMBus manufacturer (0xfe) and device
//! (0xff) IDs, and pick the driver:
//!
//! | manufacturer | device         | sensor    | channels               |
//! |--------------|----------------|-----------|------------------------|
//! | 0x55 (TI)    | 0x21-0x23      | TMP421-3  | local + remote diode   |
//! | 0x55 (TI)    | other          | TMP451    | local + remote diode   |
//! | 0x41 (ADI)   | any            | ADT7461   | local + remote diode   |
//! | 0x1a (Nuvoton) | any          | NCT218    | local only             |
//!
//! "Local" is the sensor's own die, which sits on the hashboard PCB.
//! "Remote" is a diode inside the BM1387 next to it: the ASIC die
//! temperature. All supported sensors are put in extended range, where a
//! register value `v` means `v - 64` degrees Celsius.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use parking_lot::Mutex;
use tracing::{debug, warn};

use super::s9io::{S9ioChain, S9ioCmd};
use crate::asic::bm1387::{ChipAddress, I2cBusSelect, I2cControl, MiscControl, reg};

/// Chips that may carry the sensor's I2C bus, most likely first. Standard S9
/// and S9i boards use chip 61 (or 62); if neither answers, fall back across
/// the remaining chips near the end of the chain (`58..=62`).
pub const SENSOR_CHIPS: [u8; 5] = [61, 62, 60, 59, 58];

/// Die temperature offset added to PCB temperature for NCT218 (local-only)
/// sensors, matching Braiins' `bmminer` estimate.
pub const NCT218_DIE_ESTIMATE_OFFSET_C: f32 = 15.0;

/// 8-bit I2C addresses where S9 boards place their sensor.
pub const SENSOR_I2C_ADDRESSES: [u8; 3] = [0x98, 0x9a, 0x9c];

/// SMBus identification registers.
const REG_MANUFACTURER_ID: u8 = 0xfe;
const REG_DEVICE_ID: u8 = 0xff;

/// TMP451 / ADT7461 / NCT218 registers (LM90 family).
mod lm90 {
    pub const LOCAL_TEMP: u8 = 0x00;
    pub const REMOTE_TEMP: u8 = 0x01;
    pub const STATUS: u8 = 0x02;
    pub const CONFIG: u8 = 0x03;
    pub const CONFIG_W: u8 = 0x09;
    pub const REMOTE_FRAC: u8 = 0x10;
    pub const OFFSET: u8 = 0x11;
    pub const LOCAL_FRAC: u8 = 0x15;
    /// STATUS: remote diode open.
    pub const STATUS_OPEN: u8 = 0x04;
    /// CONFIG: extended range (-64..191 C).
    pub const CONFIG_RANGE: u8 = 0x04;
}

/// TMP421/422/423 registers.
mod tmp42x {
    pub const TEMP_HIGH_BASE: u8 = 0x00;
    pub const TEMP_LOW_BASE: u8 = 0x10;
    pub const CONFIG_1: u8 = 0x09;
    pub const CONFIG_2: u8 = 0x0a;
    /// CONFIG_1: extended range.
    pub const CONFIG_1_RANGE: u8 = 0x04;
    /// CONFIG_2: local + remote 1 enabled, resistance correction.
    pub const CONFIG_2_LOCAL_REMOTE1: u8 = 0x1c;
    /// Low byte: bit 1 invalid, bit 0 open circuit, bits 7:4 fraction.
    pub const LOW_INVALID: u8 = 0x02;
    pub const LOW_OPEN: u8 = 0x01;
}

/// How many times to poll a busy I2C controller (1 ms apart).
const BUSY_TRIES: usize = 50;
const BUSY_DELAY: Duration = Duration::from_millis(1);
/// Retries when the reply does not echo the request.
const MISMATCH_TRIES: usize = 3;
const MISMATCH_DELAY: Duration = Duration::from_millis(5);
/// Timeout of one chip register read. While hashing, command frames wait
/// behind work frames, so allow a few work periods.
const REG_TIMEOUT: Duration = Duration::from_millis(60);

/// Register access to single chips, as the sensor code needs it.
pub trait ChipRegisters {
    fn read_reg(&mut self, chip: ChipAddress, register: u8) -> Result<u32>;
    fn write_reg(&mut self, chip: ChipAddress, register: u8, value: u32) -> Result<()>;
}

impl ChipRegisters for S9ioChain {
    fn read_reg(&mut self, chip: ChipAddress, register: u8) -> Result<u32> {
        self.read_register(chip, register, REG_TIMEOUT)
    }

    fn write_reg(&mut self, chip: ChipAddress, register: u8, value: u32) -> Result<()> {
        self.write_register(chip, register, value)
    }
}

impl ChipRegisters for S9ioCmd {
    fn read_reg(&mut self, chip: ChipAddress, register: u8) -> Result<u32> {
        self.read_register(chip, register, REG_TIMEOUT)
    }

    fn write_reg(&mut self, chip: ChipAddress, register: u8, value: u32) -> Result<()> {
        self.write_register(chip, register, value)
    }
}

/// The I2C master of one chip.
pub struct ChipI2c {
    chip: ChipAddress,
}

impl ChipI2c {
    /// Switch chip `index`'s pins to I2C (read-modify-write of
    /// `MISC_CONTROL`, verified by reading it back).
    pub fn open(regs: &mut impl ChipRegisters, index: u8) -> Result<Self> {
        let chip = ChipAddress::One(index);
        let misc = MiscControl::from_value(regs.read_reg(chip, reg::MISC_CONTROL)?);
        let value = misc.with_i2c(Some(I2cBusSelect::Bottom)).to_value()?;
        regs.write_reg(chip, reg::MISC_CONTROL, value)?;
        let readback = regs.read_reg(chip, reg::MISC_CONTROL)?;
        if readback != value {
            bail!(
                "chip {index}: MISC_CONTROL read back {readback:#010x} after writing {value:#010x}"
            );
        }
        let i2c = Self { chip };
        i2c.wait_idle(regs)?;
        Ok(i2c)
    }

    /// Give the pins back to their hashing functions.
    pub fn close(self, regs: &mut impl ChipRegisters) -> Result<()> {
        let misc = MiscControl::from_value(regs.read_reg(self.chip, reg::MISC_CONTROL)?);
        regs.write_reg(
            self.chip,
            reg::MISC_CONTROL,
            misc.with_i2c(None).to_value()?,
        )
    }

    /// Chip index.
    pub fn chip(&self) -> u8 {
        match self.chip {
            ChipAddress::One(i) => i,
            ChipAddress::All => 0,
        }
    }

    fn wait_idle(&self, regs: &mut impl ChipRegisters) -> Result<I2cControl> {
        for _ in 0..BUSY_TRIES {
            let reply = I2cControl::from_value(regs.read_reg(self.chip, reg::I2C_CONTROL)?);
            if !reply.busy {
                return Ok(reply);
            }
            thread::sleep(BUSY_DELAY);
        }
        bail!("chip {}: I2C controller stayed busy", self.chip())
    }

    /// Reads one byte from register `register` of device `addr`.
    pub fn read(&self, regs: &mut impl ChipRegisters, addr: u8, register: u8) -> Result<u8> {
        let request = I2cControl::read_request(addr, register);
        for _ in 0..MISMATCH_TRIES {
            self.wait_idle(regs)?;
            regs.write_reg(self.chip, reg::I2C_CONTROL, request.to_value())?;
            let reply = self.wait_idle(regs)?;
            if reply.addr == request.addr && reply.reg == register {
                return Ok(reply.data);
            }
            thread::sleep(MISMATCH_DELAY);
        }
        bail!(
            "chip {}: I2C reply never matched device {addr:#04x} register {register:#04x}",
            self.chip()
        )
    }

    /// Writes one byte to register `register` of device `addr`.
    pub fn write(
        &self,
        regs: &mut impl ChipRegisters,
        addr: u8,
        register: u8,
        data: u8,
    ) -> Result<()> {
        self.wait_idle(regs)?;
        let request = I2cControl::write_request(addr, register, data);
        regs.write_reg(self.chip, reg::I2C_CONTROL, request.to_value())?;
        self.wait_idle(regs)?;
        Ok(())
    }

    fn write_readback(
        &self,
        regs: &mut impl ChipRegisters,
        addr: u8,
        write_reg: u8,
        read_reg: u8,
        data: u8,
    ) -> Result<()> {
        self.write(regs, addr, write_reg, data)?;
        let got = self.read(regs, addr, read_reg)?;
        if got != data {
            bail!(
                "sensor {addr:#04x}: register {read_reg:#04x} reads {got:#04x}, wrote {data:#04x}"
            );
        }
        Ok(())
    }
}

/// One temperature channel reading.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Measurement {
    /// Degrees Celsius.
    Ok(f32),
    /// The sensor has no such channel.
    NotPresent,
    /// The sensor flagged the reading invalid.
    Invalid,
    /// Remote diode disconnected.
    OpenCircuit,
    /// Remote diode shorted (reads as -64 C).
    ShortCircuit,
}

impl Measurement {
    pub fn celsius(self) -> Option<f32> {
        match self {
            Self::Ok(c) => Some(c),
            _ => None,
        }
    }
}

/// One sensor reading: PCB (sensor die) and ASIC die.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Temperature {
    /// Sensor's own temperature, i.e. the hashboard PCB.
    pub local: Measurement,
    /// BM1387 die diode (or `local + 15 C` estimate on local-only NCT218).
    pub remote: Measurement,
    /// True when `remote` is estimated from `local` (NCT218 has no remote diode).
    pub die_estimated: bool,
}

impl Temperature {
    pub fn pcb_c(&self) -> Option<f32> {
        self.local.celsius()
    }

    pub fn die_c(&self) -> Option<f32> {
        self.remote.celsius()
    }

    /// Whether anything usable was read.
    pub fn is_usable(&self) -> bool {
        self.pcb_c().is_some() || self.die_c().is_some()
    }
}

/// Converts an extended-range register pair to Celsius.
fn extended_c(whole: u8, fraction: f32) -> f32 {
    f32::from(whole) - 64.0 + fraction
}

/// Supported sensor models.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SensorModel {
    Tmp451,
    Adt7461,
    Nct218,
    /// TMP421/422/423.
    Tmp42x,
}

impl SensorModel {
    /// Picks the driver from the SMBus IDs, like Braiins' `probe_i2c_device`.
    pub fn identify(manufacturer: u8, device: u8) -> Option<Self> {
        match (manufacturer, device) {
            (0x55, 0x21..=0x23) => Some(Self::Tmp42x),
            (0x55, _) => Some(Self::Tmp451),
            (0x41, _) => Some(Self::Adt7461),
            (0x1a, _) => Some(Self::Nct218),
            _ => None,
        }
    }

    /// Whether the model reports the ASIC die temperature.
    pub fn has_die_channel(self) -> bool {
        !matches!(self, Self::Nct218)
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Tmp451 => "TMP451",
            Self::Adt7461 => "ADT7461",
            Self::Nct218 => "NCT218",
            Self::Tmp42x => "TMP42x",
        }
    }
}

/// A detected, initialized sensor.
pub struct TempSensor {
    i2c: ChipI2c,
    addr: u8,
    model: SensorModel,
    /// TMP42x: the local reading before extended range took effect; reads
    /// are invalid until the register changes.
    stale_local: Option<u8>,
}

impl TempSensor {
    /// Finds the sensor: try each candidate chip that exists on the chain
    /// and each known I2C address. Returns `None` if nothing answered.
    pub fn probe(regs: &mut impl ChipRegisters, chips_on_chain: usize) -> Result<Option<Self>> {
        for &chip in SENSOR_CHIPS
            .iter()
            .filter(|&&c| usize::from(c) < chips_on_chain)
        {
            let i2c = match ChipI2c::open(regs, chip) {
                Ok(i2c) => i2c,
                Err(e) => {
                    debug!(chip, error = %e, "No I2C master on this chip.");
                    continue;
                }
            };
            for addr in SENSOR_I2C_ADDRESSES {
                let ids = i2c
                    .read(regs, addr, REG_MANUFACTURER_ID)
                    .and_then(|m| Ok((m, i2c.read(regs, addr, REG_DEVICE_ID)?)));
                let (manufacturer, device) = match ids {
                    Ok(ids) => ids,
                    Err(e) => {
                        debug!(chip, addr = %format!("{addr:#04x}"), error = %e, "No sensor at address.");
                        continue;
                    }
                };
                debug!(
                    chip,
                    addr = %format!("{addr:#04x}"),
                    manufacturer = %format!("{manufacturer:#04x}"),
                    device = %format!("{device:#04x}"),
                    "I2C device answered."
                );
                if let Some(model) = SensorModel::identify(manufacturer, device) {
                    let mut sensor = Self {
                        i2c,
                        addr,
                        model,
                        stale_local: None,
                    };
                    sensor.init(regs)?;
                    return Ok(Some(sensor));
                }
                // Ignore floating/idle bus reads (0x00 or 0xff), but log any real
                // unknown SMBus ID so unlisted sensors can be identified from logs.
                if !matches!(manufacturer, 0x00 | 0xff) {
                    warn!(
                        chip,
                        addr = %format!("{addr:#04x}"),
                        manufacturer = %format!("{manufacturer:#04x}"),
                        device = %format!("{device:#04x}"),
                        "Unknown temperature sensor ID encountered during probe."
                    );
                }
            }
            if let Err(e) = i2c.close(regs) {
                debug!(chip, error = %e, "Failed to release I2C pins.");
            }
        }
        Ok(None)
    }

    pub fn model(&self) -> SensorModel {
        self.model
    }

    pub fn chip(&self) -> u8 {
        self.i2c.chip()
    }

    pub fn i2c_address(&self) -> u8 {
        self.addr
    }

    fn init(&mut self, regs: &mut impl ChipRegisters) -> Result<()> {
        let (i2c, addr) = (&self.i2c, self.addr);
        match self.model {
            SensorModel::Tmp451 | SensorModel::Adt7461 | SensorModel::Nct218 => {
                i2c.write_readback(regs, addr, lm90::CONFIG_W, lm90::CONFIG, lm90::CONFIG_RANGE)?;
                i2c.write(regs, addr, lm90::OFFSET, 0)?;
            }
            SensorModel::Tmp42x => {
                self.stale_local = Some(i2c.read(regs, addr, tmp42x::TEMP_HIGH_BASE)?);
                i2c.write_readback(
                    regs,
                    addr,
                    tmp42x::CONFIG_1,
                    tmp42x::CONFIG_1,
                    tmp42x::CONFIG_1_RANGE,
                )?;
                i2c.write_readback(
                    regs,
                    addr,
                    tmp42x::CONFIG_2,
                    tmp42x::CONFIG_2,
                    tmp42x::CONFIG_2_LOCAL_REMOTE1,
                )?;
            }
        }
        Ok(())
    }

    /// Reads both channels.
    pub fn read(&mut self, regs: &mut impl ChipRegisters) -> Result<Temperature> {
        let (i2c, addr) = (&self.i2c, self.addr);
        match self.model {
            SensorModel::Tmp451 | SensorModel::Adt7461 => {
                // ADT7461 has no fraction registers.
                let frac = self.model == SensorModel::Tmp451;
                let status = i2c.read(regs, addr, lm90::STATUS)?;
                let local = i2c.read(regs, addr, lm90::LOCAL_TEMP)?;
                let local_frac = if frac {
                    i2c.read(regs, addr, lm90::LOCAL_FRAC)?
                } else {
                    0
                };
                let remote = i2c.read(regs, addr, lm90::REMOTE_TEMP)?;
                let remote_frac = if frac {
                    i2c.read(regs, addr, lm90::REMOTE_FRAC)?
                } else {
                    0
                };
                Ok(decode_lm90(status, local, local_frac, remote, remote_frac))
            }
            SensorModel::Nct218 => {
                let pcb_c = extended_c(i2c.read(regs, addr, lm90::LOCAL_TEMP)?, 0.0);
                Ok(Temperature {
                    local: Measurement::Ok(pcb_c),
                    remote: Measurement::Ok(pcb_c + NCT218_DIE_ESTIMATE_OFFSET_C),
                    die_estimated: true,
                })
            }
            SensorModel::Tmp42x => {
                if let Some(stale) = self.stale_local {
                    if i2c.read(regs, addr, tmp42x::TEMP_HIGH_BASE)? == stale {
                        return Ok(Temperature {
                            local: Measurement::Invalid,
                            remote: Measurement::Invalid,
                            die_estimated: false,
                        });
                    }
                    self.stale_local = None;
                }
                let mut channel = |n: u8| -> Result<Measurement> {
                    let high = i2c.read(regs, addr, tmp42x::TEMP_HIGH_BASE + n)?;
                    let low = i2c.read(regs, addr, tmp42x::TEMP_LOW_BASE + n)?;
                    Ok(decode_tmp42x(high, low))
                };
                let local = channel(0)?;
                let remote = channel(1)?;
                Ok(Temperature {
                    local,
                    remote,
                    die_estimated: false,
                })
            }
        }
    }
}

/// Decodes an LM90-family (TMP451/ADT7461) reading in extended range.
fn decode_lm90(status: u8, local: u8, local_frac: u8, remote: u8, remote_frac: u8) -> Temperature {
    let remote = if status & lm90::STATUS_OPEN != 0 {
        Measurement::OpenCircuit
    } else if remote == 0 {
        Measurement::ShortCircuit
    } else {
        Measurement::Ok(extended_c(remote, f32::from(remote_frac) / 256.0))
    };
    Temperature {
        local: Measurement::Ok(extended_c(local, f32::from(local_frac) / 256.0)),
        remote,
        die_estimated: false,
    }
}

/// Decodes one TMP42x channel in extended range.
fn decode_tmp42x(high: u8, low: u8) -> Measurement {
    if low & tmp42x::LOW_INVALID != 0 {
        Measurement::Invalid
    } else if low & tmp42x::LOW_OPEN != 0 {
        Measurement::OpenCircuit
    } else if high == 0 {
        Measurement::ShortCircuit
    } else {
        Measurement::Ok(extended_c(high, f32::from(low >> 4) / 16.0))
    }
}

/// Latest temperature snapshot published by [`TempPoller`].
struct LatestReading {
    at: Instant,
    result: std::result::Result<Temperature, String>,
}

/// One serialized register write executed on the [`TempPoller`] thread so
/// live tuning never contends with temperature polling on `cmd-rx`.
struct RegWriteRequest {
    address: ChipAddress,
    register: u8,
    value: u32,
    reply: mpsc::SyncSender<std::result::Result<(), String>>,
}

/// Polls a hashboard's [`TempSensor`] on a dedicated background thread.
///
/// Reading a TMP451 over a BM1387's internal I2C master takes ~200 ms across
/// five register transactions. Doing that synchronously inside the hash loop
/// starves the FPGA `work-tx` FIFO for ~200 ms every 2 s, causing chips to
/// re-sweep the last work repeatedly (duplicate bursts + ~11 % dead time).
/// Driving the independent `cmd-rx` window from this thread keeps the hash
/// loop's work/nonce polling completely non-blocking.
pub struct TempPoller {
    model: SensorModel,
    chip: u8,
    i2c_address: u8,
    stop: Arc<AtomicBool>,
    latest: Arc<Mutex<LatestReading>>,
    max_age: Duration,
    reg_writes: mpsc::Sender<RegWriteRequest>,
    join: Option<JoinHandle<()>>,
}

impl TempPoller {
    /// Starts polling `sensor` over `regs` every `interval`, seeded with the
    /// already-verified `initial` reading from bring-up.
    pub fn spawn<R>(
        chain: u8,
        mut sensor: TempSensor,
        mut regs: R,
        initial: Temperature,
        interval: Duration,
    ) -> Result<Self>
    where
        R: ChipRegisters + Send + 'static,
    {
        let model = sensor.model();
        let chip = sensor.chip();
        let i2c_address = sensor.i2c_address();
        let stop = Arc::new(AtomicBool::new(false));
        let latest = Arc::new(Mutex::new(LatestReading {
            at: Instant::now(),
            result: Ok(initial),
        }));
        // A reading older than 3 intervals means the poller stalled; surface
        // an error so ThermalGuard still trips on hung I2C.
        let max_age = interval.saturating_mul(3).max(Duration::from_secs(1));
        let (reg_writes, reg_rx) = mpsc::channel::<RegWriteRequest>();
        let stop_bg = Arc::clone(&stop);
        let latest_bg = Arc::clone(&latest);
        let join = thread::Builder::new()
            .name(format!("s9-temp-j{chain}"))
            .spawn(move || {
                const SLEEP_SLICE: Duration = Duration::from_millis(50);
                while !stop_bg.load(Ordering::SeqCst) {
                    let wake_at = Instant::now() + interval;
                    while Instant::now() < wake_at {
                        if stop_bg.load(Ordering::SeqCst) {
                            return;
                        }
                        let rem = wake_at.saturating_duration_since(Instant::now());
                        match reg_rx.recv_timeout(rem.min(SLEEP_SLICE)) {
                            Ok(req) => {
                                let res = regs
                                    .write_reg(req.address, req.register, req.value)
                                    .map_err(|e| format!("{e:#}"));
                                let _ = req.reply.send(res);
                            }
                            Err(mpsc::RecvTimeoutError::Timeout) => {}
                            Err(mpsc::RecvTimeoutError::Disconnected) => return,
                        }
                    }
                    if stop_bg.load(Ordering::SeqCst) {
                        return;
                    }
                    // Drain any pending register writes before reading the sensor.
                    while let Ok(req) = reg_rx.try_recv() {
                        let res = regs
                            .write_reg(req.address, req.register, req.value)
                            .map_err(|e| format!("{e:#}"));
                        let _ = req.reply.send(res);
                    }
                    let result = sensor.read(&mut regs).map_err(|e| format!("{e:#}"));
                    *latest_bg.lock() = LatestReading {
                        at: Instant::now(),
                        result,
                    };
                }
            })?;
        Ok(Self {
            model,
            chip,
            i2c_address,
            stop,
            latest,
            max_age,
            reg_writes,
            join: Some(join),
        })
    }

    pub fn model(&self) -> SensorModel {
        self.model
    }

    pub fn chip(&self) -> u8 {
        self.chip
    }

    pub fn i2c_address(&self) -> u8 {
        self.i2c_address
    }

    /// Returns the most recent temperature reading without blocking on I2C.
    pub fn latest(&self) -> Result<Temperature> {
        let guard = self.latest.lock();
        let age = guard.at.elapsed();
        if age > self.max_age {
            bail!(
                "temperature poller reading is stale ({:.1} s old)",
                age.as_secs_f64()
            );
        }
        guard.result.clone().map_err(|msg| anyhow!("{msg}"))
    }

    /// Writes a BM1387 register serialized with temperature polling.
    pub fn write_register(&self, address: ChipAddress, register: u8, value: u32) -> Result<()> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.reg_writes
            .send(RegWriteRequest {
                address,
                register,
                value,
                reply: tx,
            })
            .map_err(|_| anyhow!("temperature poller stopped before register write"))?;
        rx.recv_timeout(Duration::from_secs(2))
            .map_err(|e| anyhow!("timed out waiting for register write: {e}"))?
            .map_err(|msg| anyhow!("{msg}"))
    }

    /// Stops and joins the background thread before disabling the chain or core.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for TempPoller {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::HashMap;

    use super::*;

    /// A chain where chip `sensor_chip` has an I2C master with one sensor
    /// at `addr` holding `sensor_regs`. Every other chip answers register
    /// reads but has nothing on its I2C bus.
    pub(crate) struct SimSensorChain {
        pub sensor_chip: u8,
        pub addr: u8,
        pub sensor_regs: HashMap<u8, u8>,
        pub misc: HashMap<u8, u32>,
        pub i2c: HashMap<u8, u32>,
        /// Fail every chip register access (dead chain).
        pub dead: bool,
    }

    impl SimSensorChain {
        pub(crate) fn new(sensor_chip: u8, addr: u8, sensor_regs: &[(u8, u8)]) -> Self {
            Self {
                sensor_chip,
                addr,
                sensor_regs: sensor_regs.iter().copied().collect(),
                misc: HashMap::new(),
                i2c: HashMap::new(),
                dead: false,
            }
        }
    }

    fn index(chip: ChipAddress) -> u8 {
        match chip {
            ChipAddress::One(i) => i,
            ChipAddress::All => panic!("sensor code must not broadcast"),
        }
    }

    impl ChipRegisters for SimSensorChain {
        fn read_reg(&mut self, chip: ChipAddress, register: u8) -> Result<u32> {
            if self.dead {
                bail!("no answer");
            }
            let i = index(chip);
            match register {
                reg::MISC_CONTROL => Ok(*self.misc.get(&i).unwrap_or(&0x0020_0180)),
                reg::I2C_CONTROL => Ok(*self.i2c.get(&i).unwrap_or(&0x0100_0000)),
                r => panic!("unexpected read of register {r:#04x}"),
            }
        }

        fn write_reg(&mut self, chip: ChipAddress, register: u8, value: u32) -> Result<()> {
            if self.dead {
                bail!("no answer");
            }
            let i = index(chip);
            match register {
                reg::MISC_CONTROL => {
                    self.misc.insert(i, value);
                }
                reg::I2C_CONTROL => {
                    let req = I2cControl::from_value(value);
                    let i2c_on = MiscControl::from_value(*self.misc.get(&i).unwrap_or(&0)).i2c;
                    assert!(i2c_on.is_some(), "I2C used before enabling it");
                    let mut reply = req;
                    reply.do_command = false;
                    let present = i == self.sensor_chip && req.addr & !1 == self.addr;
                    if !present {
                        // Nobody acknowledged: the controller echoes a
                        // different address.
                        reply.addr = 0;
                    } else if req.addr & 1 == 1 {
                        self.sensor_regs.insert(req.reg, req.data);
                        // Mirror LM90 write/read register pairs.
                        if req.reg == lm90::CONFIG_W {
                            self.sensor_regs.insert(lm90::CONFIG, req.data);
                        }
                    } else {
                        reply.data = *self.sensor_regs.get(&req.reg).unwrap_or(&0);
                    }
                    self.i2c.insert(i, reply.to_value());
                }
                r => panic!("unexpected write of register {r:#04x}"),
            }
            Ok(())
        }
    }

    pub(crate) fn tmp451_regs() -> Vec<(u8, u8)> {
        vec![
            (REG_MANUFACTURER_ID, 0x55),
            (REG_DEVICE_ID, 0x00),
            (lm90::LOCAL_TEMP, 0x57),
            (lm90::REMOTE_TEMP, 0x69),
            (lm90::STATUS, 0x00),
            (lm90::LOCAL_FRAC, 0x30),
            (lm90::REMOTE_FRAC, 0x40),
            (lm90::OFFSET, 0x7f),
        ]
    }

    #[test]
    fn identifies_sensor_models() {
        // Same cases as Braiins' probe test.
        assert_eq!(SensorModel::identify(0x55, 0x13), Some(SensorModel::Tmp451));
        assert_eq!(SensorModel::identify(0x55, 0x21), Some(SensorModel::Tmp42x));
        assert_eq!(
            SensorModel::identify(0x41, 0x12),
            Some(SensorModel::Adt7461)
        );
        assert_eq!(SensorModel::identify(0x1a, 0x37), Some(SensorModel::Nct218));
        assert_eq!(SensorModel::identify(0x37, 0x21), None);
        assert_eq!(SensorModel::identify(0xff, 0xff), None);
        assert!(!SensorModel::Nct218.has_die_channel());
    }

    #[test]
    fn decodes_readings() {
        // Braiins tmp451 test: 0x57/0x30 and 0x69/0x40 in extended range.
        assert_eq!(
            decode_lm90(0, 0x57, 0x30, 0x69, 0x40),
            Temperature {
                local: Measurement::Ok(23.1875),
                remote: Measurement::Ok(41.25),
                die_estimated: false,
            }
        );
        assert_eq!(
            decode_lm90(lm90::STATUS_OPEN, 0x57, 0, 0x69, 0).remote,
            Measurement::OpenCircuit
        );
        assert_eq!(
            decode_lm90(0, 0x57, 0, 0, 0).remote,
            Measurement::ShortCircuit
        );
        assert_eq!(decode_tmp42x(0x69, 0x80), Measurement::Ok(41.5));
        assert_eq!(decode_tmp42x(0x69, 0x02), Measurement::Invalid);
        assert_eq!(decode_tmp42x(0x69, 0x01), Measurement::OpenCircuit);
        assert_eq!(decode_tmp42x(0, 0), Measurement::ShortCircuit);
    }

    #[test]
    fn probes_and_reads_tmp451_on_chip_61() {
        let mut sim = SimSensorChain::new(61, 0x9a, &tmp451_regs());
        let mut sensor = TempSensor::probe(&mut sim, 63)
            .unwrap()
            .expect("sensor found");
        assert_eq!(sensor.model(), SensorModel::Tmp451);
        assert_eq!((sensor.chip(), sensor.i2c_address()), (61, 0x9a));
        // Init put the sensor in extended range and cleared the offset.
        assert_eq!(sim.sensor_regs[&lm90::CONFIG], lm90::CONFIG_RANGE);
        assert_eq!(sim.sensor_regs[&lm90::OFFSET], 0);
        // Chip 61 now routes its pins to I2C, keeping baud and AsicBoost.
        assert_eq!(sim.misc[&61], 0x4020_41e0);
        let t = sensor.read(&mut sim).unwrap();
        assert_eq!(t.pcb_c(), Some(23.1875));
        assert_eq!(t.die_c(), Some(41.25));
    }

    #[test]
    fn falls_back_to_chip_62() {
        let mut sim = SimSensorChain::new(62, 0x98, &tmp451_regs());
        let sensor = TempSensor::probe(&mut sim, 63)
            .unwrap()
            .expect("sensor found");
        assert_eq!(sensor.chip(), 62);
        // Chip 61 got its pins back.
        assert_eq!(sim.misc[&61], 0x4020_0180);
    }

    #[test]
    fn nct218_reports_pcb_plus_15c_estimated_die() {
        let regs = [
            (REG_MANUFACTURER_ID, 0x1a),
            (REG_DEVICE_ID, 0x37),
            (lm90::LOCAL_TEMP, 0x6e),
        ];
        let mut sim = SimSensorChain::new(61, 0x9c, &regs);
        let mut sensor = TempSensor::probe(&mut sim, 63).unwrap().unwrap();
        let t = sensor.read(&mut sim).unwrap();
        assert_eq!(t.pcb_c(), Some(46.0));
        assert_eq!(t.die_c(), Some(61.0));
        assert!(t.die_estimated);
    }

    #[test]
    fn falls_back_across_chips_58_to_62_and_rejects_unknown_id() {
        let mut sim = SimSensorChain::new(58, 0x98, &tmp451_regs());
        let sensor = TempSensor::probe(&mut sim, 63)
            .unwrap()
            .expect("sensor found on chip 58");
        assert_eq!(sensor.chip(), 58);

        let unknown = [(REG_MANUFACTURER_ID, 0x42), (REG_DEVICE_ID, 0x01)];
        let mut sim_unknown = SimSensorChain::new(61, 0x98, &unknown);
        assert!(TempSensor::probe(&mut sim_unknown, 63).unwrap().is_none());
    }

    #[test]
    fn no_sensor_found() {
        let mut sim = SimSensorChain::new(61, 0x9a, &[(REG_MANUFACTURER_ID, 0xff)]);
        assert!(TempSensor::probe(&mut sim, 63).unwrap().is_none());
        // Short chain: chips 61 and 62 do not exist.
        let mut sim = SimSensorChain::new(61, 0x9a, &tmp451_regs());
        assert!(TempSensor::probe(&mut sim, 40).unwrap().is_none());
        let mut sim = SimSensorChain::new(61, 0x9a, &tmp451_regs());
        sim.dead = true;
        assert!(TempSensor::probe(&mut sim, 63).unwrap().is_none());
    }

    #[test]
    fn read_fails_when_chain_stops_answering() {
        let mut sim = SimSensorChain::new(61, 0x98, &tmp451_regs());
        let mut sensor = TempSensor::probe(&mut sim, 63).unwrap().unwrap();
        sim.dead = true;
        assert!(sensor.read(&mut sim).is_err());
    }

    #[test]
    fn temp_poller_updates_non_blocking_and_stops_cleanly() {
        let mut chain = SimSensorChain::new(61, 0x98, &tmp451_regs());
        let mut sensor = TempSensor::probe(&mut chain, 63).unwrap().unwrap();
        let initial = sensor.read(&mut chain).unwrap();
        // Change the sensor's remote die temperature before handing it off.
        chain.sensor_regs.insert(lm90::REMOTE_TEMP, 0x70); // 112 - 64 = 48.0 C
        chain.sensor_regs.insert(lm90::REMOTE_FRAC, 0x00);

        let mut poller =
            TempPoller::spawn(6, sensor, chain, initial, Duration::from_millis(20)).unwrap();
        // First read returns the bring-up reading immediately.
        assert_eq!(poller.latest().unwrap(), initial);

        // Wait for the background poller to pick up the updated die temp.
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut saw_update = false;
        while Instant::now() < deadline {
            if let Ok(t) = poller.latest()
                && t.die_c() == Some(48.0)
            {
                saw_update = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(saw_update, "background poller never published updated temp");
        poller.stop();
    }

    #[test]
    fn temp_poller_surfaces_sensor_errors() {
        let mut chain = SimSensorChain::new(61, 0x98, &tmp451_regs());
        let mut sensor = TempSensor::probe(&mut chain, 63).unwrap().unwrap();
        let initial = sensor.read(&mut chain).unwrap();
        chain.dead = true;

        let mut poller =
            TempPoller::spawn(7, sensor, chain, initial, Duration::from_millis(20)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut saw_err = false;
        while Instant::now() < deadline {
            if poller.latest().is_err() {
                saw_err = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(saw_err, "background poller never surfaced sensor error");
        poller.stop();
    }
}
