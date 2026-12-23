// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2019 Braiins Systems s.r.o. (portions adapted from
//   bosminer-am1-s9 and the zynq-io-am1-s9 s9io documentation)
// Copyright (C) 2026 RealBusinessCat and Mujina contributors

//! BM1387 chain enumeration and address assignment.
//!
//! The sequence follows Braiins' `bosminer-am1-s9`: broadcast a read of
//! the `CHIP_ADDRESS` register and count the replies, send
//! `CHAIN_INACTIVE` three times so every chip forgets its address, then
//! issue one `SET_ADDRESS` per chip. Each chip keeps the first address it
//! sees and passes later ones down the chain, so chip N ends up at
//! hardware address 4 * N.

use std::thread;
use std::time::Duration;

use anyhow::{Result, bail};
use thiserror::Error;

use super::s9io::S9ioChain;
use crate::asic::bm1387::{
    ChipAddress, ChipAddressReg, Command, MAX_CHIPS_ON_CHAIN, RegisterResponse, reg,
};

/// Command channel to a chain of chips.
pub trait CommandLink {
    /// Sends a command; with `wait`, block until it has left the host.
    fn send(&mut self, command: &Command, wait: bool) -> Result<()>;

    /// Sends a read command and collect replies until the line is quiet
    /// for `timeout`.
    fn query(&mut self, command: &Command, timeout: Duration) -> Result<Vec<RegisterResponse>>;
}

impl CommandLink for S9ioChain {
    fn send(&mut self, command: &Command, wait: bool) -> Result<()> {
        self.send_command(command, wait)
    }

    fn query(&mut self, command: &Command, timeout: Duration) -> Result<Vec<RegisterResponse>> {
        S9ioChain::query(self, command, timeout)
    }
}

/// Reasons an enumeration attempt is rejected.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum EnumerationError {
    #[error("no chips answered on the chain")]
    NoChips,

    #[error("{0} chips answered; a chain holds fewer than {MAX_CHIPS_ON_CHAIN} (hardware fault?)")]
    TooManyChips(usize),

    #[error("chip {index} reported id {id:#06x}, expected a BM1387 (0x1387)")]
    UnexpectedChip { index: usize, id: u16 },

    #[error("{found} chips answered after addressing, expected {expected}")]
    CountChanged { expected: usize, found: usize },

    #[error("chip {index} has address {found:#04x}, expected {expected:#04x}")]
    WrongAddress {
        index: usize,
        found: u8,
        expected: u8,
    },
}

fn read_chip_addresses(
    link: &mut impl CommandLink,
    timeout: Duration,
) -> Result<Vec<ChipAddressReg>> {
    let cmd = Command::GetStatus {
        address: ChipAddress::All,
        register: reg::CHIP_ADDRESS,
    };
    Ok(link
        .query(&cmd, timeout)?
        .into_iter()
        .map(|r| ChipAddressReg::from_value(r.value))
        .collect())
}

/// Counts the chips on the chain and checks that they are all BM1387s.
pub fn detect_chips(link: &mut impl CommandLink, timeout: Duration) -> Result<Vec<ChipAddressReg>> {
    let chips = read_chip_addresses(link, timeout)?;
    if chips.is_empty() {
        bail!(EnumerationError::NoChips);
    }
    // 64 replies would leave no room for an address step of four.
    if chips.len() >= MAX_CHIPS_ON_CHAIN {
        bail!(EnumerationError::TooManyChips(chips.len()));
    }
    if let Some((index, chip)) = chips.iter().enumerate().find(|(_, c)| !c.is_bm1387()) {
        bail!(EnumerationError::UnexpectedChip {
            index,
            id: chip.chip_id,
        });
    }
    Ok(chips)
}

/// Resets every chip's address, then assign addresses 0, 4, 8, ...
///
/// Every command waits until it has left the host, and
/// `set_address_delay` is slept after each `SET_ADDRESS` so the chip can
/// latch its address and re-enable forwarding to the next chip before
/// the following address is sent.
pub fn assign_addresses(
    link: &mut impl CommandLink,
    count: usize,
    inactive_delay: Duration,
    set_address_delay: Duration,
) -> Result<()> {
    // Repeat so that every chip sees the request.
    for _ in 0..3 {
        link.send(&Command::ChainInactive, true)?;
        thread::sleep(inactive_delay);
    }
    for index in 0..count {
        let chip = ChipAddress::chip(index)?;
        link.send(&Command::SetAddress { chip }, true)?;
        thread::sleep(set_address_delay);
    }
    Ok(())
}

/// Ask chip 0 alone for its `CHIP_ADDRESS` register.
///
/// Diagnostic for a failed address verification: any reply shows that
/// chip 0 accepted its address.
pub fn query_chip0_address(
    link: &mut impl CommandLink,
    timeout: Duration,
) -> Result<Vec<RegisterResponse>> {
    let cmd = Command::GetStatus {
        address: ChipAddress::One(0),
        register: reg::CHIP_ADDRESS,
    };
    link.query(&cmd, timeout)
}

