// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2019 Braiins Systems s.r.o. (portions adapted from
//   bosminer-am1-s9 and the zynq-io-am1-s9 s9io documentation)
// Copyright (C) 2026 RealBusinessCat and Mujina contributors

//! BM1387 command and response encoding.
//!
//! # Command layout
//!
//! Every control command starts with a three byte header:
//!
//! | byte | meaning                                                      |
//! |------|--------------------------------------------------------------|
//! | 0    | `0b010` (command type), broadcast flag (bit 4), code (3:0)    |
//! | 1    | total length in bytes, including the trailing CRC5 byte      |
//! | 2    | hardware chip address (chip index * 4), 0 for a broadcast    |
//!
//! followed by a payload (a register number, or a register number and a
//! big-endian 32-bit value) and, on the wire, a CRC5 byte (polynomial
//! 0x05, initial value 0x1f).
//!
//! # Response layout
//!
//! A register read returns seven bytes: the 32-bit register value
//! (big-endian), two bytes that are zero on the BM1387, and a CRC byte.

use std::fmt;

use thiserror::Error;

use crate::asic::bm13xx::crc::crc5;

/// Chip identifier reported in the top 16 bits of the chip address
/// register.
pub const CHIP_ID: u16 = 0x1387;

/// Crystal oscillator frequency feeding every chip on an S9 hashboard.
pub const CHIP_OSC_CLK_HZ: u32 = 25_000_000;

/// Base divisor of the chip's UART baud generator.
pub const CHIP_OSC_CLK_BASE_BAUD_DIV: u32 = 8;

/// Largest baud divisor the `MISC_CONTROL` register accepts.
pub const MAX_CHIP_BAUD_DIV: u32 = 26;

/// Baud rate the chips use after reset (exact value of the reset divisor).
pub const INIT_BAUD_RATE: u32 = 115_740;

/// Baud rate used while hashing at full speed.
pub const TARGET_BAUD_RATE: u32 = 1_562_500;

/// Hardware chip addresses are an 8-bit field assigned in steps of four,
/// which caps a chain at 64 chips.
pub const MAX_CHIPS_ON_CHAIN: usize = 64;

/// Number of chips populated on an Antminer S9 hashboard.
pub const EXPECTED_CHIPS_ON_CHAIN: usize = 63;

/// Distance between consecutive hardware chip addresses.
pub const CHIP_ADDRESS_STEP: u8 = 4;

/// Number of hashing cores per chip.
pub const NUM_CORES_ON_CHIP: usize = 114;

/// Length of a register read response on the wire, including CRC.
pub const RESPONSE_LEN: usize = 7;

/// Chip register numbers.
pub mod reg {
    /// Chip ID and assigned address (read-only).
    pub const CHIP_ADDRESS: u8 = 0x00;
    /// Hash counter in units of 2^24 hashes.
    pub const HASHRATE: u8 = 0x08;
    /// PLL configuration.
    pub const PLL: u8 = 0x0c;
    /// Ticket mask (chip-side difficulty filter).
    pub const TICKET_MASK: u8 = 0x18;
    /// Baud rate, clock inversion, gate block and AsicBoost settings.
    pub const MISC_CONTROL: u8 = 0x1c;
    /// Chip-side I2C master (temperature sensors).
    pub const I2C_CONTROL: u8 = 0x20;
}

/// Command codes (bits 3:0 of the header byte).
mod code {
    pub const SET_ADDRESS: u8 = 0x01;
    pub const GET_STATUS: u8 = 0x04;
    pub const CHAIN_INACTIVE: u8 = 0x05;
    pub const SET_CONFIG: u8 = 0x08;
}

/// Command type bits (7:5) for control commands.
const CMD_TYPE_CONTROL: u8 = 0b010 << 5;

/// Broadcast flag (bit 4).
const CMD_BROADCAST: u8 = 1 << 4;

/// Errors raised while building or parsing BM1387 frames.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ProtocolError {
    #[error("chip index {0} out of range (chains hold at most 64 chips)")]
    ChipIndexOutOfRange(usize),

    #[error("command requires a single chip address, not a broadcast")]
    BroadcastNotAllowed,

    #[error("baud rate {requested} not reachable: nearest is {actual} (divisor {divisor})")]
    BaudRate {
        requested: u32,
        actual: u32,
        divisor: u32,
    },

    #[error("chip baud divisor {0} exceeds maximum {MAX_CHIP_BAUD_DIV}")]
    ChipBaudDivisor(u32),

    #[error("difficulty {0} must be a non-zero power of two")]
    Difficulty(u32),

    #[error("PLL frequency {0} Hz outside 100-1200 MHz")]
    Frequency(u32),
}

/// Chip address on a chain.
///
/// Software thinks of chips by index (`0..=62` on an S9); the hardware
/// addresses them in increments of [`CHIP_ADDRESS_STEP`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChipAddress {
    /// Every chip on the chain.
    All,
    /// One chip, by linear index (at most 63).
    One(u8),
}

