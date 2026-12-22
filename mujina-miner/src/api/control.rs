//! Hardened configuration update (`POST /api/v1/config`) and graceful reboot
//! (`POST /api/v1/reboot`) endpoints.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};

use super::{feed::ConfigSummary, server::SharedState};
use crate::tracing::prelude::*;

/// Default env file path on the Antminer S9 SD/NAND image.
pub const DEFAULT_CONFIG_PATH: &str = "/boot/mujina.env";

const MAX_POOL_URL_LEN: usize = 256;
const MAX_POOL_USER_LEN: usize = 128;
const MAX_POOL_PASS_LEN: usize = 128;

/// Injectable callback invoked after graceful shutdown completes on reboot.
pub type RebootHook = Arc<dyn Fn() + Send + Sync>;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Request body for `POST /api/v1/config`.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigUpdateRequest {
    pub pool_url: String,
    pub pool_user: String,
    #[serde(default)]
    pub pool_pass: Option<String>,
    pub autotune: String,
    /// Fallback pool URL: omitted keeps the saved fallback, empty clears it.
    #[serde(default)]
    pub fallback_pool_url: Option<String>,
    /// Fallback worker; empty uses the primary worker.
    #[serde(default)]
    pub fallback_pool_user: Option<String>,
    /// Fallback password; omitted or empty keeps the saved one.
    #[serde(default)]
    pub fallback_pool_pass: Option<String>,
}

/// Response body for `POST /api/v1/config`.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ConfigUpdateResponse {
    pub saved: bool,
    pub restart_required: bool,
    pub config_path: String,
    pub message: String,
}

/// Request body for `POST /api/v1/reboot`.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RebootRequest {
    pub confirm: bool,
}

/// Response body for `POST /api/v1/reboot`.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RebootResponse {
    pub rebooting: bool,
    pub message: String,
}

/// Standard JSON error body.
#[derive(Clone, Debug, Deserialize, Serialize)]
struct ApiErrorBody {
    error: String,
}

/// Resolve the active env config path from `MUJINA_CONFIG_PATH` or default.
pub fn config_path_from_env() -> PathBuf {
    match std::env::var("MUJINA_CONFIG_PATH") {
        Ok(v) if !v.trim().is_empty() => PathBuf::from(v.trim()),
        _ => PathBuf::from(DEFAULT_CONFIG_PATH),
    }
}

/// Default production reboot hook: executes `/sbin/reboot` (or `reboot` on PATH)
/// with no shell interpolation.
pub fn system_reboot_hook() -> RebootHook {
    Arc::new(|| {
        info!("Executing system reboot.");
        let status = std::process::Command::new("/sbin/reboot")
            .status()
            .or_else(|_| std::process::Command::new("reboot").status());
        if let Err(e) = status {
            error!(error = %e, "Failed to invoke system reboot command.");
        }
    })
}

/// `POST /api/v1/config` — validate and atomically save pool & autotune settings.
pub(crate) async fn post_config(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Json(req): Json<ConfigUpdateRequest>,
) -> Response {
    if !has_same_origin_header(&headers) {
        return error_response(
            StatusCode::FORBIDDEN,
            "Same-origin Origin or Referer header required",
        );
    }

    let validated = match validate_config_update(&req) {
        Ok(v) => v,
        Err(msg) => return error_response(StatusCode::BAD_REQUEST, msg),
    };

    if let Err(e) = update_env_file_atomic(&state.config_path, &validated) {
        error!(path = %state.config_path.display(), error = %e, "Failed to save config file.");
        return error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to save configuration file",
        );
    }

    info!(
        path = %state.config_path.display(),
        pool_url = %validated.pool_url,
        autotune = %validated.autotune,
        "Saved miner configuration via web UI."
    );

    (
        StatusCode::OK,
        Json(ConfigUpdateResponse {
            saved: true,
            restart_required: true,
            config_path: state.config_path.display().to_string(),
            message: "Configuration saved. Reboot the miner to apply changes.".to_string(),
        }),
    )
        .into_response()
}

