//! Live fan mode requests from the web UI / API to the board fan loop.
//!
//! The HTTP handlers record the requested mode here; the Antminer S9
//! monitor loop picks it up on its next tick and applies it. Requests are
//! runtime-only: a restart returns to the fan mode configured in the env
//! file.

use std::sync::Mutex;

/// Lowest manual duty accepted from the API, in percent.
///
/// Matches the lowest duty the firmware accepts for fixed fan speeds, so
/// the fans always keep enough airflow while hashboards are powered.
pub const MIN_MANUAL_PERCENT: u8 = 50;
/// Highest manual duty accepted from the API, in percent.
pub const MAX_MANUAL_PERCENT: u8 = 100;

/// Requested live fan mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FanModeRequest {
    /// Closed-loop thermal control.
    Auto,
    /// Fixed duty in percent (already validated).
    Manual(u8),
}

#[derive(Debug, Default)]
struct Pending {
    seq: u64,
    request: Option<FanModeRequest>,
}

static PENDING: Mutex<Pending> = Mutex::new(Pending {
    seq: 0,
    request: None,
});

/// Records a new fan mode request.
pub fn request(mode: FanModeRequest) {
    let mut p = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    p.seq = p.seq.wrapping_add(1);
    p.request = Some(mode);
}

/// Sequence number of the latest request (0 if none yet).
pub fn latest_seq() -> u64 {
    PENDING.lock().unwrap_or_else(|e| e.into_inner()).seq
}

/// Returns the latest request if it is newer than `seen_seq`, updating
/// `seen_seq`.
pub fn take_new(seen_seq: &mut u64) -> Option<FanModeRequest> {
    let p = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    if p.seq == *seen_seq {
        return None;
    }
    *seen_seq = p.seq;
    p.request
}

/// Clears any pending request (tests only).
#[cfg(test)]
pub fn reset_for_test() {
    let mut p = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    p.seq = 0;
    p.request = None;
}
