// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2019 Braiins Systems s.r.o. (portions adapted from
//   bosminer-am1-s9 and the zynq-io-am1-s9 s9io documentation)
// Copyright (C) 2026 RealBusinessCat and Mujina contributors

//! BM1387 ASIC support (Antminer S9).
//!
//! The BM1387 is the 16 nm SHA-256 chip used on Antminer S9 hashboards
//! (63 chips per board). It predates the BM13xx framing that the
//! [`crate::asic::bm13xx`] driver speaks: its control commands carry no
//! `0x55 0xAA` preamble, chip addresses are assigned in steps of four,
//! and work is sent as host-computed midstates.
//!
//! On the S9 the chips are not reached over a tty. The Zynq FPGA's
//! `s9io` IP core serializes command words, appends the CRC5, and checks
//! the CRC5 of every response before handing it to software. This module
//! therefore models the frames both as the FPGA expects them (no CRC) and
//! as they appear on the wire (with CRC), so the encoding can be checked
//! against known-good captures.
//!
//! The command layout, register numbers and bit fields follow the
//! GPL-3.0-or-later Braiins open-source S9 driver (`bosminer-am1-s9`) and
//! the `zynq-io-am1-s9` IP core documentation.

pub mod protocol;
pub mod work;

pub use protocol::*;
