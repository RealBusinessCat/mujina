//! Live telemetry feed (`/api/v1/feed`), Prometheus metrics (`/metrics`),
//! miner state derivation, and calibrated power/efficiency estimation.

use std::fmt::Write as _;
use std::path::Path;
use std::sync::atomic::Ordering;

use axum::{
    Json,
    extract::State,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};

use super::{control::read_env_config_summary, server::SharedState};
use crate::api_client::types::{
    AutotunerChainStatus, AutotunerStatus, BoardTelemetry, ChainChipsTelemetry, Fan,
    FanControlStatus, MinerTelemetry,
};
use crate::board::s9_power;

/// Current schema version for `GET /api/v1/feed`.
pub const FEED_SCHEMA_VERSION: u32 = 1;

/// Thermal fault threshold in degrees C (matches S9 hard cutoff margin).
const THERMAL_FAULT_C: f32 = 85.0;

/// Top-level miner operational state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MinerState {
    Booting,
    TuningChains,
    TuningChips,
    Running,
    Degraded,
    Fault,
    Rebooting,
    /// No pool URL or worker configured yet; hashboards stay off.
    AwaitingPoolSetup,
    /// Hashing, but a chain has no measured hashrate yet (its first 30 s
    /// of work, or a hashboard restart in progress).
    WarmingUp,
    /// Every hashboard is switched off on purpose.
    HashboardsOff,
}

impl MinerState {
    /// Machine-readable snake_case identifier.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Booting => "booting",
            Self::TuningChains => "tuning_chains",
            Self::TuningChips => "tuning_chips",
            Self::Running => "running",
            Self::Degraded => "degraded",
            Self::Fault => "fault",
            Self::Rebooting => "rebooting",
            Self::AwaitingPoolSetup => "awaiting_pool_setup",
            Self::WarmingUp => "warming_up",
            Self::HashboardsOff => "hashboards_off",
        }
    }

    /// Human-readable label for the UI badge.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Booting => "Booting",
            Self::TuningChains => "Tuning — Chains",
            Self::TuningChips => "Tuning — Chips",
            // Display label only: the state stays `running` in the API.
            Self::Running => "Hashing",
            Self::Degraded => "Degraded",
            Self::Fault => "Fault",
            Self::Rebooting => "Rebooting",
            Self::AwaitingPoolSetup => "Awaiting pool setup",
            Self::WarmingUp => "Warming up",
            Self::HashboardsOff => "Off",
        }
    }

    /// All possible states in canonical order (for Prometheus gauge export).
    pub const ALL: [Self; 10] = [
        Self::Booting,
        Self::TuningChains,
        Self::TuningChips,
        Self::Running,
        Self::Degraded,
        Self::Fault,
        Self::Rebooting,
        Self::AwaitingPoolSetup,
        Self::WarmingUp,
        Self::HashboardsOff,
    ];
}

/// Complete live telemetry feed returned by `GET /api/v1/feed`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LiveFeed {
    /// Feed format version ([`FEED_SCHEMA_VERSION`]).
    pub schema_version: u32,
    pub state: MinerState,
    /// Human-readable form of `state` for the dashboard.
    pub state_label: String,
    /// Short explanation of why the miner is in `state`.
    pub state_reason: String,
    pub uptime_secs: u64,
    /// Mining is paused through the API.
    pub paused: bool,
    /// Current hashrate: the sum of the chains' `hashrate_ths`, measured
    /// from their own verified nonces. On boards that do not count their
    /// nonces it is the scheduler's estimate from pool shares instead.
    pub hashrate_hs: u64,
    pub hashrate_ths: f64,
    /// Rolling 5 min / 1 h / 24 h hashrate averages (TH/s) of the verified
    /// work, sampled every 10 s; null before the first sample in that
    /// window.
    pub hashrate_5m_ths: Option<f64>,
    pub hashrate_1h_ths: Option<f64>,
    pub hashrate_24h_ths: Option<f64>,
    pub power: PowerSummary,
    pub pool: PoolSummary,
    pub autotuner: Option<AutotunerStatus>,
    pub fans: Vec<Fan>,
    /// Fan control mode (auto/manual) and applied duty, if the board reports it.
    pub fan_control: Option<FanControlStatus>,
    pub chains: Vec<ChainFeed>,
    /// One switch per hashboard: on or off now, and after the next start.
    #[serde(default)]
    pub hashboards: Vec<HashboardSwitch>,
    pub config: ConfigSummary,
    /// Highest submitted share difficulty since this daemon started.
    pub best_share_difficulty_session: Option<f64>,
    /// Highest submitted share difficulty ever recorded (persisted).
    pub best_share_difficulty_all_time: Option<f64>,
    /// Total valid Bitcoin blocks found (share hash met the network target).
    pub blocks_found: u64,
}

/// Power draw and efficiency summary (measured or calibrated estimate).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PowerSummary {
    /// True when the power figures come from the model, not a sensor.
    pub estimated: bool,
    pub wall_watts: f64,
    pub efficiency_j_per_th: Option<f64>,
    /// Lowest one-hour efficiency since the program started (J/TH), counted
    /// only after an hour of steady hashing with the autotuner finished;
    /// empty again after every restart, never saved.
    pub best_efficiency_j_per_th: Option<f64>,
    /// Rolling power-weighted 5 min / 1 h / 24 h efficiency (J/TH), null
    /// until that window holds enough powered samples.
    pub efficiency_5m_j_per_th: Option<f64>,
    pub efficiency_1h_j_per_th: Option<f64>,
    pub efficiency_24h_j_per_th: Option<f64>,
    /// Energy used since the daemon started, integrated from the power
    /// samples, in kWh.
    pub energy_kwh: f64,
    /// Power price used for the cost, in US dollars per kWh: the saved
    /// price, or the US average default when none is saved.
    pub price_usd_per_kwh: f64,
    /// True while no price is saved and the default is in use.
    pub price_is_default: bool,
    /// Estimated cost of the energy since boot at that price, in US
    /// dollars, from the unrounded energy total and the estimated power
    /// (not a wall meter).
    pub cost_since_boot_usd: f64,
    /// Where the power figures come from, for display.
    pub note: String,
}

/// Pool connection and share summary (never includes pool password).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PoolSummary {
    pub name: String,
    pub url: Option<String>,
    pub worker: Option<String>,
    pub connected: bool,
    /// Share difficulty of the job being mined, from whichever pool is
    /// active (the failover forwards only the active pool's jobs).
    pub difficulty: Option<f64>,
    pub shares: SharesSummary,
    /// Which configured pool is mining now: "primary" or "fallback".
    pub active: String,
    /// Fallback pool URL when one is configured in the running daemon.
    pub fallback_url: Option<String>,
    /// Fallback worker name (the primary worker when none was set).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_worker: Option<String>,
    /// Fallback pool state: "active", "standby", or "disconnected".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_status: Option<String>,
    /// Problem with the pool settings found at startup (a pool that was not
    /// started). Never contains the URL, worker or password.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup_error: Option<String>,
}

/// Share counters for the active pool.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SharesSummary {
    /// Shares sent to the pool since the daemon started.
    pub submitted: u64,
    /// Pool responses since the daemon started.
    pub accepted: Option<u64>,
    pub rejected: Option<u64>,
    pub stale: Option<u64>,
}

