//! Rolling hashrate and efficiency averages (5 min, 1 h, 24 h) kept in the
//! daemon.
//!
//! Samples are folded into fixed one-minute buckets held in a bounded ring
//! of 1,440 buckets (24 h). Each bucket stores the sum of the hashrate
//! samples that fell in that minute and their count, so memory stays tiny
//! and constant no matter how long the miner runs. Samples that come with a
//! wall-power reading also add to a power sum and a powered-hashrate sum, so
//! each window's efficiency is the power-weighted ratio
//! sum(watts) / sum(TH/s), which a few low-hashrate samples cannot skew. The history lives in
//! the daemon, so it survives browser reloads and keeps filling even when
//! no browser is open.
//!
//! On boards that count their verified nonces, each sample is the hashrate
//! of that work over the last sampling interval (see [`NonceWorkMeter`]),
//! so the averages and efficiencies follow the work the chips actually did
//! rather than the pool share rate.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::api_client::types::BoardTelemetry;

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
    /// Sum of wall watts over samples that carried a power reading.
    sum_watts: f64,
    /// Sum of hashrate (H/s) over the same powered samples.
    sum_powered_hs: f64,
    powered: u32,
}

/// Bounded ring of one-minute hashrate buckets.
#[derive(Debug, Default)]
pub struct HashrateHistory {
    start: Option<Instant>,
    buckets: VecDeque<Bucket>,
    /// When the current run of consecutive powered samples began.
    powered_run_start: Option<Instant>,
    /// Time of the latest powered sample.
    last_powered: Option<Instant>,
    /// Latest time the autotuner was seen actively tuning. The since-boot best
    /// efficiency ignores everything up to this point, so its one-hour
    /// steady-state window starts fresh once tuning is over.
    last_tuning: Option<Instant>,
    /// True when the previous autotuner observation was still tuning.
    was_tuning: bool,
}

/// True when an autotuner stage string means tuning is still in progress.
/// Only "locked" and "disabled" (autotuning off) count as finished; any
/// other stage, including future ones, is treated as still tuning.
pub fn autotuner_stage_is_tuning(stage: &str) -> bool {
    !matches!(stage, "locked" | "disabled")
}

/// True when any board reports an autotuner that is actively tuning.
pub fn any_autotuner_tuning<'a>(stages: impl IntoIterator<Item = &'a str>) -> bool {
    stages.into_iter().any(autotuner_stage_is_tuning)
}

/// Rolling averages in H/s; None until at least one sample exists.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HashrateWindows {
    pub m5_hs: Option<f64>,
    pub h1_hs: Option<f64>,
    pub h24_hs: Option<f64>,
    /// Rolling power-weighted efficiency in J/TH; None until the window
    /// holds enough powered samples.
    pub m5_j_per_th: Option<f64>,
    pub h1_j_per_th: Option<f64>,
    pub h24_j_per_th: Option<f64>,
}

/// Powered samples a window needs before it reports an efficiency (one
/// minute of 10 s samples).
pub const MIN_POWERED_SAMPLES: u64 = 6;

/// Longest gap between powered samples that still counts as continuous.
/// The sampler records every 10 s, so this tolerates two missed samples.
pub const MAX_POWERED_GAP: Duration = Duration::from_secs(30);

/// Continuous powered sampling required before the since-boot best
/// efficiency may update; it is also the window the best is averaged over.
pub const BEST_EFFICIENCY_WINDOW: Duration = Duration::from_secs(60 * 60);

/// Hashrate below which a sample adds nothing to the efficiency averages
/// (boot ramp, paused or faulted rig), in H/s.
pub const MIN_POWERED_HS: f64 = 0.5e12;

impl HashrateHistory {
    pub fn new() -> Self {
        Self::default()
    }

    fn minute_of(&mut self, now: Instant) -> u64 {
        let start = *self.start.get_or_insert(now);
        (now.saturating_duration_since(start).as_secs()) / BUCKET.as_secs()
    }

