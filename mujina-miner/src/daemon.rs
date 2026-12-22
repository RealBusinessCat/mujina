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

        // Inject the Antminer S9 platform device if enabled
        #[cfg(target_os = "linux")]
        if crate::board::antminer_s9::S9Config::enabled_in_env() {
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

        // Create job source (Stratum v1 or Dummy)
        // Controlled by environment variables:
        // - MUJINA_POOL_URL: Pool address (e.g., stratum+tcp://localhost:3333)
        // - MUJINA_POOL_USER: Worker username (optional, defaults to "mujina-testing")
        // - MUJINA_POOL_PASS: Worker password (optional, defaults to "x")
        // - MUJINA_FALLBACK_POOL_URL / _USER / _PASS: optional fallback pool,
        //   used while the primary is down (see job_source::failover)
        let (source_event_tx, source_event_rx) = mpsc::channel::<SourceEvent>(100);
        let (source_cmd_tx, source_cmd_rx) = mpsc::channel(10);

        if let Ok(pool_url) = env::var("MUJINA_POOL_URL") {
            // Use Stratum v1 source
            let pool_user =
                env::var("MUJINA_POOL_USER").unwrap_or_else(|_| "mujina-testing".to_string());
            let pool_pass = env::var("MUJINA_POOL_PASS").unwrap_or_else(|_| "x".to_string());

            let stratum_config = StratumPoolConfig {
                url: pool_url.clone(),
                username: pool_user,
                password: pool_pass,
                user_agent: "mujina-miner/0.1.0-alpha".to_string(),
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

                let stratum_source = StratumV1Source::new(
                    stratum_config,
                    inner_cmd_rx,
                    inner_event_tx,
                    self.shutdown.clone(),
                    Box::new(TcpConnector::new(pool_url.clone())),
                );
                let stratum_name = stratum_source.name();

                // Spawn stratum source
                self.tracker.spawn(async move {
                    if let Err(e) = stratum_source.run().await {
                        error!("Stratum v1 source error: {}", e);
                    }
                });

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
            } else if let Some(fallback) = FallbackPool::from_env() {
                // Primary + fallback behind a failover switch.
                info!(fallback_url = %fallback.url, "Fallback pool configured.");
                let (p_event_tx, p_event_rx) = mpsc::channel::<SourceEvent>(100);
                let (p_cmd_tx, p_cmd_rx) = mpsc::channel::<SourceCommand>(10);
                let (f_event_tx, f_event_rx) = mpsc::channel::<SourceEvent>(100);
                let (f_cmd_tx, f_cmd_rx) = mpsc::channel::<SourceCommand>(10);

                let primary = StratumV1Source::new(
                    stratum_config,
                    p_cmd_rx,
                    p_event_tx,
                    self.shutdown.clone(),
                    Box::new(TcpConnector::new(pool_url.clone())),
                );
                let fallback_source = StratumV1Source::new(
                    StratumPoolConfig {
                        url: fallback.url.clone(),
                        username: fallback.user.clone(),
                        password: fallback.pass,
                        user_agent: "mujina-miner/0.1.0-alpha".to_string(),
                    },
                    f_cmd_rx,
                    f_event_tx,
                    self.shutdown.clone(),
                    Box::new(TcpConnector::new(fallback.url.clone())),
                );
                let name = primary.name();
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
                    if let Err(e) = primary.run().await {
                        error!("Primary pool source error: {}", e);
                    }
                });
                self.tracker.spawn(async move {
                    if let Err(e) = fallback_source.run().await {
                        error!("Fallback pool source error: {}", e);
                    }
                });
                self.tracker.spawn(async move {
                    if let Err(e) = failover_source.run().await {
                        error!("Pool failover error: {}", e);
                    }
                });
            } else {
                // Direct stratum source (no wrapper)
                let stratum_source = StratumV1Source::new(
                    stratum_config,
                    source_cmd_rx,
                    source_event_tx,
                    self.shutdown.clone(),
                    Box::new(TcpConnector::new(pool_url.clone())),
                );

                source_reg_tx
                    .send(SourceRegistration {
                        name: stratum_source.name(),
                        url: Some(pool_url),
                        event_rx: source_event_rx,
                        command_tx: source_cmd_tx,
                    })
                    .await?;

                self.tracker.spawn(async move {
                    if let Err(e) = stratum_source.run().await {
                        error!("Stratum v1 source error: {}", e);
                    }
                });
            }
        } else {
            // Use DummySource
            info!("Using dummy job source (set MUJINA_POOL_URL to use Stratum v1)");

            let dummy_source = DummySource::new(
                source_cmd_rx,
                source_event_tx,
                self.shutdown.clone(),
                tokio::time::Duration::from_secs(30),
            )?;

            source_reg_tx
                .send(SourceRegistration {
                    name: "dummy".into(),
                    url: None,
                    event_rx: source_event_rx,
                    command_tx: source_cmd_tx,
                })
                .await?;

            self.tracker.spawn(async move {
                if let Err(e) = dummy_source.run().await {
                    error!("DummySource error: {}", e);
                }
            });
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

/// Optional fallback pool from `MUJINA_FALLBACK_POOL_*`.
struct FallbackPool {
    url: String,
    user: String,
    pass: String,
}

impl FallbackPool {
    fn from_env() -> Option<Self> {
        Self::from_vars(|k| env::var(k).ok())
    }

    /// Build from a variable lookup; None when no fallback URL is set.
    fn from_vars(get: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let url = get("MUJINA_FALLBACK_POOL_URL")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())?;
        let user = get("MUJINA_FALLBACK_POOL_USER")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .or_else(|| get("MUJINA_POOL_USER"))
            .unwrap_or_else(|| "mujina-testing".to_string());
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
        assert!(FallbackPool::from_vars(|_| None).is_none());
        assert!(
            FallbackPool::from_vars(|k| (k == "MUJINA_FALLBACK_POOL_URL").then(|| " ".into()))
                .is_none()
        );
        let f = FallbackPool::from_vars(|k| match k {
            "MUJINA_FALLBACK_POOL_URL" => Some("stratum+tcp://backup.example:3333".into()),
            "MUJINA_POOL_USER" => Some("primary.worker".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(f.url, "stratum+tcp://backup.example:3333");
        assert_eq!(f.user, "primary.worker", "falls back to the primary worker");
        assert_eq!(f.pass, "x");
    }
}
