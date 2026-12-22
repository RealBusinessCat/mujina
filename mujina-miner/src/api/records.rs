//! Persistent "best ever" records for the status UI.
//!
//! Tracks three lifetime records:
//! - the lowest valid estimated efficiency (J/TH),
//! - the highest share difficulty found (session and all-time),
//! - the total number of valid Bitcoin blocks found.
//!
//! The all-time values are stored in one small JSON state file next to the
//! daemon config (normally `/boot/mujina-records.json`). If that location is
//! read-only or the write fails, the records simply stay in memory.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

/// File name of the records state file (placed beside the daemon config).
pub const RECORDS_FILE_NAME: &str = "mujina-records.json";

/// Minimum steady hashrate (TH/s) before an efficiency sample can set a record.
pub const MIN_STEADY_THS: f64 = 1.0;

/// Maximum allowed relative gap between the instantaneous hashrate and the
/// 5-minute rolling average for a sample to count as steady.
const MAX_STEADY_DEVIATION: f64 = 0.15;

/// Values persisted across reboots.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PersistedRecords {
    /// Lowest valid estimated efficiency seen so far (J/TH).
    #[serde(default)]
    pub best_efficiency_j_per_th: Option<f64>,
    /// Highest submitted share difficulty seen so far.
    #[serde(default)]
    pub best_share_difficulty: Option<f64>,
    /// Total valid Bitcoin blocks found.
    #[serde(default)]
    pub blocks_found: u64,
}

/// Snapshot of all records for the live feed.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RecordsSnapshot {
    pub best_efficiency_j_per_th: Option<f64>,
    pub best_share_difficulty_session: Option<f64>,
    pub best_share_difficulty_all_time: Option<f64>,
    pub blocks_found: u64,
}

/// In-memory records plus the optional persistence path.
#[derive(Debug, Default)]
pub struct Records {
    persisted: PersistedRecords,
    session_best_share: Option<f64>,
    path: Option<PathBuf>,
    loaded: bool,
}

impl Records {
    /// Point the records at a state file and load any saved values once.
    pub fn set_path(&mut self, path: PathBuf) {
        if self.loaded && self.path.as_ref() == Some(&path) {
            return;
        }
        self.path = Some(path);
        self.loaded = true;
        if let Some(saved) = self.path.as_deref().and_then(load) {
            // Merge rather than overwrite so values collected before the
            // path was known are not lost.
            let p = &mut self.persisted;
            if let Some(v) = saved.best_efficiency_j_per_th
                && v.is_finite()
                && v > 0.0
                && p.best_efficiency_j_per_th.is_none_or(|cur| v < cur)
            {
                p.best_efficiency_j_per_th = Some(v);
            }
            if let Some(v) = saved.best_share_difficulty
                && v.is_finite()
                && v > 0.0
                && p.best_share_difficulty.is_none_or(|cur| v > cur)
            {
                p.best_share_difficulty = Some(v);
            }
            p.blocks_found = p.blocks_found.max(saved.blocks_found);
        }
    }

    /// Consider an efficiency sample. Returns true if a new record was set.
    ///
    /// A sample only counts when the miner is hashing steadily: the 5-minute
    /// rolling hashrate must be available and at least [`MIN_STEADY_THS`], the
    /// instantaneous hashrate must be at least [`MIN_STEADY_THS`], and the two
    /// must agree within [`MAX_STEADY_DEVIATION`]. The recorded value is the
    /// wall power divided by the 5-minute rolling hashrate, so a momentary
    /// nonce burst or boot transient cannot set an unrealistically low record.
    pub fn observe_efficiency(
        &mut self,
        wall_watts: f64,
        current_ths: f64,
        rolling_5m_ths: Option<f64>,
    ) -> bool {
        let Some(candidate) = steady_efficiency(wall_watts, current_ths, rolling_5m_ths) else {
            return false;
        };
        if self
            .persisted
            .best_efficiency_j_per_th
            .is_some_and(|best| candidate >= best)
        {
            return false;
        }
        self.persisted.best_efficiency_j_per_th = Some(candidate);
        self.save();
        true
    }

