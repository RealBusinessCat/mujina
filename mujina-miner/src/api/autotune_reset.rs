// SPDX-License-Identifier: GPL-3.0-or-later

//! Fresh autotune requests from the web UI.
//!
//! The API bumps a sequence number; the S9 board notices the change on its
//! monitor tick, deletes the saved tuning profile and restarts the
//! autotuner from Stage 1.

use std::sync::atomic::{AtomicU64, Ordering};

static RESET_SEQ: AtomicU64 = AtomicU64::new(0);

/// Ask the board to clear the saved profile and retune from Stage 1.
pub fn request_reset() -> u64 {
    RESET_SEQ.fetch_add(1, Ordering::SeqCst) + 1
}

/// Sequence number of the latest reset request.
pub fn latest_seq() -> u64 {
    RESET_SEQ.load(Ordering::SeqCst)
}