/// `POST /api/v1/reboot` — confirm, shut down hashboards cleanly, and reboot.
pub(crate) async fn post_reboot(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Json(req): Json<RebootRequest>,
) -> Response {
    if !has_same_origin_header(&headers) {
        return error_response(
            StatusCode::FORBIDDEN,
            "Same-origin Origin or Referer header required",
        );
    }

    if !req.confirm {
        return error_response(
            StatusCode::BAD_REQUEST,
            "Reboot requires {\"confirm\": true}",
        );
    }

    let already_rebooting = state.rebooting.swap(true, Ordering::SeqCst);
    if !already_rebooting {
        info!("Graceful reboot requested via API.");
        let shutdown = state.shutdown.clone();
        let hook = state.reboot_hook.clone();
        let run_hook_directly = state.invoke_reboot_hook_on_cancel;
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            shutdown.cancel();
            if run_hook_directly {
                hook();
            }
        });
    }

    (
        StatusCode::ACCEPTED,
        Json(RebootResponse {
            rebooting: true,
            message: "Shutting down hashboards cleanly and rebooting.".to_string(),
        }),
    )
        .into_response()
}

fn error_response(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(ApiErrorBody { error: msg.into() })).into_response()
}

/// Require an explicit `Origin` or `Referer` header whose authority matches `Host`.
fn has_same_origin_header(headers: &HeaderMap) -> bool {
    let Some(req_host) = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|h| !h.is_empty())
    else {
        return false;
    };

    if let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        return extract_authority(origin).is_some_and(|a| a.eq_ignore_ascii_case(req_host));
    }

    if let Some(referer) = headers.get(header::REFERER).and_then(|v| v.to_str().ok()) {
        return extract_authority(referer).is_some_and(|a| a.eq_ignore_ascii_case(req_host));
    }

    false
}

fn extract_authority(url: &str) -> Option<&str> {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    Some(authority)
}

/// Validated configuration update ready for atomic persistence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidatedConfig {
    pub pool_url: String,
    pub pool_user: String,
    pub pool_pass: Option<String>,
    pub autotune: String,
    pub fallback: FallbackUpdate,
}

/// Requested change to the fallback pool settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FallbackUpdate {
    /// Leave any saved fallback pool as it is.
    Unchanged,
    /// Remove the fallback pool (URL, worker and password).
    Clear,
    /// Save this fallback pool; a None password keeps the saved one.
    Set {
        url: String,
        user: String,
        pass: Option<String>,
    },
}

/// Validate all config fields against strict OWASP allowlists.
pub fn validate_config_update(req: &ConfigUpdateRequest) -> Result<ValidatedConfig, &'static str> {
    let pool_url = req.pool_url.trim();
    validate_pool_url(pool_url)?;

    let pool_user = req.pool_user.trim();
    validate_pool_user(pool_user)?;

    let pool_pass = match req.pool_pass.as_deref() {
        None | Some("") => None,
        Some(raw) => {
            validate_pool_pass(raw)?;
            Some(raw.to_string())
        }
    };

    let autotune = req.autotune.trim().to_ascii_lowercase();
    if !matches!(autotune.as_str(), "off" | "auto" | "force") {
        return Err("autotune must be one of: off, auto, force");
    }

    let fallback = match req.fallback_pool_url.as_deref().map(str::trim) {
        None => FallbackUpdate::Unchanged,
        Some("") => FallbackUpdate::Clear,
        Some(url) => {
            validate_pool_url(url)
                .map_err(|_| "fallback_pool_url is invalid (stratum+tcp://host:port)")?;
            if url == pool_url {
                return Err("fallback_pool_url must differ from pool_url");
            }
            let user = match req.fallback_pool_user.as_deref().map(str::trim) {
                None | Some("") => pool_user.to_string(),
                Some(u) => {
                    validate_pool_user(u).map_err(|_| "fallback_pool_user is invalid")?;
                    u.to_string()
                }
            };
            let pass = match req.fallback_pool_pass.as_deref() {
                None | Some("") => None,
                Some(raw) => {
                    validate_pool_pass(raw).map_err(|_| "fallback_pool_pass is invalid")?;
                    Some(raw.to_string())
                }
            };
            FallbackUpdate::Set {
                url: url.to_string(),
                user,
                pass,
            }
        }
    };

    Ok(ValidatedConfig {
        pool_url: pool_url.to_string(),
        pool_user: pool_user.to_string(),
        pool_pass,
        autotune,
        fallback,
    })
}