    /// Record a submitted share's difficulty and whether it met the network
    /// target (a valid block).
    pub fn record_share(&mut self, difficulty: f64, is_block: bool) {
        let mut changed = false;
        if difficulty.is_finite() && difficulty > 0.0 {
            if self.session_best_share.is_none_or(|b| difficulty > b) {
                self.session_best_share = Some(difficulty);
            }
            if self
                .persisted
                .best_share_difficulty
                .is_none_or(|b| difficulty > b)
            {
                self.persisted.best_share_difficulty = Some(difficulty);
                changed = true;
            }
        }
        if is_block {
            self.persisted.blocks_found = self.persisted.blocks_found.saturating_add(1);
            changed = true;
        }
        if changed {
            self.save();
        }
    }

    /// Current snapshot of all records.
    pub fn snapshot(&self) -> RecordsSnapshot {
        RecordsSnapshot {
            best_efficiency_j_per_th: self.persisted.best_efficiency_j_per_th,
            best_share_difficulty_session: self.session_best_share,
            best_share_difficulty_all_time: self.persisted.best_share_difficulty,
            blocks_found: self.persisted.blocks_found,
        }
    }

    fn save(&self) {
        let Some(path) = self.path.as_deref() else {
            return;
        };
        if let Err(e) = save_atomic(path, &self.persisted) {
            tracing::debug!(path = %path.display(), error = %e, "records not persisted (kept in memory)");
        }
    }
}

/// Steady efficiency (J/TH) for a sample, or `None` if the sample is not a
/// trustworthy steady-state measurement.
pub fn steady_efficiency(
    wall_watts: f64,
    current_ths: f64,
    rolling_5m_ths: Option<f64>,
) -> Option<f64> {
    let m5 = rolling_5m_ths?;
    if !wall_watts.is_finite() || wall_watts <= 0.0 {
        return None;
    }
    if !m5.is_finite()
        || m5 < MIN_STEADY_THS
        || !current_ths.is_finite()
        || current_ths < MIN_STEADY_THS
    {
        return None;
    }
    if (current_ths - m5).abs() > MAX_STEADY_DEVIATION * m5 {
        return None;
    }
    let eff = wall_watts / m5;
    (eff.is_finite() && eff > 0.0).then(|| (eff * 10.0).round() / 10.0)
}

/// State file path beside the daemon config file.
pub fn records_path_for_config(config_path: &Path) -> PathBuf {
    match config_path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join(RECORDS_FILE_NAME),
        _ => PathBuf::from(RECORDS_FILE_NAME),
    }
}

fn load(path: &Path) -> Option<PersistedRecords> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn save_atomic(path: &Path, records: &PersistedRecords) -> std::io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    let text = serde_json::to_string(records).map_err(std::io::Error::other)?;
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

static RECORDS: Mutex<Records> = Mutex::new(Records {
    persisted: PersistedRecords {
        best_efficiency_j_per_th: None,
        best_share_difficulty: None,
        blocks_found: 0,
    },
    session_best_share: None,
    path: None,
    loaded: false,
});

fn with_records<R>(f: impl FnOnce(&mut Records) -> R) -> R {
    let mut g = RECORDS.lock().unwrap_or_else(|e| e.into_inner());
    f(&mut g)
}

/// Use the state file beside `config_path` (loads saved records on first call).
pub fn configure_from_config(config_path: &Path) {
    let path = records_path_for_config(config_path);
    with_records(|r| r.set_path(path));
}

/// Feed an efficiency sample into the process-wide records.
pub fn observe_efficiency_global(wall_watts: f64, current_ths: f64, rolling_5m_ths: Option<f64>) {
    with_records(|r| {
        r.observe_efficiency(wall_watts, current_ths, rolling_5m_ths);
    });
}

/// Feed a submitted share into the process-wide records.
pub fn record_share_global(difficulty: f64, is_block: bool) {
    with_records(|r| r.record_share(difficulty, is_block));
}

/// Read the process-wide records.
pub fn global_snapshot() -> RecordsSnapshot {
    with_records(|r| r.snapshot())
}

