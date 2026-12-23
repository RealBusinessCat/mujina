// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2019 Braiins Systems s.r.o. (portions adapted from
//   bosminer-am1-s9 and the zynq-io-am1-s9 s9io documentation)
// Copyright (C) 2026 RealBusinessCat and Mujina contributors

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
    // Read-only flash pointer and read commands (write/erase opcodes are intentionally omitted).
    pub const SET_FLASH_POINTER: u8 = 0x01;
    pub const READ_DATA_FROM_FLASH: u8 = 0x03;
    pub const JUMP_FROM_LOADER_TO_APP: u8 = 0x06;
    pub const RESET_PIC: u8 = 0x07;
    pub const GET_FLASH_POINTER: u8 = 0x08;
    pub const SET_VOLTAGE: u8 = 0x10;
    pub const ENABLE_VOLTAGE: u8 = 0x15;
    pub const SEND_HEART_BEAT: u8 = 0x16;
    pub const GET_PIC_SOFTWARE_VERSION: u8 = 0x17;
    pub const GET_VOLTAGE: u8 = 0x18;
    pub const GET_TEMP_OFFSET: u8 = 0x23;
}

/// PIC flash start address of the 64-byte BADCORE section (`0x0F80..=0x0F9F` in 16-bit words).
const FLASH_BADCORE_ADDR: [u8; 2] = [0x0f, 0x80];
/// PIC flash start address of the 128-byte FREQ section (`0x0FA0..=0x0FDF` in 16-bit words).
const FLASH_FREQ_ADDR: [u8; 2] = [0x0f, 0xa0];
const FREQ_MAGIC: u8 = 0x7d;
const BADCORE_MAGIC: u8 = 0x23;
const BACKUP_FIELD_MAGIC: u8 = 0x23;
const FLASH_CHUNK_LEN: usize = 16;
const FREQ_SECTION_LEN: usize = 128;
const BADCORE_SECTION_LEN: usize = 64;
const TEMP_OFFSET_LEN: usize = 8;
const CHIPS_PER_S9_CHAIN: usize = 63;

/// Factory calibration data read (strictly read-only) from a hashboard PIC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PicCalibration {
    /// Per-chip factory frequency table indices when `FREQ_MAGIC` (`0x7d`) is present.
    pub chip_freq_indices: Option<[u8; CHIPS_PER_S9_CHAIN]>,
    /// Per-chip bad-core counts when `BADCORE_MAGIC` (`0x23`) is present.
    pub bad_cores: Option<[u8; CHIPS_PER_S9_CHAIN]>,
    /// Optional backup chain voltage in millivolts (from the FREQ section).
    pub backup_voltage_mv: Option<u32>,
    /// Optional factory test-OK temperature in degrees C (from the FREQ section).
    pub test_ok_temp_c: Option<i8>,
    /// Raw 8-byte temperature offset table read via `GET_TEMP_OFFSET` (`0x23`).
    pub temp_offset_raw: [u8; TEMP_OFFSET_LEN],
}

impl PicCalibration {
    /// Parses raw PIC flash and temperature-offset bytes without panicking on
    /// blank (`0xff`), zeroed, or malformed flash contents.
    pub fn parse(
        freq_raw: &[u8; FREQ_SECTION_LEN],
        badcore_raw: &[u8; BADCORE_SECTION_LEN],
        temp_offset_raw: [u8; TEMP_OFFSET_LEN],
    ) -> Self {
        let has_freq = freq_raw[1] == FREQ_MAGIC;
        let chip_freq_indices = has_freq.then(|| std::array::from_fn(|j| freq_raw[j * 2 + 3]));
        let backup_voltage_mv = (has_freq && freq_raw[40] == BACKUP_FIELD_MAGIC).then(|| {
            let raw = (u32::from(freq_raw[36] & 0x0f) << 4) | u32::from(freq_raw[38] & 0x0f);
            raw * 10
        });
        let test_ok_temp_c = (has_freq && freq_raw[46] == BACKUP_FIELD_MAGIC)
            .then(|| (((freq_raw[42] & 0x0f) << 4) | (freq_raw[44] & 0x0f)) as i8);
        let bad_cores = (badcore_raw[0] == BADCORE_MAGIC).then(|| {
            std::array::from_fn(|j| {
                let byte = badcore_raw[(j / 2) * 2 + 1];
                if j % 2 == 1 {
                    byte & 0x0f
                } else {
                    (byte >> 4) & 0x0f
                }
            })
        });
        Self {
            chip_freq_indices,
            bad_cores,
            backup_voltage_mv,
            test_ok_temp_c,
            temp_offset_raw,
        }
    }