fn has_forbidden_chars(s: &str) -> bool {
    s.chars().any(|c| {
        c.is_control()
            || matches!(
                c,
                ';' | '|'
                    | '&'
                    | '$'
                    | '`'
                    | '\''
                    | '"'
                    | '\\'
                    | '<'
                    | '>'
                    | '('
                    | ')'
                    | '\n'
                    | '\r'
            )
    })
}

fn validate_pool_url(url: &str) -> Result<(), &'static str> {
    if url.is_empty() || url.len() > MAX_POOL_URL_LEN {
        return Err("pool_url must be between 1 and 256 characters");
    }
    if has_forbidden_chars(url) || url.chars().any(char::is_whitespace) {
        return Err("pool_url contains forbidden characters");
    }
    let rest = url
        .strip_prefix("stratum+tcp://")
        .or_else(|| url.strip_prefix("stratum2+tcp://"))
        .ok_or("pool_url must start with stratum+tcp:// or stratum2+tcp://")?;

    if rest.contains('/') || rest.contains('?') || rest.contains('#') || rest.contains('@') {
        return Err("pool_url must be scheme://host:port with no path or credentials");
    }

    let (host, port_str) = if let Some(after_bracket) = rest.strip_prefix('[') {
        let (ipv6, port_part) = after_bracket
            .split_once("]:")
            .ok_or("pool_url IPv6 host must be [addr]:port")?;
        if ipv6.is_empty() || !ipv6.chars().all(|c| c.is_ascii_hexdigit() || c == ':') {
            return Err("pool_url contains invalid IPv6 host");
        }
        (ipv6, port_part)
    } else {
        let (h, p) = rest
            .rsplit_once(':')
            .ok_or("pool_url must include a numeric :port")?;
        if h.is_empty()
            || h.starts_with('.')
            || h.ends_with('.')
            || h.contains("..")
            || !h
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
        {
            return Err("pool_url contains invalid host");
        }
        (h, p)
    };

    if host.is_empty() {
        return Err("pool_url host cannot be empty");
    }
    let port: u16 = port_str
        .parse()
        .map_err(|_| "pool_url port must be a valid TCP port (1-65535)")?;
    if port == 0 {
        return Err("pool_url port must be between 1 and 65535");
    }

    Ok(())
}

fn validate_pool_user(user: &str) -> Result<(), &'static str> {
    if user.is_empty() || user.len() > MAX_POOL_USER_LEN {
        return Err("pool_user must be between 1 and 128 characters");
    }
    if has_forbidden_chars(user) || user.chars().any(char::is_whitespace) {
        return Err("pool_user contains forbidden characters");
    }
    if !user
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':' | '@' | '/' | '+'))
    {
        return Err("pool_user contains unsupported characters");
    }
    Ok(())
}

fn validate_pool_pass(pass: &str) -> Result<(), &'static str> {
    if pass.len() > MAX_POOL_PASS_LEN {
        return Err("pool_pass must be at most 128 characters");
    }
    if has_forbidden_chars(pass) || pass.chars().any(char::is_whitespace) {
        return Err("pool_pass contains forbidden characters");
    }
    if !pass.chars().all(|c| c.is_ascii_graphic()) {
        return Err("pool_pass must contain printable ASCII characters only");
    }
    Ok(())
}

