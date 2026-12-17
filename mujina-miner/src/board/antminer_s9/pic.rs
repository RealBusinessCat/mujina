// SPDX-License-Identifier: GPL-3.0-or-later

//! Antminer S9 hashboard voltage controller (PIC16F1704 on I2C).
//!
//! Every S9 hashboard carries a PIC that controls its DC-DC converter.
//! The protocol below follows Braiins' GPL-3.0-or-later
//! `bosminer-am1-s9/src/power.rs` (itself derived from bmminer):
//!
//! - I2C address `0x50 + N - 1` for hashboard connector JN.
//! - Commands are `0x55 0xAA <cmd> <data...>` with no length or checksum,
//!   each byte written in its own I2C transaction.
//! - Replies are read one byte per transaction after sending the command.
//! - The application firmware expects a heartbeat about once a second
//!   and turns the DC-DC converter off after roughly ten seconds without
//!   one.
//! - Voltage maps to the PIC value as `round(1608.420446 - 170.423497 * V)`.

use std::thread;
use std::time::Duration;

use anyhow::{Result, bail};

/// I2C address of the PIC on connector J1.
pub const PIC_BASE_ADDRESS: u8 = 0x50;

/// Command preamble.
pub const PIC_MAGIC: [u8; 2] = [0x55, 0xaa];

/// PIC commands.
pub mod cmd {
    pub const JUMP_FROM_LOADER_TO_APP: u8 = 0x06;
    pub const RESET_PIC: u8 = 0x07;
    pub const SET_VOLTAGE: u8 = 0x10;
    pub const ENABLE_VOLTAGE: u8 = 0x15;
    pub const SEND_HEART_BEAT: u8 = 0x16;
    pub const GET_PIC_SOFTWARE_VERSION: u8 = 0x17;
    pub const GET_VOLTAGE: u8 = 0x18;
}

/// Firmware version the protocol above was verified against.
pub const EXPECTED_PIC_VERSION: u8 = 0x03;

/// Interval between heartbeats.
pub const HEARTBEAT_PERIOD: Duration = Duration::from_millis(1000);

/// The PIC does not answer on I2C while it boots after a reset.
pub const RESET_DELAY: Duration = Duration::from_millis(500);

/// Settling delay after jump-to-app and set-voltage (from bmminer).
pub const COMMAND_DELAY: Duration = Duration::from_millis(100);

/// Number of attempts per byte before an I2C write is treated as failed.
const WRITE_ATTEMPTS: usize = 15;

/// I2C address of the PIC on hashboard connector `chain` (1-8).
pub fn i2c_address(chain: u8) -> Result<u8> {
    if !(1..=8).contains(&chain) {
        bail!("hashboard connector {chain} out of range (1-8)");
    }
    Ok(PIC_BASE_ADDRESS + chain - 1)
}

/// Build a command frame.
pub fn frame(command: u8, data: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(3 + data.len());
    v.extend_from_slice(&PIC_MAGIC);
    v.push(command);
    v.extend_from_slice(data);
    v
}

/// Hashboard supply voltage.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Voltage(f32);

impl Voltage {
    /// Lowest voltage this driver will request.
    pub const MIN: Voltage = Voltage(8.0);
    /// Highest voltage this driver will request.
    pub const MAX: Voltage = Voltage(9.2);

    const COEF_1: f64 = 1608.420446;
    const COEF_2: f64 = 170.423497;

    /// Create a voltage inside [`Self::MIN`, `Self::MAX`].
    pub fn new(volts: f32) -> Result<Self> {
        if !volts.is_finite() || !(Self::MIN.0..=Self::MAX.0).contains(&volts) {
            bail!(
                "voltage {volts} V outside the allowed {}-{} V range",
                Self::MIN.0,
                Self::MAX.0
            );
        }
        Ok(Self(volts))
    }

    pub fn volts(self) -> f32 {
        self.0
    }

    /// PIC DAC value for this voltage.
    pub fn to_pic(self) -> Result<u8> {
        let v = (Self::COEF_1 - Self::COEF_2 * f64::from(self.0)).round();
        if !(0.0..=255.0).contains(&v) {
            bail!("voltage {} V not representable by the PIC", self.0);
        }
        Ok(v as u8)
    }