/// Re-read every chip and confirm the addresses landed in chain order.
pub fn verify_addresses(
    link: &mut impl CommandLink,
    expected: usize,
    timeout: Duration,
) -> Result<Vec<ChipAddressReg>> {
    let chips = read_chip_addresses(link, timeout)?;
    if chips.len() != expected {
        bail!(EnumerationError::CountChanged {
            expected,
            found: chips.len(),
        });
    }
    for (index, chip) in chips.iter().enumerate() {
        let want = ChipAddress::chip(index)?.hw_addr();
        if !chip.is_bm1387() {
            bail!(EnumerationError::UnexpectedChip {
                index,
                id: chip.chip_id,
            });
        }
        if chip.address != want {
            bail!(EnumerationError::WrongAddress {
                index,
                found: chip.address,
                expected: want,
            });
        }
    }
    Ok(chips)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Simulated chain that follows BM1387 addressing semantics.
    struct SimChain {
        ids: Vec<u16>,
        addresses: Vec<Option<u8>>,
        sent: Vec<Command>,
        waits: Vec<bool>,
    }

    impl SimChain {
        fn new(n: usize) -> Self {
            Self {
                ids: vec![0x1387; n],
                addresses: vec![Some(0); n],
                sent: Vec::new(),
                waits: Vec::new(),
            }
        }
    }

    impl CommandLink for SimChain {
        fn send(&mut self, command: &Command, wait: bool) -> Result<()> {
            command.encode()?;
            self.sent.push(*command);
            self.waits.push(wait);
            match *command {
                Command::ChainInactive => self.addresses.iter_mut().for_each(|a| *a = None),
                Command::SetAddress { chip } => {
                    if let Some(a) = self.addresses.iter_mut().find(|a| a.is_none()) {
                        *a = Some(chip.hw_addr());
                    }
                }
                _ => {}
            }
            Ok(())
        }

        fn query(
            &mut self,
            command: &Command,
            _timeout: Duration,
        ) -> Result<Vec<RegisterResponse>> {
            self.sent.push(*command);
            Ok(self
                .ids
                .iter()
                .zip(&self.addresses)
                .map(|(id, addr)| RegisterResponse {
                    value: (u32::from(*id) << 16) | 0x9000 | u32::from(addr.unwrap_or(0)),
                    extra: [0, 0],
                    crc: 0,
                })
                .collect())
        }
    }

    const T: Duration = Duration::ZERO;

    #[test]
    fn enumerates_full_s9_chain() {
        let mut sim = SimChain::new(63);
        let chips = detect_chips(&mut sim, T).unwrap();
        assert_eq!(chips.len(), 63);
        assign_addresses(&mut sim, chips.len(), T, T).unwrap();
        let verified = verify_addresses(&mut sim, 63, T).unwrap();
        assert_eq!(verified.first().unwrap().address, 0);
        assert_eq!(verified[1].address, 4);
        assert_eq!(verified.last().unwrap().address, 248);

        // GET_STATUS, 3x CHAIN_INACTIVE, 63x SET_ADDRESS, GET_STATUS.
        assert_eq!(sim.sent.len(), 1 + 3 + 63 + 1);
        assert_eq!(sim.sent[1], Command::ChainInactive);
        assert_eq!(
            sim.sent[4],
            Command::SetAddress {
                chip: ChipAddress::One(0)
            }
        );
        // Every addressing command waits until it has left the host.
        assert_eq!(sim.waits.len(), 3 + 63);
        assert!(sim.waits.iter().all(|wait| *wait));
    }

    #[test]
    fn chip0_diagnostic_is_unicast() {
        let mut sim = SimChain::new(63);
        assign_addresses(&mut sim, 63, T, T).unwrap();
        let replies = query_chip0_address(&mut sim, T).unwrap();
        assert_eq!(replies.len(), 63);
        assert_eq!(
            sim.sent.last(),
            Some(&Command::GetStatus {
                address: ChipAddress::One(0),
                register: reg::CHIP_ADDRESS
            })
        );
        assert_eq!(ChipAddressReg::from_value(replies[0].value).address, 0);
    }

    #[test]
    fn rejects_empty_chain() {
        let mut sim = SimChain::new(0);
        let err = detect_chips(&mut sim, T).unwrap_err();
        assert_eq!(
            err.downcast_ref::<EnumerationError>(),
            Some(&EnumerationError::NoChips)
        );
    }

    #[test]
    fn rejects_too_many_chips() {
        let mut sim = SimChain::new(64);
        let err = detect_chips(&mut sim, T).unwrap_err();
        assert_eq!(
            err.downcast_ref::<EnumerationError>(),
            Some(&EnumerationError::TooManyChips(64))
        );
    }

    #[test]
    fn rejects_foreign_chip() {
        let mut sim = SimChain::new(10);
        sim.ids[3] = 0x1386;
        let err = detect_chips(&mut sim, T).unwrap_err();
        assert_eq!(
            err.downcast_ref::<EnumerationError>(),
            Some(&EnumerationError::UnexpectedChip {
                index: 3,
                id: 0x1386
            })
        );
    }

    #[test]
    fn verify_catches_missing_and_misaddressed_chips() {
        let mut sim = SimChain::new(63);
        assign_addresses(&mut sim, 63, T, T).unwrap();
        let err = verify_addresses(&mut sim, 62, T).unwrap_err();
        assert!(matches!(
            err.downcast_ref::<EnumerationError>(),
            Some(EnumerationError::CountChanged { .. })
        ));

        // Only 10 addresses handed out: chip 10 keeps no address.
        let mut sim = SimChain::new(12);
        assign_addresses(&mut sim, 10, T, T).unwrap();
        let err = verify_addresses(&mut sim, 12, T).unwrap_err();
        assert_eq!(
            err.downcast_ref::<EnumerationError>(),
            Some(&EnumerationError::WrongAddress {
                index: 10,
                found: 0,
                expected: 40
            })
        );
    }
}