    /// Formats a compact summary of non-zero bad-core entries for logging.
    pub fn bad_core_summary(&self) -> String {
        match &self.bad_cores {
            None => "absent".to_string(),
            Some(counts) => {
                let entries: Vec<String> = counts
                    .iter()
                    .enumerate()
                    .filter(|&(_, &n)| n > 0)
                    .map(|(i, n)| format!("c{i}:{n}"))
                    .collect();
                if entries.is_empty() {
                    "none(0)".to_string()
                } else {
                    entries.join(",")
                }
            }
        }
    }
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

/// Builds a command frame.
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
    ///
    /// The DAC is a single byte, so the encodable floor is DAC 255
    /// (~7.94 V); 7.95 V (DAC 254) is the lowest round value inside it.
    pub const MIN: Voltage = Voltage(7.95);
    /// Highest voltage this driver will request.
    pub const MAX: Voltage = Voltage(9.2);

    const COEF_1: f64 = 1608.420446;
    const COEF_2: f64 = 170.423497;

    /// Creates a voltage inside [`Self::MIN`, `Self::MAX`].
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

    fn read_flash_section<const N: usize>(&mut self, addr: [u8; 2]) -> Result<[u8; N]> {
        debug_assert_eq!(N % FLASH_CHUNK_LEN, 0);
        self.write(cmd::SET_FLASH_POINTER, &addr)?;
        let ptr = self.read(cmd::GET_FLASH_POINTER, 2)?;
        if ptr.as_slice() != addr {
            bail!(
                "PIC on chain {}: flash pointer readback {:02x}{:02x}, expected {:02x}{:02x}",
                self.chain,
                ptr[0],
                ptr[1],
                addr[0],
                addr[1]
            );
        }
        let mut out = [0u8; N];
        for chunk in out.as_chunks_mut::<FLASH_CHUNK_LEN>().0 {
            let bytes = self.read(cmd::READ_DATA_FROM_FLASH, FLASH_CHUNK_LEN)?;
            chunk.copy_from_slice(&bytes);
        }
        Ok(out)
    }

    /// Read the FREQ and BADCORE calibration sections from PIC flash
    /// (strictly read-only: only pointer-set, pointer-read and data-read
    /// commands are sent).
    ///
    /// The flash commands belong to the PIC bootloader, so call this after
    /// reset and before jump-to-app. In application mode the PIC answers
    /// them with its "unknown command" byte (0xf1).
    pub fn read_flash_sections(
        &mut self,
    ) -> Result<([u8; FREQ_SECTION_LEN], [u8; BADCORE_SECTION_LEN])> {
        let freq_raw = self.read_flash_section::<FREQ_SECTION_LEN>(FLASH_FREQ_ADDR)?;
        let badcore_raw = self.read_flash_section::<BADCORE_SECTION_LEN>(FLASH_BADCORE_ADDR)?;
        Ok((freq_raw, badcore_raw))
    }