impl ChipAddress {
    /// Address a single chip by linear index.
    pub fn chip(index: usize) -> Result<Self, ProtocolError> {
        if index >= MAX_CHIPS_ON_CHAIN {
            return Err(ProtocolError::ChipIndexOutOfRange(index));
        }
        Ok(Self::One(index as u8))
    }

    /// Whether this address is a broadcast.
    pub fn is_broadcast(self) -> bool {
        matches!(self, Self::All)
    }

    /// Hardware address byte (0 for a broadcast).
    pub fn hw_addr(self) -> u8 {
        match self {
            Self::All => 0,
            Self::One(index) => index.wrapping_mul(CHIP_ADDRESS_STEP),
        }
    }
}

/// A BM1387 control command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// Give the first not-yet-addressed chip on the chain this address.
    SetAddress { chip: ChipAddress },
    /// Reads a register from one chip or from all chips.
    GetStatus { address: ChipAddress, register: u8 },
    /// Marks every chip as unaddressed so addresses can be reassigned.
    ChainInactive,
    /// Writes a register on one chip or on all chips.
    SetConfig {
        address: ChipAddress,
        register: u8,
        value: u32,
    },
}

impl Command {
    fn header(code: u8, address: ChipAddress, payload_len: usize) -> [u8; 3] {
        let broadcast = if address.is_broadcast() {
            CMD_BROADCAST
        } else {
            0
        };
        // Length counts the header, the payload, and the CRC5 byte.
        let len = (3 + payload_len + 1) as u8;
        [CMD_TYPE_CONTROL | broadcast | code, len, address.hw_addr()]
    }

    /// Encodes the command without CRC, as written to the s9io command FIFO.
    ///
    /// The result is always a multiple of four bytes long, which the IP
    /// core requires.
    pub fn encode(&self) -> Result<Vec<u8>, ProtocolError> {
        let bytes = match *self {
            Self::SetAddress { chip } => {
                if chip.is_broadcast() {
                    return Err(ProtocolError::BroadcastNotAllowed);
                }
                let mut v = Self::header(code::SET_ADDRESS, chip, 1).to_vec();
                v.push(0x00);
                v
            }
            Self::GetStatus { address, register } => {
                let mut v = Self::header(code::GET_STATUS, address, 1).to_vec();
                v.push(register);
                v
            }
            Self::ChainInactive => {
                let mut v = Self::header(code::CHAIN_INACTIVE, ChipAddress::All, 1).to_vec();
                v.push(0x00);
                v
            }
            Self::SetConfig {
                address,
                register,
                value,
            } => {
                let mut v = Self::header(code::SET_CONFIG, address, 5).to_vec();
                v.push(register);
                v.extend_from_slice(&value.to_be_bytes());
                v
            }
        };
        debug_assert_eq!(bytes.len() % 4, 0);
        Ok(bytes)
    }

    /// Encodes the command as it appears on the wire: body plus CRC5.
    pub fn encode_with_crc(&self) -> Result<Vec<u8>, ProtocolError> {
        let mut bytes = self.encode()?;
        bytes.push(crc5(&bytes));
        Ok(bytes)
    }

    /// Encodes the command as 32-bit words for the s9io command TX FIFO.
    ///
    /// The IP core transmits the least significant byte of each word first.
    pub fn to_fifo_words(&self) -> Result<Vec<u32>, ProtocolError> {
        Ok(self
            .encode()?
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
            .collect())
    }
}

/// A register read response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegisterResponse {
    /// Register value (big-endian on the wire).
    pub value: u32,
    /// Two trailing bytes; zero on the BM1387.
    pub extra: [u8; 2],
    /// CRC byte as received (the s9io core has already checked it).
    pub crc: u8,
}

impl RegisterResponse {
    /// Parses the two words the s9io core pushes into the command RX FIFO.
    ///
    /// The first word holds received bytes 3..0 (first byte in the least
    /// significant position); the second holds `[crc, 0x00, byte5, byte4]`
    /// from most to least significant.
    pub fn from_fifo_words(word1: u32, word2: u32) -> Self {
        let b = word1.to_le_bytes();
        let c = word2.to_le_bytes();
        Self {
            value: u32::from_be_bytes(b),
            extra: [c[0], c[1]],
            crc: c[3],
        }
    }

    /// Parses a seven byte response as received on the wire.
    pub fn from_wire(bytes: &[u8; RESPONSE_LEN]) -> Self {
        Self {
            value: u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            extra: [bytes[4], bytes[5]],
            crc: bytes[6],
        }
    }
}

/// Contents of the `CHIP_ADDRESS` register.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChipAddressReg {
    /// Chip identifier, [`CHIP_ID`] for a BM1387.
    pub chip_id: u16,
    /// Undocumented byte (observed as 0x90).
    pub reserved: u8,
    /// Hardware address assigned to this chip.
    pub address: u8,
}