/// Read non-sensitive config summary from the env file (falling back to process env).
/// Never returns the pool password value.
pub fn read_env_config_summary(path: &Path) -> ConfigSummary {
    let mut pool_url = String::new();
    let mut pool_user = String::new();
    let mut pool_password_set = false;
    let mut autotune = String::new();
    let mut fallback_pool_url = String::new();
    let mut fallback_pool_user = String::new();
    let mut fallback_pool_password_set = false;

    if let Ok(contents) = fs::read_to_string(path) {
        for raw_line in contents.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let key = k.trim();
            let val = strip_quotes(v.trim());
            match key {
                "MUJINA_POOL_URL" => pool_url = val.to_string(),
                "MUJINA_POOL_USER" => pool_user = val.to_string(),
                "MUJINA_POOL_PASS" => pool_password_set = !val.is_empty(),
                "MUJINA_S9_AUTOTUNE" => autotune = val.to_string(),
                "MUJINA_FALLBACK_POOL_URL" => fallback_pool_url = val.to_string(),
                "MUJINA_FALLBACK_POOL_USER" => fallback_pool_user = val.to_string(),
                "MUJINA_FALLBACK_POOL_PASS" => fallback_pool_password_set = !val.is_empty(),
                _ => {}
            }
        }
    }

    if pool_url.is_empty()
        && let Ok(v) = std::env::var("MUJINA_POOL_URL")
    {
        pool_url = v;
    }
    if pool_user.is_empty()
        && let Ok(v) = std::env::var("MUJINA_POOL_USER")
    {
        pool_user = v;
    }
    if !pool_password_set && let Ok(v) = std::env::var("MUJINA_POOL_PASS") {
        pool_password_set = !v.is_empty();
    }
    if autotune.is_empty() {
        autotune = std::env::var("MUJINA_S9_AUTOTUNE").unwrap_or_else(|_| "off".to_string());
    }

    ConfigSummary {
        pool_url,
        pool_user,
        pool_password_set,
        autotune,
        fallback_pool_url,
        fallback_pool_user,
        fallback_pool_password_set,
        config_path: path.display().to_string(),
    }
}

fn strip_quotes(s: &str) -> &str {
    if let Some(inner) = s.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
        inner
    } else if let Some(inner) = s.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')) {
        inner
    } else {
        s
    }
}

