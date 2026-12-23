// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 RealBusinessCat and Mujina contributors

//! Recent per-chip yield for the chip matrix's "lagging" color.
//!
//! Counters since program start hide a chip that stops late in a long run
//! and keep a chip that recovered after a restart marked for hours. This
//! keeps, per chain, a few snapshots of every chip's valid and expected
//! nonces from about the last [`WINDOW`] of hashing, and compares each
//! chip's share of its own expected nonces over that span with the same
//! share for its board. Expected nonces already allow for each chip's
//! clock, the ticket difficulty and time without work.
//!
//! Memory is fixed: at most [`MAX_SAMPLES`] snapshots per chain.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Span the recent share is measured over.
pub const WINDOW: Duration = Duration::from_secs(10 * 60);
/// A new snapshot is kept at most this often, however often the feed is read.
pub const SAMPLE_EVERY: Duration = Duration::from_secs(30);
/// Snapshots kept per chain: one window plus the one it starts from.
pub const MAX_SAMPLES: usize = (WINDOW.as_secs() / SAMPLE_EVERY.as_secs()) as usize + 1;
/// A chip is judged only once it should have returned this many nonces in
/// the window. A healthy chip then falls under half its board's share by
/// counting noise alone well under once in a thousand checks (half of 40 is
/// more than three Poisson sigmas below 40).
pub const MIN_RECENT_EXPECTED: u64 = 40;

/// One snapshot of a chain's chips: `(valid_nonces, expected_nonces)`.
#[derive(Debug, Clone)]
struct Sample {
    at: Instant,
    chips: Vec<(u64, u64)>,
}

/// Each chip's recent share of its expected nonces, and its board's.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RecentYield {
    /// `None` while a chip has expected fewer than [`MIN_RECENT_EXPECTED`].
    pub chips: Vec<Option<f64>>,
    /// The board's share over the same span (`None` with no expected work).
    pub board: Option<f64>,
}

impl RecentYield {
    /// Whether `chip` gives under half its board's recent share.
    pub fn lagging(&self, chip: usize) -> bool {
        match (self.chips.get(chip).copied().flatten(), self.board) {
            (Some(c), Some(b)) => c < b * 0.5,
            _ => false,
        }
    }
}

/// Recent snapshots for every chain.
#[derive(Debug, Default)]
pub struct RecentChips {
    chains: BTreeMap<u8, VecDeque<Sample>>,
}

impl RecentChips {
    /// Records `chips` (`(valid_nonces, expected_nonces)` per chip) for
    /// `chain` at `now` and returns the recent yield. `reset` starts fresh
    /// (the board is off or restarting); so do counters that went back or
    /// a different chip count.
    pub fn observe(
        &mut self,
        now: Instant,
        chain: u8,
        reset: bool,
        chips: &[(u64, u64)],
    ) -> RecentYield {
        let samples = self.chains.entry(chain).or_default();
        let went_back = samples.back().is_some_and(|last| {
            last.chips.len() != chips.len()
                || last
                    .chips
                    .iter()
                    .zip(chips)
                    .any(|(&(v0, e0), &(v1, e1))| v1 < v0 || e1 < e0)
        });
        if reset || went_back {
            samples.clear();
        }
        // Forget snapshots older than the window (keeping the newest).
        while samples.len() > 1
            && samples
                .front()
                .is_some_and(|s| now.saturating_duration_since(s.at) > WINDOW)
        {
            samples.pop_front();
        }
        if samples
            .back()
            .is_none_or(|last| now.saturating_duration_since(last.at) >= SAMPLE_EVERY)
        {
            samples.push_back(Sample {
                at: now,
                chips: chips.to_vec(),
            });
            while samples.len() > MAX_SAMPLES {
                samples.pop_front();
            }
        }
        let Some(first) = samples.front() else {
            return RecentYield::default();
        };
        let deltas: Vec<(u64, u64)> = first
            .chips
            .iter()
            .zip(chips)
            .map(|(&(v0, e0), &(v1, e1))| (v1.saturating_sub(v0), e1.saturating_sub(e0)))
            .collect();
        let (valid, expected) = deltas
            .iter()
            .fold((0u64, 0u64), |(a, b), &(v, e)| (a + v, b + e));
        RecentYield {
            chips: deltas
                .iter()
                .map(|&(v, e)| (e >= MIN_RECENT_EXPECTED).then(|| v as f64 / e as f64))
                .collect(),
            board: (expected > 0).then(|| valid as f64 / expected as f64),
        }
    }
}

