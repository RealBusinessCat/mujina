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

        // Without a primary pool URL and worker the daemon idles in
        // "Awaiting pool setup" and serves only the API and web UI.
        let pool_ready = pool_configured();
        if !pool_ready {
            info!("Awaiting pool setup: no pool URL or worker configured; hashboards stay off.");
        }

        // Inject the Antminer S9 platform device if enabled and a pool is configured
        #[cfg(target_os = "linux")]
        if pool_ready && crate::board::antminer_s9::S9Config::enabled_in_env() {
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

        if pool_ready && let Ok(pool_url) = env::var("MUJINA_POOL_URL") {
            // pool_configured() already checked that the worker is set.
            let pool_user = env::var("MUJINA_POOL_USER").unwrap_or_default();
            let pool_pass = env::var("MUJINA_POOL_PASS").unwrap_or_else(|_| "x".to_string());

            let primary_spec = PoolSpec {
                url: pool_url.clone(),
                user: pool_user,
                pass: pool_pass,
                authority_key: env::var("MUJINA_POOL_AUTHORITY_PUBKEY").ok(),
            };

            // Optionally wrap with ForcedRateSource for testing
            if let Some(forced_rate_config) = ForcedRateConfig::from_env() {
                info!(
                    rate = %forced_rate_config.target_rate,
                    "Forced share rate wrapper enabled"
                );

                // Create inner channels (stratum <-> wrapper)
                let (inner_event_tx, inner_event_rx) = mpsc::channel::<SourceEvent>(100);
                let (inner_cmd_tx, inner_cmd_rx) = mpsc::channel::<SourceCommand>(10);

                let stratum_name = self.spawn_pool(&primary_spec, inner_cmd_rx, inner_event_tx)?;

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
            } else if let Some(fallback) = FallbackPool::from_env(&primary_spec.user) {
                // Primary + fallback behind a failover switch.
                info!(fallback_url = %fallback.url, "Fallback pool configured.");
                let (p_event_tx, p_event_rx) = mpsc::channel::<SourceEvent>(100);
                let (p_cmd_tx, p_cmd_rx) = mpsc::channel::<SourceCommand>(10);
                let (f_event_tx, f_event_rx) = mpsc::channel::<SourceEvent>(100);
                let (f_cmd_tx, f_cmd_rx) = mpsc::channel::<SourceCommand>(10);

                let fallback_spec = PoolSpec {
                    url: fallback.url.clone(),
                    user: fallback.user.clone(),
                    pass: fallback.pass,
                    authority_key: env::var("MUJINA_FALLBACK_POOL_AUTHORITY_PUBKEY").ok(),
                };
                let name = self.spawn_pool(&primary_spec, p_cmd_rx, p_event_tx)?;
                self.spawn_pool(&fallback_spec, f_cmd_rx, f_event_tx)?;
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
                    fallback.url,
                    fallback.user,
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
                let name = self.spawn_pool(&primary_spec, source_cmd_rx, source_event_tx)?;

                source_reg_tx
                    .send(SourceRegistration {
                        name,
                        url: Some(pool_url),
                        event_rx: source_event_rx,
                        command_tx: source_cmd_tx,
                    })
                    .await?;
            }
        } else {
            // No pool configured: stay idle with no job source, so nothing is
            // hashed. The web UI stays available for pool setup.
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

/// True when the running process has a primary pool URL and worker.
pub fn pool_configured() -> bool {
    pool_configured_from(|k| env::var(k).ok())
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
) -> anyhow::Result<Option<crate::stratum_v2::url::AuthorityKey>> {
    if parsed.authority_key.is_some() {
        return Ok(parsed.authority_key);
    }
    match configured.map(str::trim).filter(|k| !k.is_empty()) {
        None => Ok(None),
        Some(k) => crate::stratum_v2::url::decode_authority_key(k)
            .map(Some)
            .map_err(|e| anyhow::anyhow!("authority public key: {e}")),
    }
}

impl Daemon {
    /// Starts a pool source for `spec`, choosing Stratum V1 or V2 by the URL
    /// scheme. Returns the source name for registration.
    fn spawn_pool(
        &self,
        spec: &PoolSpec,
        cmd_rx: mpsc::Receiver<SourceCommand>,
        event_tx: mpsc::Sender<SourceEvent>,
    ) -> anyhow::Result<String> {
        if crate::stratum_v2::url::is_sv2_url(&spec.url) {
            let parsed = crate::stratum_v2::url::parse_sv2_url(&spec.url)
                .map_err(|e| anyhow::anyhow!("invalid Stratum V2 pool URL: {e}"))?;
            let authority_key = resolve_authority_key(&parsed, spec.authority_key.as_deref())?;
            let source = crate::job_source::stratum_v2::StratumV2Source::new(
                crate::job_source::stratum_v2::Sv2PoolConfig {
                    url: spec.url.clone(),
                    parsed,
                    user_identity: spec.user.clone(),
                    authority_key,
                },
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
            return Ok(name);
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
        Ok(name)
    }
}

/// Optional fallback pool from `MUJINA_FALLBACK_POOL_*`.
struct FallbackPool {
    url: String,
    user: String,
    pass: String,
}

impl FallbackPool {
    fn from_env(primary_user: &str) -> Option<Self> {
        Self::from_vars(|k| env::var(k).ok(), primary_user)
    }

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
