//! Registry of environment variables that control the daemon, plus the
//! help text shown by `mujina-minerd --help`.
//!
//! Each variable is read in its own module; this registry is the single
//! place that documents them for users. Keep it in sync when adding or
//! changing a control variable.

use std::fmt::Write;

/// Render the grouped environment-variable reference for `--help`.
pub fn help_text() -> String {
    let mut out = String::from("Configuration is read from environment variables:\n");

    for group in GROUPS {
        write!(out, "\n{}:\n", group.title).unwrap();
        for var in group.vars {
            writeln!(out, "  {}", var.name).unwrap();
            out.push_str(&wrap(var.summary, INDENT, WIDTH));
            if let Some(default) = var.default {
                writeln!(out, "{INDENT}default: {default}").unwrap();
            }
            if let Some(example) = var.example {
                writeln!(out, "{INDENT}example: {example}").unwrap();
            }
        }
    }

    out
}

/// Hanging indent applied to every line under a variable name.
const INDENT: &str = "      ";

/// Maximum rendered line width before wrapping.
const WIDTH: usize = 79;

/// Wrap `text` into `indent`-prefixed lines no wider than `width`,
/// breaking on spaces. Words longer than the available width are kept
/// whole rather than split.
fn wrap(text: &str, indent: &str, width: usize) -> String {
    let avail = width.saturating_sub(indent.len());
    let mut out = String::new();
    let mut line = String::new();

    for word in text.split_whitespace() {
        if !line.is_empty() && line.len() + 1 + word.len() > avail {
            writeln!(out, "{indent}{line}").unwrap();
            line.clear();
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if !line.is_empty() {
        writeln!(out, "{indent}{line}").unwrap();
    }

    out
}

/// A titled group of related variables.
struct EnvGroup {
    title: &'static str,
    vars: &'static [EnvVar],
}

/// A single environment variable users can set to control the daemon.
struct EnvVar {
    /// Variable name, e.g. `MUJINA_POOL_URL`.
    name: &'static str,

    /// One-line explanation of what the variable does.
    summary: &'static str,

    /// Behavior when the variable is unset, when there is a meaningful
    /// fallback worth naming.
    default: Option<&'static str>,

    /// Example value, when one clarifies the expected format.
    example: Option<&'static str>,
}

const GROUPS: &[EnvGroup] = &[
    EnvGroup {
        title: "Pool (job source)",
        vars: &[
            EnvVar {
                name: "MUJINA_POOL_URL",
                summary: "Pool URL. stratum+tcp:// selects Stratum V1; \
                          stratum2+tcp:// or sv2:// selects Stratum V2, \
                          optionally followed by /<authority_pubkey>. When \
                          unset, the daemon stays idle (awaiting pool setup) \
                          with hashboards off until a pool is configured.",
                default: None,
                example: Some("stratum+tcp://pool.example.com:3333"),
            },
            EnvVar {
                name: "MUJINA_POOL_USER",
                summary: "Worker username sent to the pool. Required: without it \
                          the daemon waits for pool setup.",
                default: None,
                example: Some("myworker.1"),
            },
            EnvVar {
                name: "MUJINA_POOL_PASS",
                summary: "Worker password sent to the pool.",
                default: Some("x"),
                example: None,
            },
            EnvVar {
                name: "MUJINA_FALLBACK_POOL_URL",
                summary: "Optional fallback pool. Both pools stay connected; \
                          mining moves to the fallback after the primary has \
                          had no work for 30 s and returns once the primary \
                          has been stable for 2 min.",
                default: None,
                example: Some("stratum+tcp://backup.example.com:3333"),
            },
            EnvVar {
                name: "MUJINA_FALLBACK_POOL_USER",
                summary: "Worker for the fallback pool; defaults to MUJINA_POOL_USER.",
                default: None,
                example: None,
            },
            EnvVar {
                name: "MUJINA_FALLBACK_POOL_PASS",
                summary: "Worker password for the fallback pool.",
                default: Some("x"),
                example: None,
            },
            EnvVar {
                name: "MUJINA_POOL_AUTHORITY_PUBKEY",
                summary: "Stratum V2 pool authority public key (Base58Check). \
                          The encrypted connection fails unless the pool \
                          proves it holds this key. A key in the URL path wins.",
                default: None,
                example: None,
            },
            EnvVar {
                name: "MUJINA_FALLBACK_POOL_AUTHORITY_PUBKEY",
                summary: "Stratum V2 authority public key for the fallback pool.",
                default: None,
                example: None,
            },
            EnvVar {
                name: "MUJINA_ALLOW_UNAUTH_FALLBACK",
                summary: "Set to 1 to allow an unauthenticated fallback pool after \
                          the primary SV2 pool fails authority verification. \
                          The miner logs a warning when this is used.",
                default: Some("0"),
                example: None,
            },
            EnvVar {
                name: "MUJINA_POOL_FORCED_RATE",
                summary: "Override the share target so the source receives \
                          roughly this many shares per minute regardless of \
                          pool difficulty, for testing share submission at low \
                          hashrate. Requires MUJINA_POOL_URL.",
                default: Some("18 when set to an invalid value"),
                example: None,
            },
            EnvVar {
                name: "MUJINA_DUMMY_SOURCE",
                summary: "Set to 1 to mine fixed test jobs from a historical \
                          block when no pool is configured, to exercise the \
                          hashing pipeline. Nothing reaches any pool and the \
                          dashboard shows the test source. Ignored when a pool \
                          is configured.",
                default: Some("0 (no pool means idle)"),
                example: None,
            },
        ],
    },
    EnvGroup {
        title: "CPU miner",
        vars: &[
            EnvVar {
                name: "MUJINA_CPUMINER_THREADS",
                summary: "Number of CPU mining threads. Setting this enables the \
                          CPU mining backend, which needs no ASIC hardware.",
                default: Some("unset disables CPU mining"),
                example: Some("4"),
            },
            EnvVar {
                name: "MUJINA_CPUMINER_DUTY",
                summary: "CPU duty cycle percent (1-100). Each thread hashes this \
                          fraction of every second and sleeps the rest, capping \
                          sustained CPU load.",
                default: Some("50"),
                example: None,
            },
            EnvVar {
                name: "MUJINA_CPUMINER_START_NONCE",
                summary: "Initial nonce for each CPU mining task (decimal or 0x hex). \
                          Useful for replaying known blocks without sweeping from zero.",
                default: Some("0"),
                example: Some("0xd69f0000"),
            },
        ],
    },
    EnvGroup {
        title: "API server",
        vars: &[
            EnvVar {
                name: "MUJINA_API_LISTEN",
                summary: "Address the REST API and embedded web UI listen on. A bare \
                          host or IP gets the default port :7785 appended.",
                default: Some("127.0.0.1:7785"),
                example: Some("0.0.0.0:7785"),
            },
            EnvVar {
                name: "MUJINA_CONFIG_PATH",
                summary: "Path to the env file updated atomically by the web UI pool \
                          and autotune settings form (POST /api/v1/config).",
                default: Some("/boot/mujina.env"),
                example: Some("/etc/mujina-minerd.env"),
            },
        ],
    },
    EnvGroup {
        title: "Hardware",
        vars: &[EnvVar {
            name: "MUJINA_USB_DISABLE",
            summary: "Set to any value to skip USB board discovery, useful for \
                      CPU-only runs.",
            default: Some("unset enables USB discovery"),
            example: None,
        }],
    },
    EnvGroup {
        title: "Antminer S9 (experimental, Linux on the S9 control board)",
        vars: &[
            EnvVar {
                name: "MUJINA_S9_ENABLE",
                summary: "Set to 1 to drive the S9 hashboards through the s9io \
                          FPGA cores (UIO), the PIC voltage controllers and \
                          the fan controller. Plugged boards are found \
                          automatically and hash at conservative defaults.",
                default: Some("unset disables S9 support"),
                example: Some("1"),
            },
            EnvVar {
                name: "MUJINA_S9_CHAINS",
                summary: "Comma-separated hashboard connectors to use instead \
                          of auto-detection. Connectors without a board are \
                          skipped with a warning.",
                default: Some("auto-detect 6,7,8"),
                example: Some("7"),
            },
            EnvVar {
                name: "MUJINA_S9_CHAINS_OFF",
                summary: "Comma-separated hashboard connectors switched off \
                          (the web UI's hashboard switches save this). Read \
                          at start: an off board stays unpowered and gets no \
                          work, and its saved tuning is kept. Unset or empty \
                          means every board is on.",
                default: Some("unset (all boards on)"),
                example: Some("7"),
            },
            EnvVar {
                name: "MUJINA_S9_TARGET_TEMP_C",
                summary: "Closed-loop fan control target for the hottest chain \
                          temperature in °C (50-72). Fans never drop below 50% \
                          while boards are powered.",
                default: Some("70"),
                example: None,
            },
            EnvVar {
                name: "MUJINA_S9_FAN_SPEED",
                summary: "Fixed fan duty cycle in percent (50-100); turns \
                          closed-loop fan control off. The thermal cutoff \
                          stays on, and fans go to 100% on exit.",
                default: Some("unset (closed loop)"),
                example: None,
            },
            EnvVar {
                name: "MUJINA_S9_VOLTAGE_MV",
                summary: "Hashboard supply voltage in millivolts (7950-9200).",
                default: Some("8600"),
                example: None,
            },
            EnvVar {
                name: "MUJINA_S9_VOLTAGE",
                summary: "Hashboard supply voltage in volts (7.95-9.2); older \
                          spelling of MUJINA_S9_VOLTAGE_MV. Set only one.",
                default: Some("8.6"),
                example: None,
            },
            EnvVar {
                name: "MUJINA_S9_FREQ_MHZ",
                summary: "BM1387 chip frequency in MHz (100-650). Raise it \
                          only together with the voltage and with good \
                          cooling.",
                default: Some("250"),
                example: None,
            },
            EnvVar {
                name: "MUJINA_S9_CHAIN_VOLTAGES",
                summary: "Per-chain voltage overrides in volts (7.95-9.2) as \
                          comma-separated chain:volts pairs, overriding \
                          MUJINA_S9_VOLTAGE for listed connectors.",
                default: None,
                example: Some("6:8.15,7:8.30,8:8.15"),
            },
            EnvVar {
                name: "MUJINA_S9_CHAIN_FREQS",
                summary: "Per-chain chip frequency overrides in MHz (100-650) \
                          as comma-separated chain:mhz pairs, overriding \
                          MUJINA_S9_FREQ_MHZ for listed connectors.",
                default: None,
                example: Some("6:450,7:425,8:450"),
            },
            EnvVar {
                name: "MUJINA_S9_CHIP_FREQS",
                summary: "Per-chip PLL frequency overrides in MHz (100-650) \
                          as comma-separated chain:chip=mhz or \
                          chain:start-end=mhz pairs, applied via unicast \
                          writes after broadcast chain PLL setup.",
                default: None,
                example: Some("6:0=425,6:12=400,7:5-10=425"),
            },
            EnvVar {
                name: "MUJINA_S9_MIDSTATES",
                summary: "Midstates per work (1, 2 or 4). 4 enables AsicBoost \
                          and needs a pool that allows version rolling; use 1 \
                          otherwise.",
                default: Some("4"),
                example: None,
            },
            EnvVar {
                name: "MUJINA_S9_CHIP_DIFFICULTY",
                summary: "Difficulty at which the chips report nonces, a power \
                          of two (1-65536). Higher means fewer, coarser \
                          hashrate samples.",
                default: Some("64"),
                example: None,
            },
            EnvVar {
                name: "MUJINA_S9_PROBE_ONLY",
                summary: "Set to 1 to only enumerate the chips and hold them \
                          idle without hashing (hardware check). Needs no pool.",
                default: Some("0"),
                example: None,
            },
            EnvVar {
                name: "MUJINA_S9_PROBE_HOLD_SECS",
                summary: "Probe mode only: seconds to keep probed hashboards \
                          powered (with heartbeat) before turning their DC-DC \
                          converters off; the daemon keeps running until \
                          stopped (0-600).",
                default: Some("10"),
                example: None,
            },
            EnvVar {
                name: "MUJINA_S9_MIN_FANS",
                summary: "Fans that must report RPM before hashboards are \
                          powered and while they run (1-4). Losing fans stops \
                          every chain.",
                default: Some("2"),
                example: None,
            },
            EnvVar {
                name: "MUJINA_S9_ENUM_RETRIES",
                summary: "Extra enumeration attempts when fewer than 63 chips \
                          answer (0-6).",
                default: Some("3"),
                example: None,
            },
            EnvVar {
                name: "MUJINA_S9_I2C_BUS",
                summary: "I2C bus device of the hashboard PIC voltage \
                          controllers.",
                default: Some("/dev/i2c-0"),
                example: None,
            },
            EnvVar {
                name: "MUJINA_S9_ALLOW_PARTIAL_CHAIN",
                summary: "Set to 1 to allow hashing chains with fewer than 63 \
                          BM1387 chips (repair boards). Default refuses \
                          non-63-chip layouts.",
                default: Some("0"),
                example: Some("1"),
            },
            EnvVar {
                name: "MUJINA_S9_DUMP_PIC_CAL",
                summary: "Set to 1 to read and log factory calibration data \
                          from each hashboard PIC flash at startup (strictly \
                          read-only).",
                default: Some("0"),
                example: Some("1"),
            },
            EnvVar {
                name: "MUJINA_S9_AUTOTUNE",
                summary: "Two-stage chain-then-chip autotuner: off keeps the \
                          manual settings, auto loads a valid saved profile \
                          or tunes and saves one, and force always re-tunes.",
                default: Some("off"),
                example: Some("auto"),
            },
            EnvVar {
                name: "MUJINA_S9_AUTOTUNE_MODE",
                summary: "Autotuner objective: efficiency searches for the \
                          lowest modeled wall J/TH; balanced favors hashrate.",
                default: Some("efficiency"),
                example: Some("balanced"),
            },
            EnvVar {
                name: "MUJINA_S9_TUNE_PROFILE",
                summary: "File where the autotuner saves its profile and \
                          reloads it in auto mode (no '..' components).",
                default: Some("/boot/mujina-tune.conf"),
                example: None,
            },
            EnvVar {
                name: "MUJINA_S9_TUNE_MIN_VOLTAGE",
                summary: "Lowest hashboard voltage, in volts (7.95-8.60), the \
                          autotuner may try in any stage. A saved profile \
                          below it still runs as saved.",
                default: Some("7.95"),
                example: Some("8.00"),
            },
        ],
    },
    EnvGroup {
        title: "Logging",
        vars: &[
            EnvVar {
                name: "MUJINA_LOG",
                summary: "Log filter for Mujina's own modules, overriding \
                          RUST_LOG. Module names are written as the log output \
                          shows them, without a crate prefix. A bare level like \
                          'debug' applies to all of Mujina.",
                default: None,
                example: Some("asic::bm13xx=trace"),
            },
            EnvVar {
                name: "RUST_LOG",
                summary: "Log filter in tracing-subscriber EnvFilter syntax. \
                          A directive that names a crate adds to the built-in \
                          defaults; a bare level like 'debug' replaces them, \
                          as in any Rust program.",
                default: Some("warn,mujina_miner=info"),
                example: Some("nusb=debug"),
            },
        ],
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_text_wraps_within_width() {
        for line in help_text().lines() {
            assert!(
                line.len() <= WIDTH,
                "line exceeds {WIDTH} columns ({}): {line:?}",
                line.len()
            );
        }
    }

    #[test]
    fn help_text_lists_every_registered_variable() {
        let text = help_text();
        for group in GROUPS {
            assert!(
                text.contains(group.title),
                "missing group title: {}",
                group.title
            );
            for var in group.vars {
                assert!(text.contains(var.name), "missing variable: {}", var.name);
                if let Some(example) = var.example {
                    assert!(text.contains(example), "missing example for: {}", var.name);
                }
            }
        }
    }
}