static RECENT: Mutex<Option<RecentChips>> = Mutex::new(None);

/// [`RecentChips::observe`] on the process-wide snapshots.
pub fn global_observe(now: Instant, chain: u8, reset: bool, chips: &[(u64, u64)]) -> RecentYield {
    let mut g = RECENT.lock().unwrap_or_else(|e| e.into_inner());
    g.get_or_insert_with(RecentChips::default)
        .observe(now, chain, reset, chips)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 63 chips; every chip expects `per_min` nonces a minute and gives
    /// `share(chip)` of them, starting from `start` counters.
    struct Board {
        valid: Vec<f64>,
        expected: Vec<f64>,
    }

    impl Board {
        fn new() -> Self {
            Self {
                valid: vec![0.0; 63],
                expected: vec![0.0; 63],
            }
        }

        /// `minutes` of hashing, chip `i` expecting `per_min(i)` a minute
        /// and giving `share(i)` of it.
        fn hash(
            &mut self,
            minutes: f64,
            per_min: impl Fn(usize) -> f64,
            share: impl Fn(usize) -> f64,
        ) {
            for i in 0..63 {
                let e = per_min(i) * minutes;
                self.expected[i] += e;
                self.valid[i] += e * share(i);
            }
        }

        fn counters(&self) -> Vec<(u64, u64)> {
            self.valid
                .iter()
                .zip(&self.expected)
                .map(|(&v, &e)| (v as u64, e as u64))
                .collect()
        }
    }

    /// Runs `minutes` in 30 s steps, observing after each; returns the last.
    fn run(
        r: &mut RecentChips,
        b: &mut Board,
        t: &mut Instant,
        minutes: u32,
        per_min: impl Fn(usize) -> f64 + Copy,
        share: impl Fn(usize) -> f64 + Copy,
    ) -> RecentYield {
        let mut y = RecentYield::default();
        for _ in 0..minutes * 2 {
            b.hash(0.5, per_min, share);
            *t += SAMPLE_EVERY;
            y = r.observe(*t, 6, false, &b.counters());
        }
        y
    }

    const PER_MIN: fn(usize) -> f64 = |_| 50.0;

    #[test]
    fn a_chip_that_stops_after_a_long_good_run_turns_lagging_within_the_window() {
        let (mut r, mut b, mut t) = (RecentChips::default(), Board::new(), Instant::now());
        let y = run(&mut r, &mut b, &mut t, 10 * 60, PER_MIN, |_| 1.0);
        assert!(!y.lagging(48));
        // Chip 48 stops; its totals stay excellent for hours.
        let mut first_lagging = None;
        for minute in 1..=10 {
            let y = run(&mut r, &mut b, &mut t, 1, PER_MIN, |i| {
                if i == 48 { 0.0 } else { 1.0 }
            });
            if y.lagging(48) && first_lagging.is_none() {
                first_lagging = Some(minute);
            }
        }
        let m = first_lagging.expect("lagging within the window");
        assert!(m <= 6, "lagging after {m} minutes");
        assert!(b.valid[48] / b.expected[48] > 0.98, "totals still good");
    }

    #[test]
    fn a_chip_recovers_after_a_restart() {
        let (mut r, mut b, mut t) = (RecentChips::default(), Board::new(), Instant::now());
        // Chip 60 at 10 % for an hour: lagging.
        let y = run(&mut r, &mut b, &mut t, 60, PER_MIN, |i| {
            if i == 60 { 0.1 } else { 1.0 }
        });
        assert!(y.lagging(60));
        // The board restarts (counters carry on); then chip 60 is fine.
        t += Duration::from_secs(120);
        r.observe(t, 6, true, &b.counters());
        let y = run(&mut r, &mut b, &mut t, 2, PER_MIN, |_| 1.0);
        assert!(!y.lagging(60), "fresh after the restart: {y:?}");
        let y = run(&mut r, &mut b, &mut t, 10, PER_MIN, |_| 1.0);
        assert!(!y.lagging(60));
        assert!(
            b.valid[60] / b.expected[60] < 0.5,
            "its totals still look bad"
        );
    }

    #[test]
    fn counters_going_back_to_zero_start_fresh() {
        let (mut r, mut b, mut t) = (RecentChips::default(), Board::new(), Instant::now());
        let y = run(&mut r, &mut b, &mut t, 30, PER_MIN, |i| {
            if i == 5 { 0.1 } else { 1.0 }
        });
        assert!(y.lagging(5));
        let mut b = Board::new();
        let y = run(&mut r, &mut b, &mut t, 3, PER_MIN, |_| 1.0);
        assert!(!y.lagging(5));
    }

    #[test]
    fn a_chip_at_a_low_clock_is_not_lagging() {
        // Chip 3 at half the clock expects and returns half the nonces.
        let (mut r, mut b, mut t) = (RecentChips::default(), Board::new(), Instant::now());
        let y = run(
            &mut r,
            &mut b,
            &mut t,
            20,
            |i| if i == 3 { 25.0 } else { 50.0 },
            |_| 1.0,
        );
        assert!(!y.lagging(3));
        assert!((y.chips[3].unwrap() - 1.0).abs() < 0.05);
    }

    #[test]
    fn too_little_data_is_never_lagging() {
        // 30 s at 50 a minute: 25 expected, under the minimum.
        let (mut r, mut b, mut t) = (RecentChips::default(), Board::new(), Instant::now());
        r.observe(t, 6, false, &b.counters());
        let y = run(&mut r, &mut b, &mut t, 0, PER_MIN, |_| 1.0);
        assert!(!y.lagging(0));
        b.hash(0.5, PER_MIN, |i| if i == 9 { 0.0 } else { 1.0 });
        t += SAMPLE_EVERY;
        let y = r.observe(t, 6, false, &b.counters());
        assert_eq!(y.chips[9], None);
        assert!(!y.lagging(9));
        // A slow chip at a low difficulty-adjusted rate waits for its data.
        let y = run(
            &mut r,
            &mut b,
            &mut t,
            10,
            |i| if i == 9 { 2.0 } else { 50.0 },
            |i| if i == 9 { 0.0 } else { 1.0 },
        );
        assert_eq!(y.chips[9], None);
    }

    #[test]
    fn idle_time_does_not_make_a_chip_lagging() {
        let (mut r, mut b, mut t) = (RecentChips::default(), Board::new(), Instant::now());
        run(&mut r, &mut b, &mut t, 10, PER_MIN, |_| 1.0);
        // No work for 20 minutes: nothing is expected, so nothing counts.
        let y = run(&mut r, &mut b, &mut t, 20, |_| 0.0, |_| 1.0);
        assert!((0..63).all(|i| !y.lagging(i)));
        let y = run(&mut r, &mut b, &mut t, 3, PER_MIN, |_| 1.0);
        assert!((0..63).all(|i| !y.lagging(i)));
    }

    #[test]
    fn memory_stays_fixed() {
        let (mut r, mut b, mut t) = (RecentChips::default(), Board::new(), Instant::now());
        run(&mut r, &mut b, &mut t, 300, PER_MIN, |_| 1.0);
        // Many reads between snapshots add nothing.
        for _ in 0..100 {
            t += Duration::from_millis(100);
            r.observe(t, 6, false, &b.counters());
        }
        assert!(r.chains[&6].len() <= MAX_SAMPLES);
    }
}
