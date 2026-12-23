//! The power price used for the cost estimate under Est. Power.
//!
//! The price is a saved setting, not a record: it lives in its own small
//! JSON file beside the daemon config (normally
//! `/boot/mujina-power-price.json`), found the same way as the records
//! file, so it needs no new environment setting. Resetting records or
//! starting a new autotune never touches it. A missing, unreadable or
//! out-of-range file means the default price; it never stops the miner.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Default price in US dollars per kWh: the US residential average of
/// 18.10 cents/kWh for the 12 months ending October 2026 (preliminary),
/// from the EIA Electric Power Monthly, Table 5.3, released December 22,
/// 2026: https://www.eia.gov/electricity/monthly/epm_table_grapher.php?t=table_5_03
pub const DEFAULT_USD_PER_KWH: f64 = 0.18;

/// Highest price accepted, in US dollars per kWh.
pub const MAX_USD_PER_KWH: f64 = 10.0;

/// Most decimal places accepted.
const MAX_DECIMALS: i32 = 4;

/// File name of the saved price (placed beside the daemon config).
pub const PRICE_FILE_NAME: &str = "mujina-power-price.json";

/// Largest price file read, in bytes; the real one is about 25 bytes.
const MAX_FILE_BYTES: u64 = 4 * 1024;

/// What the file holds.
#[derive(Serialize, Deserialize)]
struct SavedPrice {
    usd_per_kwh: f64,
}

/// The price in use and whether it is the default (nothing saved).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PowerPrice {
    pub usd_per_kwh: f64,
    pub is_default: bool,
}

impl PowerPrice {
    const DEFAULT: Self = Self {
        usd_per_kwh: DEFAULT_USD_PER_KWH,
        is_default: true,
    };
}

/// Saved price file beside `config_path`.
pub fn price_path_for_config(config_path: &Path) -> PathBuf {
    match config_path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join(PRICE_FILE_NAME),
        _ => PathBuf::from(PRICE_FILE_NAME),
    }
}

/// Checks a price: finite, 0 to 10 $/kWh, at most 4 decimals.
pub fn validate(usd_per_kwh: f64) -> Result<f64, String> {
    if !usd_per_kwh.is_finite() || !(0.0..=MAX_USD_PER_KWH).contains(&usd_per_kwh) {
        return Err(format!(
            "The power price must be between 0 and {MAX_USD_PER_KWH} dollars per kWh"
        ));
    }
    let scaled = usd_per_kwh * 10f64.powi(MAX_DECIMALS);
    if (scaled - scaled.round()).abs() > 1e-6 {
        return Err(format!(
            "The power price can have at most {MAX_DECIMALS} decimal places"
        ));
    }
    Ok(usd_per_kwh)
}

/// The saved price, or the default when there is none or it can't be used.
pub fn load(path: &Path) -> PowerPrice {
    read_saved(path).map_or(PowerPrice::DEFAULT, |usd_per_kwh| PowerPrice {
        usd_per_kwh,
        is_default: false,
    })
}

fn read_saved(path: &Path) -> Option<f64> {
    use std::io::Read;
    let mut text = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_FILE_BYTES + 1)
        .read_to_string(&mut text)
        .ok()?;
    if text.len() as u64 > MAX_FILE_BYTES {
        return None;
    }
    let saved: SavedPrice = serde_json::from_str(&text).ok()?;
    validate(saved.usd_per_kwh).ok()
}

/// Saves a checked price, or removes the saved one (`None`) to go back to
/// the default. Nothing is written when the value is already saved.
pub fn save(path: &Path, usd_per_kwh: Option<f64>) -> std::io::Result<()> {
    match usd_per_kwh {
        None => match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        },
        Some(v) if read_saved(path) == Some(v) => Ok(()),
        Some(v) => {
            let text = serde_json::to_string(&SavedPrice { usd_per_kwh: v })
                .map_err(std::io::Error::other)?;
            super::records::write_atomic(path, &text)
        }
    }
}

/// Cost in US dollars of `kwh` at `usd_per_kwh`.
pub fn cost_usd(kwh: f64, usd_per_kwh: f64) -> f64 {
    kwh * usd_per_kwh
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mujina-price-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn cost_is_energy_times_price() {
        assert!((cost_usd(1.2, 0.12) - 0.144).abs() < 1e-12);
        assert_eq!(cost_usd(0.004, 0.0), 0.0);
        assert!((cost_usd(0.004, DEFAULT_USD_PER_KWH) - 0.00072).abs() < 1e-12);
    }

    #[test]
    fn only_finite_prices_from_0_to_10_with_4_decimals_pass() {
        for ok in [0.0, 0.18, 0.1234, 10.0, 3.0] {
            assert_eq!(validate(ok), Ok(ok), "{ok}");
        }
        for bad in [
            -0.01,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            10.0001,
            0.12345,
            11.0,
        ] {
            assert!(validate(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_new_miner_uses_the_default_and_a_saved_price_wins() {
        let dir = temp_dir("default");
        let path = dir.join(PRICE_FILE_NAME);
        assert_eq!(
            load(&path),
            PowerPrice {
                usd_per_kwh: 0.18,
                is_default: true
            }
        );

        save(&path, Some(0.1234)).unwrap();
        assert_eq!(
            load(&path),
            PowerPrice {
                usd_per_kwh: 0.1234,
                is_default: false
            }
        );

        // Saving exactly the default is still a saved price.
        save(&path, Some(0.18)).unwrap();
        assert_eq!(
            load(&path),
            PowerPrice {
                usd_per_kwh: 0.18,
                is_default: false
            }
        );

        // 0 is a valid saved price.
        save(&path, Some(0.0)).unwrap();
        assert_eq!(
            load(&path),
            PowerPrice {
                usd_per_kwh: 0.0,
                is_default: false
            }
        );

        // Clearing goes back to the default, and clearing twice is fine.
        save(&path, None).unwrap();
        assert!(!path.exists());
        assert_eq!(
            load(&path),
            PowerPrice {
                usd_per_kwh: 0.18,
                is_default: true
            }
        );
        save(&path, None).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unchanged_price_is_not_written_again() {
        let dir = temp_dir("unchanged");
        let path = dir.join(PRICE_FILE_NAME);
        save(&path, Some(0.25)).unwrap();
        // Make the file read-only: a second write would fail.
        let mut perms = std::fs::metadata(&dir).unwrap().permissions();
        let before = std::fs::metadata(&path).unwrap().modified().unwrap();
        perms.set_readonly(true);
        std::fs::set_permissions(&dir, perms.clone()).unwrap();
        let again = save(&path, Some(0.25));
        perms.set_readonly(false);
        std::fs::set_permissions(&dir, perms).unwrap();
        again.unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            before
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_bad_or_older_file_means_the_default() {
        let dir = temp_dir("bad");
        let path = dir.join(PRICE_FILE_NAME);
        for text in [
            "{not json",
            "{}",
            r#"{"usd_per_kwh":-1}"#,
            r#"{"usd_per_kwh":"0.2"}"#,
            r#"{"usd_per_kwh":99}"#,
        ] {
            std::fs::write(&path, text).unwrap();
            assert_eq!(load(&path), PowerPrice::DEFAULT, "{text}");
        }
        std::fs::write(&path, " ".repeat(5000)).unwrap();
        assert_eq!(load(&path), PowerPrice::DEFAULT);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