/// Per-chain telemetry row for the UI and JSON feed.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChainFeed {
    pub board: String,
    pub chain: u8,
    pub running: bool,
    pub status: String,
    pub voltage_v: f32,
    pub base_freq_mhz: u32,
    /// Hashrate measured from this chain's own verified nonces over the
    /// last minute. 0 when the chain is stopped; null while it has hashed
    /// for less than 30 s (the UI shows "measuring").
    pub hashrate_ths: Option<f64>,
    pub estimated_watts: f64,
    pub pcb_temp_c: Option<f32>,
    pub die_temp_c: Option<f32>,
    pub valid_nonces: u64,
    pub duplicates: u64,
    pub hw_errors: u64,
    /// Nonces below the chip ticket target since the chain's hash thread
    /// started, summed over its chips. Never counted as hashrate.
    #[serde(default)]
    pub below_target: u64,
    /// Chips the autotuner runs below the chain base frequency.
    pub trimmed_down_chips: usize,
    /// Chips the autotuner runs above the chain base frequency.
    pub nudged_up_chips: usize,
    pub autotuner_stage: Option<String>,
    /// Hashrate this chain should reach at its chip clocks, in TH/s (each
    /// chip's clock x its cores). 0 when the chain is stopped.
    #[serde(default)]
    pub expected_ths: f64,
    /// Start-up with a saved profile: the saved voltage, the walk state
    /// (see the autotuner's chain status), why it stopped short, and when
    /// the state last changed (Unix seconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved_voltage_v: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_since_unix: Option<u64>,
    pub chips: Vec<ChipFeed>,
}

/// Per-chip health entry for the 3 x 63 chip matrix.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChipFeed {
    pub chip: u8,
    pub freq_mhz: u32,
    pub valid_nonces: u64,
    /// Duplicates since the daemon started (monotonic).
    pub duplicates: u64,
    /// Duplicates since the autotuner last locked (or since start when it
    /// is off); sweep-era duplicates do not count. Drives the health color.
    pub recent_duplicates: u64,
    pub hw_errors: u64,
    /// Nonces from this chip below its ticket target (see the chain's).
    #[serde(default)]
    pub below_target: u64,
    /// Valid nonces this chip should have returned over its hashing time at
    /// its clocks and ticket difficulties, counted from the same start as
    /// `valid_nonces` (see the API's chip telemetry).
    #[serde(default)]
    pub expected_nonces: u64,
    /// Share of its expected nonces this chip returned over about the last
    /// 10 minutes of hashing (see [`super::chip_recent`]); `None` until
    /// enough nonces are expected.
    #[serde(default)]
    pub recent_share: Option<f64>,
    /// "error", "lagging", "trimmed" or "clean", for the chip matrix
    /// colors.
    pub health: String,
}

/// Non-sensitive configuration summary (passwords are never echoed).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConfigSummary {
    pub pool_url: String,
    pub pool_user: String,
    pub pool_password_set: bool,
    pub autotune: String,
    /// Fallback pool URL and worker (empty when none is configured).
    pub fallback_pool_url: String,
    pub fallback_pool_user: String,
    pub fallback_pool_password_set: bool,
    /// Stratum V2 authority public keys (public, not secret; empty if unset).
    pub pool_authority_pubkey: String,
    pub fallback_pool_authority_pubkey: String,
    /// Env file the web UI settings form writes to.
    pub config_path: String,
    /// Hashboards switched off in the env file (`MUJINA_S9_CHAINS_OFF`),
    /// which the next start applies.
    #[serde(default)]
    pub chains_off: Vec<u8>,
}

/// A hashboard switch. A change is saved at once and takes effect the
/// next time the miner starts, so `on` and `on_after_restart` can differ.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct HashboardSwitch {
    pub chain: u8,
    /// Whether the board is on in this run.
    pub on: bool,
    /// Whether it will be on after the next start.
    pub on_after_restart: bool,
}

/// Every hashboard present in this run (hashing or switched off), with
/// its saved setting for the next start.
pub(super) fn build_hashboard_switches(
    telemetry: &MinerTelemetry,
    saved_off: &[u8],
) -> Vec<HashboardSwitch> {
    let mut out: Vec<HashboardSwitch> = Vec::new();
    for board in &telemetry.boards {
        let on = board.chip_telemetry.iter().map(|c| (c.chain, true));
        let off = board.chains_off.iter().map(|&c| (c, false));
        for (chain, on) in on.chain(off) {
            if !out.iter().any(|s| s.chain == chain) {
                out.push(HashboardSwitch {
                    chain,
                    on,
                    on_after_restart: !saved_off.contains(&chain),
                });
            }
        }
    }
    out.sort_by_key(|s| s.chain);
    out
}

/// `GET /api/v1/feed` — structured JSON telemetry feed.
pub(crate) async fn get_feed(State(state): State<SharedState>) -> Json<LiveFeed> {
    let telemetry = state.miner_telemetry();
    let rebooting = state.rebooting.load(Ordering::SeqCst);
    let feed = build_live_feed(&telemetry, rebooting, &state.config_path);
    Json(feed)
}

/// `GET /metrics` — Prometheus text exposition format (0.0.4).
pub(crate) async fn get_metrics(State(state): State<SharedState>) -> Response {
    let telemetry = state.miner_telemetry();
    let rebooting = state.rebooting.load(Ordering::SeqCst);
    let feed = build_live_feed(&telemetry, rebooting, &state.config_path);
    let body = render_prometheus(&feed);

    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        body,
    )
        .into_response()
}

/// A copy of the telemetry with every per-board list in connector order
/// (J6, J7, J8), so every board list in the feed and on the page reads the
/// same way whatever order the boards reported in.
fn in_board_order(telemetry: &MinerTelemetry) -> MinerTelemetry {
    let mut t = telemetry.clone();
    for b in &mut t.boards {
        b.chip_telemetry.sort_by_key(|c| c.chain);
        b.chains_off.sort_unstable();
        if let Some(at) = &mut b.autotuner {
            at.chains.sort_by_key(|c| c.chain);
        }
    }
    t
}

/// Builds a complete [`LiveFeed`] from miner telemetry and config state.
pub fn build_live_feed(
    telemetry: &MinerTelemetry,
    rebooting: bool,
    config_path: &Path,
) -> LiveFeed {
    let telemetry = &in_board_order(telemetry);
    let (state, state_reason) = derive_miner_state(telemetry, rebooting);
    let config = read_env_config_summary(config_path);

    let fans: Vec<Fan> = telemetry
        .boards
        .iter()
        .flat_map(|b| b.fans.iter().cloned())
        .collect();

    let autotuner = telemetry.boards.iter().find_map(|b| b.autotuner.clone());
    let fan_control = telemetry.boards.iter().find_map(|b| b.fan_control.clone());
    let windows = super::hashrate_history::global_windows(std::time::Instant::now());
    let to_ths = |hs: Option<f64>| hs.map(|v| round3(v / 1e12));

    let (mut power, chain_watts) = estimate_power(telemetry, &fans);
    super::records::configure_from_config(config_path);
    // The since-boot best efficiency only counts once autotuning is finished and the
    // miner has then hashed steadily for an hour.
    super::records::observe_sustained_efficiency(
        std::time::Instant::now(),
        super::records::autotuner_stages(telemetry),
    );
    let records = super::records::global_snapshot();
    power.best_efficiency_j_per_th = records.best_efficiency_j_per_th;
    power.energy_kwh = energy_kwh_since_boot();
    let price = super::power_price::load(&super::power_price::price_path_for_config(config_path));
    power.price_usd_per_kwh = price.usd_per_kwh;
    power.price_is_default = price.is_default;
    power.cost_since_boot_usd =
        super::power_price::cost_usd(energy_wh_since_boot() / 1000.0, price.usd_per_kwh);
    power.efficiency_5m_j_per_th = windows.m5_j_per_th.map(round1);
    power.efficiency_1h_j_per_th = windows.h1_j_per_th.map(round1);
    power.efficiency_24h_j_per_th = windows.h24_j_per_th.map(round1);
    let chains = build_chain_feeds(telemetry, &chain_watts);
    let hashboards = build_hashboard_switches(telemetry, &config.chains_off);

    // The scheduler sees one source. With a fallback pool configured it is
    // the failover switch, whose jobs (and so the difficulty below) always
    // come from the active pool.
    let primary_source = telemetry.sources.first();
    let failover = crate::job_source::failover::status();
    let fallback_active = failover
        .as_ref()
        .is_some_and(|f| f.active == crate::job_source::failover::PoolRole::Fallback);
    let pool_url = match &failover {
        Some(f) if fallback_active => Some(f.fallback_url.clone()),
        _ => primary_source
            .and_then(|s| s.url.clone())
            .or_else(|| (!config.pool_url.is_empty()).then(|| config.pool_url.clone())),
    };
    let pool_name = primary_source
        .map(|s| s.name.clone())
        .unwrap_or_else(|| "none".to_string());
    let pool_connected = primary_source.is_some_and(|s| {
        s.url.is_some() && (s.difficulty.is_some() || telemetry.shares_submitted > 0)
    });
    let worker = if let Some(f) = failover.as_ref().filter(|_| fallback_active) {
        Some(f.fallback_user.clone())
    } else if !config.pool_user.is_empty() {
        Some(config.pool_user.clone())
    } else {
        std::env::var("MUJINA_POOL_USER")
            .ok()
            .filter(|v| !v.is_empty())
    };

    let hashrate_hs = current_hashrate_hs(telemetry);
    let hashrate_ths = round3(hashrate_hs as f64 / 1e12);

    LiveFeed {
        schema_version: FEED_SCHEMA_VERSION,
        state,
        state_label: state.label().to_string(),
        state_reason,
        uptime_secs: telemetry.uptime_secs,
        paused: telemetry.paused,
        hashrate_hs,
        hashrate_ths,
        hashrate_5m_ths: to_ths(windows.m5_hs),
        hashrate_1h_ths: to_ths(windows.h1_hs),
        hashrate_24h_ths: to_ths(windows.h24_hs),
        power,
        pool: PoolSummary {
            name: pool_name,
            url: pool_url,
            worker,
            connected: pool_connected,
            difficulty: primary_source.and_then(|s| s.difficulty),
            shares: SharesSummary {
                submitted: telemetry.shares_submitted,
                accepted: Some(telemetry.shares_accepted),
                rejected: Some(telemetry.shares_rejected),
                stale: Some(telemetry.shares_stale),
            },
            active: if fallback_active {
                "fallback".to_string()
            } else {
                "primary".to_string()
            },
            fallback_url: failover.as_ref().map(|f| f.fallback_url.clone()),
            fallback_worker: failover.as_ref().map(|f| f.fallback_user.clone()),
            fallback_status: failover.as_ref().map(|f| {
                if !f.fallback_has_work {
                    "disconnected"
                } else if fallback_active {
                    "active"
                } else {
                    "standby"
                }
                .to_string()
            }),
            setup_error: crate::daemon::pool_setup_error().map(str::to_string),
        },
        autotuner,
        fans,
        fan_control,
        chains,
        hashboards,
        config,
        best_share_difficulty_session: records.best_share_difficulty_session,
        best_share_difficulty_all_time: records.best_share_difficulty_all_time,
        blocks_found: records.blocks_found,
    }
}

