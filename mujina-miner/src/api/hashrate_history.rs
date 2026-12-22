//! Rolling hashrate averages (5 min, 1 h, 24 h) kept in the daemon.
//!
//! Samples are folded into fixed one-minute buckets held in a bounded ring
//! of 1,440 buckets (24 h). Each bucket stores the sum of the hashrate
//! samples that fell in that minute and their count, so memory stays tiny
//! and constant no matter how long the miner runs. The history lives in
//! the daemon, so it survives browser reloads and keeps filling even when
//! no browser is open.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Bucket width.
pub const BUCKET: Duration = Duration::from_secs(60);
/// Buckets kept (24 h of one-minute buckets).
pub const MAX_BUCKETS: usize = 24 * 60;

#[derive(Clone, Copy, Debug)]
struct Bucket {
    /// Minute index since the history started.
    minute: u64,
    sum_hs: f64,
    count: u32,
}

/// Bounded ring of one-minute hashrate buckets.
#[derive(Debug, Default)]
pub struct HashrateHistory {
    start: Option<Instant>,
    buckets: VecDeque<Bucket>,
}

/// Rolling averages in H/s; None until at least one sample exists.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HashrateWindows {
    pub m5_hs: Option<f64>,
    pub h1_hs: Option<f64>,
    pub h24_hs: Option<f64>,
}

impl HashrateHistory {
    pub fn new() -> Self {
        Self::default()
    }

    fn minute_of(&mut self, now: Instant) -> u64 {
        let start = *self.start.get_or_insert(now);
        (now.saturating_duration_since(start).as_secs()) / BUCKET.as_secs()
    }

    /// Record a hashrate sample (H/s) taken at now.
    pub fn record(&mut self, now: Instant, hashrate_hs: f64) {
        let minute = self.minute_of(now);
        match self.buckets.back_mut() {
            Some(b) if b.minute == minute => {
                b.sum_hs += hashrate_hs;
                b.count += 1;
            }
            _ => {
                self.buckets.push_back(Bucket {
                    minute,
                    sum_hs: hashrate_hs,
                    count: 1,
                });
                while self.buckets.len() > MAX_BUCKETS {
                    self.buckets.pop_front();
                }
            }
        }
    }

    /// Average of all samples in buckets covering the last minutes
    /// minutes (including the current, partial minute).
    fn average(&self, now: Instant, minutes: u64) -> Option<f64> {
        let start = self.start?;
        let current = (now.saturating_duration_since(start).as_secs()) / BUCKET.as_secs();
        let oldest = current.saturating_sub(minutes.saturating_sub(1));
        let (mut sum, mut count) = (0.0f64, 0u64);
        for b in self.buckets.iter().rev() {
            if b.minute < oldest {
                break;
            }
            if b.minute <= current {
                sum += b.sum_hs;
                count += u64::from(b.count);
            }
        }
        (count > 0).then(|| sum / count as f64)
    }

    /// Rolling 5 min, 1 h and 24 h averages at now.
    pub fn windows(&self, now: Instant) -> HashrateWindows {
        HashrateWindows {
            m5_hs: self.average(now, 5),
            h1_hs: self.average(now, 60),
            h24_hs: self.average(now, 24 * 60),
        }
    }

    #[cfg(test)]
    fn bucket_count(&self) -> usize {
        self.buckets.len()
    }
}

static HISTORY: Mutex<Option<HashrateHistory>> = Mutex::new(None);

/// Record a sample into the process-wide history.
pub fn record_global(now: Instant, hashrate_hs: f64) {
    let mut g = HISTORY.lock().unwrap_or_else(|e| e.into_inner());
    g.get_or_insert_with(HashrateHistory::new)
        .record(now, hashrate_hs);
}

/// Read the process-wide rolling averages.
pub fn global_windows(now: Instant) -> HashrateWindows {
    let g = HISTORY.lock().unwrap_or_else(|e| e.into_inner());
    g.as_ref().map(|h| h.windows(now)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_history_has_no_averages() {
        let h = HashrateHistory::new();
        assert_eq!(h.windows(Instant::now()), HashrateWindows::default());
    }

    #[test]
    fn averages_weight_samples_within_each_window() {
        let t0 = Instant::now();
        let mut h = HashrateHistory::new();
        // Minute 0: 10 TH/s, minute 10: 20 TH/s, minute 120: 30 TH/s.
        h.record(t0, 10e12);
        h.record(t0 + Duration::from_secs(10 * 60), 20e12);
        h.record(t0 + Duration::from_secs(120 * 60), 30e12);
        let now = t0 + Duration::from_secs(120 * 60 + 30);
        let w = h.windows(now);
        assert_eq!(w.m5_hs, Some(30e12));
        assert_eq!(w.h1_hs, Some(30e12));
        assert_eq!(w.h24_hs, Some(20e12));

        // Move to minute 124: the 20 TH/s sample (minute 10) is outside 1 h? no.
        let w = h.windows(t0 + Duration::from_secs(65 * 60));
        // current minute 65, 1 h window covers minutes 6..=65 -> only 20 TH/s
        assert_eq!(w.h1_hs, Some(20e12));
        assert_eq!(w.m5_hs, None);
    }

    #[test]
    fn samples_in_same_minute_share_a_bucket() {
        let t0 = Instant::now();
        let mut h = HashrateHistory::new();
        h.record(t0, 10e12);
        h.record(t0 + Duration::from_secs(30), 30e12);
        assert_eq!(h.bucket_count(), 1);
        assert_eq!(h.windows(t0 + Duration::from_secs(40)).m5_hs, Some(20e12));
    }

    #[test]
    fn ring_is_bounded_to_24h() {
        let t0 = Instant::now();
        let mut h = HashrateHistory::new();
        for m in 0..(MAX_BUCKETS as u64 + 100) {
            h.record(t0 + Duration::from_secs(m * 60), m as f64);
        }
        assert_eq!(h.bucket_count(), MAX_BUCKETS);
        let now = t0 + Duration::from_secs((MAX_BUCKETS as u64 + 99) * 60);
        // Oldest kept minute is 100; 24 h average is the mean of 100..=1539.
        let expected = (100.0 + 1539.0) / 2.0;
        let w = h.windows(now);
        assert!((w.h24_hs.unwrap() - expected).abs() < 1e-9);
    }

    #[test]
    fn old_samples_drop_out_of_short_windows() {
        let t0 = Instant::now();
        let mut h = HashrateHistory::new();
        h.record(t0, 5e12);
        let later = t0 + Duration::from_secs(25 * 3600);
        let w = h.windows(later);
        assert_eq!(w, HashrateWindows::default());
    }
}