    /// Records a hashrate sample (H/s) taken at now.
    pub fn record(&mut self, now: Instant, hashrate_hs: f64) {
        self.record_with_power(now, hashrate_hs, None);
    }

    /// Records a hashrate sample (H/s) with an optional wall-power reading (W).
    pub fn record_with_power(&mut self, now: Instant, hashrate_hs: f64, wall_watts: Option<f64>) {
        let minute = self.minute_of(now);
        let powered = wall_watts.filter(|w| {
            w.is_finite() && *w > 0.0 && hashrate_hs.is_finite() && hashrate_hs >= MIN_POWERED_HS
        });
        let (w, phs, n) = match powered {
            Some(w) => (w, hashrate_hs, 1),
            None => (0.0, 0.0, 0),
        };
        // Track the current continuous run of powered samples.
        if powered.is_some() {
            let broken = self
                .last_powered
                .is_none_or(|last| now.saturating_duration_since(last) > MAX_POWERED_GAP);
            if broken {
                self.powered_run_start = Some(now);
            }
            self.last_powered = Some(now);
        } else {
            self.powered_run_start = None;
            self.last_powered = None;
        }
        match self.buckets.back_mut() {
            Some(b) if b.minute == minute => {
                b.sum_hs += hashrate_hs;
                b.count += 1;
                b.sum_watts += w;
                b.sum_powered_hs += phs;
                b.powered += n;
            }
            _ => {
                self.buckets.push_back(Bucket {
                    minute,
                    sum_hs: hashrate_hs,
                    count: 1,
                    sum_watts: w,
                    sum_powered_hs: phs,
                    powered: n,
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
        self.window(now, minutes).0
    }

    /// Power-weighted efficiency (J/TH) over the last minutes minutes.
    fn efficiency(&self, now: Instant, minutes: u64) -> Option<f64> {
        self.window(now, minutes).1
    }

    /// Hashrate average and efficiency over buckets covering the last
    /// minutes minutes (including the current, partial minute).
    fn window(&self, now: Instant, minutes: u64) -> (Option<f64>, Option<f64>) {
        let Some(start) = self.start else {
            return (None, None);
        };
        let current = (now.saturating_duration_since(start).as_secs()) / BUCKET.as_secs();
        let oldest = current.saturating_sub(minutes.saturating_sub(1));
        let (mut sum, mut count) = (0.0f64, 0u64);
        let (mut watts, mut powered_hs, mut powered) = (0.0f64, 0.0f64, 0u64);
        for b in self.buckets.iter().rev() {
            if b.minute < oldest {
                break;
            }
            if b.minute <= current {
                sum += b.sum_hs;
                count += u64::from(b.count);
                watts += b.sum_watts;
                powered_hs += b.sum_powered_hs;
                powered += u64::from(b.powered);
            }
        }
        let avg = (count > 0).then(|| sum / count as f64);
        let eff = (powered >= MIN_POWERED_SAMPLES && powered_hs > 0.0)
            .then(|| watts / (powered_hs / 1e12))
            .filter(|e| e.is_finite() && *e > 0.0);
        (avg, eff)
    }

    /// Note whether the autotuner is actively tuning at now. While it is,
    /// the since-boot best efficiency window keeps restarting, so a fresh
    /// hour of steady-state hashing is required after tuning finishes.
    /// The first finished observation after tuning also counts as the end
    /// of tuning, so the hour starts when the autotuner locks.
    pub fn note_autotuner(&mut self, now: Instant, tuning: bool) {
        if tuning || self.was_tuning {
            self.last_tuning = Some(now);
        }
        self.was_tuning = tuning;
    }

    /// Power-weighted efficiency (J/TH) over the last hour, but only once
    /// powered samples have arrived continuously for at least an hour. Used
    /// to qualify the since-boot best efficiency.
    ///
    /// The continuous run only counts from the last time the autotuner was
    /// seen tuning, and nothing qualifies while that moment is less than an
    /// hour ago, so tuning sweeps can never set a since-boot best.
    pub fn sustained_efficiency_1h(&self, now: Instant) -> Option<f64> {
        let (mut start, last) = (self.powered_run_start?, self.last_powered?);
        if now.saturating_duration_since(last) > MAX_POWERED_GAP {
            return None;
        }
        if let Some(tuned) = self.last_tuning {
            start = start.max(tuned);
        }
        if last.saturating_duration_since(start) < BEST_EFFICIENCY_WINDOW {
            return None;
        }
        self.efficiency(now, BEST_EFFICIENCY_WINDOW.as_secs() / 60)
    }

    /// Rolling 5 min, 1 h and 24 h averages at now.
    pub fn windows(&self, now: Instant) -> HashrateWindows {
        HashrateWindows {
            m5_hs: self.average(now, 5),
            h1_hs: self.average(now, 60),
            h24_hs: self.average(now, 24 * 60),
            m5_j_per_th: self.efficiency(now, 5),
            h1_j_per_th: self.efficiency(now, 60),
            h24_j_per_th: self.efficiency(now, 24 * 60),
        }
    }

    #[cfg(test)]
    fn bucket_count(&self) -> usize {
        self.buckets.len()
    }
}

/// What [`NonceWorkMeter::sample`] found.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NonceRate {
    /// No board reports its verified work; use the scheduler's estimate.
    NotCounted,
    /// The first reading, which only sets the starting totals.
    Starting,
    /// Hashrate in H/s from the work verified since the previous reading.
    Rate(f64),
}

/// Each chain's verified-work total, keyed by (board index, chain).
type ChainTotals = Vec<((usize, u8), u64)>;

/// Turns each chain's running total of verified work into the rig's
/// hashrate over every sampling interval.
#[derive(Debug, Default)]
pub struct NonceWorkMeter {
    /// Time of the previous reading and each chain's total then, keyed by
    /// (board index, chain).
    last: Option<(Instant, ChainTotals)>,
}

impl NonceWorkMeter {
    /// Hashrate from the work the chains verified since the previous call.
    ///
    /// A total lower than before belongs to a restarted hash thread, which
    /// counts from zero again, so all of it is new work. A chain seen for
    /// the first time counts in full for the same reason. A stopped chain
    /// adds nothing because its total does not move.
    pub fn sample(&mut self, now: Instant, boards: &[BoardTelemetry]) -> NonceRate {
        let totals: ChainTotals = boards
            .iter()
            .enumerate()
            .flat_map(|(i, b)| {
                b.chip_telemetry
                    .iter()
                    .filter_map(move |c| c.valid_work.map(|w| ((i, c.chain), w)))
            })
            .collect();
        if totals.is_empty() {
            self.last = None;
            return NonceRate::NotCounted;
        }
        let Some((then, before)) = self.last.replace((now, totals.clone())) else {
            return NonceRate::Starting;
        };
        let secs = now.saturating_duration_since(then).as_secs_f64();
        if secs <= 0.0 {
            return NonceRate::Starting;
        }
        let work: u64 = totals
            .iter()
            .map(|(key, total)| match before.iter().find(|(k, _)| k == key) {
                Some((_, prev)) if total >= prev => total - prev,
                _ => *total,
            })
            .sum();
        // Each unit of difficulty-1 work stands for 2^32 hashes.
        NonceRate::Rate(work as f64 * 4_294_967_296.0 / secs)
    }
}

static HISTORY: Mutex<Option<HashrateHistory>> = Mutex::new(None);

/// Record a sample with an optional wall-power reading into the
/// process-wide history.
pub fn record_global_with_power(now: Instant, hashrate_hs: f64, wall_watts: Option<f64>) {
    let mut g = HISTORY.lock().unwrap_or_else(|e| e.into_inner());
    g.get_or_insert_with(HashrateHistory::new)
        .record_with_power(now, hashrate_hs, wall_watts);
}

/// Tell the process-wide history whether any autotuner is actively tuning.
pub fn note_global_autotuner(now: Instant, tuning: bool) {
    let mut g = HISTORY.lock().unwrap_or_else(|e| e.into_inner());
    g.get_or_insert_with(HashrateHistory::new)
        .note_autotuner(now, tuning);
}

/// Read the sustained one-hour efficiency used for the since-boot best efficiency.
pub fn global_sustained_efficiency_1h(now: Instant) -> Option<f64> {
    let g = HISTORY.lock().unwrap_or_else(|e| e.into_inner());
    g.as_ref().and_then(|h| h.sustained_efficiency_1h(now))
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
    fn efficiency_is_power_weighted_and_needs_enough_samples() {
        let t0 = Instant::now();
        let mut h = HashrateHistory::new();
        // Five powered samples: not enough for an efficiency yet.
        for i in 0..5 {
            h.record_with_power(t0 + Duration::from_secs(i * 10), 10e12, Some(700.0));
        }
        let now = t0 + Duration::from_secs(50);
        assert_eq!(h.windows(now).m5_j_per_th, None);
        assert!(h.windows(now).m5_hs.is_some());
        // Sixth sample at a different operating point: 6 samples, power
        // weighted: (5 * 700 + 760) / (5 * 10 + 10) = 71.0 J/TH.
        h.record_with_power(t0 + Duration::from_secs(55), 10e12, Some(760.0));
        let w = h.windows(t0 + Duration::from_secs(56));
        assert!((w.m5_j_per_th.unwrap() - 71.0).abs() < 1e-9);
        assert_eq!(w.m5_j_per_th, w.h24_j_per_th);
        // Boot-ramp samples (low hashrate) and missing power are ignored.
        h.record_with_power(t0 + Duration::from_secs(57), 0.1e12, Some(300.0));
        h.record_with_power(t0 + Duration::from_secs(58), 10e12, None);
        h.record_with_power(t0 + Duration::from_secs(59), 10e12, Some(f64::NAN));
        let w = h.windows(t0 + Duration::from_secs(59));
        assert!((w.m5_j_per_th.unwrap() - 71.0).abs() < 1e-9);
        // Long after, short windows forget it while 24 h still has it.
        let later = t0 + Duration::from_secs(2 * 3600);
        assert_eq!(h.windows(later).m5_j_per_th, None);
        assert!(h.windows(later).h24_j_per_th.is_some());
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

    /// Feed powered samples every 10 s from `from_s` to `to_s` inclusive.
    fn feed(h: &mut HashrateHistory, t0: Instant, from_s: u64, to_s: u64, watts: f64) {
        let mut s = from_s;
        while s <= to_s {
            h.record_with_power(t0 + Duration::from_secs(s), 10e12, Some(watts));
            s += 10;
        }
    }

    /// Note the autotuner stage at `at_s`, as the sampler does every 10 s.
    fn note(h: &mut HashrateHistory, t0: Instant, at_s: u64, stage: &str) {
        h.note_autotuner(
            t0 + Duration::from_secs(at_s),
            autotuner_stage_is_tuning(stage),
        );
    }

    #[test]
    fn only_locked_and_disabled_count_as_finished_tuning() {
        assert!(!autotuner_stage_is_tuning("locked"));
        assert!(!autotuner_stage_is_tuning("disabled"));
        assert!(autotuner_stage_is_tuning("stage1_chain_sweep"));
        assert!(autotuner_stage_is_tuning("stage2_chip_trim"));
        assert!(autotuner_stage_is_tuning("resuming"));
        assert!(any_autotuner_tuning(["locked", "stage2_chip_trim"]));
        assert!(!any_autotuner_tuning(["locked"]));
        assert!(!any_autotuner_tuning(std::iter::empty()));
    }

    #[test]
    fn best_efficiency_is_not_recorded_while_autotuning() {
        let t0 = Instant::now();
        let mut h = HashrateHistory::new();
        // Stage 1 then Stage 2 for 80 minutes of continuous hashing.
        let mut s = 0;
        while s <= 4800 {
            feed(&mut h, t0, s, s, 600.0);
            note(
                &mut h,
                t0,
                s,
                if s < 2400 {
                    "stage1_chain_sweep"
                } else {
                    "stage2_chip_trim"
                },
            );
            s += 10;
        }
        assert_eq!(
            h.sustained_efficiency_1h(t0 + Duration::from_secs(4800)),
            None
        );
    }

    #[test]
    fn best_efficiency_waits_an_hour_after_lock() {
        let t0 = Instant::now();
        let mut h = HashrateHistory::new();
        let mut s = 0;
        while s <= 1200 {
            feed(&mut h, t0, s, s, 600.0);
            note(&mut h, t0, s, "stage1_chain_sweep");
            s += 10;
        }
        // Locked from 1210 s; keep hashing.
        while s <= 4810 {
            s += 10;
            feed(&mut h, t0, s, s, 700.0);
            note(&mut h, t0, s, "locked");
            // 59 min 50 s after lock: not yet eligible.
            if s == 4800 {
                assert_eq!(h.sustained_efficiency_1h(t0 + Duration::from_secs(s)), None);
            }
        }
        // An hour after lock: 700 W / 10 TH/s, none of the tuning samples.
        let eff = h
            .sustained_efficiency_1h(t0 + Duration::from_secs(4810))
            .unwrap();
        assert!((eff - 70.0).abs() < 1e-9);
    }

    #[test]
    fn best_efficiency_records_normally_when_autotuning_is_disabled() {
        let t0 = Instant::now();
        let mut h = HashrateHistory::new();
        let mut s = 0;
        while s <= 3600 {
            feed(&mut h, t0, s, s, 700.0);
            note(&mut h, t0, s, "disabled");
            s += 10;
        }
        assert!(
            h.sustained_efficiency_1h(t0 + Duration::from_secs(3600))
                .is_some()
        );
    }

    #[test]
    fn new_autotune_restarts_the_best_efficiency_hour() {
        let t0 = Instant::now();
        let mut h = HashrateHistory::new();
        // Locked and steady for an hour: eligible.
        let mut s = 0;
        while s <= 3600 {
            feed(&mut h, t0, s, s, 700.0);
            note(&mut h, t0, s, "locked");
            s += 10;
        }
        assert!(
            h.sustained_efficiency_1h(t0 + Duration::from_secs(3600))
                .is_some()
        );

        // Force New Autotune: tuning for 5 minutes makes it ineligible.
        while s <= 3900 {
            s += 10;
            feed(&mut h, t0, s, s, 600.0);
            note(&mut h, t0, s, "stage1_chain_sweep");
        }
        assert_eq!(
            h.sustained_efficiency_1h(t0 + Duration::from_secs(3900)),
            None
        );

        // Locked again from 3910 s: still needs a fresh hour.
        while s <= 7500 {
            s += 10;
            feed(&mut h, t0, s, s, 700.0);
            note(&mut h, t0, s, "locked");
        }
        assert_eq!(
            h.sustained_efficiency_1h(t0 + Duration::from_secs(7500)),
            None
        );
        s += 10;
        feed(&mut h, t0, s, s, 700.0);
        note(&mut h, t0, s, "locked");
        assert!(
            h.sustained_efficiency_1h(t0 + Duration::from_secs(7510))
                .is_some()
        );
    }

    #[test]
    fn best_efficiency_window_needs_a_continuous_hour() {
        let t0 = Instant::now();
        let mut h = HashrateHistory::new();
        // 59 min 50 s of samples: not yet eligible.
        feed(&mut h, t0, 0, 3590, 700.0);
        assert_eq!(
            h.sustained_efficiency_1h(t0 + Duration::from_secs(3590)),
            None
        );
        // One more sample reaches a full hour: 700 W / 10 TH/s.
        feed(&mut h, t0, 3600, 3600, 700.0);
        let eff = h
            .sustained_efficiency_1h(t0 + Duration::from_secs(3600))
            .unwrap();
        assert!((eff - 70.0).abs() < 1e-9);
    }

    #[test]
    fn best_efficiency_averages_the_last_hour_only() {
        let t0 = Instant::now();
        let mut h = HashrateHistory::new();
        // A first hour at 800 W, then an hour at 700 W, both at 10 TH/s.
        feed(&mut h, t0, 0, 3590, 800.0);
        feed(&mut h, t0, 3600, 7200, 700.0);
        let eff = h
            .sustained_efficiency_1h(t0 + Duration::from_secs(7200))
            .unwrap();
        assert!((eff - 70.0).abs() < 1e-9);
    }

    #[test]
    fn best_efficiency_window_restarts_after_a_gap_or_unpowered_sample() {
        let t0 = Instant::now();
        let mut h = HashrateHistory::new();
        feed(&mut h, t0, 0, 3600, 700.0);
        assert!(
            h.sustained_efficiency_1h(t0 + Duration::from_secs(3600))
                .is_some()
        );

        // Miner stops hashing: the continuous run ends.
        h.record_with_power(t0 + Duration::from_secs(3610), 0.0, Some(50.0));
        assert_eq!(
            h.sustained_efficiency_1h(t0 + Duration::from_secs(3610)),
            None
        );

        // Restarts, but less than an hour has passed since the restart.
        feed(&mut h, t0, 3620, 7210, 700.0);
        assert_eq!(
            h.sustained_efficiency_1h(t0 + Duration::from_secs(7210)),
            None
        );
        feed(&mut h, t0, 7220, 7220, 700.0);
        assert!(
            h.sustained_efficiency_1h(t0 + Duration::from_secs(7220))
                .is_some()
        );

        // A gap in the samples longer than MAX_POWERED_GAP also restarts
        // the hour.
        assert_eq!(
            h.sustained_efficiency_1h(t0 + Duration::from_secs(7300)),
            None
        );
        feed(&mut h, t0, 7300, 10_890, 700.0);
        assert_eq!(
            h.sustained_efficiency_1h(t0 + Duration::from_secs(10_890)),
            None
        );
        feed(&mut h, t0, 10_900, 10_900, 700.0);
        assert!(
            h.sustained_efficiency_1h(t0 + Duration::from_secs(10_900))
                .is_some()
        );
    }

    use crate::api_client::types::ChainChipsTelemetry;

    /// One board with the given chains as (chain, running, verified work).
    fn board(chains: &[(u8, bool, Option<u64>)]) -> BoardTelemetry {
        BoardTelemetry {
            chip_telemetry: chains
                .iter()
                .map(|&(chain, running, valid_work)| ChainChipsTelemetry {
                    chain,
                    running,
                    valid_work,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    /// Hashes per unit of difficulty-1 work.
    const HASHES_PER_WORK: f64 = 4_294_967_296.0;

    #[test]
    fn first_reading_only_sets_the_starting_totals() {
        let t0 = Instant::now();
        let mut m = NonceWorkMeter::default();
        assert_eq!(
            m.sample(t0, &[board(&[(6, true, Some(5_000))])]),
            NonceRate::Starting
        );
        let rate = m.sample(
            t0 + Duration::from_secs(10),
            &[board(&[(6, true, Some(5_640))])],
        );
        assert_eq!(rate, NonceRate::Rate(64.0 * HASHES_PER_WORK));
    }

    /// Pseudo-random numbers in (0, 1) from a fixed seed (xorshift64), so
    /// the simulated nonces are the same on every run.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> f64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            ((self.0 >> 11) as f64 + 0.5) / (1u64 << 53) as f64
        }
    }

    #[test]
    fn steady_rig_reads_within_one_percent_over_fifteen_minutes() {
        // Three chains at a fixed true hashrate, finding nonces at random
        // (Poisson) at ticket difficulty 64, read every 10 s.
        let true_hs = [3.4e12, 2.7e12, 3.4e12];
        let difficulty = 64.0;
        let mut rng = Rng(0x5eed_1234_abcd_0042);
        let mut next = [0.0f64; 3];
        let mut totals = [0u64; 3];
        let t0 = Instant::now();
        let mut m = NonceWorkMeter::default();
        let mut h = HashrateHistory::new();
        for tick in 0..=90u64 {
            let t = (tick * 10) as f64;
            for c in 0..3 {
                let nonces_per_sec = true_hs[c] / (difficulty * HASHES_PER_WORK);
                while next[c] <= t {
                    if next[c] > 0.0 {
                        totals[c] += difficulty as u64;
                    }
                    next[c] += -rng.next().ln() / nonces_per_sec;
                }
            }
            let rig = board(&[
                (6, true, Some(totals[0])),
                (7, true, Some(totals[1])),
                (8, true, Some(totals[2])),
            ]);
            let now = t0 + Duration::from_secs(tick * 10);
            if let NonceRate::Rate(hs) = m.sample(now, &[rig]) {
                h.record(now, hs);
            }
        }
        let avg = h.average(t0 + Duration::from_secs(900), 15).unwrap();
        let truth: f64 = true_hs.iter().sum();
        assert!(
            (avg / truth - 1.0).abs() < 0.01,
            "15-minute average {avg:e} vs {truth:e}"
        );
    }

    #[test]
    fn ticket_difficulty_change_keeps_the_rate() {
        // The same hashrate (about 10 TH/s) found as 1,456 nonces of
        // difficulty 16 per 10 s at first, then as 364 of difficulty 64.
        let work_per_10s = 23_296u64;
        let true_hs = work_per_10s as f64 * HASHES_PER_WORK / 10.0;
        let t0 = Instant::now();
        let mut m = NonceWorkMeter::default();
        let mut total = 0u64;
        m.sample(t0, &[board(&[(6, true, Some(total))])]);
        for (tick, difficulty) in [(1u64, 16u64), (2, 16), (3, 64), (4, 64)] {
            total += (work_per_10s / difficulty) * difficulty;
            assert_eq!(work_per_10s % difficulty, 0);
            let rate = m.sample(
                t0 + Duration::from_secs(tick * 10),
                &[board(&[(6, true, Some(total))])],
            );
            let NonceRate::Rate(hs) = rate else {
                panic!("no rate at tick {tick}");
            };
            assert!((hs / true_hs - 1.0).abs() < 1e-9, "{hs:e} at tick {tick}");
        }
    }

    #[test]
    fn board_restart_counts_only_new_work() {
        let t0 = Instant::now();
        let mut m = NonceWorkMeter::default();
        m.sample(
            t0,
            &[board(&[
                (6, true, Some(1_000_000)),
                (7, true, Some(900_000)),
            ])],
        );
        // Chain 6's hash thread restarted and has 500 work since; chain 7 did 100.
        let rate = m.sample(
            t0 + Duration::from_secs(10),
            &[board(&[(6, true, Some(500)), (7, true, Some(900_100))])],
        );
        assert_eq!(rate, NonceRate::Rate(600.0 * HASHES_PER_WORK / 10.0));
    }

    #[test]
    fn switched_off_chain_adds_nothing() {
        let t0 = Instant::now();
        let mut m = NonceWorkMeter::default();
        m.sample(
            t0,
            &[board(&[
                (6, true, Some(1_000)),
                (7, true, Some(2_000)),
                (8, true, Some(3_000)),
            ])],
        );
        // Chain 7 is switched off (its total stays put) and chain 8 is gone
        // from the list; only chain 6's new work counts.
        let rate = m.sample(
            t0 + Duration::from_secs(10),
            &[board(&[(6, true, Some(1_100)), (7, false, Some(2_000))])],
        );
        assert_eq!(rate, NonceRate::Rate(100.0 * HASHES_PER_WORK / 10.0));
    }

    #[test]
    fn boards_without_nonce_counts_fall_back() {
        let t0 = Instant::now();
        let mut m = NonceWorkMeter::default();
        assert_eq!(m.sample(t0, &[]), NonceRate::NotCounted);
        assert_eq!(
            m.sample(t0, &[board(&[(6, true, None)])]),
            NonceRate::NotCounted
        );
        // Counts appearing later start fresh rather than from a stale reading.
        assert_eq!(
            m.sample(
                t0 + Duration::from_secs(10),
                &[board(&[(6, true, Some(10))])]
            ),
            NonceRate::Starting
        );
    }
}
