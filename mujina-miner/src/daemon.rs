//! Daemon lifecycle management for mujina-miner.
//!
//! This module handles the core daemon functionality including initialization,
//! task management, signal handling, and graceful shutdown.

use std::env;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::signal::unix::{self, SignalKind};
use tokio::sync::{mpsc, watch};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::api_client::types::MinerTelemetry;
use crate::tracing::prelude::*;
use crate::{
    api::{self, ApiConfig, commands::SchedulerCommand},
    backplane::Backplane,
    cpu_miner::CpuMinerConfig,
    job_source::{
        SourceCommand, SourceEvent,
        dummy::DummySource,
        failover::{FailoverPolicy, FailoverSource, PoolLink},
        forced_rate::{ForcedRateConfig, ForcedRateSource},
        stratum_v1::StratumV1Source,
    },
    scheduler::{self, SourceRegistration, ThreadRegistration},
    stratum_v1::{PoolConfig as StratumPoolConfig, TcpConnector},
    transport::{CpuDeviceInfo, Device, TransportEvent, UsbTransport, cpu as cpu_transport},
};

/// The main daemon.
pub struct Daemon {
    shutdown: CancellationToken,
    tracker: TaskTracker,
}

impl Daemon {
    /// Create a new daemon instance.
    pub fn new() -> Self {
        Self {
            shutdown: CancellationToken::new(),
            tracker: TaskTracker::new(),
        }
    }