impl ChipAddressReg {
    /// Decodes the register from its 32-bit value.
    pub fn from_value(value: u32) -> Self {
        let b = value.to_be_bytes();
        Self {
            chip_id: u16::from_be_bytes([b[0], b[1]]),
            reserved: b[2],
            address: b[3],
        }
    }

    /// Whether the responding chip identifies as a BM1387.
    pub fn is_bm1387(&self) -> bool {
        self.chip_id == CHIP_ID
    }
}

impl fmt::Display for ChipAddressReg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "BM{:04x}@{:#04x}", self.chip_id, self.address)
    }
}

/// Which of the chip's two I2C buses the `MISC_CONTROL` register routes
/// to the TF/RF pins (bit 16, called `addr` in the BM1387 datasheet).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum I2cBusSelect {
    /// The bus the S9 temperature sensors sit on.
    Bottom = 0,
    Middle = 1,
}

/// Builder for the `MISC_CONTROL` register.
///
/// Bit layout (from Braiins' `bosminer-am1-s9` `MiscCtrlReg`):
///
/// | bits  | field          | meaning                                          |
/// |-------|----------------|--------------------------------------------------|
/// | 30    | `not_set_baud` | set during chain init, clear to apply the baud   |
/// | 21    | `inv_clock`    | invert the clock output (always set on S9)       |
/// | 16    | `i2c_bus`      | I2C bus routed to TF/RF when I2C is enabled      |
/// | 15    | `gate_block`   | cores ignore work until opencore work opens them |
/// | 14    | `rfs`          | RF pin: 0 = open drain, 1 = I2C SDA              |
/// | 12:8  | `baud_div`     | UART divisor: 25 MHz / (8 * (div + 1))           |
/// | 7     | `mmen`         | multi-midstate (AsicBoost) processing            |
/// | 6:5   | `tfs`          | TF pin: 0 = "hash doing", 3 = I2C SCL            |
///
/// The baud divisor must always hold the current baud rate, even when
/// `not_set_baud` is set, or the chain stops answering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MiscControl {
    /// Bit 30: set while initializing the chain, clear when setting baud.
    pub not_set_baud: bool,
    /// Bit 21: invert clock output (always set on S9).
    pub inv_clock: bool,
    /// Bit 15: ignore work until enabled block by block.
    pub gate_block: bool,
    /// Bits 12:8: UART baud divisor (at most [`MAX_CHIP_BAUD_DIV`]).
    pub baud_div: u8,
    /// Bit 7: multi-midstate processing (AsicBoost).
    pub mmen: bool,
    /// Bits 16, 14 and 6:5: when `Some`, the TF/RF pins become SCL/SDA
    /// of the chip's I2C master on that bus.
    pub i2c: Option<I2cBusSelect>,
}

const MISC_TFS_SHIFT: u32 = 5;
const MISC_TFS_SCL: u32 = 0b11;
const MISC_RFS_SDA: u32 = 1 << 14;
const MISC_I2C_BUS_SHIFT: u32 = 16;

impl MiscControl {
    /// The value that switches every chip to a new baud divisor: baud
    /// applied (`not_set_baud` clear), inverted clock, no I2C.
    pub fn for_baud(baud_div: u8, gate_block: bool, mmen: bool) -> Self {
        Self {
            not_set_baud: false,
            inv_clock: true,
            gate_block,
            baud_div,
            mmen,
            i2c: None,
        }
    }

    /// Encodes as a register value.
    pub fn to_value(&self) -> Result<u32, ProtocolError> {
        if u32::from(self.baud_div) > MAX_CHIP_BAUD_DIV {
            return Err(ProtocolError::ChipBaudDivisor(self.baud_div.into()));
        }
        let i2c_bits = match self.i2c {
            Some(bus) => {
                ((bus as u32) << MISC_I2C_BUS_SHIFT)
                    | MISC_RFS_SDA
                    | (MISC_TFS_SCL << MISC_TFS_SHIFT)
            }
            None => 0,
        };
        Ok((u32::from(self.not_set_baud) << 30)
            | (u32::from(self.inv_clock) << 21)
            | (u32::from(self.gate_block) << 15)
            | (u32::from(self.baud_div) << 8)
            | (u32::from(self.mmen) << 7)
            | i2c_bits)
    }

    /// Decodes a register value read back from a chip.
    pub fn from_value(value: u32) -> Self {
        let tfs = (value >> MISC_TFS_SHIFT) & 0b11;
        let i2c = if tfs == MISC_TFS_SCL && value & MISC_RFS_SDA != 0 {
            Some(if value & (1 << MISC_I2C_BUS_SHIFT) != 0 {
                I2cBusSelect::Middle
            } else {
                I2cBusSelect::Bottom
            })
        } else {
            None
        };
        Self {
            not_set_baud: value & (1 << 30) != 0,
            inv_clock: value & (1 << 21) != 0,
            gate_block: value & (1 << 15) != 0,
            baud_div: ((value >> 8) & 0x1f) as u8,
            mmen: value & (1 << 7) != 0,
            i2c,
        }
    }

