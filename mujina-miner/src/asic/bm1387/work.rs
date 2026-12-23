// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2019 Braiins Systems s.r.o. (portions adapted from
//   bosminer-am1-s9 and the zynq-io-am1-s9 s9io documentation)
// Copyright (C) 2026 RealBusinessCat and Mujina contributors

//! BM1387 mining work as the s9io FPGA core exchanges it.
//!
//! The S9 host never talks to the chips about work directly. It writes
//! work into the s9io `work-tx` FIFO, the FPGA serializes it to the chain
//! at a fixed pace (the `WORK_TIME` register), and nonces the chips find
//! come back through the `work-rx` FIFO. This module holds the pure
//! encoding of both directions so it can be tested without hardware.
//!
//! # Midstates and AsicBoost
//!
//! A block header is 80 bytes, so SHA-256 hashes it in two 64-byte
//! chunks. The first chunk (version, previous block hash and the first 28
//! bytes of the merkle root) never changes while the chips roll the
//! nonce, so the host hashes it once and sends the resulting SHA-256
//! state, the *midstate*. The chips only process the second chunk:
//! merkle root tail, ntime, nbits and the nonce.
//!
//! With multi-midstate mode (AsicBoost, `MISC_CONTROL.mmen`) one work
//! carries 2 or 4 midstates that share the second chunk and differ only
//! in the version field (BIP320 version rolling). The chips try every
//! nonce against each midstate, so one work covers 4 * 2^32 hashes.
//!
//! # Work frame (work-tx FIFO, 32-bit words)
//!
//! | word   | content                                                   |
//! |--------|-----------------------------------------------------------|
//! | 0      | extended work ID (`work_id << log2(midstates)`)           |
//! | 1      | nbits, as the little-endian header field                  |
//! | 2      | ntime, as the little-endian header field                  |
//! | 3      | merkle root tail (header bytes 64..68, little endian)     |
//! | 4..12  | midstate 0 as SHA-256 state words `H7, H6, ..., H0`       |
//! | ...    | midstates 1-3 the same way when sending 2 or 4 midstates  |
//!
//! The s9io core swaps the bytes of the state words itself, so they are
//! written as plain numbers.
//!
//! # Nonce frame (work-rx FIFO, two 32-bit words)
//!
//! - word 1: the nonce, exactly as it goes into the header (little endian)
//! - word 2: `[CRC (8b), extended work ID (16b), solution index (8b)]`
//!
//! The low bits of the extended work ID say which midstate (and so which
//! rolled version) the nonce belongs to.

use bitcoin::hashes::{HashEngine, sha256};
use thiserror::Error;

/// Number of midstates per work frame, kept as log2 like the s9io `CTRL`
/// register's `MIDSTATE_CNT` field (0 = 1, 1 = 2, 2 = 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MidstateCount(u8);

/// Errors raised while building work frames.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum WorkError {
    #[error("{0} midstates per work is not supported (1, 2 or 4)")]
    MidstateCount(usize),

    #[error("work id {work_id} does not fit {midstates} midstates per work")]
    WorkId { work_id: u32, midstates: usize },

    #[error("work has {got} midstates, the chain is set up for {expected}")]
    MidstateMismatch { got: usize, expected: usize },
}

impl MidstateCount {
    pub const ONE: Self = Self(0);
    pub const FOUR: Self = Self(2);

    pub fn new(count: usize) -> Result<Self, WorkError> {
        match count {
            1 => Ok(Self(0)),
            2 => Ok(Self(1)),
            4 => Ok(Self(2)),
            n => Err(WorkError::MidstateCount(n)),
        }
    }

    pub fn count(self) -> usize {
        1 << self.0
    }

    /// Value of the s9io `CTRL.MIDSTATE_CNT` field.
    pub fn log2(self) -> u8 {
        self.0
    }

    /// Mask that extracts the midstate index from an extended work ID.
    pub fn mask(self) -> u32 {
        (1 << self.0) - 1
    }