/// Atomically update `MUJINA_POOL_URL`, `MUJINA_POOL_USER`, `MUJINA_S9_AUTOTUNE`,
/// optionally `MUJINA_POOL_PASS`, and the `MUJINA_FALLBACK_POOL_*` keys in `path`,
/// preserving all other keys and comments.
pub fn update_env_file_atomic(path: &Path, cfg: &ValidatedConfig) -> std::io::Result<()> {
    let existing = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };

    let mut out_lines: Vec<String> = Vec::new();
    let mut seen_url = false;
    let mut seen_user = false;
    let mut seen_pass = false;
    let mut seen_autotune = false;
    let mut seen_fb_url = false;
    let mut seen_fb_user = false;
    let mut seen_fb_pass = false;

    for raw_line in existing.lines() {
        let trimmed = raw_line.trim();
        if !trimmed.is_empty()
            && !trimmed.starts_with('#')
            && let Some((k, _)) = trimmed.split_once('=')
        {
            match k.trim() {
                "MUJINA_POOL_URL" => {
                    if !seen_url {
                        out_lines.push(format!("MUJINA_POOL_URL={}", cfg.pool_url));
                        seen_url = true;
                    }
                    continue;
                }
                "MUJINA_POOL_USER" => {
                    if !seen_user {
                        out_lines.push(format!("MUJINA_POOL_USER={}", cfg.pool_user));
                        seen_user = true;
                    }
                    continue;
                }
                "MUJINA_POOL_PASS" => {
                    if !seen_pass {
                        if let Some(ref p) = cfg.pool_pass {
                            out_lines.push(format!("MUJINA_POOL_PASS={p}"));
                        } else {
                            out_lines.push(raw_line.to_string());
                        }
                        seen_pass = true;
                    }
                    continue;
                }
                "MUJINA_S9_AUTOTUNE" => {
                    if !seen_autotune {
                        out_lines.push(format!("MUJINA_S9_AUTOTUNE={}", cfg.autotune));
                        seen_autotune = true;
                    }
                    continue;
                }
                key @ ("MUJINA_FALLBACK_POOL_URL"
                | "MUJINA_FALLBACK_POOL_USER"
                | "MUJINA_FALLBACK_POOL_PASS") => {
                    let seen = match key {
                        "MUJINA_FALLBACK_POOL_URL" => &mut seen_fb_url,
                        "MUJINA_FALLBACK_POOL_USER" => &mut seen_fb_user,
                        _ => &mut seen_fb_pass,
                    };
                    if *seen {
                        continue;
                    }
                    *seen = true;
                    match &cfg.fallback {
                        FallbackUpdate::Unchanged => out_lines.push(raw_line.to_string()),
                        FallbackUpdate::Clear => {}
                        FallbackUpdate::Set { url, user, pass } => match key {
                            "MUJINA_FALLBACK_POOL_URL" => {
                                out_lines.push(format!("{key}={url}"));
                            }
                            "MUJINA_FALLBACK_POOL_USER" => {
                                out_lines.push(format!("{key}={user}"));
                            }
                            _ => match pass {
                                Some(p) => out_lines.push(format!("{key}={p}")),
                                None => out_lines.push(raw_line.to_string()),
                            },
                        },
                    }
                    continue;
                }
                _ => {}
            }
        }
        out_lines.push(raw_line.to_string());
    }

    if !seen_url {
        out_lines.push(format!("MUJINA_POOL_URL={}", cfg.pool_url));
    }
    if !seen_user {
        out_lines.push(format!("MUJINA_POOL_USER={}", cfg.pool_user));
    }
    if !seen_pass && let Some(ref p) = cfg.pool_pass {
        out_lines.push(format!("MUJINA_POOL_PASS={p}"));
    }
    if !seen_autotune {
        out_lines.push(format!("MUJINA_S9_AUTOTUNE={}", cfg.autotune));
    }
    if let FallbackUpdate::Set { url, user, pass } = &cfg.fallback {
        if !seen_fb_url {
            out_lines.push(format!("MUJINA_FALLBACK_POOL_URL={url}"));
        }
        if !seen_fb_user {
            out_lines.push(format!("MUJINA_FALLBACK_POOL_USER={user}"));
        }
        if !seen_fb_pass && let Some(p) = pass {
            out_lines.push(format!("MUJINA_FALLBACK_POOL_PASS={p}"));
        }
    }

    let mut content = out_lines.join("\n");
    if !content.is_empty() {
        content.push('\n');
    }

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    if !parent.as_os_str().is_empty() {
        fs::create_dir_all(parent)?;
    }

    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("mujina.env");
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)?;

    let write_result = (|| -> std::io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }

        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        drop(file);

        fs::rename(&tmp_path, path)
    })();
    if write_result.is_err() {
        // Never leave a stray temp file (which may hold pool settings) behind.
        let _ = fs::remove_file(&tmp_path);
    }
    write_result?;

    if let Ok(dir) = fs::File::open(parent) {
        let _ = dir.sync_all();
    }

    Ok(())
}

/// Request body for POST /api/v1/fan.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FanModeUpdateRequest {
    /// "auto" or "manual".
    pub mode: String,
    /// Manual duty in percent (required for "manual", rejected for "auto").
    #[serde(default)]
    pub percent: Option<u8>,
}

/// Response body for POST /api/v1/fan.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct FanModeUpdateResponse {
    pub applied: bool,
    pub mode: String,
    pub percent: Option<u8>,
    pub clamped: bool,
    pub message: String,
}

/// Lowest manual duty the UI may request, in percent.
pub const MIN_REQUESTED_MANUAL_PERCENT: u8 = 10;