/// Derive the top-level miner state and a concise human-readable reason.
pub fn derive_miner_state(telemetry: &MinerTelemetry, rebooting: bool) -> (MinerState, String) {
    if rebooting {
        return (
            MinerState::Rebooting,
            "Reboot requested; shutting down hashboards cleanly".to_string(),
        );
    }

    let mut max_temp_c: Option<f32> = None;
    let mut total_chains = 0usize;
    let mut running_chains = 0usize;
    let mut stopped_chain_ids: Vec<u8> = Vec::new();
    let mut high_err_chains: Vec<u8> = Vec::new();
    let mut any_fan_zero = false;
    let mut any_fan_forced_full = false;

    for board in &telemetry.boards {
        for temp in &board.temperatures {
            if let Some(t) = temp.temperature {
                let c = t.as_degrees_c();
                max_temp_c = Some(max_temp_c.map_or(c, |prev| prev.max(c)));
            }
        }
        for fan in &board.fans {
            if fan.rpm == Some(0) {
                any_fan_zero = true;
            }
            if fan.target_percent == Some(100) && fan.percent == Some(100) {
                any_fan_forced_full = true;
            }
        }
        for chain in &board.chip_telemetry {
            total_chains += 1;
            if chain.running {
                running_chains += 1;
            } else {
                stopped_chain_ids.push(chain.chain);
            }
            let valid: u64 = chain.chips.iter().map(|c| c.valid_nonces).sum();
            let hw_err: u64 = chain.chips.iter().map(|c| c.hw_errors).sum();
            if hw_err >= 10 && hw_err.saturating_mul(20) > valid.max(1) {
                high_err_chains.push(chain.chain);
            }
        }
    }

    // 0. No pool configured: the daemon starts no hashboards and no job
    // source, so report the idle setup state instead of booting or fault.
    if telemetry.sources.is_empty() && !rebooting {
        let reason = match crate::daemon::pool_setup_error() {
            Some(problem) => problem.to_string(),
            None => "No pool configured — enter a pool below to start mining".to_string(),
        };
        return (MinerState::AwaitingPoolSetup, reason);
    }

    // 1. Fault states (thermal trip, all chains stopped, persistent no-boards).
    if let Some(max_c) = max_temp_c
        && max_c >= THERMAL_FAULT_C
    {
        return (
            MinerState::Fault,
            format!("Thermal cutoff exceeded (max temp {max_c:.1} C)"),
        );
    }

    // Every board present is switched off on purpose: not a fault.
    if total_chains == 0 && telemetry.boards.iter().any(|b| !b.chains_off.is_empty()) {
        return (
            MinerState::HashboardsOff,
            "All hashboards are off. Switch one on below; it starts the next time the miner starts."
                .to_string(),
        );
    }

    if total_chains > 0 && running_chains == 0 {
        if any_fan_zero {
            return (
                MinerState::Fault,
                "Fan failure detected; all hashboards stopped".to_string(),
            );
        }
        if any_fan_forced_full || telemetry.uptime_secs >= 30 {
            return (
                MinerState::Fault,
                "All hashboards stopped (thermal or hardware fault)".to_string(),
            );
        }
        return (
            MinerState::Booting,
            "Bringing up hashboards and initializing chips".to_string(),
        );
    }

    // 2. Booting states.
    if telemetry.boards.is_empty() {
        if telemetry.uptime_secs < 120 {
            return (
                MinerState::Booting,
                "Initializing hashboards and waiting for board telemetry".to_string(),
            );
        }
        return (
            MinerState::Fault,
            "No hashboards detected after startup".to_string(),
        );
    }

    // 3. Active autotuner stages.
    for board in &telemetry.boards {
        if let Some(at) = &board.autotuner {
            if at.stage == "stage1_chain_sweep" {
                let active: Vec<String> = at
                    .chains
                    .iter()
                    .filter(|c| !c.locked)
                    .map(|c| format!("J{}", c.chain))
                    .collect();
                let detail = if active.is_empty() {
                    "Sweeping chain voltage and base clock".to_string()
                } else {
                    format!("Sweeping chain voltage/clock on {}", active.join(", "))
                };
                return (MinerState::TuningChains, detail);
            }
            if at.stage == "stage2_chip_trim" {
                let active: Vec<String> = at
                    .chains
                    .iter()
                    .filter(|c| !c.locked)
                    .map(|c| format!("J{}", c.chain))
                    .collect();
                let detail = if active.is_empty() {
                    "Trimming per-chip frequencies".to_string()
                } else {
                    format!("Trimming per-chip clocks on {}", active.join(", "))
                };
                return (MinerState::TuningChips, detail);
            }
        }
    }

    // 4. Degraded states.
    if telemetry.paused {
        return (MinerState::Degraded, "Mining is paused".to_string());
    }

    if !stopped_chain_ids.is_empty() {
        let names: Vec<String> = stopped_chain_ids.iter().map(|c| format!("J{c}")).collect();
        return (
            MinerState::Degraded,
            format!(
                "Chain {} offline ({running_chains}/{total_chains} chains running)",
                names.join(", ")
            ),
        );
    }

    if any_fan_zero {
        return (
            MinerState::Degraded,
            "Fan tachometer reads 0 RPM".to_string(),
        );
    }

    if !high_err_chains.is_empty() {
        let names: Vec<String> = high_err_chains.iter().map(|c| format!("J{c}")).collect();
        return (
            MinerState::Degraded,
            format!("Elevated HW error rate on {}", names.join(", ")),
        );
    }

    match telemetry.sources.first() {
        None => {
            return (
                MinerState::AwaitingPoolSetup,
                "No pool configured — enter a pool below to start mining".to_string(),
            );
        }
        Some(src) if src.url.is_none() => {
            return (
                MinerState::Degraded,
                "Dummy job source active (configure a pool URL to mine)".to_string(),
            );
        }
        Some(src)
            if src.difficulty.is_none()
                && telemetry.shares_submitted == 0
                && telemetry.uptime_secs >= 30 =>
        {
            return (
                MinerState::Degraded,
                "Pool disconnected or waiting for Stratum job".to_string(),
            );
        }
        _ => {}
    }

    if telemetry.hashrate == 0 {
        if telemetry.uptime_secs < 60 {
            return (
                MinerState::Booting,
                "Warming up hashboards and waiting for first shares".to_string(),
            );
        }
        return (
            MinerState::Degraded,
            "Hashboards online but reported hashrate is 0 TH/s".to_string(),
        );
    }

    // 5. Tuned settings that didn't hold after a restart. These stay on
    // the page for the whole run, until a later start holds the saved
    // profile or a fresh tune replaces it.
    if let Some(reason) = resume_warning(telemetry) {
        return (MinerState::Degraded, reason);
    }

    // 6. A chain without a measured hashrate yet: its first 30 s of
    // hashing, or its hashboard is restarting.
    if let Some(reason) = warming_up_reason(telemetry) {
        return (MinerState::WarmingUp, reason);
    }

    // 7. Hashing well below what the chip clocks should give. Only
    // measured nonces count (never power), and only chains that are on.
    let (measured_ths, expected_ths) = telemetry
        .boards
        .iter()
        .flat_map(|b| &b.chip_telemetry)
        .filter(|c| c.running)
        .fold((0.0, 0.0), |(m, e), c| {
            let ths = c.hashrate_hs.unwrap_or(0) as f64 / 1e12;
            (m + ths, e + chain_expected_ths(c))
        });
    if below_expected(measured_ths, expected_ths) {
        return (
            MinerState::Degraded,
            format!(
                "Running below expected speed: {measured_ths:.1} of about {expected_ths:.0} TH/s"
            ),
        );
    }

    // 8. Running normally.
    let reason = if total_chains > 0 {
        format!("All {total_chains} chains hashing cleanly")
    } else {
        "Hashing cleanly".to_string()
    };
    (MinerState::Running, reason)
}