    /// Number of distinct work IDs: the extended ID is 16 bits and its
    /// low bits carry the midstate index.
    pub fn work_id_count(self) -> usize {
        0x1_0000 >> self.0
    }

    /// Length of one work frame in FIFO words.
    pub fn words_per_work(self) -> usize {
        4 + 8 * self.count()
    }
}

/// Extended work ID: the s9io core widens the chips' 7-bit work ID to 16
/// bits by remembering what it sent last. Work IDs advance in steps of
/// the midstate count so the chip can report the midstate in the low bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtWorkId {
    pub work_id: u32,
    pub midstate_idx: u32,
}

impl ExtWorkId {
    pub fn to_hw(self, midstates: MidstateCount) -> Result<u32, WorkError> {
        if self.work_id as usize >= midstates.work_id_count()
            || self.midstate_idx > midstates.mask()
        {
            return Err(WorkError::WorkId {
                work_id: self.work_id,
                midstates: midstates.count(),
            });
        }
        Ok((self.work_id << midstates.log2()) | self.midstate_idx)
    }

    pub fn from_hw(midstates: MidstateCount, ext_id: u32) -> Self {
        let ext_id = ext_id & 0xffff;
        Self {
            work_id: ext_id >> midstates.log2(),
            midstate_idx: ext_id & midstates.mask(),
        }
    }
}

/// SHA-256 state after the first 64 header bytes, as words `H0..H7`.
pub type Midstate = [u32; 8];

/// Hash the first 64 bytes of a block header and return the SHA-256 state.
pub fn midstate(first_chunk: &[u8; 64]) -> Midstate {
    let mut engine = sha256::HashEngine::default();
    engine.input(first_chunk);
    let bytes = engine.midstate().to_byte_array();
    // bitcoin_hashes serializes each state word big-endian.
    std::array::from_fn(|i| {
        u32::from_be_bytes([
            bytes[4 * i],
            bytes[4 * i + 1],
            bytes[4 * i + 2],
            bytes[4 * i + 3],
        ])
    })
}

/// One work frame for the s9io `work-tx` FIFO.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkFrame {
    /// Work ID before widening (see [`ExtWorkId`]).
    pub work_id: u32,
    /// nbits header field.
    pub nbits: u32,
    /// ntime header field.
    pub ntime: u32,
    /// Last four bytes of the merkle root, read little endian.
    pub merkle_tail: u32,
    /// One midstate per rolled version.
    pub midstates: Vec<Midstate>,
}

impl WorkFrame {
    /// The frame `bosminer` sends 114 times (once per core) right after
    /// enabling `gate_block`: nbits all ones (bit 0 opens a core),
    /// all-zero midstates. Its nonces are meaningless and ignored.
    pub fn opencore(work_id: u32, midstates: MidstateCount) -> Self {
        Self {
            work_id,
            nbits: 0xffff_ffff,
            ntime: 0,
            merkle_tail: 0xffff_ffff,
            midstates: vec![[0; 8]; midstates.count()],
        }
    }

    /// Serialize into FIFO words, checking the frame fits the chain's
    /// midstate setting.
    pub fn to_fifo_words(&self, midstates: MidstateCount) -> Result<Vec<u32>, WorkError> {
        if self.midstates.len() != midstates.count() {
            return Err(WorkError::MidstateMismatch {
                got: self.midstates.len(),
                expected: midstates.count(),
            });
        }
        let ext = ExtWorkId {
            work_id: self.work_id,
            midstate_idx: 0,
        }
        .to_hw(midstates)?;
        let mut words = Vec::with_capacity(midstates.words_per_work());
        words.extend_from_slice(&[ext, self.nbits, self.ntime, self.merkle_tail]);
        for state in &self.midstates {
            // Reverse word order: H7 first.
            words.extend(state.iter().rev());
        }
        Ok(words)
    }
}

/// A nonce read from the `work-rx` FIFO.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkSolution {
    pub nonce: u32,
    pub work_id: u32,
    pub midstate_idx: u32,
    /// Index of the solution within the work (diagnostic only).
    pub solution_idx: u8,
}

