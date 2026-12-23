// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 RealBusinessCat and Mujina contributors

//! Minimal blocking Linux i2c-dev access for single-byte transactions.
//!
//! The S9 hashboard PICs only work reliably with one byte per I2C
//! transaction, so this exposes just that.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::path::Path;

use anyhow::{Context, Result};

/// `I2C_SLAVE` ioctl from `linux/i2c-dev.h`.
const I2C_SLAVE: u16 = 0x0703;

nix::ioctl_write_int_bad!(i2c_set_slave, I2C_SLAVE);

/// An open `/dev/i2c-N` bus.
pub struct I2cBus {
    file: File,
    address: Option<u8>,
}

impl I2cBus {
    pub fn open(path: &Path) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .with_context(|| format!("cannot open {}", path.display()))?;
        Ok(Self {
            file,
            address: None,
        })
    }

    fn select(&mut self, address: u8) -> std::io::Result<()> {
        if self.address != Some(address) {
            // SAFETY: the fd is a valid open i2c-dev file; the ioctl takes
            // the 7-bit address by value.
            unsafe { i2c_set_slave(self.file.as_raw_fd(), i32::from(address)) }
                .map_err(std::io::Error::from)?;
            self.address = Some(address);
        }
        Ok(())
    }

    /// Writes one byte in its own transaction.
    pub fn write_byte(&mut self, address: u8, byte: u8) -> std::io::Result<()> {
        self.select(address)?;
        self.file.write_all(&[byte])
    }

    /// Reads one byte in its own transaction.
    pub fn read_byte(&mut self, address: u8) -> std::io::Result<u8> {
        self.select(address)?;
        let mut b = [0u8; 1];
        self.file.read_exact(&mut b)?;
        Ok(b[0])
    }
}