/// Validate a fan mode request.
///
/// Manual duties from MIN_REQUESTED_MANUAL_PERCENT to 100 are accepted;
/// values below the firmware floor are raised to that floor (safely
/// clamped) rather than applied as-is.
pub fn validate_fan_mode(
    req: &FanModeUpdateRequest,
) -> Result<(super::fan_control::FanModeRequest, bool), String> {
    use super::fan_control::{FanModeRequest, MAX_MANUAL_PERCENT, MIN_MANUAL_PERCENT};
    match req.mode.trim().to_ascii_lowercase().as_str() {
        "auto" => {
            if req.percent.is_some() {
                return Err("percent is only allowed with mode \"manual\"".to_string());
            }
            Ok((FanModeRequest::Auto, false))
        }
        "manual" => {
            let Some(p) = req.percent else {
                return Err("manual mode requires percent".to_string());
            };
            if !(MIN_REQUESTED_MANUAL_PERCENT..=MAX_MANUAL_PERCENT).contains(&p) {
                return Err(format!(
                    "percent must be between {MIN_REQUESTED_MANUAL_PERCENT} and {MAX_MANUAL_PERCENT}"
                ));
            }
            let applied = p.max(MIN_MANUAL_PERCENT);
            Ok((FanModeRequest::Manual(applied), applied != p))
        }
        _ => Err("mode must be \"auto\" or \"manual\"".to_string()),
    }
}

/// POST /api/v1/fan: switch live fan control between automatic and manual.
///
/// The change applies on the board's next monitor tick and lasts until the
/// next change or a restart. Safety protections (thermal cutoff, fan
/// failure, and the over-temperature override in manual mode) stay active.
pub(crate) async fn post_fan(
    State(_state): State<SharedState>,
    headers: HeaderMap,
    Json(req): Json<FanModeUpdateRequest>,
) -> Response {
    use super::fan_control::{self, FanModeRequest};

    if !has_same_origin_header(&headers) {
        return error_response(
            StatusCode::FORBIDDEN,
            "Same-origin Origin or Referer header required",
        );
    }

    let (request, clamped) = match validate_fan_mode(&req) {
        Ok(v) => v,
        Err(msg) => return error_response(StatusCode::BAD_REQUEST, msg),
    };

    fan_control::request(request);

    let (mode, percent, message) = match request {
        FanModeRequest::Auto => (
            "auto",
            None,
            "Fan control set to automatic (closed-loop thermal control).".to_string(),
        ),
        FanModeRequest::Manual(p) => (
            "manual",
            Some(p),
            if clamped {
                format!(
                    "Manual fan speed raised to the safe minimum of {p}% (applies within a few seconds)."
                )
            } else {
                format!("Manual fan speed set to {p}% (applies within a few seconds).")
            },
        ),
    };
    info!(mode, percent = ?percent, "Fan mode changed via web UI.");

    (
        StatusCode::OK,
        Json(FanModeUpdateResponse {
            applied: true,
            mode: mode.to_string(),
            percent,
            clamped,
            message,
        }),
    )
        .into_response()
}

#[cfg(test)]
mod fan_tests {
    use super::*;

    fn req(mode: &str, percent: Option<u8>) -> FanModeUpdateRequest {
        FanModeUpdateRequest {
            mode: mode.into(),
            percent,
        }
    }

    #[test]
    fn fan_mode_validation() {
        use crate::api::fan_control::FanModeRequest;
        assert_eq!(
            validate_fan_mode(&req("auto", None)).unwrap(),
            (FanModeRequest::Auto, false)
        );
        assert_eq!(
            validate_fan_mode(&req(" Manual ", Some(75))).unwrap(),
            (FanModeRequest::Manual(75), false)
        );
        assert_eq!(
            validate_fan_mode(&req("manual", Some(20))).unwrap(),
            (FanModeRequest::Manual(50), true)
        );
        assert_eq!(
            validate_fan_mode(&req("manual", Some(100))).unwrap(),
            (FanModeRequest::Manual(100), false)
        );
        assert!(validate_fan_mode(&req("manual", Some(9))).is_err());
        assert!(validate_fan_mode(&req("manual", Some(101))).is_err());
        assert!(validate_fan_mode(&req("manual", None)).is_err());
        assert!(validate_fan_mode(&req("auto", Some(50))).is_err());
        assert!(validate_fan_mode(&req("turbo", None)).is_err());
    }
}

#[cfg(test)]
mod fallback_config_tests {
    use super::*;