    /// Run the daemon until shutdown is requested.
    pub async fn run(self) -> anyhow::Result<()> {
        // Create channels for component communication. Each transport gets its
        // own event channel; the backplane waits for one enumeration completion
        // per channel.
        let (thread_tx, thread_rx) = mpsc::channel::<ThreadRegistration>(10);
        let (source_reg_tx, source_reg_rx) = mpsc::channel::<SourceRegistration>(10);
        let mut transport_rxs: Vec<mpsc::Receiver<TransportEvent>> = Vec::new();

        // Create and start USB transport discovery
        if std::env::var("MUJINA_USB_DISABLE").is_err() {
            let (usb_tx, usb_rx) = mpsc::channel::<TransportEvent>(100);
            let usb_transport = UsbTransport::new(usb_tx);
            if let Err(e) = usb_transport.start_discovery(self.shutdown.clone()).await {
                error!("Failed to start USB discovery: {}", e);
            }
            transport_rxs.push(usb_rx);
        } else {
            info!("USB discovery disabled (MUJINA_USB_DISABLE set)");
        }

        // Inject CPU miner virtual device if configured
        if let Some(config) = CpuMinerConfig::from_env() {
            info!(
                threads = config.thread_count,
                duty = config.duty_percent,
                "CPU miner enabled"
            );
            let (cpu_tx, cpu_rx) = mpsc::channel::<TransportEvent>(100);
            let device = TransportEvent::Connected(Device::Cpu(CpuDeviceInfo {
                device_id: cpu_transport::DeviceId::new(format!(
                    "cpu-{}x{}%",
                    config.thread_count, config.duty_percent
                )),
                thread_count: config.thread_count,
                duty_percent: config.duty_percent,
            }));
            // Send the device and its enumeration completion, then drop the
            // sender; the CPU transport has no further events.
            if let Err(e) = cpu_tx.send(device).await {
                error!("Failed to send CPU miner event: {}", e);
            }
            let _ = cpu_tx
                .send(TransportEvent::InitialEnumerationComplete)
                .await;
            transport_rxs.push(cpu_rx);
        }

        // Without a valid primary pool URL and worker the daemon idles in
        // "Awaiting pool setup" and serves only the API and web UI. Pool
        // settings are checked here, before any hashboard starts, so a bad
        // hand-edited setting cannot stop the daemon before the web UI is up.
        let plan = PoolPlan::from_vars(|k| env::var(k).ok());
        if let Some(problem) = &plan.problem {
            warn!("Pool settings problem: {problem}");
            set_pool_setup_error(problem.clone());
        }
        let pool_ready = plan.primary.is_some();
        if !pool_ready {
            info!("Awaiting pool setup: no valid pool URL and worker; hashboards stay off.");
        }

        // The test job source is opt-in and only runs when no pool is
        // configured at all, so it can never replace a real pool silently.
        let dummy_requested = env::var(DUMMY_SOURCE_VAR).is_ok_and(|v| v.trim() == "1");
        let use_dummy_source = plan.allows_dummy_source(dummy_requested);
        if dummy_requested && !use_dummy_source {
            warn!("{DUMMY_SOURCE_VAR}=1 ignored: a pool is configured.");
        }

        // Inject the Antminer S9 platform device if enabled and there is
        // work for it: a pool, the opt-in test source, or probe mode (which
        // only enumerates the chips and never hashes).
        #[cfg(target_os = "linux")]
        if (pool_ready
            || use_dummy_source
            || crate::board::antminer_s9::S9Config::probe_only_in_env())
            && crate::board::antminer_s9::S9Config::enabled_in_env()
        {
            info!("Antminer S9 support enabled");
            let (s9_tx, s9_rx) = mpsc::channel::<TransportEvent>(4);
            let device =
                TransportEvent::Connected(Device::Platform(crate::transport::PlatformDeviceInfo {
                    device_id: crate::transport::platform::DeviceId::new("antminer-s9"),
                    device_type: crate::board::antminer_s9::DEVICE_TYPE,
                }));
            if let Err(e) = s9_tx.send(device).await {
                error!("Failed to send Antminer S9 event: {}", e);
            }
            let _ = s9_tx.send(TransportEvent::InitialEnumerationComplete).await;
            transport_rxs.push(s9_rx);
        }

        // Board registration channel: backplane forwards board
        // registrations here, the API server collects and serves them.
        let (board_reg_tx, board_reg_rx) = mpsc::channel(10);

        // Create and start backplane
        let backplane = Backplane::new(transport_rxs, thread_tx, board_reg_tx);
        self.tracker.spawn(backplane.run(self.shutdown.clone()));

        // Create the job source (Stratum V1 or V2, chosen by URL scheme)
        // Controlled by environment variables:
        // - MUJINA_POOL_URL: Pool address (e.g., stratum+tcp://localhost:3333)
        // - MUJINA_POOL_USER: Worker username (required with MUJINA_POOL_URL)
        // - MUJINA_POOL_PASS: Worker password (optional, defaults to "x")
        // - MUJINA_FALLBACK_POOL_URL / _USER / _PASS: optional fallback pool,
        //   used while the primary is down (see job_source::failover)
        let (source_event_tx, source_event_rx) = mpsc::channel::<SourceEvent>(100);
        let (source_cmd_tx, source_cmd_rx) = mpsc::channel(10);

        if let Some(primary) = plan.primary {
            let pool_url = primary.spec.url.clone();

            // Optionally wrap with ForcedRateSource for testing
            if let Some(forced_rate_config) = ForcedRateConfig::from_env() {
                info!(
                    rate = %forced_rate_config.target_rate,
                    "Forced share rate wrapper enabled"
                );

                // Create inner channels (stratum <-> wrapper)
                let (inner_event_tx, inner_event_rx) = mpsc::channel::<SourceEvent>(100);
                let (inner_cmd_tx, inner_cmd_rx) = mpsc::channel::<SourceCommand>(10);

                let stratum_name = self.spawn_pool(primary, inner_cmd_rx, inner_event_tx);

                // Create and spawn wrapper (uses outer channels from above)
                let forced_rate = ForcedRateSource::new(
                    forced_rate_config,
                    inner_event_rx,
                    source_event_tx,
                    inner_cmd_tx,
                    source_cmd_rx,
                    self.shutdown.clone(),
                );

                source_reg_tx
                    .send(SourceRegistration {
                        name: format!("{} (forced-rate)", stratum_name),
                        url: Some(pool_url.clone()),
                        event_rx: source_event_rx,
                        command_tx: source_cmd_tx,
                    })
                    .await?;

                self.tracker.spawn(async move {
                    if let Err(e) = forced_rate.run().await {
                        error!("Forced rate wrapper error: {}", e);
                    }
                });
            } else if let Some(fallback) = plan.fallback {
                // Primary + fallback behind a failover switch.
                let (fallback_url, fallback_user) =
                    (fallback.spec.url.clone(), fallback.spec.user.clone());
                info!(fallback_url = %fallback_url, "Fallback pool configured.");
                let (p_event_tx, p_event_rx) = mpsc::channel::<SourceEvent>(100);
                let (p_cmd_tx, p_cmd_rx) = mpsc::channel::<SourceCommand>(10);
                let (f_event_tx, f_event_rx) = mpsc::channel::<SourceEvent>(100);
                let (f_cmd_tx, f_cmd_rx) = mpsc::channel::<SourceCommand>(10);

                let name = self.spawn_pool(primary, p_cmd_rx, p_event_tx);
                self.spawn_pool(fallback, f_cmd_rx, f_event_tx);
                let failover_source = FailoverSource::new(
                    PoolLink {
                        event_rx: p_event_rx,
                        command_tx: p_cmd_tx,
                    },
                    PoolLink {
                        event_rx: f_event_rx,
                        command_tx: f_cmd_tx,
                    },
                    source_event_tx,
                    source_cmd_rx,
                    self.shutdown.clone(),
                    FailoverPolicy::default(),
                    pool_url.clone(),
                    fallback_url,
                    fallback_user,
                );

                source_reg_tx
                    .send(SourceRegistration {
                        name,
                        url: Some(pool_url),
                        event_rx: source_event_rx,
                        command_tx: source_cmd_tx,
                    })
                    .await?;

                self.tracker.spawn(async move {
                    if let Err(e) = failover_source.run().await {
                        error!("Pool failover error: {}", e);
                    }
                });
            } else {
                // Direct stratum source (no wrapper)
                let name = self.spawn_pool(primary, source_cmd_rx, source_event_tx);

                source_reg_tx
                    .send(SourceRegistration {
                        name,
                        url: Some(pool_url),
                        event_rx: source_event_rx,
                        command_tx: source_cmd_tx,
                    })
                    .await?;
            }
        } else if use_dummy_source {
            // Opt-in test work from a fixed historical block. Nothing reaches
            // any pool; the dashboard shows "Dummy job source active".
            warn!("{DUMMY_SOURCE_VAR}=1: mining test jobs; no pool is used and nothing is paid.");
            match DummySource::new(
                source_cmd_rx,
                source_event_tx,
                self.shutdown.clone(),
                tokio::time::Duration::from_secs(30),
            ) {
                Ok(dummy) => {
                    source_reg_tx
                        .send(SourceRegistration {
                            name: "dummy".into(),
                            url: None,
                            event_rx: source_event_rx,
                            command_tx: source_cmd_tx,
                        })
                        .await?;
                    self.tracker.spawn(async move {
                        if let Err(e) = dummy.run().await {
                            error!("Dummy job source error: {}", e);
                        }
                    });
                }
                Err(e) => error!("Dummy job source not started: {}", e),
            }
        } else {
            // No valid pool: stay idle with no job source, so nothing is
            // hashed. The web UI stays available for pool setup and shows
            // any settings problem found above.
            info!("Awaiting pool setup: set the pool URL and worker in the web UI, then reboot.");
            drop(source_event_tx);
            drop(source_cmd_rx);
        }
        // Miner state channel: scheduler publishes snapshots, API serves them.
        let (miner_telemetry_tx, miner_telemetry_rx) = watch::channel(MinerTelemetry::default());

        // Command channel: API sends commands, scheduler processes them.
        let (scheduler_cmd_tx, scheduler_cmd_rx) = mpsc::channel::<SchedulerCommand>(16);

        // Start the scheduler
        self.tracker.spawn(scheduler::task(
            self.shutdown.clone(),
            thread_rx,
            source_reg_rx,
            miner_telemetry_tx,
            scheduler_cmd_rx,
        ));

        // Shared reboot flag set by POST /api/v1/reboot; executed only after
        // all tasks (including hashboard power-off) finish shutting down.
        let reboot_requested = Arc::new(AtomicBool::new(false));

        // Start the API server
        self.tracker.spawn({
            let shutdown = self.shutdown.clone();
            let rebooting = Arc::clone(&reboot_requested);
            async move {
                // ASCII 'M' (77) + 'U' (85) = 7785
                const API_PORT: u16 = 7785;

                let bind_addr = match env::var("MUJINA_API_LISTEN") {
                    Ok(addr) => {
                        let trimmed = addr.trim();
                        if trimmed.is_empty() {
                            format!("127.0.0.1:{API_PORT}")
                        } else if trimmed.contains(':') {
                            trimmed.to_string()
                        } else {
                            format!("{trimmed}:{API_PORT}")
                        }
                    }
                    Err(_) => format!("127.0.0.1:{API_PORT}"),
                };
                let config = ApiConfig {
                    bind_addr,
                    config_path: api::config_path_from_env(),
                    rebooting,
                };
                if let Err(e) = api::serve(
                    config,
                    shutdown,
                    miner_telemetry_rx,
                    board_reg_rx,
                    scheduler_cmd_tx,
                )
                .await
                {
                    error!("API server error: {}", e);
                }
            }
        });

        self.tracker.close();

        info!("Started.");
        info!("For debugging, set MUJINA_LOG=debug or trace.");

        // Install signal handlers
        let mut sigint = unix::signal(SignalKind::interrupt())?;
        let mut sigterm = unix::signal(SignalKind::terminate())?;

        // Wait for shutdown signal or API-triggered reboot/shutdown
        tokio::select! {
            _ = sigint.recv() => {
                info!("Received SIGINT.");
            },
            _ = sigterm.recv() => {
                info!("Received SIGTERM.");
            },
            _ = self.shutdown.cancelled() => {
                info!("Shutdown requested via API.");
            },
        }

        // Initiate shutdown
        self.shutdown.cancel();

        // Wait for all tasks to complete (powers off hashboards cleanly)
        self.tracker.wait().await;

        if reboot_requested.load(Ordering::SeqCst) {
            api::system_reboot_hook()();
        }

        info!("Exiting.");

        Ok(())
    }
}