/// A chain hashing under this share of its expected rate is below
/// expected speed. Wide enough that one minute of nonce noise (about 2 %
/// at S9 rates) never trips it.
const BELOW_EXPECTED_SHARE: f64 = 0.80;

/// Hashrate a chain should reach at its chip clocks, in TH/s: one hash per
/// core per clock cycle, summed over its chips.
fn chain_expected_ths(chain: &ChainChipsTelemetry) -> f64 {
    let mhz: f64 = chain.chips.iter().map(|c| f64::from(c.freq_mhz)).sum();
    mhz * crate::asic::bm1387::NUM_CORES_ON_CHIP as f64 / 1e6
}

/// Whether a measured rate is below expected speed.
fn below_expected(measured_ths: f64, expected_ths: f64) -> bool {
    expected_ths > 0.0 && measured_ths < BELOW_EXPECTED_SHARE * expected_ths
}

/// The saved-profile start-up chain status for one chain, if any.
fn resume_chain(telemetry: &MinerTelemetry, chain: u8) -> Option<&AutotunerChainStatus> {
    telemetry
        .boards
        .iter()
        .filter_map(|b| b.autotuner.as_ref())
        .flat_map(|at| &at.chains)
        .find(|c| c.chain == chain && c.resume_state.is_some())
}

/// The plain warning for chains whose saved profile didn't hold, for
/// example "Tuned settings didn't hold after restart: J7 is running at
/// 8.20 V instead of 7.95 V".
fn resume_warning(telemetry: &MinerTelemetry) -> Option<String> {
    let mut parts = Vec::new();
    let mut below_after_restarts = false;
    for at in telemetry.boards.iter().filter_map(|b| b.autotuner.as_ref()) {
        for c in &at.chains {
            let saved = c.saved_voltage_v.unwrap_or(c.voltage_v);
            match c.resume_state.as_deref() {
                Some("fallback" | "baseline") => parts.push(format!(
                    "J{} is running at {:.2} V instead of {saved:.2} V",
                    c.chain, c.voltage_v
                )),
                Some("below_expected") => {
                    below_after_restarts = true;
                    parts.push(format!(
                        "J{} is still below expected speed at {:.2} V / {} MHz after the last restart",
                        c.chain, c.voltage_v, c.base_freq_mhz
                    ));
                }
                _ => {}
            }
        }
    }
    if parts.is_empty() {
        return None;
    }
    let mut reason = format!(
        "Tuned settings didn't hold after restart: {}",
        parts.join("; ")
    );
    if below_after_restarts {
        // Software restarts are used up; this is what may still help.
        reason
            .push_str(". Turn the miner off at the wall for about a minute, then turn it back on.");
    }
    Some(reason)
}

/// Why the miner is warming up, if a running chain has no measured
/// hashrate yet, is ramping its clock up, or its hashboard is restarting.
fn warming_up_reason(telemetry: &MinerTelemetry) -> Option<String> {
    let mut restarting = Vec::new();
    let mut ramping = Vec::new();
    let mut measuring = Vec::new();
    for chain in telemetry.boards.iter().flat_map(|b| &b.chip_telemetry) {
        let state = resume_chain(telemetry, chain.chain).and_then(|c| c.resume_state.as_deref());
        if chain.running && state == Some("restarting") {
            restarting.push(format!("J{}", chain.chain));
        } else if chain.running && chain.ramping {
            ramping.push(format!("J{}", chain.chain));
        } else if chain.running && chain.hashrate_hs.is_none() {
            measuring.push(format!("J{}", chain.chain));
        }
    }
    if !restarting.is_empty() {
        return Some(format!("Restarting hashboard {}", restarting.join(", ")));
    }
    if !ramping.is_empty() {
        return Some(format!("Raising the clock on {}", ramping.join(", ")));
    }
    (!measuring.is_empty()).then(|| format!("Measuring hashrate on {}", measuring.join(", ")))
}

/// The miner's current hashrate in H/s. When the boards count their
/// verified nonces it is the sum of the running chains' own measured
/// rates, so the boards always add up to the total (a chain still in its
/// first 30 s adds 0). Otherwise it is the scheduler's estimate from
/// pool shares.
pub fn current_hashrate_hs(telemetry: &MinerTelemetry) -> u64 {
    let chains = || telemetry.boards.iter().flat_map(|b| &b.chip_telemetry);
    if !chains().any(|c| c.valid_work.is_some()) {
        return telemetry.hashrate;
    }
    chains()
        .filter(|c| c.running)
        .filter_map(|c| c.hashrate_hs)
        .sum()
}