    /// Route the chip's I2C master to `bus` (or release the pins with
    /// `None`), keeping the baud and AsicBoost settings.
    ///
    /// Meant for a read-modify-write of the register on the one chip that
    /// has the temperature sensor wired to it, so the chip keeps the
    /// multi-midstate mode the rest of the chain uses. Like Braiins'
    /// driver, this sets `not_set_baud` and clears `gate_block`, which only
    /// matter during chain initialization.
    pub fn with_i2c(self, bus: Option<I2cBusSelect>) -> Self {
        Self {
            not_set_baud: true,
            gate_block: false,
            i2c: bus,
            ..self
        }
    }
}

/// The BM1387 `I2C_CONTROL` register (0x20): the chip's built-in I2C
/// master, used to reach the hashboard temperature sensor.
///
/// Layout, most significant byte first: `[flags, addr, reg, data]`, where
/// `flags` bit 7 is "busy" and bit 0 starts a transaction. `addr` is the
/// 8-bit I2C address: even for a read, odd (address | 1) for a write.
///
/// A transaction is: wait until not busy, write the register with
/// `do_command` set, wait until not busy again, then (for a read) take
/// `data` from the last read once `addr` and `reg` match the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct I2cControl {
    /// Bit 31: a transaction is in progress.
    pub busy: bool,
    /// Bit 24: start a transaction.
    pub do_command: bool,
    /// Bits 23:16: 8-bit I2C device address (bit 0 set for writes).
    pub addr: u8,
    /// Bits 15:8: device register.
    pub reg: u8,
    /// Bits 7:0: data written, or data read back.
    pub data: u8,
}

impl I2cControl {
    /// Request a read of `reg` from the device at 8-bit address `addr`.
    pub fn read_request(addr: u8, reg: u8) -> Self {
        Self {
            busy: false,
            do_command: true,
            addr: addr & !1,
            reg,
            data: 0,
        }
    }

    /// Request a write of `data` to `reg` of the device at 8-bit `addr`.
    pub fn write_request(addr: u8, reg: u8, data: u8) -> Self {
        Self {
            busy: false,
            do_command: true,
            addr: addr | 1,
            reg,
            data,
        }
    }

    pub fn to_value(&self) -> u32 {
        (u32::from(self.busy) << 31)
            | (u32::from(self.do_command) << 24)
            | (u32::from(self.addr) << 16)
            | (u32::from(self.reg) << 8)
            | u32::from(self.data)
    }

    pub fn from_value(value: u32) -> Self {
        let b = value.to_be_bytes();
        Self {
            busy: b[0] & 0x80 != 0,
            do_command: b[0] & 0x01 != 0,
            addr: b[1],
            reg: b[2],
            data: b[3],
        }
    }
}

/// Settings of the chip PLL (`PLL` register, 0x0c).
///
/// `f = 25 MHz * fbdiv / (refdiv * postdiv1 * postdiv2)`, encoded as
/// `fbdiv` in bits 23:16, `refdiv` in 11:8, `postdiv1` in 7:4 and
/// `postdiv2` in 3:0. Bitmain's frequency tables (and Braiins' search
/// below) always use `refdiv = 2` and `postdiv2 = 1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PllConfig {
    pub fbdiv: u8,
    pub refdiv: u8,
    pub postdiv1: u8,
    pub postdiv2: u8,
}

impl PllConfig {
    /// Lowest frequency the search accepts.
    pub const MIN_FREQ_HZ: u32 = 100_000_000;
    /// Highest frequency the search accepts.
    pub const MAX_FREQ_HZ: u32 = 1_200_000_000;

    /// Frequency this setting produces from crystal `xtal_hz`.
    pub fn frequency_hz(&self, xtal_hz: u32) -> u32 {
        let div = u64::from(self.refdiv) * u64::from(self.postdiv1) * u64::from(self.postdiv2);
        if div == 0 {
            return 0;
        }
        (u64::from(xtal_hz) * u64::from(self.fbdiv) / div) as u32
    }

    /// Closest setting to `target_hz`, searched exactly like Braiins'
    /// `PllReg::find_divider`: `fbdiv` 32..128 (the range Bitmain's tables
    /// use), `postdiv1` 1..=7, `refdiv = 2`, `postdiv2 = 1`; the first
    /// setting with the smallest error wins.
    pub fn from_frequency(xtal_hz: u32, target_hz: u32) -> Result<Self, ProtocolError> {
        if !(Self::MIN_FREQ_HZ..=Self::MAX_FREQ_HZ).contains(&target_hz) {
            return Err(ProtocolError::Frequency(target_hz));
        }
        let error = |pll: &Self| pll.frequency_hz(xtal_hz).abs_diff(target_hz);
        let mut best = Self {
            fbdiv: 0,
            refdiv: 1,
            postdiv1: 1,
            postdiv2: 1,
        };
        for fbdiv in 32..128 {
            for postdiv1 in 1..=7 {
                let pll = Self {
                    fbdiv,
                    refdiv: 2,
                    postdiv1,
                    postdiv2: 1,
                };
                if error(&pll) < error(&best) {
                    best = pll;
                }
            }
        }
        Ok(best)
    }