    /// Read the 8-byte temperature offset table. This is an application
    /// command, so call it after jump-to-app.
    pub fn read_temp_offset(&mut self) -> Result<[u8; TEMP_OFFSET_LEN]> {
        let bytes = self.read(cmd::GET_TEMP_OFFSET, TEMP_OFFSET_LEN)?;
        let mut out = [0u8; TEMP_OFFSET_LEN];
        out.copy_from_slice(&bytes);
        Ok(out)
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
        assert_eq!(Voltage::new(7.95).unwrap().to_pic().unwrap(), 254);
        assert!(Voltage::new(7.9).is_err());
        assert!(Voltage(7.9).to_pic().is_err(), "below the DAC floor");
        assert!(Voltage::new(9.2).is_ok());
        assert!(Voltage::new(7.94).is_err());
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

    #[test]
    fn calibration_parser_handles_valid_and_blank_flash() {
        let mut freq = [0u8; FREQ_SECTION_LEN];
        freq[1] = FREQ_MAGIC;
        freq[3] = 42;
        freq[127] = 55;
        freq[36] = 0x03;
        freq[38] = 0x05;
        freq[40] = BACKUP_FIELD_MAGIC;
        freq[42] = 0x03;
        freq[44] = 0x0c;
        freq[46] = BACKUP_FIELD_MAGIC;
        let mut badcore = [0u8; BADCORE_SECTION_LEN];
        badcore[0] = BADCORE_MAGIC;
        badcore[1] = 0x21; // chip 0 = 2 bad cores, chip 1 = 1 bad core
        let cal = PicCalibration::parse(&freq, &badcore, [0, 1, 2, 3, 4, 5, 6, 7]);
        let freqs = cal.chip_freq_indices.expect("freq table present");
        assert_eq!(freqs[0], 42);
        assert_eq!(freqs[62], 55);
        assert_eq!(cal.backup_voltage_mv, Some(0x35 * 10));
        assert_eq!(cal.test_ok_temp_c, Some(0x3c));
        let bc = cal.bad_cores.expect("badcore table present");
        assert_eq!(bc[0], 2);
        assert_eq!(bc[1], 1);
        assert_eq!(bc[2], 0);
        assert_eq!(cal.bad_core_summary(), "c0:2,c1:1");

        // Blank (0xff) and zeroed flash must parse gracefully with no panic.
        let blank = PicCalibration::parse(
            &[0xff; FREQ_SECTION_LEN],
            &[0xff; BADCORE_SECTION_LEN],
            [0xff; TEMP_OFFSET_LEN],
        );
        assert!(blank.chip_freq_indices.is_none());
        assert!(blank.bad_cores.is_none());
        assert!(blank.backup_voltage_mv.is_none());
        assert!(blank.test_ok_temp_c.is_none());
        assert_eq!(blank.bad_core_summary(), "absent");
    }

    #[test]
    fn flash_sections_use_loader_read_only_framing() {
        let mut bus = MockBus::default();
        // FREQ pointer readback, 128 bytes; BADCORE pointer readback, 64 bytes.
        bus.reads.extend([0x0f, 0xa0]);
        bus.reads.extend(0..128u8);
        bus.reads.extend([0x0f, 0x80]);
        bus.reads.extend((0..64u8).map(|b| 0x80 | b));
        let mut p = pic(bus);
        let (freq, badcore) = p.read_flash_sections().unwrap();
        assert_eq!(freq[5], 5);
        assert_eq!(badcore[3], 0x83);

        let mut expected = vec![0x55, 0xaa, 0x01, 0x0f, 0xa0, 0x55, 0xaa, 0x08];
        expected.extend([0x55, 0xaa, 0x03].repeat(8));
        expected.extend([0x55, 0xaa, 0x01, 0x0f, 0x80, 0x55, 0xaa, 0x08]);
        expected.extend([0x55, 0xaa, 0x03].repeat(4));
        let written = p.into_bus().written;
        assert_eq!(written, expected);
        // Never send flash write (0x02), erase (0x04), program (0x05) or
        // erase-app (0x09) opcodes.
        // Opcode is the byte after each 0x55 0xaa preamble.
        let opcodes: Vec<u8> = written
            .windows(3)
            .filter(|w| w[..2] == [0x55, 0xaa])
            .map(|w| w[2])
            .collect();
        assert_eq!(opcodes.len(), 16);
        assert!(opcodes.iter().all(|op| [0x01, 0x03, 0x08].contains(op)));
    }

    #[test]
    fn flash_pointer_in_app_mode_is_rejected() {
        // In application mode the PIC answers bootloader opcodes with 0xf1.
        let mut bus = MockBus::default();
        bus.reads.extend([0xf1, 0xf1]);
        let mut p = pic(bus);
        let err = p.read_flash_sections().unwrap_err().to_string();
        assert!(err.contains("flash pointer readback f1f1"), "{err}");
    }

    #[test]
    fn temp_offset_read_framing() {
        let mut bus = MockBus::default();
        bus.reads.extend(0..8u8);
        let mut p = pic(bus);
        assert_eq!(p.read_temp_offset().unwrap(), [0, 1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(p.into_bus().written, [0x55, 0xaa, 0x23]);
    }
}