impl Default for Daemon {
    fn default() -> Self {
        Self::new()
    }
}

/// Opt-in switch for the test job source: `1` mines fixed test jobs
/// when no pool is configured. Ignored when a pool is configured.
const DUMMY_SOURCE_VAR: &str = "MUJINA_DUMMY_SOURCE";

/// True when the primary pool URL and worker are both configured.
///
/// A fresh install leaves both empty: the daemon then stays idle in the
/// "Awaiting pool setup" state, starts no hashboards, and serves the web UI
/// so the user can enter a pool. It never connects to a placeholder pool.
pub fn pool_configured_from(get: impl Fn(&str) -> Option<String>) -> bool {
    let set = |k: &str| {
        get(k)
            .map(|v| {
                v.trim()
                    .trim_matches(|c| c == '"' || c == '\'')
                    .trim()
                    .to_string()
            })
            .is_some_and(|v| !v.is_empty())
    };
    set("MUJINA_POOL_URL") && set("MUJINA_POOL_USER")
}

/// Settings for one pool, Stratum V1 or V2.
#[derive(Clone, Debug)]
struct PoolSpec {
    url: String,
    user: String,
    pass: String,
    /// Authority public key from MUJINA_(FALLBACK_)POOL_AUTHORITY_PUBKEY.
    authority_key: Option<String>,
}