/// Estimates wall power draw (W) and efficiency (J/TH) from live telemetry.
///
/// Uses measured `power_w` when hardware reports it; otherwise applies the
/// calibrated S9 physics model from chain voltage, chip frequencies, and fan PWM.
pub fn estimate_power(telemetry: &MinerTelemetry, fans: &[Fan]) -> (PowerSummary, Vec<(u8, f64)>) {
    let mut measured_watts = 0.0f64;
    let mut has_measured = false;
    for board in &telemetry.boards {
        for p in &board.powers {
            if let Some(w) = p.power_w
                && w.is_finite()
                && w >= 0.0
            {
                measured_watts += f64::from(w);
                has_measured = true;
            }
        }
    }

    if has_measured {
        let ths = current_hashrate_hs(telemetry) as f64 / 1e12;
        let eff = (ths > 0.001).then(|| round1(measured_watts / ths));
        return (
            PowerSummary {
                estimated: false,
                wall_watts: round1(measured_watts),
                efficiency_j_per_th: eff,
                best_efficiency_j_per_th: None,
                efficiency_5m_j_per_th: None,
                efficiency_1h_j_per_th: None,
                efficiency_24h_j_per_th: None,
                energy_kwh: 0.0,
                price_usd_per_kwh: super::power_price::DEFAULT_USD_PER_KWH,
                price_is_default: true,
                cost_since_boot_usd: 0.0,
                note: "Measured from board power telemetry".to_string(),
            },
            Vec::new(),
        );
    }

    let mut chain_dc_watts = Vec::new();
    let mut total_board_dc = 0.0f64;
    let mut any_running_chain = false;

    for board in &telemetry.boards {
        for chain in &board.chip_telemetry {
            let dc_w = estimate_chain_dc_watts(chain);
            if chain.running {
                any_running_chain = true;
            }
            total_board_dc += dc_w;
            chain_dc_watts.push((chain.chain, round1(s9_power::wall_watts(dc_w))));
        }
    }

    let fan_dc = estimate_fans_dc_watts(fans);
    let controller_dc = if telemetry.boards.is_empty() && !any_running_chain {
        0.0
    } else {
        s9_power::CONTROLLER_DC_W
    };
    let total_dc = total_board_dc + fan_dc + controller_dc;
    let wall_watts = if total_dc > 0.0 {
        round1(s9_power::wall_watts(total_dc))
    } else {
        0.0
    };

    let ths = current_hashrate_hs(telemetry) as f64 / 1e12;
    let efficiency_j_per_th = (ths > 0.001 && wall_watts > 0.0).then(|| round1(wall_watts / ths));

    (
        PowerSummary {
            estimated: true,
            wall_watts,
            efficiency_j_per_th,
            best_efficiency_j_per_th: None,
            efficiency_5m_j_per_th: None,
            efficiency_1h_j_per_th: None,
            efficiency_24h_j_per_th: None,
                energy_kwh: 0.0,
                price_usd_per_kwh: super::power_price::DEFAULT_USD_PER_KWH,
                price_is_default: true,
                cost_since_boot_usd: 0.0,
            note: "Estimated from chain voltage, chip frequency, active chip count, and fan PWM (Antminer S9 has no PSU current sensor)".to_string(),
        },
        chain_dc_watts,
    )
}

/// Estimates DC power draw (W) of a single Antminer S9 hashboard chain.
pub fn estimate_chain_dc_watts(chain: &ChainChipsTelemetry) -> f64 {
    if !chain.running || chain.voltage_v <= 0.0 || !chain.voltage_v.is_finite() {
        return 0.0;
    }
    let v = f64::from(chain.voltage_v);

    let (chip_count, sum_freq_mhz) = if !chain.chips.is_empty() {
        let count = chain.chips.len() as f64;
        let sum_f: f64 = chain
            .chips
            .iter()
            .map(|c| {
                let f = if c.freq_mhz > 0 {
                    c.freq_mhz
                } else {
                    chain.freq_mhz
                };
                f64::from(f)
            })
            .sum();
        (count, sum_f)
    } else {
        (63.0, 63.0 * f64::from(chain.freq_mhz))
    };

    s9_power::chain_dc_watts(v, chip_count, sum_freq_mhz)
}

fn estimate_fans_dc_watts(fans: &[Fan]) -> f64 {
    if fans.is_empty() {
        return 0.0;
    }
    fans.iter()
        .map(|f| {
            let pwm = f.percent.unwrap_or(0);
            if f.rpm == Some(0) && pwm == 0 {
                0.0
            } else {
                s9_power::fan_dc_watts(pwm)
            }
        })
        .sum()
}

pub(super) fn build_chain_feeds(
    telemetry: &MinerTelemetry,
    chain_watts: &[(u8, f64)],
) -> Vec<ChainFeed> {
    let mut out = Vec::new();

    for board in &telemetry.boards {
        for chain in &board.chip_telemetry {
            let pcb_temp_c = find_temp(board, &format!("j{}-pcb", chain.chain));
            let die_temp_c = find_temp(board, &format!("j{}-die", chain.chain));

            let valid_nonces: u64 = chain.chips.iter().map(|c| c.valid_nonces).sum();
            let duplicates: u64 = chain.chips.iter().map(|c| c.duplicates).sum();
            let hw_errors: u64 = chain.chips.iter().map(|c| c.hw_errors).sum();

            let auto_chain = board
                .autotuner
                .as_ref()
                .and_then(|at| at.chains.iter().find(|c| c.chain == chain.chain));

            let hashrate_ths = if chain.running {
                chain.hashrate_hs.map(|hs| round3(hs as f64 / 1e12))
            } else {
                Some(0.0)
            };

            // "Lagging" is judged on recent work: each chip's share of its
            // own expected nonces against its board's, over about the last
            // 10 minutes, starting fresh when the board is off or restarts.
            let restarting = !chain.running
                || auto_chain.and_then(|c| c.resume_state.as_deref()) == Some("restarting");
            let counters: Vec<(u64, u64)> = chain
                .chips
                .iter()
                .map(|c| (c.valid_nonces, c.expected_nonces))
                .collect();
            let recent = super::chip_recent::global_observe(
                std::time::Instant::now(),
                chain.chain,
                restarting,
                &counters,
            );

            let chips: Vec<ChipFeed> = chain
                .chips
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    let health = classify_chip_health(
                        c.freq_mhz,
                        chain.freq_mhz,
                        c.valid_nonces,
                        c.recent_duplicates,
                        c.hw_errors,
                        recent.lagging(i),
                    );
                    ChipFeed {
                        chip: c.chip,
                        freq_mhz: c.freq_mhz,
                        valid_nonces: c.valid_nonces,
                        duplicates: c.duplicates,
                        recent_duplicates: c.recent_duplicates,
                        hw_errors: c.hw_errors,
                        below_target: c.below_target,
                        expected_nonces: c.expected_nonces,
                        recent_share: recent.chips.get(i).copied().flatten().map(round3),
                        health: health.to_string(),
                    }
                })
                .collect();

            let trimmed_down = auto_chain.map_or_else(
                || {
                    chain
                        .chips
                        .iter()
                        .filter(|c| c.freq_mhz > 0 && c.freq_mhz < chain.freq_mhz)
                        .count()
                },
                |ac| ac.trimmed_down_chips,
            );
            let nudged_up = auto_chain.map_or_else(
                || {
                    chain
                        .chips
                        .iter()
                        .filter(|c| c.freq_mhz > chain.freq_mhz)
                        .count()
                },
                |ac| ac.nudged_up_chips,
            );

            let est_w = chain_watts
                .iter()
                .find(|(ch, _)| *ch == chain.chain)
                .map_or(0.0, |(_, w)| *w);

            let expected_ths = if chain.running {
                chain_expected_ths(chain)
            } else {
                0.0
            };
            let tuning = auto_chain.is_some_and(|ac| {
                ac.stage == "stage1_chain_sweep" || ac.stage == "stage2_chip_trim"
            });
            let resume_state = auto_chain.and_then(|ac| ac.resume_state.as_deref());
            let status = if !chain.running {
                "stopped"
            } else if tuning {
                "tuning"
            } else if resume_state == Some("restarting") {
                "restarting"
            } else if chain.hashrate_hs.is_none() {
                "warming_up"
            } else if resume_state == Some("below_expected")
                || below_expected(hashrate_ths.unwrap_or(0.0), expected_ths)
            {
                "below_expected"
            } else {
                "running"
            }
            .to_string();

            out.push(ChainFeed {
                board: board.name.clone(),
                chain: chain.chain,
                running: chain.running,
                status,
                voltage_v: chain.voltage_v,
                base_freq_mhz: chain.freq_mhz,
                hashrate_ths,
                estimated_watts: est_w,
                pcb_temp_c,
                die_temp_c,
                valid_nonces,
                duplicates,
                hw_errors,
                below_target: chain.below_target,
                trimmed_down_chips: trimmed_down,
                nudged_up_chips: nudged_up,
                autotuner_stage: auto_chain.map(|ac| ac.stage.clone()),
                expected_ths,
                saved_voltage_v: auto_chain.and_then(|ac| ac.saved_voltage_v),
                resume_state: resume_state.map(str::to_string),
                resume_reason: auto_chain.and_then(|ac| ac.resume_reason.clone()),
                resume_since_unix: auto_chain.and_then(|ac| ac.resume_since_unix),
                chips,
            });
        }
    }

    out
}