    fn req(url: Option<&str>, user: Option<&str>, pass: Option<&str>) -> ConfigUpdateRequest {
        ConfigUpdateRequest {
            pool_url: "stratum+tcp://main.example.com:3333".into(),
            pool_user: "main.worker".into(),
            pool_pass: None,
            autotune: "auto".into(),
            fallback_pool_url: url.map(Into::into),
            fallback_pool_user: user.map(Into::into),
            fallback_pool_pass: pass.map(Into::into),
        }
    }

    #[test]
    fn fallback_validation() {
        assert_eq!(
            validate_config_update(&req(None, None, None))
                .unwrap()
                .fallback,
            FallbackUpdate::Unchanged
        );
        assert_eq!(
            validate_config_update(&req(Some("  "), None, None))
                .unwrap()
                .fallback,
            FallbackUpdate::Clear
        );
        assert_eq!(
            validate_config_update(&req(
                Some("stratum+tcp://backup.example.com:3334"),
                Some(""),
                None
            ))
            .unwrap()
            .fallback,
            FallbackUpdate::Set {
                url: "stratum+tcp://backup.example.com:3334".into(),
                user: "main.worker".into(),
                pass: None,
            }
        );
        assert!(validate_config_update(&req(Some("http://evil/x"), None, None)).is_err());
        assert!(
            validate_config_update(&req(
                Some("stratum+tcp://main.example.com:3333"),
                None,
                None
            ))
            .is_err()
        );
        assert!(
            validate_config_update(&req(
                Some("stratum+tcp://b.example.com:1"),
                Some("a b"),
                None
            ))
            .is_err()
        );
        assert!(
            validate_config_update(&req(
                Some("stratum+tcp://b.example.com:1"),
                None,
                Some("x;rm")
            ))
            .is_err()
        );
    }

    #[test]
    fn fallback_is_saved_kept_and_cleared() {
        let path = std::env::temp_dir().join(format!(
            "mujina-fallback-test-{}-{}.env",
            std::process::id(),
            TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::write(
            &path,
            "# keep me\nMUJINA_POOL_URL=stratum+tcp://old.example.com:3333\nOTHER=1\n",
        )
        .unwrap();

        let set = validate_config_update(&req(
            Some("stratum+tcp://backup.example.com:3334"),
            Some("backup.worker"),
            Some("secret1"),
        ))
        .unwrap();
        update_env_file_atomic(&path, &set).unwrap();
        let saved = fs::read_to_string(&path).unwrap();
        assert!(saved.contains("MUJINA_FALLBACK_POOL_URL=stratum+tcp://backup.example.com:3334"));
        assert!(saved.contains("MUJINA_FALLBACK_POOL_USER=backup.worker"));
        assert!(saved.contains("MUJINA_FALLBACK_POOL_PASS=secret1"));
        assert!(saved.contains("# keep me") && saved.contains("OTHER=1"));
        let summary = read_env_config_summary(&path);
        assert_eq!(summary.fallback_pool_user, "backup.worker");
        assert!(summary.fallback_pool_password_set);

        // Blank password keeps the saved one; omitted URL leaves it alone.
        let keep = validate_config_update(&req(
            Some("stratum+tcp://backup2.example.com:3334"),
            None,
            Some(""),
        ))
        .unwrap();
        update_env_file_atomic(&path, &keep).unwrap();
        let saved = fs::read_to_string(&path).unwrap();
        assert!(saved.contains("MUJINA_FALLBACK_POOL_URL=stratum+tcp://backup2.example.com:3334"));
        assert!(saved.contains("MUJINA_FALLBACK_POOL_PASS=secret1"));
        update_env_file_atomic(
            &path,
            &validate_config_update(&req(None, None, None)).unwrap(),
        )
        .unwrap();
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .contains("backup2.example.com")
        );

        // Empty URL clears every fallback key.
        update_env_file_atomic(
            &path,
            &validate_config_update(&req(Some(""), None, None)).unwrap(),
        )
        .unwrap();
        let saved = fs::read_to_string(&path).unwrap();
        assert!(!saved.contains("MUJINA_FALLBACK_POOL"));
        assert!(saved.contains("OTHER=1"));
        let _ = fs::remove_file(&path);
    }
}