    /// Voltage that a PIC DAC value represents.
    pub fn from_pic(value: u8) -> f32 {
        ((Self::COEF_1 - f64::from(value)) / Self::COEF_2) as f32
    }
}

/// Byte-level transport to one PIC.
pub trait PicBus: Send {
    fn write_byte(&mut self, byte: u8) -> std::io::Result<()>;
    fn read_byte(&mut self) -> std::io::Result<u8>;
}

/// Command layer for one hashboard PIC.
pub struct Pic<B: PicBus> {
    bus: B,
    chain: u8,
    retry_delay: Duration,
}

impl<B: PicBus> Pic<B> {
    pub fn new(bus: B, chain: u8) -> Self {
        Self {
            bus,
            chain,
            retry_delay: Duration::from_millis(100),
        }
    }

    pub fn chain(&self) -> u8 {
        self.chain
    }

    #[cfg(test)]
    fn into_bus(self) -> B {
        self.bus
    }

    /// Override the delay between write retries (tests only).
    #[cfg(test)]
    pub(crate) fn with_retry_delay(mut self, delay: Duration) -> Self {
        self.retry_delay = delay;
        self
    }

    fn write_byte(&mut self, byte: u8) -> Result<()> {
        let mut last_err = None;
        for attempt in 0..WRITE_ATTEMPTS {
            match self.bus.write_byte(byte) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    if attempt == 0 {
                        tracing::debug!(chain = self.chain, error = %e, "PIC I2C write failed, retrying");
                    }
                    last_err = Some(e);
                    thread::sleep(self.retry_delay);
                }
            }
        }
        let e = last_err.expect("at least one attempt");
        bail!("PIC on chain {}: I2C write failed: {e}", self.chain)
    }

    fn write(&mut self, command: u8, data: &[u8]) -> Result<()> {
        for b in frame(command, data) {
            self.write_byte(b)?;
        }
        Ok(())
    }

    fn read(&mut self, command: u8, len: usize) -> Result<Vec<u8>> {
        self.write(command, &[])?;
        (0..len)
            .map(|_| {
                self.bus.read_byte().map_err(|e| {
                    anyhow::anyhow!("PIC on chain {}: I2C read failed: {e}", self.chain)
                })
            })
            .collect()
    }

    /// Reset the PIC into its bootloader. This also turns the DC-DC off.
    pub fn reset(&mut self) -> Result<()> {
        // The PIC's command parser does not resynchronize on a repeated
        // 0x55, so feed it a dummy command with zero arguments first to
        // bring it back to its idle state.
        self.write(0x00, &[0u8; 16])?;
        self.write(cmd::RESET_PIC, &[])?;
        thread::sleep(RESET_DELAY);
        Ok(())
    }

    /// Start the application firmware.
    pub fn jump_to_app(&mut self) -> Result<()> {
        self.write(cmd::JUMP_FROM_LOADER_TO_APP, &[])?;
        thread::sleep(COMMAND_DELAY);
        Ok(())
    }

    pub fn software_version(&mut self) -> Result<u8> {
        Ok(self.read(cmd::GET_PIC_SOFTWARE_VERSION, 1)?[0])
    }

    pub fn set_voltage(&mut self, voltage: Voltage) -> Result<()> {
        let value = voltage.to_pic()?;
        self.write(cmd::SET_VOLTAGE, &[value])?;
        thread::sleep(COMMAND_DELAY);
        Ok(())
    }

    /// Read back the programmed voltage DAC value.
    pub fn voltage_value(&mut self) -> Result<u8> {
        Ok(self.read(cmd::GET_VOLTAGE, 1)?[0])
    }

    /// Turn the DC-DC converter on or off.
    pub fn enable_voltage(&mut self, on: bool) -> Result<()> {
        self.write(cmd::ENABLE_VOLTAGE, &[u8::from(on)])
    }

    pub fn heartbeat(&mut self) -> Result<()> {
        self.write(cmd::SEND_HEART_BEAT, &[])
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::VecDeque;

    /// Records written bytes and replays canned reads.
    #[derive(Default)]
    pub(crate) struct MockBus {
        pub written: Vec<u8>,
        pub reads: VecDeque<u8>,
        pub fail_writes: usize,
    }

    impl PicBus for MockBus {
        fn write_byte(&mut self, byte: u8) -> std::io::Result<()> {
            if self.fail_writes > 0 {
                self.fail_writes -= 1;
                return Err(std::io::Error::other("nak"));
            }
            self.written.push(byte);
            Ok(())
        }

        fn read_byte(&mut self) -> std::io::Result<u8> {
            self.reads
                .pop_front()
                .ok_or_else(|| std::io::Error::other("no data"))
        }
    }

    fn pic(bus: MockBus) -> Pic<MockBus> {
        let mut p = Pic::new(bus, 7);
        p.retry_delay = Duration::ZERO;
        p
    }

    #[test]
    fn addresses() {
        assert_eq!(i2c_address(6).unwrap(), 0x55);
        assert_eq!(i2c_address(7).unwrap(), 0x56);
        assert_eq!(i2c_address(8).unwrap(), 0x57);
        assert!(i2c_address(0).is_err());
        assert!(i2c_address(9).is_err());
    }

    #[test]
    fn voltage_conversion_matches_reference() {
        assert_eq!(Voltage(9.4).to_pic().unwrap(), 6);
        assert_eq!(Voltage(8.9).to_pic().unwrap(), 92);
        assert_eq!(Voltage(8.1).to_pic().unwrap(), 228);
        assert!(Voltage(10.0).to_pic().is_err());
        assert!((Voltage::from_pic(6) - 9.40).abs() < 0.01);
        assert!((Voltage::from_pic(92) - 8.9).abs() < 0.01);
        assert_eq!(Voltage::new(8.6).unwrap().to_pic().unwrap(), 143);
    }

    #[test]
    fn voltage_limits() {
        assert!(Voltage::new(8.0).is_ok());
        assert!(Voltage::new(9.2).is_ok());
        assert!(Voltage::new(7.99).is_err());
        assert!(Voltage::new(9.21).is_err());
        assert!(Voltage::new(f32::NAN).is_err());
    }

    #[test]
    fn command_frames() {
        let mut p = pic(MockBus::default());
        p.set_voltage(Voltage::new(8.9).unwrap()).unwrap();
        p.enable_voltage(true).unwrap();
        p.heartbeat().unwrap();
        p.enable_voltage(false).unwrap();
        assert_eq!(
            p.into_bus().written,
            [
                0x55, 0xaa, 0x10, 92, // set voltage
                0x55, 0xaa, 0x15, 0x01, // enable
                0x55, 0xaa, 0x16, // heartbeat
                0x55, 0xaa, 0x15, 0x00, // disable
            ]
        );
    }

    #[test]
    fn reset_resynchronizes_parser() {
        let mut p = pic(MockBus::default());
        p.reset().unwrap();
        let w = p.into_bus().written;
        assert_eq!(&w[..3], &[0x55, 0xaa, 0x00]);
        assert!(w[3..19].iter().all(|&b| b == 0));
        assert_eq!(&w[19..], &[0x55, 0xaa, 0x07]);
    }

    #[test]
    fn version_read() {
        let mut bus = MockBus::default();
        bus.reads.push_back(0x03);
        let mut p = pic(bus);
        assert_eq!(p.software_version().unwrap(), EXPECTED_PIC_VERSION);
        assert_eq!(p.into_bus().written, [0x55, 0xaa, 0x17]);
    }

    #[test]
    fn writes_retry_then_fail() {
        let mut p = pic(MockBus {
            fail_writes: 3,
            ..Default::default()
        });
        p.heartbeat().unwrap();
        assert_eq!(p.into_bus().written, [0x55, 0xaa, 0x16]);

        let mut p = pic(MockBus {
            fail_writes: usize::MAX,
            ..Default::default()
        });
        assert!(p.heartbeat().is_err());
    }
}
