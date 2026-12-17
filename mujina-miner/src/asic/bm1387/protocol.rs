// SPDX-License-Identifier: GPL-3.0-or-later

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
    /// Read a register from one chip or from all chips.
    GetStatus { address: ChipAddress, register: u8 },
    /// Mark every chip as unaddressed so addresses can be reassigned.
    ChainInactive,
    /// Write a register on one chip or on all chips.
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

    /// Encode the command without CRC, as written to the s9io command FIFO.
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

    /// Encode the command as it appears on the wire: body plus CRC5.
    pub fn encode_with_crc(&self) -> Result<Vec<u8>, ProtocolError> {
        let mut bytes = self.encode()?;
        bytes.push(crc5(&bytes));
        Ok(bytes)
    }

    /// Encode the command as 32-bit words for the s9io command TX FIFO.
    ///
    /// The IP core transmits the least significant byte of each word first.
    pub fn to_fifo_words(&self) -> Result<Vec<u32>, ProtocolError> {
        Ok(self
            .encode()?
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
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
    /// Parse the two words the s9io core pushes into the command RX FIFO.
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

    /// Parse a seven byte response as received on the wire.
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
    /// Decode the register from its 32-bit value.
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

/// Builder for the `MISC_CONTROL` register.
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
}

impl MiscControl {
    /// Encode as a register value.
    pub fn to_value(&self) -> Result<u32, ProtocolError> {
        if u32::from(self.baud_div) > MAX_CHIP_BAUD_DIV {
            return Err(ProtocolError::ChipBaudDivisor(self.baud_div.into()));
        }
        Ok((u32::from(self.not_set_baud) << 30)
            | (u32::from(self.inv_clock) << 21)
            | (u32::from(self.gate_block) << 15)
            | (u32::from(self.baud_div) << 8)
            | (u32::from(self.mmen) << 7))
    }
}

/// Encode a ticket mask register value for a power-of-two difficulty.
pub fn ticket_mask(difficulty: u32) -> Result<u32, ProtocolError> {
    if difficulty == 0 || !difficulty.is_power_of_two() {
        return Err(ProtocolError::Difficulty(difficulty));
    }
    Ok((difficulty - 1).reverse_bits().swap_bytes())
}

/// Compute a UART divisor so that `base_hz / (base_div * (divisor + 1))`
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

/// Compute the chip-side baud divisor for [`MiscControl::baud_div`].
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
        };
        assert_eq!(misc.to_value().unwrap(), 0x4020_9a80);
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
}
