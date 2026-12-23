// SPDX-License-Identifier: GPL-3.0-or-later

//! Fresh autotune requests from the web UI.
//!
//! The API bumps a sequence number; the S9 board notices the change on its
//! monitor tick, deletes the saved tuning profile and restarts the
//! autotuner from Stage 1. The board also publishes whether it can act on
//! a request, so the API can refuse one that would be ignored.

use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

static RESET_SEQ: AtomicU64 = AtomicU64::new(0);

/// Whether a reset request would be acted on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ResetAvailability {
    /// No board with an autotuner is hashing (yet).
    NoBoard = 0,
    /// Autotuning is off (`MUJINA_S9_AUTOTUNE=off`).
    AutotuneOff = 1,
    /// The board will retune on its next tick.
    Ready = 2,
}

static AVAILABILITY: AtomicU8 = AtomicU8::new(ResetAvailability::NoBoard as u8);

/// Called by the board once it knows its autotune policy and chains.
pub fn set_availability(a: ResetAvailability) {
    AVAILABILITY.store(a as u8, Ordering::SeqCst);
}

/// Whether a reset request would be acted on now.
pub fn availability() -> ResetAvailability {
    match AVAILABILITY.load(Ordering::SeqCst) {
        2 => ResetAvailability::Ready,
        1 => ResetAvailability::AutotuneOff,
        _ => ResetAvailability::NoBoard,
    }
}

/// Ask the board to clear the saved profile and retune from Stage 1.
pub fn request_reset() -> u64 {
    RESET_SEQ.fetch_add(1, Ordering::SeqCst) + 1
}

/// Sequence number of the latest reset request.
pub fn latest_seq() -> u64 {
    RESET_SEQ.load(Ordering::SeqCst)
}