fn find_temp(board: &BoardTelemetry, name: &str) -> Option<f32> {
    board
        .temperatures
        .iter()
        .find(|t| t.name == name)
        .and_then(|t| t.temperature)
        .map(|t| t.as_degrees_c())
}

/// Health color of one chip in the chip matrix. `duplicates` is the
/// post-lock (recent) count, so duplicates provoked by autotune sweeps do
/// not paint a chip that is healthy now. `lagging` comes from the chip's
/// recent work ([`super::chip_recent::RecentYield::lagging`]).
fn classify_chip_health(
    freq_mhz: u32,
    base_freq_mhz: u32,
    valid_nonces: u64,
    duplicates: u64,
    hw_errors: u64,
    lagging: bool,
) -> &'static str {
    if hw_errors > 0
        || duplicates > 2
        || (valid_nonces > 0 && duplicates.saturating_mul(20) > valid_nonces)
    {
        "error"
    } else if lagging {
        "lagging"
    } else if freq_mhz > 0 && base_freq_mhz > 0 && freq_mhz != base_freq_mhz {
        "trimmed"
    } else {
        "clean"
    }
}

/// Renders [`LiveFeed`] in standard Prometheus 0.0.4 text exposition format.
pub fn render_prometheus(feed: &LiveFeed) -> String {
    let mut out = String::with_capacity(4096);

    let _ = writeln!(
        out,
        "# HELP mujina_miner_state Current operational state of the miner (1 = active)."
    );
    let _ = writeln!(out, "# TYPE mujina_miner_state gauge");
    for s in MinerState::ALL {
        let val = if feed.state == s { 1 } else { 0 };
        let _ = writeln!(out, "mujina_miner_state{{state=\"{}\"}} {val}", s.as_str());
    }

    let _ = writeln!(
        out,
        "# HELP mujina_uptime_seconds Miner daemon uptime in seconds."
    );
    let _ = writeln!(out, "# TYPE mujina_uptime_seconds counter");
    let _ = writeln!(out, "mujina_uptime_seconds {}", feed.uptime_secs);

    let _ = writeln!(
        out,
        "# HELP mujina_hashrate_hs Aggregate miner hashrate in H/s."
    );
    let _ = writeln!(out, "# TYPE mujina_hashrate_hs gauge");
    let _ = writeln!(out, "mujina_hashrate_hs {}", feed.hashrate_hs);

    let _ = writeln!(
        out,
        "# HELP mujina_hashrate_ths Aggregate miner hashrate in TH/s."
    );
    let _ = writeln!(out, "# TYPE mujina_hashrate_ths gauge");
    let _ = writeln!(out, "mujina_hashrate_ths {:.3}", feed.hashrate_ths);

    let est_label = if feed.power.estimated {
        "true"
    } else {
        "false"
    };
    let _ = writeln!(out, "# HELP mujina_power_watts Wall power draw in watts.");
    let _ = writeln!(out, "# TYPE mujina_power_watts gauge");
    let _ = writeln!(
        out,
        "mujina_power_watts{{estimated=\"{est_label}\"}} {:.1}",
        feed.power.wall_watts
    );

    if let Some(eff) = feed.power.efficiency_j_per_th {
        let _ = writeln!(
            out,
            "# HELP mujina_efficiency_j_per_th Miner efficiency in J/TH."
        );
        let _ = writeln!(out, "# TYPE mujina_efficiency_j_per_th gauge");
        let _ = writeln!(
            out,
            "mujina_efficiency_j_per_th{{estimated=\"{est_label}\"}} {:.1}",
            eff
        );
    }

    let _ = writeln!(
        out,
        "# HELP mujina_pool_connected Whether the primary pool is connected (1 = yes)."
    );
    let _ = writeln!(out, "# TYPE mujina_pool_connected gauge");
    let _ = writeln!(
        out,
        "mujina_pool_connected {}",
        if feed.pool.connected { 1 } else { 0 }
    );

    if let Some(diff) = feed.pool.difficulty {
        let _ = writeln!(
            out,
            "# HELP mujina_pool_difficulty Current Stratum share difficulty."
        );
        let _ = writeln!(out, "# TYPE mujina_pool_difficulty gauge");
        let _ = writeln!(out, "mujina_pool_difficulty {diff}");
    }

    let _ = writeln!(
        out,
        "# HELP mujina_shares_submitted_total Total shares submitted to the pool."
    );
    let _ = writeln!(out, "# TYPE mujina_shares_submitted_total counter");
    let _ = writeln!(
        out,
        "mujina_shares_submitted_total {}",
        feed.pool.shares.submitted
    );
    for (name, help, value) in [
        (
            "mujina_shares_accepted_total",
            "Shares accepted by the pool.",
            feed.pool.shares.accepted,
        ),
        (
            "mujina_shares_rejected_total",
            "Shares rejected by the pool (including stale shares).",
            feed.pool.shares.rejected,
        ),
        (
            "mujina_shares_stale_total",
            "Shares rejected by the pool as stale or for an unknown job.",
            feed.pool.shares.stale,
        ),
    ] {
        if let Some(v) = value {
            let _ = writeln!(out, "# HELP {name} {help}");
            let _ = writeln!(out, "# TYPE {name} counter");
            let _ = writeln!(out, "{name} {v}");
        }
    }

    for (window, value) in [
        ("5m", feed.hashrate_5m_ths),
        ("1h", feed.hashrate_1h_ths),
        ("24h", feed.hashrate_24h_ths),
    ] {
        if let Some(v) = value {
            let _ = writeln!(
                out,
                "# HELP mujina_hashrate_{window}_ths Rolling {window} average hashrate in TH/s."
            );
            let _ = writeln!(out, "# TYPE mujina_hashrate_{window}_ths gauge");
            let _ = writeln!(out, "mujina_hashrate_{window}_ths {v:.3}");
        }
    }

    if let Some(fc) = &feed.fan_control {
        let _ = writeln!(
            out,
            "# HELP mujina_fan_manual_mode 1 when fans run at a manual fixed duty, 0 in automatic mode."
        );
        let _ = writeln!(out, "# TYPE mujina_fan_manual_mode gauge");
        let _ = writeln!(
            out,
            "mujina_fan_manual_mode {}",
            u8::from(fc.mode == "manual")
        );
        let _ = writeln!(
            out,
            "# HELP mujina_fan_pwm_percent Fan PWM duty cycle currently applied, in percent."
        );
        let _ = writeln!(out, "# TYPE mujina_fan_pwm_percent gauge");
        let _ = writeln!(out, "mujina_fan_pwm_percent {}", fc.pwm_percent);
    }

    if !feed.fans.is_empty() {
        let _ = writeln!(out, "# HELP mujina_fan_rpm Measured fan speed in RPM.");
        let _ = writeln!(out, "# TYPE mujina_fan_rpm gauge");
        for fan in &feed.fans {
            if let Some(rpm) = fan.rpm {
                let name = escape_prom_label(&fan.name);
                let _ = writeln!(out, "mujina_fan_rpm{{fan=\"{name}\"}} {rpm}");
            }
        }
        let _ = writeln!(
            out,
            "# HELP mujina_fan_percent Fan PWM duty cycle percentage."
        );
        let _ = writeln!(out, "# TYPE mujina_fan_percent gauge");
        for fan in &feed.fans {
            if let Some(pct) = fan.percent {
                let name = escape_prom_label(&fan.name);
                let _ = writeln!(out, "mujina_fan_percent{{fan=\"{name}\"}} {pct}");
            }
        }
    }

    if !feed.chains.is_empty() {
        let _ = writeln!(
            out,
            "# HELP mujina_chain_running Whether a hashboard chain is running (1 = yes)."
        );
        let _ = writeln!(out, "# TYPE mujina_chain_running gauge");
        for ch in &feed.chains {
            let _ = writeln!(
                out,
                "mujina_chain_running{{chain=\"{}\"}} {}",
                ch.chain,
                if ch.running { 1 } else { 0 }
            );
        }

        let _ = writeln!(
            out,
            "# HELP mujina_chain_voltage_volts Configured chain voltage in volts."
        );
        let _ = writeln!(out, "# TYPE mujina_chain_voltage_volts gauge");
        for ch in &feed.chains {
            let _ = writeln!(
                out,
                "mujina_chain_voltage_volts{{chain=\"{}\"}} {:.2}",
                ch.chain, ch.voltage_v
            );
        }

        let _ = writeln!(
            out,
            "# HELP mujina_chain_freq_mhz Configured chain base PLL frequency in MHz."
        );
        let _ = writeln!(out, "# TYPE mujina_chain_freq_mhz gauge");
        for ch in &feed.chains {
            let _ = writeln!(
                out,
                "mujina_chain_freq_mhz{{chain=\"{}\"}} {}",
                ch.chain, ch.base_freq_mhz
            );
        }

        let _ = writeln!(
            out,
            "# HELP mujina_chain_temp_celsius Chain temperature sensor reading in degrees C."
        );
        let _ = writeln!(out, "# TYPE mujina_chain_temp_celsius gauge");
        for ch in &feed.chains {
            if let Some(t) = ch.pcb_temp_c {
                let _ = writeln!(
                    out,
                    "mujina_chain_temp_celsius{{chain=\"{}\",sensor=\"pcb\"}} {:.1}",
                    ch.chain, t
                );
            }
            if let Some(t) = ch.die_temp_c {
                let _ = writeln!(
                    out,
                    "mujina_chain_temp_celsius{{chain=\"{}\",sensor=\"die\"}} {:.1}",
                    ch.chain, t
                );
            }
        }

        let _ = writeln!(
            out,
            "# HELP mujina_chain_valid_nonces_total Valid nonces returned by the chain."
        );
        let _ = writeln!(out, "# TYPE mujina_chain_valid_nonces_total counter");
        for ch in &feed.chains {
            let _ = writeln!(
                out,
                "mujina_chain_valid_nonces_total{{chain=\"{}\"}} {}",
                ch.chain, ch.valid_nonces
            );
        }

        let _ = writeln!(
            out,
            "# HELP mujina_chain_duplicates_total Duplicate nonces returned by the chain."
        );
        let _ = writeln!(out, "# TYPE mujina_chain_duplicates_total counter");
        for ch in &feed.chains {
            let _ = writeln!(
                out,
                "mujina_chain_duplicates_total{{chain=\"{}\"}} {}",
                ch.chain, ch.duplicates
            );
        }

        let _ = writeln!(
            out,
            "# HELP mujina_chain_hw_errors_total Hardware errors returned by the chain."
        );
        let _ = writeln!(out, "# TYPE mujina_chain_hw_errors_total counter");
        for ch in &feed.chains {
            let _ = writeln!(
                out,
                "mujina_chain_hw_errors_total{{chain=\"{}\"}} {}",
                ch.chain, ch.hw_errors
            );
        }

        let _ = writeln!(
            out,
            "# HELP mujina_chain_estimated_watts Estimated wall-equivalent watts for the chain."
        );
        let _ = writeln!(out, "# TYPE mujina_chain_estimated_watts gauge");
        for ch in &feed.chains {
            let _ = writeln!(
                out,
                "mujina_chain_estimated_watts{{chain=\"{}\"}} {:.1}",
                ch.chain, ch.estimated_watts
            );
        }
    }

    if let Some(at) = &feed.autotuner {
        let _ = writeln!(
            out,
            "# HELP mujina_autotuner_stage Current autotuner lifecycle stage (1 = active)."
        );
        let _ = writeln!(out, "# TYPE mujina_autotuner_stage gauge");
        for stage in [
            "disabled",
            "stage1_chain_sweep",
            "stage2_chip_trim",
            "locked",
        ] {
            let active = if at.stage == stage { 1 } else { 0 };
            let _ = writeln!(out, "mujina_autotuner_stage{{stage=\"{stage}\"}} {active}");
        }
    }

    out
}

