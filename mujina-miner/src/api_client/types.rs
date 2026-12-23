//! API data transfer objects.
//!
//! These types define the API contract shared between the server and
//! clients (CLI, TUI). See `docs/api.md` (at the repository root)
//! for the full API contract documentation, including conventions
//! for null values and units.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::types::Temperature;

/// Full miner telemetry snapshot.
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct MinerTelemetry {
    pub uptime_secs: u64,
    /// Aggregate hashrate in hashes per second.
    pub hashrate: u64,
    pub shares_submitted: u64,
    /// Shares accepted by the pool.
    #[serde(default)]
    pub shares_accepted: u64,
    /// Shares rejected by the pool (including stale shares).
    #[serde(default)]
    pub shares_rejected: u64,
    /// Shares rejected by the pool as stale or for an unknown job.
    #[serde(default)]
    pub shares_stale: u64,
    pub paused: bool,
    pub boards: Vec<BoardTelemetry>,
    pub sources: Vec<SourceTelemetry>,
}

/// Board telemetry snapshot.
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct BoardTelemetry {
    /// URL-friendly identifier (e.g. "bitaxe-e2f56f9b").
    pub name: String,
    pub model: String,
    pub serial: Option<String>,
    pub fans: Vec<Fan>,
    pub temperatures: Vec<TemperatureSensor>,
    pub powers: Vec<PowerMeasurement>,
    pub threads: Vec<ThreadTelemetry>,
    /// Optional per-chain, per-chip counters exposed via `GET /api/v0/boards/{name}/chips`.
    /// Omitted from the summary board payload to keep `/miner` and `/boards` compact.
    #[serde(skip)]
    #[schema(ignore)]
    pub chip_telemetry: Vec<ChainChipsTelemetry>,
    /// Optional autotuner status snapshot (populated on boards with an active autotuner).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autotuner: Option<AutotunerStatus>,
    /// Fan control mode and duty cycle on boards with controllable fans.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fan_control: Option<FanControlStatus>,
    /// Hashboards present but switched off for this run (held unpowered).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chains_off: Vec<u8>,
}

/// Fan control mode and current duty cycle.
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema, PartialEq)]
pub struct FanControlStatus {
    /// "auto" (closed-loop thermal control) or "manual" (fixed duty).
    pub mode: String,
    /// Manual target duty in percent; null in automatic mode.
    pub manual_percent: Option<u8>,
    /// Duty cycle currently applied to the fans, in percent.
    pub pwm_percent: u8,
    /// True while a safety override (fault or over-temperature) forces the fans to full speed.
    pub safety_override: bool,
    /// Lowest manual duty accepted, in percent.
    pub min_manual_percent: u8,
    /// Highest manual duty accepted, in percent.
    pub max_manual_percent: u8,
}

/// Board-level autotuner status exposed on board telemetry.
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct AutotunerStatus {
    /// Configured startup policy ("off", "auto", "force").
    pub mode: String,
    /// Optimization objective ("efficiency", "balanced").
    pub profile_mode: String,
    /// Current lifecycle stage ("disabled", "resuming", "stage1_chain_sweep", "stage2_chip_trim", "locked").
    pub stage: String,
    /// Path to the persisted autotuner profile, if autotuning is enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_path: Option<String>,
    /// True if startup loaded and locked an existing saved profile.
    pub profile_loaded: bool,
    /// True if the autotuner converged and saved a profile during this run.
    pub profile_saved: bool,
    /// Unix epoch seconds when the saved profile in use was created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_created_unix: Option<u64>,
    /// Per-chain autotuner state.
    pub chains: Vec<AutotunerChainStatus>,
}

/// Per-chain autotuner status.
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct AutotunerChainStatus {
    pub chain: u8,
    pub stage: String,
    pub voltage_v: f32,
    pub base_freq_mhz: u32,
    pub trimmed_down_chips: usize,
    pub nudged_up_chips: usize,
    pub locked: bool,
    /// Start-up with a saved profile: this chain's saved voltage in volts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved_voltage_v: Option<f32>,
    /// Start-up with a saved profile: "walking" (still reaching it),
    /// "restarting" (its hashboard is being restarted), "held" (running
    /// it), "fallback" (running at 8.00 V instead), "baseline" (back on the
    /// configured settings) or "below_expected" (below expected speed on
    /// the configured voltage after its restarts). The last three mean the
    /// tuned settings didn't hold and stay set for the run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_state: Option<String>,
    /// Why the start-up stopped short of the saved profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_reason: Option<String>,
    /// Unix seconds when `resume_state` last changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_since_unix: Option<u64>,
}

