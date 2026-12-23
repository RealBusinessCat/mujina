//! HTTP API server, embedded status UI, and live telemetry feeds.
//!
//! Implements the REST API, bare-bones embedded status UI (`GET /`),
//! JSON data feed (`GET /api/v1/feed`), Prometheus metrics (`GET /metrics`),
//! and hardened configuration/reboot endpoints. Built on Axum, binds to
//! localhost only by default.

pub mod autotune_reset;
pub mod chip_recent;
pub mod commands;
pub mod control;
pub mod fan_control;
pub mod feed;
pub mod hashrate_history;
pub mod power_price;
pub mod records;
mod registry;
mod server;
mod ui;
mod v0;

pub use control::{config_path_from_env, system_reboot_hook};
pub use registry::BoardRegistration;
pub use server::{ApiConfig, serve};