/// Resolves an SV2 authority key: the URL's inline key wins, then the
/// configured key. An invalid configured key is an error, so the miner never
/// silently connects without the authentication the operator asked for.
fn resolve_authority_key(
    parsed: &crate::stratum_v2::url::Sv2Url,
    configured: Option<&str>,
) -> Result<Option<crate::stratum_v2::url::AuthorityKey>, String> {
    if parsed.authority_key.is_some() {
        return Ok(parsed.authority_key);
    }
    match configured.map(str::trim).filter(|k| !k.is_empty()) {
        None => Ok(None),
        // The error text names only what is wrong, never the key itself.
        Some(k) => crate::stratum_v2::url::decode_authority_key(k)
            .map(Some)
            .map_err(|e| e.to_string()),
    }
}

/// A pool whose settings passed the startup checks.
struct ReadyPool {
    spec: PoolSpec,
    /// Parsed Stratum V2 settings; None for a Stratum V1 pool.
    sv2: Option<crate::job_source::stratum_v2::Sv2PoolConfig>,
}

impl ReadyPool {
    /// Checks a pool's settings. Stratum V2 URLs and authority keys are
    /// parsed here; a Stratum V1 URL is checked when it connects, and a bad
    /// one only fails (and retries) that connection. Error messages never
    /// contain the URL, worker or password.
    fn check(spec: PoolSpec) -> Result<Self, String> {
        use crate::stratum_v2::url::{is_sv2_url, parse_sv2_url};
        if !is_sv2_url(&spec.url) {
            return Ok(Self { spec, sv2: None });
        }
        let parsed =
            parse_sv2_url(&spec.url).map_err(|e| format!("invalid Stratum V2 pool URL: {e}"))?;
        let authority_key = resolve_authority_key(&parsed, spec.authority_key.as_deref())?;
        let sv2 = crate::job_source::stratum_v2::Sv2PoolConfig {
            url: spec.url.clone(),
            parsed,
            user_identity: spec.user.clone(),
            authority_key,
        };
        Ok(Self {
            spec,
            sv2: Some(sv2),
        })
    }
}

