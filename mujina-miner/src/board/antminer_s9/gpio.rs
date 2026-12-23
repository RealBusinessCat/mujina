// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2019 Braiins Systems s.r.o. (portions adapted from
//   bosminer-am1-s9 and the zynq-io-am1-s9 s9io documentation)
// Copyright (C) 2026 RealBusinessCat and Mujina contributors

//! S9 control board GPIOs through the sysfs GPIO interface.
//!
//! Pin numbers follow Braiins' `bosminer-am1-s9`: hashboard reset lines
//! are GPIO 888 + (N - 1) and plug-detect inputs are GPIO 897 + (N - 1)
//! for connector JN. A reset line held low keeps the chain in reset; a
//! plug-detect input reads high when a hashboard is connected.

use std::fs;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};

/// First hashboard reset GPIO (connector J1).
pub const RESET_GPIO_BASE: u32 = 888;
/// First plug-detect GPIO (connector J1).
pub const PLUG_GPIO_BASE: u32 = 897;

const SYSFS_GPIO: &str = "/sys/class/gpio";

/// Reset GPIO for hashboard connector `chain` (1-8).
pub fn reset_gpio(chain: u8) -> Result<u32> {
    check_chain(chain)?;
    Ok(RESET_GPIO_BASE + u32::from(chain) - 1)
}

/// Plug-detect GPIO for hashboard connector `chain` (1-8).
pub fn plug_gpio(chain: u8) -> Result<u32> {
    check_chain(chain)?;
    Ok(PLUG_GPIO_BASE + u32::from(chain) - 1)
}

fn check_chain(chain: u8) -> Result<()> {
    if !(1..=8).contains(&chain) {
        bail!("hashboard connector {chain} out of range (1-8)");
    }
    Ok(())
}

/// A sysfs GPIO line.
pub struct Gpio {
    number: u32,
    dir: PathBuf,
}

impl Gpio {
    fn export(number: u32) -> Result<Self> {
        let dir = PathBuf::from(format!("{SYSFS_GPIO}/gpio{number}"));
        if !dir.exists() {
            fs::write(format!("{SYSFS_GPIO}/export"), number.to_string())
                .with_context(|| format!("cannot export GPIO {number}"))?;
            // udev may need a moment to create the attribute files.
            for _ in 0..50 {
                if dir.join("value").exists() {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
        Ok(Self { number, dir })
    }

    /// Opens a line as an input.
    pub fn input(number: u32) -> Result<Self> {
        let gpio = Self::export(number)?;
        gpio.write_attr("direction", "in")?;
        Ok(gpio)
    }

    /// Opens a line as an output, driving `high` immediately (glitch-free).
    pub fn output(number: u32, high: bool) -> Result<Self> {
        let gpio = Self::export(number)?;
        gpio.write_attr("direction", if high { "high" } else { "low" })?;
        Ok(gpio)
    }

    fn write_attr(&self, attr: &str, value: &str) -> Result<()> {
        fs::write(self.dir.join(attr), value)
            .with_context(|| format!("cannot write {value:?} to GPIO {} {attr}", self.number))
    }

    pub fn number(&self) -> u32 {
        self.number
    }

    pub fn get(&self) -> Result<bool> {
        let v = fs::read_to_string(self.dir.join("value"))
            .with_context(|| format!("cannot read GPIO {}", self.number))?;
        Ok(v.trim() != "0")
    }

    pub fn set(&self, high: bool) -> Result<()> {
        self.write_attr("value", if high { "1" } else { "0" })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_numbers_match_reference() {
        assert_eq!(reset_gpio(6).unwrap(), 893);
        assert_eq!(reset_gpio(7).unwrap(), 894);
        assert_eq!(reset_gpio(8).unwrap(), 895);
        assert_eq!(plug_gpio(1).unwrap(), 897);
        assert_eq!(plug_gpio(7).unwrap(), 903);
        assert_eq!(plug_gpio(8).unwrap(), 904);
        assert!(reset_gpio(0).is_err());
        assert!(plug_gpio(9).is_err());
    }
}
