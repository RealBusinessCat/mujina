//! Records for the status UI.
//!
//! Two all-time records survive a restart:
//! - the highest share difficulty found (also tracked per session),
//! - the total number of valid Bitcoin blocks found.
//!
//! The best sustained efficiency (J/TH) is a since-boot value: it lives
//! only in memory and starts empty every time the program starts.
//!
//! The all-time values are stored in one small JSON state file next to the
//! daemon config (normally `/boot/mujina-records.json`). If that location is
//! read-only or the write fails, the records simply stay in memory. Older
//! files may still hold `best_efficiency_j_per_th`; it is ignored on load
//! and dropped at the next save.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

/// File name of the records state file (placed beside the daemon config).
pub const RECORDS_FILE_NAME: &str = "mujina-records.json";

/// Values persisted across reboots. Unknown fields (such as the old
/// `best_efficiency_j_per_th`) are ignored when loading.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PersistedRecords {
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
    /// Lowest sustained efficiency since the program started (J/TH).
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
    /// Lowest sustained efficiency since the program started; never saved.
    session_best_efficiency: Option<f64>,
    path: Option<PathBuf>,
    loaded: bool,
    /// True when the state file exists but could not be read or parsed.
    /// Saves are skipped then, so a damaged file is never replaced by a
    /// lower in-memory count.
    load_failed: bool,
}

impl Records {
    /// Point the records at a state file and load any saved values once.
    pub fn set_path(&mut self, path: PathBuf) {
        if self.loaded && self.path.as_ref() == Some(&path) {
            return;
        }
        let exists = path.exists();
        self.path = Some(path);
        self.loaded = true;
        let saved = self.path.as_deref().and_then(load);
        self.load_failed = exists && saved.is_none();
        if self.load_failed {
            tracing::warn!("Records file exists but could not be read; keeping it unchanged.");
        }
        if let Some(saved) = saved {
            // Merge rather than overwrite so values collected before the
            // path was known are not lost.
            let p = &mut self.persisted;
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

    /// Consider a sustained efficiency reading for the since-boot best.
    /// Returns true if a new best was set. Nothing is written to disk.
    ///
    /// `sustained_15m_j_per_th` is the power-weighted 15-minute efficiency,
    /// and is `None` until powered samples have arrived continuously for at
    /// least 15 minutes (see `hashrate_history::sustained_efficiency_15m`).
    /// Short warmup periods or share-variance spikes therefore cannot set a
    /// bogus best.
    pub fn observe_efficiency(&mut self, sustained_15m_j_per_th: Option<f64>) -> bool {
        let Some(candidate) = sustained_15m_j_per_th.filter(|e| e.is_finite() && *e > 0.0) else {
            return false;
        };
        let candidate = (candidate * 10.0).round() / 10.0;
        if self
            .session_best_efficiency
            .is_some_and(|best| candidate >= best)
        {
            return false;
        }
        self.session_best_efficiency = Some(candidate);
        true
    }

    /// Records a submitted share's difficulty and whether it met the network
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
            best_efficiency_j_per_th: self.session_best_efficiency,
            best_share_difficulty_session: self.session_best_share,
            best_share_difficulty_all_time: self.persisted.best_share_difficulty,
            blocks_found: self.persisted.blocks_found,
        }
    }

    fn save(&mut self) {
        let Some(path) = self.path.clone() else {
            return;
        };
        let path = path.as_path();
        if self.load_failed {
            if path.exists() {
                // Retry the read; merge if the file is readable again.
                let Some(saved) = load(path) else {
                    return;
                };
                self.persisted.blocks_found = self.persisted.blocks_found.max(saved.blocks_found);
            }
            self.load_failed = false;
        }
        // Never write a lower block count than the file already holds, for
        // example if another process or an earlier run saved a higher one.
        if let Some(saved) = load(path)
            && saved.blocks_found > self.persisted.blocks_found
        {
            self.persisted.blocks_found = saved.blocks_found;
        }
        if let Err(e) = save_atomic(path, &self.persisted) {
            tracing::debug!(path = %path.display(), error = %e, "records not persisted (kept in memory)");
        }
    }
}

/// State file path beside the daemon config file.
pub fn records_path_for_config(config_path: &Path) -> PathBuf {
    match config_path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join(RECORDS_FILE_NAME),
        _ => PathBuf::from(RECORDS_FILE_NAME),
    }
}