/// The pools to mine with, decided before any hashboard starts.
///
/// - No primary URL or worker: no pools, no problem (fresh install).
/// - Bad primary: no pools, so the miner idles in "Awaiting pool setup"
///   and the web UI shows the problem. It does not mine on the fallback
///   alone, so a typo never sends hashrate somewhere unexpected.
/// - Bad fallback only: mine on the primary without failover, and show
///   the problem so the user can fix the fallback.
#[derive(Default)]
struct PoolPlan {
    primary: Option<ReadyPool>,
    fallback: Option<ReadyPool>,
    /// What is wrong with the pool settings, for the log and the web UI.
    problem: Option<String>,
}

impl PoolPlan {
    /// Whether the opt-in test source may run: only when it was asked for
    /// and no pool is configured at all (not even an invalid one).
    fn allows_dummy_source(&self, requested: bool) -> bool {
        requested && self.primary.is_none() && self.problem.is_none()
    }

    fn from_vars(get: impl Fn(&str) -> Option<String>) -> Self {
        if !pool_configured_from(&get) {
            return Self::default();
        }
        let primary = PoolSpec {
            url: get("MUJINA_POOL_URL").unwrap_or_default(),
            user: get("MUJINA_POOL_USER").unwrap_or_default(),
            pass: get("MUJINA_POOL_PASS").unwrap_or_else(|| "x".to_string()),
            authority_key: get("MUJINA_POOL_AUTHORITY_PUBKEY"),
        };
        let primary = match ReadyPool::check(primary) {
            Ok(p) => p,
            Err(e) => {
                return Self {
                    problem: Some(format!(
                        "Primary pool not started: {e}. Fix the pool settings, then reboot."
                    )),
                    ..Self::default()
                };
            }
        };
        let fallback = FallbackPool::from_vars(&get, &primary.spec.user).map(|f| PoolSpec {
            url: f.url,
            user: f.user,
            pass: f.pass,
            authority_key: get("MUJINA_FALLBACK_POOL_AUTHORITY_PUBKEY"),
        });
        match fallback.map(ReadyPool::check) {
            Some(Err(e)) => Self {
                primary: Some(primary),
                fallback: None,
                problem: Some(format!(
                    "Fallback pool not started: {e}. Mining on the primary pool \
                     without failover until the fallback settings are fixed."
                )),
            },
            fallback => Self {
                primary: Some(primary),
                fallback: fallback.and_then(Result::ok),
                problem: None,
            },
        }
    }
}

/// Pool settings problem found at startup, shown by the web UI.
static POOL_SETUP_ERROR: std::sync::OnceLock<String> = std::sync::OnceLock::new();

fn set_pool_setup_error(problem: String) {
    let _ = POOL_SETUP_ERROR.set(problem);
}