    /// Bit 31 of the PLL register reads back as the PLL lock flag: set
    /// once the PLL has locked onto the programmed dividers. It is never
    /// written.
    pub const LOCKED_BIT: u32 = 1 << 31;

    /// Whether a PLL register readback shows the setting `expected`
    /// (ignoring the lock flag) with the PLL locked.
    pub fn readback_matches(expected: u32, readback: u32) -> bool {
        readback & Self::LOCKED_BIT != 0
            && (readback & !Self::LOCKED_BIT) == (expected & !Self::LOCKED_BIT)
    }

    /// Encodes as a register value.
    pub fn to_value(&self) -> u32 {
        (u32::from(self.fbdiv) << 16)
            | (u32::from(self.refdiv & 0xf) << 8)
            | (u32::from(self.postdiv1 & 0xf) << 4)
            | u32::from(self.postdiv2 & 0xf)
    }
}

/// Chip and core that found a nonce.
///
/// The chips split the nonce space by address: bits 7:2 of a nonce hold
/// the chip index and bits 30:24 the core, so every nonce says where it
/// came from. Useful to pin hardware errors on one chip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoreAddress {
    pub chip: u8,
    pub core: u8,
}

impl CoreAddress {
    pub fn from_nonce(nonce: u32) -> Self {
        Self {
            chip: ((nonce >> 2) & 0x3f) as u8,
            core: ((nonce >> 24) & 0x7f) as u8,
        }
    }
}

/// Encodes a ticket mask register value for a power-of-two difficulty.
pub fn ticket_mask(difficulty: u32) -> Result<u32, ProtocolError> {
    if difficulty == 0 || !difficulty.is_power_of_two() {
        return Err(ProtocolError::Difficulty(difficulty));
    }
    Ok((difficulty - 1).reverse_bits().swap_bytes())
}

/// Computes a UART divisor so that `base_hz / (base_div * (divisor + 1))`
/// is as close as possible to `baud`.
///
/// Returns the divisor and the resulting baud rate, or an error if the
/// nearest achievable rate is more than 5 % away from the request.
pub fn uart_divisor(baud: u32, base_hz: u32, base_div: u32) -> Result<(u32, u32), ProtocolError> {
    let baud64 = u64::from(baud.max(1));
    let base = u64::from(base_hz);
    let div = u64::from(base_div.max(1));
    // Round base / (div * baud) to the nearest integer, then subtract one.
    let divisor = ((10 * base / (div * baud64) + 5) / 10).saturating_sub(1);
    let actual = (base / (div * (divisor + 1))) as u32;
    let diff = actual.abs_diff(baud);
    if u64::from(diff) * 100 > 5 * baud64 {
        return Err(ProtocolError::BaudRate {
            requested: baud,
            actual,
            divisor: divisor as u32,
        });
    }
    Ok((divisor as u32, actual))
}