impl WorkSolution {
    /// Parses the two FIFO words. The CRC byte has already been checked by
    /// the FPGA.
    pub fn from_fifo_words(midstates: MidstateCount, word1: u32, word2: u32) -> Self {
        let ext = ExtWorkId::from_hw(midstates, (word2 >> 8) & 0xffff);
        Self {
            nonce: word1,
            work_id: ext.work_id,
            midstate_idx: ext.midstate_idx,
            solution_idx: (word2 & 0xff) as u8,
        }
    }
}

/// Time one work keeps the chain busy, in seconds (Braiins' formula).
///
/// The chips split each nonce range by chip (6 bits) and core (7 bits),
/// so every core searches `2^(32 - 13) = 2^19` nonces per midstate:
/// `delay = midstates * 2^19 / f_pll`. A 0.9 factor sends work 11 % early
/// so the chips never starve.
pub fn work_delay_secs(midstates: MidstateCount, pll_hz: u32) -> f64 {
    0.9 * (midstates.count() as f64 * f64::from(1u32 << 19)) / f64::from(pll_hz.max(1))
}

/// Value for the s9io `WORK_TIME` register: the work delay in FPGA clock
/// ticks (24 bits). The FPGA emits one work frame per period.
pub fn work_time_ticks(midstates: MidstateCount, pll_hz: u32, fpga_clk_hz: u32) -> u32 {
    let ticks = work_delay_secs(midstates, pll_hz) * f64::from(fpga_clk_hz);
    (ticks as u32).min(0x00ff_ffff)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::consensus::serialize;
    use bitcoin::hashes::Hash;

    use crate::job_source::test_blocks::block_881423;

    fn mc(n: usize) -> MidstateCount {
        MidstateCount::new(n).unwrap()
    }

    #[test]
    fn midstate_counts() {
        assert_eq!(mc(1).log2(), 0);
        assert_eq!(mc(2).mask(), 1);
        assert_eq!(mc(4).log2(), 2);
        assert_eq!(mc(4).mask(), 3);
        assert_eq!(mc(4).words_per_work(), 36);
        assert_eq!(mc(1).words_per_work(), 12);
        assert_eq!(MidstateCount::new(3), Err(WorkError::MidstateCount(3)));
        // Braiins: 16-bit extended ID space shrinks with midstate bits.
        assert_eq!(mc(1).work_id_count(), 0x1_0000);
        assert_eq!(mc(2).work_id_count(), 0x8000);
        assert_eq!(mc(4).work_id_count(), 0x4000);
    }

    #[test]
    fn ext_work_id_matches_reference() {
        // Vectors from Braiins' io/ext_work_id.rs.
        let id = |w, m| ExtWorkId {
            work_id: w,
            midstate_idx: m,
        };
        assert_eq!(ExtWorkId::from_hw(mc(1), 0x8765), id(0x8765, 0));
        assert_eq!(ExtWorkId::from_hw(mc(2), 0x8765), id(0x43b2, 1));
        assert_eq!(ExtWorkId::from_hw(mc(4), 0x8765), id(0x21d9, 1));
        assert_eq!(id(0x8765, 0).to_hw(mc(1)), Ok(0x8765));
        assert_eq!(id(0x43b2, 1).to_hw(mc(2)), Ok(0x8765));
        assert_eq!(id(0x21d9, 1).to_hw(mc(4)), Ok(0x8765));
        assert!(id(0x8765, 2).to_hw(mc(2)).is_err());
        assert!(id(0x8765, 1).to_hw(mc(1)).is_err());
    }

    #[test]
    fn nonce_frame_matches_reference() {
        // Vector from Braiins' io.rs test_work_rx_response.
        let (w1, w2) = (0xdead_0666, 0x9812_3502);
        let expect = [(1, 0x1235, 0), (2, 0x091a, 1), (4, 0x048d, 1)];
        for (n, work_id, midstate_idx) in expect {
            let s = WorkSolution::from_fifo_words(mc(n), w1, w2);
            assert_eq!(s.nonce, 0xdead_0666);
            assert_eq!(
                (s.work_id, s.midstate_idx, s.solution_idx),
                (work_id, midstate_idx, 2)
            );
        }
        // s9io README: bytes 72 03 ea 83 00 03 98 arrive as these words.
        let s = WorkSolution::from_fifo_words(mc(1), 0x83ea_0372, 0x9800_0300);
        assert_eq!(
            (s.nonce, s.work_id, s.solution_idx),
            (0x83ea_0372, 0x0003, 0)
        );
    }

    #[test]
    fn work_frame_layout() {
        let a: Midstate = [0, 1, 2, 3, 4, 5, 6, 7];
        let b: Midstate = std::array::from_fn(|i| 0x10 + i as u32);
        let frame = WorkFrame {
            work_id: 5,
            nbits: 0x1702_8c61,
            ntime: 0x679a_c169,
            merkle_tail: 0xdead_beef,
            midstates: vec![a, b, a, b],
        };
        let words = frame.to_fifo_words(mc(4)).unwrap();
        assert_eq!(words.len(), 36);
        assert_eq!(
            &words[..4],
            &[5 << 2, 0x1702_8c61, 0x679a_c169, 0xdead_beef]
        );
        assert_eq!(&words[4..12], &[7, 6, 5, 4, 3, 2, 1, 0]);
        assert_eq!(words[12], 0x17);
        assert_eq!(words[19], 0x10);
        assert!(matches!(
            frame.to_fifo_words(mc(1)),
            Err(WorkError::MidstateMismatch {
                got: 4,
                expected: 1
            })
        ));
        let too_big = WorkFrame {
            work_id: 0x4000,
            ..frame
        };
        assert!(too_big.to_fifo_words(mc(4)).is_err());
    }

    #[test]
    fn opencore_frame() {
        let words = WorkFrame::opencore(1, mc(4)).to_fifo_words(mc(4)).unwrap();
        assert_eq!(&words[..4], &[4, 0xffff_ffff, 0, 0xffff_ffff]);
        assert!(words[4..].iter().all(|&w| w == 0));
    }

    #[test]
    fn midstate_finishes_to_block_hash() {
        // Finishing SHA-256 from our midstate over the last 16 header
        // bytes, then hashing again, must give block 881423's hash.
        let header = serialize(&*block_881423::HEADER);
        assert_eq!(header.len(), 80);
        let state = midstate(header[..64].try_into().unwrap());
        let mut bytes = [0u8; 32];
        for (i, w) in state.iter().enumerate() {
            bytes[4 * i..4 * i + 4].copy_from_slice(&w.to_be_bytes());
        }
        let mut engine =
            sha256::HashEngine::from_midstate(sha256::Midstate::from_byte_array(bytes), 64);
        engine.input(&header[64..]);
        let first = sha256::Hash::from_engine(engine);
        let double = sha256::Hash::hash(first.as_byte_array());
        assert_eq!(
            double.to_byte_array(),
            block_881423::BLOCK_HASH.to_byte_array()
        );
        // SHA-256 initial state is not what comes out.
        assert_ne!(state[0], 0x6a09_e667);
    }

    #[test]
    fn work_time() {
        // 4 midstates at 650 MHz (stock): 0.9 * 4 * 2^19 / 650e6 s.
        assert_eq!(work_time_ticks(mc(4), 650_000_000, 50_000_000), 145_187);
        // Default bring-up: 4 midstates at 250 MHz is about 7.5 ms.
        assert_eq!(work_time_ticks(mc(4), 250_000_000, 50_000_000), 377_487);
        assert_eq!(work_time_ticks(mc(1), 250_000_000, 50_000_000), 94_371);
        // Clamped to the 24-bit register.
        assert_eq!(work_time_ticks(mc(4), 1, 50_000_000), 0x00ff_ffff);
        let secs = work_delay_secs(mc(4), 250_000_000);
        assert!((secs - 0.007_549_747).abs() < 1e-9);
    }
}