/// Pool settings problem found at startup, if any. Never contains the pool
/// URL, worker or password.
pub fn pool_setup_error() -> Option<&'static str> {
    POOL_SETUP_ERROR.get().map(String::as_str)
}

impl Daemon {
    /// Starts a checked pool's source, Stratum V1 or V2. Returns the source
    /// name for registration.
    fn spawn_pool(
        &self,
        pool: ReadyPool,
        cmd_rx: mpsc::Receiver<SourceCommand>,
        event_tx: mpsc::Sender<SourceEvent>,
    ) -> String {
        let spec = pool.spec;
        if let Some(sv2) = pool.sv2 {
            let source = crate::job_source::stratum_v2::StratumV2Source::new(
                sv2,
                cmd_rx,
                event_tx,
                self.shutdown.clone(),
            );
            let name = source.name();
            self.tracker.spawn(async move {
                if let Err(e) = source.run().await {
                    error!("Stratum V2 source error: {}", e);
                }
            });
            return name;
        }

        let source = StratumV1Source::new(
            StratumPoolConfig {
                url: spec.url.clone(),
                username: spec.user.clone(),
                password: spec.pass.clone(),
                user_agent: "mujina-miner/0.1.0-alpha".to_string(),
            },
            cmd_rx,
            event_tx,
            self.shutdown.clone(),
            Box::new(TcpConnector::new(spec.url.clone())),
        );
        let name = source.name();
        self.tracker.spawn(async move {
            if let Err(e) = source.run().await {
                error!("Stratum v1 source error: {}", e);
            }
        });
        name
    }
}

/// Optional fallback pool from `MUJINA_FALLBACK_POOL_*`.
struct FallbackPool {
    url: String,
    user: String,
    pass: String,
}

impl FallbackPool {
    /// Builds from a variable lookup; None when no fallback URL is set.
    /// The worker defaults to the primary pool's worker.
    fn from_vars(get: impl Fn(&str) -> Option<String>, primary_user: &str) -> Option<Self> {
        let url = get("MUJINA_FALLBACK_POOL_URL")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())?;
        let user = get("MUJINA_FALLBACK_POOL_USER")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| primary_user.to_string());
        let pass = get("MUJINA_FALLBACK_POOL_PASS")
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "x".to_string());
        Some(Self { url, user, pass })
    }
}

#[cfg(test)]
mod fallback_pool_tests {
    use super::FallbackPool;

    #[test]
    fn fallback_pool_is_optional_and_defaults_sensibly() {
        assert!(FallbackPool::from_vars(|_| None, "primary.worker").is_none());
        assert!(
            FallbackPool::from_vars(
                |k| (k == "MUJINA_FALLBACK_POOL_URL").then(|| " ".into()),
                "primary.worker"
            )
            .is_none()
        );
        let f = FallbackPool::from_vars(
            |k| {
                (k == "MUJINA_FALLBACK_POOL_URL")
                    .then(|| "stratum+tcp://backup.example:3333".into())
            },
            "primary.worker",
        )
        .unwrap();
        assert_eq!(f.url, "stratum+tcp://backup.example:3333");
        assert_eq!(f.user, "primary.worker", "falls back to the primary worker");
        assert_eq!(f.pass, "x");
    }
}

#[cfg(test)]
mod pool_setup_tests {
    use super::pool_configured_from;

    #[test]
    fn fresh_install_without_pool_or_worker_is_unconfigured() {
        assert!(!pool_configured_from(|_| None));
        assert!(!pool_configured_from(
            |k| (k == "MUJINA_POOL_URL").then(|| "  ".into())
        ));
        // URL without worker, or worker without URL, is still unconfigured.
        assert!(!pool_configured_from(|k| {
            (k == "MUJINA_POOL_URL").then(|| "stratum+tcp://pool.example:3333".into())
        }));
        assert!(!pool_configured_from(|k| {
            (k == "MUJINA_POOL_USER").then(|| "worker.1".into())
        }));
        assert!(pool_configured_from(|k| match k {
            "MUJINA_POOL_URL" => Some("stratum+tcp://pool.example:3333".into()),
            "MUJINA_POOL_USER" => Some("worker.1".into()),
            _ => None,
        }));
    }
}