/// Largest records file accepted when loading, in bytes. The real file is a
/// few hundred bytes; anything bigger is corrupt or hostile.
const MAX_RECORDS_FILE_BYTES: u64 = 256 * 1024;

/// Counter for unique temporary file names.
static TMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn load(path: &Path) -> Option<PersistedRecords> {
    use std::io::Read;
    // Read at most one byte past the cap so an oversized file is rejected
    // without loading it all into memory.
    let file = std::fs::File::open(path).ok()?;
    let mut text = String::new();
    file.take(MAX_RECORDS_FILE_BYTES + 1)
        .read_to_string(&mut text)
        .ok()?;
    if text.len() as u64 > MAX_RECORDS_FILE_BYTES {
        return None;
    }
    serde_json::from_str(&text).ok()
}

/// Writes the records through a fresh temporary file in the same directory,
/// fsync it, then rename it over the old file, so a crash never leaves a
/// half-written records file. The temporary file is removed on any failure.
fn save_atomic(path: &Path, records: &PersistedRecords) -> std::io::Result<()> {
    let text = serde_json::to_string(records).map_err(std::io::Error::other)?;
    write_atomic(path, &text)
}

/// Writes `text` to `path` the same crash-safe way (temporary file in the
/// same directory, fsync, rename). Shared with the saved power price.
pub(crate) fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::sync::atomic::Ordering;

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(RECORDS_FILE_NAME);
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));

    let write_result = (|| -> std::io::Result<()> {
        // create_new refuses to follow or overwrite an existing file, so a
        // planted symlink or leftover temp file cannot be written through.
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()
    })();

    let result = write_result.and_then(|()| std::fs::rename(&tmp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

static RECORDS: Mutex<Records> = Mutex::new(Records {
    persisted: PersistedRecords {
        best_share_difficulty: None,
        blocks_found: 0,
    },
    session_best_share: None,
    session_best_efficiency: None,
    path: None,
    loaded: false,
    load_failed: false,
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
pub fn observe_efficiency_global(sustained_15m_j_per_th: Option<f64>) {
    with_records(|r| {
        r.observe_efficiency(sustained_15m_j_per_th);
    });
}

/// Feed a submitted share into the process-wide records.
pub fn record_share_global(difficulty: f64, is_block: bool) {
    with_records(|r| r.record_share(difficulty, is_block));
}

/// Consider the sustained 15-minute efficiency at `now` for the
/// since-boot best.
///
/// `autotuner_stages` are the stage strings reported by the boards. If any
/// autotuner is still tuning, the efficiency window restarts, so the best
/// efficiency is only recorded after tuning has finished (locked or
/// disabled) and 15 minutes of steady-state hashing have followed.
pub fn observe_sustained_efficiency<'a>(
    now: std::time::Instant,
    autotuner_stages: impl IntoIterator<Item = &'a str>,
) {
    let tuning = super::hashrate_history::any_autotuner_tuning(autotuner_stages);
    super::hashrate_history::note_global_autotuner(now, tuning);
    observe_efficiency_global(super::hashrate_history::global_sustained_efficiency_15m(
        now,
    ));
}

/// Autotuner stage strings reported by the boards in `telemetry`.
pub fn autotuner_stages(
    telemetry: &crate::api_client::types::MinerTelemetry,
) -> impl Iterator<Item = &str> {
    telemetry
        .boards
        .iter()
        .filter_map(|b| b.autotuner.as_ref())
        .map(|a| a.stage.as_str())
}

/// Reads the process-wide records.
pub fn global_snapshot() -> RecordsSnapshot {
    with_records(|r| r.snapshot())
}

/// Sample current telemetry (with board snapshots) and return the wall
/// watts it used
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
    (power.wall_watts.is_finite() && power.wall_watts > 0.0).then_some(power.wall_watts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn efficiency_record_needs_a_sustained_reading_and_only_updates_lower() {
        let mut r = Records::default();
        // No sustained 15-minute window yet.
        assert!(!r.observe_efficiency(None));
        assert!(!r.observe_efficiency(Some(f64::NAN)));
        assert!(!r.observe_efficiency(Some(0.0)));
        assert_eq!(r.snapshot().best_efficiency_j_per_th, None);

        assert!(r.observe_efficiency(Some(84.44)));
        assert_eq!(r.snapshot().best_efficiency_j_per_th, Some(84.4));
        // Worse (higher) value does not replace the record.
        assert!(!r.observe_efficiency(Some(88.9)));
        assert_eq!(r.snapshot().best_efficiency_j_per_th, Some(84.4));
        // New lower sustained value wins.
        assert!(r.observe_efficiency(Some(75.55)));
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
        r.observe_efficiency(Some(75.55));
        r.record_share(5.0e6, false);
        r.record_share(10.0, true);

        assert_eq!(r.snapshot().best_efficiency_j_per_th, Some(75.6));

        // A restart: best share and blocks come back, the efficiency
        // best starts empty.
        let mut reloaded = Records::default();
        reloaded.set_path(path.clone());
        let s = reloaded.snapshot();
        assert_eq!(s.best_efficiency_j_per_th, None);
        assert_eq!(s.best_share_difficulty_all_time, Some(5.0e6));
        assert_eq!(s.best_share_difficulty_session, None);
        assert_eq!(s.blocks_found, 1);

        // Unwritable location: no panic, values kept in memory.
        let mut ro = Records::default();
        ro.set_path(dir.join("missing-subdir").join(RECORDS_FILE_NAME));
        assert!(ro.observe_efficiency(Some(66.7)));
        assert_eq!(ro.snapshot().best_efficiency_j_per_th, Some(66.7));

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn blocks_found_is_monotonic_across_restarts_and_never_overwrites_unreadable_file() {
        let dir = std::env::temp_dir().join(format!("mujina-blocks-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(RECORDS_FILE_NAME);
        let _ = std::fs::remove_file(&path);

        // First run finds two blocks.
        let mut run1 = Records::default();
        run1.set_path(path.clone());
        run1.record_share(1.0e12, true);
        run1.record_share(1.0e12, true);
        assert_eq!(run1.snapshot().blocks_found, 2);

        // Restart (or pool change): the saved count is restored and keeps growing.
        let mut run2 = Records::default();
        run2.set_path(path.clone());
        assert_eq!(run2.snapshot().blocks_found, 2);
        run2.record_share(1.0, false);
        run2.observe_efficiency(Some(70.0));
        assert_eq!(run2.snapshot().blocks_found, 2);
        run2.record_share(1.0e12, true);

        let mut run3 = Records::default();
        run3.set_path(path.clone());
        assert_eq!(run3.snapshot().blocks_found, 3);

        // A stale in-memory instance cannot lower the saved count.
        let mut stale = Records::default();
        stale.persisted.blocks_found = 1;
        stale.path = Some(path.clone());
        stale.loaded = true;
        stale.observe_efficiency(Some(60.0));
        let mut check = Records::default();
        check.set_path(path.clone());
        assert_eq!(check.snapshot().blocks_found, 3);

        // An unreadable file is left alone instead of being replaced.
        std::fs::write(&path, "{not json").unwrap();
        let mut broken = Records::default();
        broken.set_path(path.clone());
        broken.record_share(1.0e12, true);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{not json");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A records file from before the change, still holding a best
    /// efficiency, loads its best share and blocks without errors; the
    /// old efficiency is not shown and is dropped at the next save.
    #[test]
    fn an_old_records_file_with_a_best_efficiency_loads_without_it() {
        let dir = std::env::temp_dir().join(format!("mujina-old-records-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(RECORDS_FILE_NAME);
        std::fs::write(
            &path,
            r#"{"best_efficiency_j_per_th":65.3,"best_share_difficulty":123456.0,"blocks_found":2}"#,
        )
        .unwrap();

        let mut r = Records::default();
        r.set_path(path.clone());
        let s = r.snapshot();
        assert_eq!(s.best_efficiency_j_per_th, None);
        assert_eq!(s.best_share_difficulty_all_time, Some(123456.0));
        assert_eq!(s.blocks_found, 2);
        assert!(!r.load_failed);

        // A new best share saves; the old efficiency is gone from the file.
        r.record_share(200000.0, false);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("efficiency"), "{text}");
        assert!(text.contains("\"blocks_found\":2"), "{text}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The since-boot best efficiency is never written to the file.
    #[test]
    fn the_efficiency_best_is_never_saved() {
        let dir = std::env::temp_dir().join(format!("mujina-eff-nosave-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(RECORDS_FILE_NAME);
        let _ = std::fs::remove_file(&path);
        let mut r = Records::default();
        r.set_path(path.clone());
        assert!(r.observe_efficiency(Some(70.0)));
        assert!(!path.exists(), "an efficiency best alone writes nothing");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