/// Sample current telemetry (with board snapshots), consider its
/// efficiency for the best-ever record, and return the wall watts it used
/// (None when nothing is drawing power). Called periodically by the API
/// server so records keep updating even when no browser is open.
pub fn observe_current(
    rx: &tokio::sync::watch::Receiver<crate::api_client::types::MinerTelemetry>,
    registry: &Mutex<super::registry::BoardRegistry>,
) -> Option<f64> {
    let mut telemetry = rx.borrow().clone();
    telemetry.boards = registry.lock().unwrap_or_else(|e| e.into_inner()).boards();
    let fans: Vec<_> = telemetry
        .boards
        .iter()
        .flat_map(|b| b.fans.iter().cloned())
        .collect();
    let (power, _) = super::feed::estimate_power(&telemetry, &fans);
    let m5 = super::hashrate_history::global_windows(std::time::Instant::now())
        .m5_hs
        .map(|v| v / 1e12);
    observe_efficiency_global(power.wall_watts, telemetry.hashrate as f64 / 1e12, m5);
    (power.wall_watts.is_finite() && power.wall_watts > 0.0).then_some(power.wall_watts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_low_hashrate_zero_power_and_burst_transients() {
        assert_eq!(steady_efficiency(0.0, 9.0, Some(9.0)), None);
        assert_eq!(steady_efficiency(690.0, 0.2, Some(0.3)), None);
        assert_eq!(steady_efficiency(690.0, 9.0, None), None);
        assert_eq!(steady_efficiency(690.0, 9.0, Some(0.5)), None);
        // Momentary nonce burst: instant hashrate far above the 5m average.
        assert_eq!(steady_efficiency(690.0, 20.0, Some(9.0)), None);
        // Hashrate collapse: instant far below the 5m average.
        assert_eq!(steady_efficiency(690.0, 3.0, Some(9.0)), None);
        assert_eq!(steady_efficiency(f64::NAN, 9.0, Some(9.0)), None);
        assert_eq!(steady_efficiency(694.0, 9.1, Some(9.0)), Some(77.1));
    }

    #[test]
    fn efficiency_record_only_updates_on_lower_valid_value() {
        let mut r = Records::default();
        assert!(!r.observe_efficiency(690.0, 0.1, Some(0.1)));
        assert_eq!(r.snapshot().best_efficiency_j_per_th, None);
        assert!(r.observe_efficiency(760.0, 9.0, Some(9.0)));
        assert_eq!(r.snapshot().best_efficiency_j_per_th, Some(84.4));
        // Worse (higher) value does not replace the record.
        assert!(!r.observe_efficiency(800.0, 9.0, Some(9.0)));
        assert_eq!(r.snapshot().best_efficiency_j_per_th, Some(84.4));
        // Transient burst does not replace the record.
        assert!(!r.observe_efficiency(700.0, 30.0, Some(9.0)));
        assert_eq!(r.snapshot().best_efficiency_j_per_th, Some(84.4));
        // New lower valid value wins.
        assert!(r.observe_efficiency(680.0, 9.0, Some(9.0)));
        assert_eq!(r.snapshot().best_efficiency_j_per_th, Some(75.6));
    }

    #[test]
    fn share_records_track_session_all_time_and_blocks() {
        let mut r = Records::default();
        r.record_share(8192.0, false);
        r.record_share(1500.0, false);
        r.record_share(f64::NAN, false);
        let s = r.snapshot();
        assert_eq!(s.best_share_difficulty_session, Some(8192.0));
        assert_eq!(s.best_share_difficulty_all_time, Some(8192.0));
        assert_eq!(s.blocks_found, 0);
        r.record_share(3.0e12, true);
        let s = r.snapshot();
        assert_eq!(s.best_share_difficulty_session, Some(3.0e12));
        assert_eq!(s.blocks_found, 1);
    }

    #[test]
    fn persists_and_reloads_records_and_survives_read_only_location() {
        let dir = std::env::temp_dir().join(format!("mujina-records-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("mujina.env");
        let path = records_path_for_config(&cfg);
        assert_eq!(path, dir.join(RECORDS_FILE_NAME));
        let _ = std::fs::remove_file(&path);

        let mut r = Records::default();
        r.set_path(path.clone());
        r.observe_efficiency(680.0, 9.0, Some(9.0));
        r.record_share(5.0e6, false);
        r.record_share(10.0, true);

        let mut reloaded = Records::default();
        reloaded.set_path(path.clone());
        let s = reloaded.snapshot();
        assert_eq!(s.best_efficiency_j_per_th, Some(75.6));
        assert_eq!(s.best_share_difficulty_all_time, Some(5.0e6));
        assert_eq!(s.best_share_difficulty_session, None);
        assert_eq!(s.blocks_found, 1);

        // Unwritable location: no panic, values kept in memory.
        let mut ro = Records::default();
        ro.set_path(dir.join("missing-subdir").join(RECORDS_FILE_NAME));
        assert!(ro.observe_efficiency(600.0, 9.0, Some(9.0)));
        assert_eq!(ro.snapshot().best_efficiency_j_per_th, Some(66.7));

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }
}