#[cfg(test)]
mod pool_plan_tests {
    use super::PoolPlan;
    use std::collections::HashMap;

    fn plan(pairs: &[(&str, &str)]) -> PoolPlan {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        PoolPlan::from_vars(|k| map.get(k).cloned())
    }

    const PASS: &str = "s3cret-pass";

    #[test]
    fn fresh_install_has_no_pools_and_no_problem() {
        let p = plan(&[]);
        assert!(p.primary.is_none() && p.fallback.is_none() && p.problem.is_none());
    }

    #[test]
    fn valid_pools_start_with_failover() {
        let p = plan(&[
            ("MUJINA_POOL_URL", "stratum2+tcp://pool.example.com:3336"),
            ("MUJINA_POOL_USER", "worker.1"),
            (
                "MUJINA_FALLBACK_POOL_URL",
                "stratum+tcp://backup.example.com:3333",
            ),
        ]);
        assert!(p.problem.is_none());
        assert!(p.primary.as_ref().unwrap().sv2.is_some());
        let f = p.fallback.unwrap();
        assert!(f.sv2.is_none(), "a V1 fallback needs no SV2 settings");
        assert_eq!(f.spec.user, "worker.1");
    }

    #[test]
    fn bad_primary_idles_and_explains_without_secrets() {
        for (url, key) in [
            ("sv2://pool.example.com:notaport", ""),
            ("sv2://bad_host!:3336", ""),
            ("sv2://pool.example.com:3336", "not-a-key"),
        ] {
            let p = plan(&[
                ("MUJINA_POOL_URL", url),
                ("MUJINA_POOL_USER", "worker.1"),
                ("MUJINA_POOL_PASS", PASS),
                ("MUJINA_POOL_AUTHORITY_PUBKEY", key),
                (
                    "MUJINA_FALLBACK_POOL_URL",
                    "stratum+tcp://backup.example.com:3333",
                ),
            ]);
            assert!(p.primary.is_none() && p.fallback.is_none(), "{url}");
            let problem = p.problem.expect("problem reported");
            assert!(problem.starts_with("Primary pool not started"), "{problem}");
            for secret in [PASS, "worker.1", "pool.example.com", "not-a-key"] {
                assert!(!problem.contains(secret), "{problem} leaks {secret}");
            }
        }
    }

    #[test]
    fn dummy_source_is_opt_in_and_never_replaces_a_pool() {
        assert!(!plan(&[]).allows_dummy_source(false), "idle by default");
        assert!(plan(&[]).allows_dummy_source(true));
        let configured = plan(&[
            ("MUJINA_POOL_URL", "stratum+tcp://pool.example.com:3333"),
            ("MUJINA_POOL_USER", "worker.1"),
        ]);
        assert!(!configured.allows_dummy_source(true));
        let invalid = plan(&[
            ("MUJINA_POOL_URL", "sv2://pool.example.com:0"),
            ("MUJINA_POOL_USER", "worker.1"),
        ]);
        assert!(
            !invalid.allows_dummy_source(true),
            "a typo must not start test mining"
        );
    }

    #[test]
    fn bad_fallback_mines_on_the_primary_alone() {
        let p = plan(&[
            ("MUJINA_POOL_URL", "stratum+tcp://pool.example.com:3333"),
            ("MUJINA_POOL_USER", "worker.1"),
            ("MUJINA_FALLBACK_POOL_URL", "sv2://backup.example.com:3336"),
            ("MUJINA_FALLBACK_POOL_PASS", PASS),
            ("MUJINA_FALLBACK_POOL_AUTHORITY_PUBKEY", "not-a-key"),
        ]);
        assert!(p.primary.is_some());
        assert!(p.fallback.is_none());
        let problem = p.problem.expect("problem reported");
        assert!(
            problem.starts_with("Fallback pool not started"),
            "{problem}"
        );
        assert!(!problem.contains(PASS) && !problem.contains("not-a-key"));
    }
}