/// Per-chain chip telemetry snapshot.
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct ChainChipsTelemetry {
    /// Hashboard connector number (e.g. 6, 7, 8 on an Antminer S9).
    pub chain: u8,
    pub running: bool,
    /// Chain broadcast PLL frequency in MHz.
    pub freq_mhz: u32,
    /// The board is in its start ramp: the clock is being stepped up to
    /// the configured one after a start or a restart.
    #[serde(default)]
    pub ramping: bool,
    /// Configured chain voltage in volts (0.0 when stopped).
    pub voltage_v: f32,
    /// Hashrate measured from this chain's own verified nonces over the
    /// last minute, in hashes per second. None while the chain is not
    /// hashing or has hashed for less than 30 s, so a short, noisy
    /// estimate is never shown.
    #[serde(default)]
    pub hashrate_hs: Option<u64>,
    /// Running total of this chain's verified work in difficulty-1 units
    /// (2^32 hashes each) since its hash thread started. Each valid nonce
    /// adds the chip ticket difficulty in force when it was found;
    /// duplicates and hardware errors add nothing. None for boards that do
    /// not count their nonces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_work: Option<u64>,
    /// Nonces below the chip ticket target on all of this chain's chips
    /// since its hash thread started (the sum of the chips' `below_target`).
    /// They never count toward the hashrate.
    #[serde(default)]
    pub below_target: u64,
    pub chips: Vec<ChipTelemetry>,
}

/// Per-chip telemetry counters.
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct ChipTelemetry {
    /// Linear chip index on the chain (0-based).
    pub chip: u8,
    /// Effective chip PLL frequency in MHz.
    pub freq_mhz: u32,
    pub valid_nonces: u64,
    /// Duplicate nonces since the daemon started (monotonic).
    pub duplicates: u64,
    /// Duplicate nonces since the autotuner last locked its profile (since
    /// start when autotuning is off). Autotune sweeps provoke duplicates on
    /// purpose; this count leaves them out.
    #[serde(default)]
    pub recent_duplicates: u64,
    pub hw_errors: u64,
    pub below_target: u64,
    /// Valid nonces this chip should have returned, accumulated over its
    /// actual hashing time from its clock and the ticket difficulty in
    /// force, and starting from zero together with `valid_nonces`. Subtract
    /// two snapshots and compare the difference with the `valid_nonces`
    /// difference to get the chip's yield over that span.
    #[serde(default)]
    pub expected_nonces: u64,
}

/// Fan status.
#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
pub struct Fan {
    pub name: String,
    /// Measured RPM, or null if the tachometer read failed.
    pub rpm: Option<u32>,
    /// Measured duty cycle, or null if the read failed.
    pub percent: Option<u8>,
    /// Target duty cycle, or null if the fan is in automatic mode.
    pub target_percent: Option<u8>,
}

/// Temperature sensor reading.
#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
pub struct TemperatureSensor {
    pub name: String,
    #[serde(rename = "temperature_c")]
    #[schema(value_type = Option<f32>)]
    pub temperature: Option<Temperature>,
}

/// Voltage, current, and power from a single measurement point.
#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
pub struct PowerMeasurement {
    pub name: String,
    pub voltage_v: Option<f32>,
    pub current_a: Option<f32>,
    pub power_w: Option<f32>,
}

/// Per-thread telemetry.
#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
pub struct ThreadTelemetry {
    pub name: String,
    /// Hashrate in hashes per second.
    pub hashrate: u64,
    pub is_active: bool,
}

/// Writable fields for `PATCH /api/v0/miner`.
///
/// All fields are optional; only those present in the request body are
/// applied. Read-only fields like `uptime_secs` and `hashrate` are not
/// included and cannot be set.
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MinerPatchRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paused: Option<bool>,
}

/// Request body for setting a fan's target duty cycle.
#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SetFanTargetRequest {
    /// Target duty cycle percentage (0--100), or null for automatic control.
    pub target_percent: Option<u8>,
}

/// Job source telemetry.
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct SourceTelemetry {
    pub name: String,
    /// Connection URL (e.g. "stratum+tcp://pool:3333"), if applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Current share difficulty set by the source.
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_opt_f64_as_integer_when_whole"
    )]
    pub difficulty: Option<f64>,
}

/// Serialize an `Option<f64>` so that whole numbers appear without a
/// fractional part (e.g. `2328` instead of `2328.0`).
fn serialize_opt_f64_as_integer_when_whole<S: serde::Serializer>(
    value: &Option<f64>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match value {
        None => serializer.serialize_none(),
        Some(v) if v.fract() == 0.0 && v.is_finite() => serializer.serialize_i64(*v as i64),
        Some(v) => serializer.serialize_f64(*v),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_difficulty_serializes_as_integer() {
        let source = SourceTelemetry {
            difficulty: Some(2048.0),
            ..Default::default()
        };
        let json: serde_json::Value = serde_json::to_value(&source).unwrap();
        assert!(
            json["difficulty"].is_u64(),
            "expected integer, got {}",
            json["difficulty"]
        );
    }

    #[test]
    fn fractional_difficulty_serializes_as_float() {
        let source = SourceTelemetry {
            difficulty: Some(2048.5),
            ..Default::default()
        };
        let json: serde_json::Value = serde_json::to_value(&source).unwrap();
        assert!(
            json["difficulty"].is_f64(),
            "expected float, got {}",
            json["difficulty"]
        );
    }
}