/// Computes the chip-side baud divisor for [`MiscControl::baud_div`].
pub fn chip_baud_divisor(baud: u32) -> Result<(u8, u32), ProtocolError> {
    let (divisor, actual) = uart_divisor(baud, CHIP_OSC_CLK_HZ, CHIP_OSC_CLK_BASE_BAUD_DIV)?;
    if divisor > MAX_CHIP_BAUD_DIV {
        return Err(ProtocolError::ChipBaudDivisor(divisor));
    }
    Ok((divisor as u8, actual))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chip_address_steps_by_four() {
        assert_eq!(ChipAddress::All.hw_addr(), 0);
        assert!(ChipAddress::All.is_broadcast());
        assert_eq!(ChipAddress::chip(9).unwrap().hw_addr(), 0x24);
        assert_eq!(ChipAddress::chip(62).unwrap().hw_addr(), 248);
        assert_eq!(ChipAddress::chip(63).unwrap().hw_addr(), 252);
        assert_eq!(
            ChipAddress::chip(64),
            Err(ProtocolError::ChipIndexOutOfRange(64))
        );
    }

    // Byte vectors below come from the Braiins bosminer-am1-s9 unit tests
    // and the s9io IP core documentation.

    #[test]
    fn get_status_broadcast() {
        let cmd = Command::GetStatus {
            address: ChipAddress::All,
            register: reg::CHIP_ADDRESS,
        };
        assert_eq!(cmd.encode().unwrap(), [0x54, 0x05, 0x00, 0x00]);
    }

    #[test]
    fn chain_inactive() {
        assert_eq!(
            Command::ChainInactive.encode().unwrap(),
            [0x55, 0x05, 0x00, 0x00]
        );
    }

    #[test]
    fn set_address() {
        let cmd = Command::SetAddress {
            chip: ChipAddress::chip(1).unwrap(),
        };
        assert_eq!(cmd.encode().unwrap(), [0x41, 0x05, 0x04, 0x00]);
        assert_eq!(
            Command::SetAddress {
                chip: ChipAddress::All
            }
            .encode(),
            Err(ProtocolError::BroadcastNotAllowed)
        );
    }

    #[test]
    fn set_config_pll_unicast() {
        let cmd = Command::SetConfig {
            address: ChipAddress::chip(9).unwrap(),
            register: reg::PLL,
            value: 0x0068_0221,
        };
        assert_eq!(
            cmd.encode().unwrap(),
            [0x48, 0x09, 0x24, 0x0c, 0x00, 0x68, 0x02, 0x21]
        );
    }

    #[test]
    fn set_config_ticket_mask_broadcast() {
        let cmd = Command::SetConfig {
            address: ChipAddress::All,
            register: reg::TICKET_MASK,
            value: ticket_mask(64).unwrap(),
        };
        assert_eq!(
            cmd.encode().unwrap(),
            [0x58, 0x09, 0x00, 0x18, 0x00, 0x00, 0x00, 0xfc]
        );
    }

    #[test]
    fn ticket_mask_rejects_bad_difficulty() {
        assert_eq!(ticket_mask(0), Err(ProtocolError::Difficulty(0)));
        assert_eq!(ticket_mask(3), Err(ProtocolError::Difficulty(3)));
        assert_eq!(ticket_mask(1).unwrap(), 0);
    }

    #[test]
    fn misc_control_matches_reference() {
        let misc = MiscControl {
            not_set_baud: true,
            inv_clock: true,
            gate_block: true,
            baud_div: 26,
            mmen: true,
            i2c: None,
        };
        assert_eq!(misc.to_value().unwrap(), 0x4020_9a80);
        assert_eq!(MiscControl::from_value(0x4020_9a80), misc);
        let cmd = Command::SetConfig {
            address: ChipAddress::All,
            register: reg::MISC_CONTROL,
            value: misc.to_value().unwrap(),
        };
        assert_eq!(
            cmd.encode().unwrap(),
            [0x58, 0x09, 0x00, 0x1c, 0x40, 0x20, 0x9a, 0x80]
        );
        let too_big = MiscControl {
            baud_div: 27,
            ..misc
        };
        assert_eq!(too_big.to_value(), Err(ProtocolError::ChipBaudDivisor(27)));
    }

    #[test]
    fn crc5_matches_s9io_documentation() {
        // s9io README: FIFO word 0x00fc0541 goes out as 41 05 fc 00 0b.
        let cmd = Command::SetAddress {
            chip: ChipAddress::One(0x3f),
        };
        assert_eq!(
            cmd.encode_with_crc().unwrap(),
            [0x41, 0x05, 0xfc, 0x00, 0x0b]
        );
        // s9io README: 48 09 00 0c 00 68 02 21 goes out with CRC 0x02.
        let cmd = Command::SetConfig {
            address: ChipAddress::One(0),
            register: reg::PLL,
            value: 0x0068_0221,
        };
        assert_eq!(
            cmd.encode_with_crc().unwrap(),
            [0x48, 0x09, 0x00, 0x0c, 0x00, 0x68, 0x02, 0x21, 0x02]
        );
    }

    #[test]
    fn encode_with_crc_length_field_matches() {
        for cmd in [
            Command::ChainInactive,
            Command::GetStatus {
                address: ChipAddress::All,
                register: reg::CHIP_ADDRESS,
            },
            Command::SetAddress {
                chip: ChipAddress::chip(62).unwrap(),
            },
        ] {
            let wire = cmd.encode_with_crc().unwrap();
            assert_eq!(wire.len(), 5);
            assert_eq!(wire[1], 5);
            assert_eq!(wire[4], crc5(&wire[..4]));
        }
    }

    #[test]
    fn fifo_words_are_little_endian() {
        // s9io README: 9-byte command 48 09 00 0c 00 68 02 21 is written as
        // 0x0c000948, 0x21026800.
        let cmd = Command::SetConfig {
            address: ChipAddress::One(0),
            register: reg::PLL,
            value: 0x0068_0221,
        };
        assert_eq!(cmd.to_fifo_words().unwrap(), [0x0c00_0948, 0x2102_6800]);
        // s9io README: 5-byte command 41 05 fc 00 is written as 0x00fc0541.
        let cmd = Command::SetAddress {
            chip: ChipAddress::One(0x3f),
        };
        assert_eq!(cmd.to_fifo_words().unwrap(), [0x00fc_0541]);
    }

    #[test]
    fn response_from_fifo_words() {
        // s9io README: 13 87 90 f4 00 00 1c arrives as 0xf4908713, 0x1c000000.
        let resp = RegisterResponse::from_fifo_words(0xf490_8713, 0x1c00_0000);
        assert_eq!(resp.value, 0x1387_90f4);
        assert_eq!(resp.extra, [0, 0]);
        assert_eq!(resp.crc, 0x1c);
        assert_eq!(
            resp,
            RegisterResponse::from_wire(&[0x13, 0x87, 0x90, 0xf4, 0x00, 0x00, 0x1c])
        );
        let reg = ChipAddressReg::from_value(resp.value);
        assert!(reg.is_bm1387());
        assert_eq!(reg.reserved, 0x90);
        assert_eq!(reg.address, 0xf4);
        assert_eq!(reg.to_string(), "BM1387@0xf4");
    }

    #[test]
    fn chip_address_reg_detects_other_chip() {
        let reg = ChipAddressReg::from_value(0x1386_9004);
        assert!(!reg.is_bm1387());
        assert_eq!(reg.address, 0x04);
    }

    #[test]
    fn baud_divisors() {
        // FPGA side: 50 MHz / 16.
        assert_eq!(
            uart_divisor(INIT_BAUD_RATE, 50_000_000, 16).unwrap(),
            (26, 115_740)
        );
        assert_eq!(
            uart_divisor(TARGET_BAUD_RATE, 50_000_000, 16).unwrap(),
            (1, 1_562_500)
        );
        // Chip side: 25 MHz / 8.
        assert_eq!(chip_baud_divisor(INIT_BAUD_RATE).unwrap(), (26, 115_740));
        assert_eq!(chip_baud_divisor(TARGET_BAUD_RATE).unwrap(), (1, 1_562_500));
        assert!(matches!(
            chip_baud_divisor(9_600),
            Err(ProtocolError::ChipBaudDivisor(_))
        ));
        assert!(matches!(
            uart_divisor(2_000_000, 50_000_000, 16),
            Err(ProtocolError::BaudRate { .. })
        ));
    }
    // Vectors below come from Braiins' bosminer-am1-s9 bm1387.rs and
    // bm1387/i2c.rs unit tests unless noted.

    #[test]
    fn misc_control_i2c_matches_reference() {
        let misc = MiscControl {
            not_set_baud: true,
            inv_clock: true,
            gate_block: false,
            baud_div: 26,
            mmen: true,
            i2c: Some(I2cBusSelect::Bottom),
        };
        assert_eq!(misc.to_value().unwrap(), 0x4020_5ae0);
        assert_eq!(MiscControl::from_value(0x4020_5ae0), misc);
        // Read-modify-write on the sensor chip keeps baud and AsicBoost.
        let rmw = MiscControl::from_value(0x0020_0180).with_i2c(Some(I2cBusSelect::Bottom));
        assert_eq!(rmw.to_value().unwrap(), 0x4020_41e0);
        // Releasing the pins drops only the I2C bits.
        let off = MiscControl::from_value(0x4020_41e0).with_i2c(None);
        assert_eq!(off.to_value().unwrap(), 0x4020_0180);
        let middle = MiscControl {
            i2c: Some(I2cBusSelect::Middle),
            ..misc
        };
        assert_eq!(middle.to_value().unwrap(), 0x4021_5ae0);
        assert_eq!(
            MiscControl::from_value(0x4021_5ae0).i2c,
            Some(I2cBusSelect::Middle)
        );
    }

    #[test]
    fn misc_control_for_target_baud() {
        // 1,562,500 baud is chip divisor 1; Braiins sets gate_block and
        // AsicBoost when switching speed during init.
        let (div, baud) = chip_baud_divisor(TARGET_BAUD_RATE).unwrap();
        assert_eq!((div, baud), (1, 1_562_500));
        let misc = MiscControl::for_baud(div, true, true);
        assert_eq!(misc.to_value().unwrap(), 0x0020_8180);
        let cmd = Command::SetConfig {
            address: ChipAddress::All,
            register: reg::MISC_CONTROL,
            value: misc.to_value().unwrap(),
        };
        assert_eq!(
            cmd.encode().unwrap(),
            [0x58, 0x09, 0x00, 0x1c, 0x00, 0x20, 0x81, 0x80]
        );
        assert_eq!(
            MiscControl::for_baud(div, false, false).to_value().unwrap(),
            0x0020_0100
        );
    }

    #[test]
    fn ticket_mask_reference_values() {
        // Mask is (difficulty - 1), bit-reversed, then byte-swapped.
        assert_eq!(ticket_mask(64).unwrap(), 0x0000_00fc);
        assert_eq!(ticket_mask(2048).unwrap(), 0x0000_e0ff);
        assert_eq!(ticket_mask(256).unwrap(), 0x0000_00ff);
        assert_eq!(ticket_mask(2).unwrap(), 0x0000_0080);
        assert!(ticket_mask(2047).is_err());
    }

    #[test]
    fn i2c_control_encoding() {
        let rd = I2cControl::read_request(0x98, 0xfe);
        assert_eq!(rd.to_value(), 0x0198_fe00);
        let wr = I2cControl::write_request(0x98, 0x09, 0x04);
        assert_eq!(wr.to_value(), 0x0199_0904);
        // Idle controller as read back in Braiins' test.
        let idle = I2cControl::from_value(0x0100_0000);
        assert!(!idle.busy && idle.do_command);
        let busy = I2cControl::from_value(0x8198_fe55);
        assert!(busy.busy);
        assert_eq!((busy.addr, busy.reg, busy.data), (0x98, 0xfe, 0x55));
        assert_eq!(I2cControl::from_value(rd.to_value()), rd);
    }

    fn pll(fbdiv: u8, refdiv: u8, postdiv1: u8, postdiv2: u8) -> PllConfig {
        PllConfig {
            fbdiv,
            refdiv,
            postdiv1,
            postdiv2,
        }
    }

    #[test]
    fn pll_encoding_matches_reference() {
        let table = [
            (100_000_000, 0x0020_0241, pll(0x20, 2, 4, 1)),
            (375_000_000, 0x0078_0241, pll(0x78, 2, 4, 1)),
            (431_250_000, 0x0045_0221, pll(0x45, 2, 2, 1)),
            (466_666_666, 0x0070_0231, pll(0x70, 2, 3, 1)),
            (500_000_000, 0x0050_0221, pll(0x50, 2, 2, 1)),
            (593_750_000, 0x005f_0221, pll(0x5f, 2, 2, 1)),
            (650_000_000, 0x0068_0221, pll(0x68, 2, 2, 1)),
            (718_750_000, 0x0073_0221, pll(0x73, 2, 2, 1)),
            (1_000_000_000, 0x0050_0211, pll(0x50, 2, 1, 1)),
            (1_175_000_000, 0x005e_0211, pll(0x5e, 2, 1, 1)),
        ];
        for (freq, value, cfg) in table {
            assert_eq!(cfg.frequency_hz(CHIP_OSC_CLK_HZ), freq);
            assert_eq!(cfg.to_value(), value);
        }
    }

    #[test]
    fn pll_search() {
        assert_eq!(
            PllConfig::from_frequency(CHIP_OSC_CLK_HZ, 50_000_000),
            Err(ProtocolError::Frequency(50_000_000))
        );
        assert!(PllConfig::from_frequency(CHIP_OSC_CLK_HZ, 2_000_000_000).is_err());
        // Braiins' search picks the first exact match.
        assert_eq!(
            PllConfig::from_frequency(CHIP_OSC_CLK_HZ, 650_000_000).unwrap(),
            pll(0x34, 2, 1, 1)
        );
        // Default bring-up speed: 25 MHz * 40 / (2 * 2) = 250 MHz.
        let p250 = PllConfig::from_frequency(CHIP_OSC_CLK_HZ, 250_000_000).unwrap();
        assert_eq!(p250, pll(40, 2, 2, 1));
        assert_eq!(p250.to_value(), 0x0028_0221);
        assert_eq!(p250.frequency_hz(CHIP_OSC_CLK_HZ), 250_000_000);
        // Every 5 MHz step in the allowed range lands within 2 %.
        for mhz in (100..=650).step_by(5) {
            let target = mhz * 1_000_000;
            let got = PllConfig::from_frequency(CHIP_OSC_CLK_HZ, target)
                .unwrap()
                .frequency_hz(CHIP_OSC_CLK_HZ);
            assert!(got.abs_diff(target) * 50 <= target, "{mhz} MHz -> {got}");
        }
    }

    #[test]
    fn core_address_from_nonce() {
        assert_eq!(
            CoreAddress::from_nonce(0x3d0e_03fc),
            CoreAddress {
                chip: 0x3f,
                core: 0x3d
            }
        );
        assert_eq!(
            CoreAddress::from_nonce(0xff00_0000),
            CoreAddress {
                chip: 0,
                core: 0x7f
            }
        );
    }
    #[test]
    fn pll_readback_checks_lock_bit() {
        let expected = 0x0028_0221;
        // Live readback on an S9 at 250 MHz: same dividers, lock bit set.
        assert!(PllConfig::readback_matches(expected, 0x8028_0221));
        assert!(PllConfig::readback_matches(
            expected,
            expected | PllConfig::LOCKED_BIT
        ));
        // Not locked.
        assert!(!PllConfig::readback_matches(expected, expected));
        // Locked, but different dividers.
        assert!(!PllConfig::readback_matches(expected, 0x8028_0231));
        assert!(!PllConfig::readback_matches(expected, 0x8032_0221));
    }
}