fn escape_prom_label(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

/// Largest gap between power samples that is still integrated, in seconds.
/// The sampler runs every 10 s; a longer gap (suspend, stall) is skipped
/// rather than charged at the latest wattage.
const MAX_ENERGY_DT_SECS: f64 = 60.0;

/// Watt-hours used since the daemon started, and the last sample.
#[derive(Debug, Default)]
struct EnergyMeter {
    watt_hours: f64,
    last: Option<(std::time::Instant, f64)>,
}

impl EnergyMeter {
    /// Add a power sample of `watts` taken at `now`.
    fn sample(&mut self, now: std::time::Instant, watts: Option<f64>) {
        let watts = watts.filter(|w| w.is_finite() && *w >= 0.0);
        if let (Some((last_at, last_watts)), Some(w)) = (self.last, watts) {
            let dt = now.saturating_duration_since(last_at).as_secs_f64();
            if dt > 0.0 && dt <= MAX_ENERGY_DT_SECS {
                // Trapezoidal integration between the two samples.
                self.watt_hours += (last_watts + w) / 2.0 * dt / 3600.0;
            }
        }
        // An unpowered sample breaks the interval instead of bridging it.
        self.last = watts.map(|w| (now, w));
    }
}

static ENERGY: std::sync::Mutex<EnergyMeter> = std::sync::Mutex::new(EnergyMeter {
    watt_hours: 0.0,
    last: None,
});

/// Records a power sample (W) for the energy-since-boot total.
pub fn record_energy_sample(now: std::time::Instant, watts: Option<f64>) {
    ENERGY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .sample(now, watts);
}

/// Energy used since the daemon started, in Wh, unrounded.
fn energy_wh_since_boot() -> f64 {
    ENERGY.lock().unwrap_or_else(|e| e.into_inner()).watt_hours
}

/// Energy used since the daemon started, in kWh.
pub fn energy_kwh_since_boot() -> f64 {
    (energy_wh_since_boot() / 1000.0 * 10000.0).round() / 10000.0
}

#[cfg(test)]
mod energy_tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn integrates_power_over_time_and_skips_bad_gaps() {
        let t0 = Instant::now();
        let mut m = EnergyMeter::default();
        // 720 W for one hour in 10 s steps is 720 Wh.
        for i in 0..=360 {
            m.sample(t0 + Duration::from_secs(i * 10), Some(720.0));
        }
        assert!((m.watt_hours - 720.0).abs() < 1e-6);

        // A gap longer than the limit is not charged.
        m.sample(t0 + Duration::from_secs(3600 + 600), Some(720.0));
        assert!((m.watt_hours - 720.0).abs() < 1e-6);

        // An unpowered sample breaks the interval.
        let base = 4200;
        m.sample(t0 + Duration::from_secs(base + 10), None);
        m.sample(t0 + Duration::from_secs(base + 20), Some(720.0));
        assert!((m.watt_hours - 720.0).abs() < 1e-6);

        // Trapezoid between 600 W and 800 W over 30 s is 700 W * 30 s.
        m.sample(t0 + Duration::from_secs(base + 30), Some(600.0));
        m.sample(t0 + Duration::from_secs(base + 60), Some(800.0));
        let expect = 720.0 + 660.0 * 10.0 / 3600.0 + 700.0 * 30.0 / 3600.0;
        assert!((m.watt_hours - expect).abs() < 1e-6);

        // Invalid readings are ignored.
        m.sample(t0 + Duration::from_secs(base + 70), Some(f64::NAN));
        assert!((m.watt_hours - expect).abs() < 1e-6);
    }
}

#[cfg(test)]
mod chip_health_tests {
    use super::*;
    use crate::api_client::types::{ChainChipsTelemetry, ChipTelemetry};

