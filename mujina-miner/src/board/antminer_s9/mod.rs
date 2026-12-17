// SPDX-License-Identifier: GPL-3.0-or-later

//! Antminer S9 support (experimental).
//!
//! Low-level drivers for the S9 control board (Zynq-7010):
//!
//! - [`uio`]: discovery and mapping of the FPGA register windows,
//! - [`s9io`]: the per-connector s9io IP core (command and work FIFOs),
//! - [`fan`]: the fan controller,
//! - [`gpio`]: hashboard reset and plug-detect lines,
//! - [`i2c`], [`pic`], [`power`]: the hashboard PIC voltage controllers.

pub mod fan;
pub mod gpio;
pub mod i2c;
pub mod pic;
pub mod power;
pub mod s9io;
pub mod uio;