    fn chip(chip: u8, duplicates: u64, recent_duplicates: u64) -> ChipTelemetry {
        ChipTelemetry {
            chip,
            freq_mhz: 450,
            valid_nonces: 1_000,
            duplicates,
            recent_duplicates,
            hw_errors: 0,
            below_target: 0,
            expected_nonces: 0,
        }
    }

    /// A running board's chip list, for the order tests.
    fn running(chain: u8) -> ChainChipsTelemetry {
        ChainChipsTelemetry {
            chain,
            running: true,
            freq_mhz: 450,
            ramping: true,
            voltage_v: 8.2,
            hashrate_hs: None,
            valid_work: None,
            below_target: 0,
            chips: vec![chip(0, 0, 0)],
        }
    }

    /// Boards that report in any order, some switched off, always come
    /// out as J6, J7, J8 in every board list of the feed.
    #[test]
    fn every_board_list_in_the_feed_is_in_connector_order() {
        let cases: [(&[u8], &[u8]); 4] = [
            (&[7, 8], &[6]),
            (&[8, 6], &[7]),
            (&[8], &[7, 6]),
            (&[8, 6, 7], &[]),
        ];
        for (on, off) in cases {
            let at_chains = on
                .iter()
                .map(|&chain| AutotunerChainStatus {
                    chain,
                    ..Default::default()
                })
                .collect();
            let telemetry = MinerTelemetry {
                boards: vec![BoardTelemetry {
                    chip_telemetry: on.iter().map(|&c| running(c)).collect(),
                    chains_off: off.to_vec(),
                    autotuner: Some(AutotunerStatus {
                        chains: at_chains,
                        ..Default::default()
                    }),
                    ..Default::default()
                }],
                ..Default::default()
            };
            let sorted = in_board_order(&telemetry);
            let b = &sorted.boards[0];
            let mut want_on = on.to_vec();
            want_on.sort_unstable();
            let got: Vec<u8> = b.chip_telemetry.iter().map(|c| c.chain).collect();
            assert_eq!(got, want_on, "chains for on={on:?}");
            let got: Vec<u8> = b
                .autotuner
                .as_ref()
                .unwrap()
                .chains
                .iter()
                .map(|c| c.chain)
                .collect();
            assert_eq!(got, want_on, "autotuner chains for on={on:?}");
            let feeds = build_chain_feeds(&sorted, &[]);
            let got: Vec<u8> = feeds.iter().map(|c| c.chain).collect();
            assert_eq!(got, want_on, "chain feed for on={on:?}");
            let switches = build_hashboard_switches(&sorted, &[]);
            let got: Vec<u8> = switches.iter().map(|s| s.chain).collect();
            let mut want_all = [on, off].concat();
            want_all.sort_unstable();
            assert_eq!(got, want_all, "switches for on={on:?} off={off:?}");
            // Reason lines name the boards in the same order.
            let reason = warming_up_reason(&sorted).unwrap();
            let names: Vec<String> = want_on.iter().map(|c| format!("J{c}")).collect();
            assert_eq!(reason, format!("Raising the clock on {}", names.join(", ")));
        }
    }

    #[test]
    fn health_uses_recent_duplicates_and_totals_stay_cumulative() {
        let board = BoardTelemetry {
            chip_telemetry: vec![ChainChipsTelemetry {
                chain: 6,
                running: true,
                freq_mhz: 450,
                ramping: false,
                voltage_v: 8.0,
                hashrate_hs: None,
                valid_work: None,
                below_target: 0,
                // Chip 0 duplicated only during the sweep; chip 1 still does.
                chips: vec![chip(0, 48, 0), chip(1, 9, 5)],
            }],
            ..Default::default()
        };
        let telemetry = MinerTelemetry {
            boards: vec![board],
            ..Default::default()
        };
        let feeds = build_chain_feeds(&telemetry, &[]);
        let chips = &feeds[0].chips;
        assert_eq!(chips[0].health, "clean");
        assert_eq!(chips[1].health, "error");
        assert_eq!((chips[0].duplicates, chips[0].recent_duplicates), (48, 0));
        // The Prometheus counter keeps the cumulative, monotonic total.
        assert_eq!(feeds[0].duplicates, 57);
    }

    #[test]
    fn chain_hashrate_is_the_chains_own_measurement() {
        let chain = |chain: u8, running: bool, hashrate_hs: Option<u64>| ChainChipsTelemetry {
            chain,
            running,
            freq_mhz: 450,
            ramping: false,
            voltage_v: 8.0,
            hashrate_hs,
            valid_work: None,
            below_target: 0,
            chips: vec![chip(0, 0, 0)],
        };
        let telemetry = MinerTelemetry {
            // The board total is ignored; each chain reports its own rate.
            hashrate: 9_000_000_000_000,
            boards: vec![BoardTelemetry {
                chip_telemetry: vec![
                    chain(6, true, Some(3_210_000_000_000)),
                    chain(7, true, None),
                    chain(8, false, Some(1)),
                ],
                ..Default::default()
            }],
            ..Default::default()
        };
        let feeds = build_chain_feeds(&telemetry, &[]);
        assert_eq!(feeds[0].hashrate_ths, Some(3.21));
        assert_eq!(feeds[1].hashrate_ths, None, "still measuring");
        assert_eq!(feeds[2].hashrate_ths, Some(0.0), "stopped");
    }

    #[test]
    fn total_hashrate_is_the_sum_of_the_chains_or_the_scheduler_fallback() {
        let chain =
            |chain: u8, running: bool, hashrate_hs: Option<u64>, valid_work| ChainChipsTelemetry {
                chain,
                running,
                hashrate_hs,
                valid_work,
                ..Default::default()
            };
        let mut telemetry = MinerTelemetry {
            // The scheduler's share-based estimate.
            hashrate: 9_700_000_000_000,
            boards: vec![BoardTelemetry {
                chip_telemetry: vec![
                    chain(6, true, Some(3_400_000_000_000), Some(10)),
                    chain(7, true, Some(2_700_000_000_000), Some(10)),
                    chain(8, true, Some(3_300_000_000_000), Some(10)),
                ],
                ..Default::default()
            }],
            ..Default::default()
        };
        let feeds = build_chain_feeds(&telemetry, &[]);
        let chains_sum: f64 = feeds.iter().filter_map(|c| c.hashrate_ths).sum();
        assert_eq!(current_hashrate_hs(&telemetry), 9_400_000_000_000);
        assert!((chains_sum - 9.4).abs() < 1e-9, "the boards add up");

        // A chain still measuring and a switched-off chain add nothing.
        telemetry.boards[0].chip_telemetry[1].hashrate_hs = None;
        telemetry.boards[0].chip_telemetry[2].running = false;
        assert_eq!(current_hashrate_hs(&telemetry), 3_400_000_000_000);

        // Boards that do not count their nonces keep the scheduler's value.
        for c in &mut telemetry.boards[0].chip_telemetry {
            c.valid_work = None;
        }
        assert_eq!(current_hashrate_hs(&telemetry), 9_700_000_000_000);
        telemetry.boards.clear();
        assert_eq!(current_hashrate_hs(&telemetry), 9_700_000_000_000);
    }

    #[test]
    fn a_board_ramping_its_clock_is_warming_up_not_below_expected() {
        let chain = |chain: u8, ramping: bool| ChainChipsTelemetry {
            chain,
            running: true,
            freq_mhz: if ramping { 350 } else { 450 },
            ramping,
            voltage_v: 8.2,
            // Measured, but under the expected rate for 450 MHz.
            hashrate_hs: Some(1_000_000_000_000),
            valid_work: None,
            below_target: 0,
            chips: vec![chip(0, 0, 0)],
        };
        let telemetry = |ramping: bool| MinerTelemetry {
            boards: vec![BoardTelemetry {
                chip_telemetry: vec![chain(6, false), chain(8, ramping)],
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(
            warming_up_reason(&telemetry(true)).as_deref(),
            Some("Raising the clock on J8")
        );
        assert_eq!(warming_up_reason(&telemetry(false)), None);
    }
}
