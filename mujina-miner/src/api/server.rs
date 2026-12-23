//! HTTP server lifecycle and router construction.

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use axum::{
    Router,
    body::Body,
    extract::DefaultBodyLimit,
    http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
    routing,
};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;
use tower_http::trace::{DefaultMakeSpan, DefaultOnResponse, TraceLayer};
use tracing::Level;
use utoipa_axum::router::OpenApiRouter;
use utoipa_swagger_ui::SwaggerUi;

use super::hashrate_history::NonceRate;
use super::{
    commands::SchedulerCommand,
    control::{self, RebootHook},
    feed,
    registry::{BoardRegistration, BoardRegistry},
    ui, v0,
};
use crate::api_client::types::MinerTelemetry;
use crate::tracing::prelude::*;

/// Maximum request body size accepted by the API (16 KiB).
const MAX_REQUEST_BODY_BYTES: usize = 16 * 1024;

/// Maximum time a single HTTP request handler may run before timing out.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// Custom header required on all state-changing API requests to block CSRF.
pub const CSRF_ACTION_HEADER: &str = "x-mujina-action";

const CSP_API: &str =
    "default-src 'none'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";
const CSP_UI: &str = "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; font-src 'self'; connect-src 'self'; object-src 'none'; base-uri 'self'; form-action 'none'; frame-ancestors 'none'";
const CSP_SWAGGER: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; font-src 'self'; connect-src 'self'; object-src 'none'; base-uri 'self'; form-action 'none'; frame-ancestors 'none'";
const PERMISSIONS_POLICY: &str = "camera=(), microphone=(), geolocation=(), payment=(), usb=()";

/// API server configuration.
#[derive(Debug, Clone)]
pub struct ApiConfig {
    /// Address and port to bind the API server to.
    pub bind_addr: String,
    /// Path to the env file updated by `POST /api/v1/config`.
    pub config_path: PathBuf,
    /// Shared flag set to true when `POST /api/v1/reboot` triggers graceful shutdown.
    pub rebooting: Arc<AtomicBool>,
}

/// Shared application state available to all handlers.
#[derive(Clone)]
pub(crate) struct SharedState {
    pub miner_telemetry_rx: watch::Receiver<MinerTelemetry>,
    pub board_registry: Arc<Mutex<BoardRegistry>>,
    pub scheduler_cmd_tx: mpsc::Sender<SchedulerCommand>,
    pub config_path: PathBuf,
    pub rebooting: Arc<AtomicBool>,
    pub shutdown: CancellationToken,
    pub reboot_hook: RebootHook,
    pub invoke_reboot_hook_on_cancel: bool,
}

impl SharedState {
    /// Build a complete MinerTelemetry by combining scheduler data with board
    /// snapshots from the registry.
    pub fn miner_telemetry(&self) -> MinerTelemetry {
        let mut telemetry = self.miner_telemetry_rx.borrow().clone();
        telemetry.boards = self
            .board_registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .boards();
        telemetry
    }
}

/// Start the API server.
///
/// This function starts the HTTP API server and runs until the provided
/// cancellation token is triggered. It binds to localhost only by default for
/// security.
///
/// Board registrations arrive via `board_reg_rx` as boards connect. The
/// server manages the collection internally and cleans up when boards
/// disconnect.
pub async fn serve(
    config: ApiConfig,
    shutdown: CancellationToken,
    miner_telemetry_rx: watch::Receiver<MinerTelemetry>,
    mut board_reg_rx: mpsc::Receiver<BoardRegistration>,
    scheduler_cmd_tx: mpsc::Sender<SchedulerCommand>,
) -> Result<()> {
    let board_registry = Arc::new(Mutex::new(BoardRegistry::new()));
    super::records::configure_from_config(&config.config_path);

    // Drain board registrations into the registry as they arrive.
    // Exits when the sender is dropped (backplane shutdown).
    tokio::spawn({
        let registry = board_registry.clone();
        async move {
            while let Some(reg) = board_reg_rx.recv().await {
                registry.lock().unwrap_or_else(|e| e.into_inner()).push(reg);
            }
        }
    });

    // Sample the aggregate hashrate and wall power every 10 s into the
    // rolling-average history, independent of any HTTP client. The hashrate
    // is the work the chains verified since the previous sample; boards that
    // do not count their nonces keep the scheduler's share-based estimate.
    tokio::spawn({
        let rx = miner_telemetry_rx.clone();
        let sampler_registry = board_registry.clone();
        let shutdown = shutdown.clone();
        async move {
            let mut interval = tokio::time::interval(Duration::from_secs(10));
            let mut meter = super::hashrate_history::NonceWorkMeter::default();
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = interval.tick() => {
                        let now = std::time::Instant::now();
                        let boards = sampler_registry
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .boards();
                        let hs = match meter.sample(now, &boards) {
                            NonceRate::Rate(hs) => Some(hs),
                            // The first reading only sets the starting totals.
                            NonceRate::Starting => None,
                            NonceRate::NotCounted => Some(rx.borrow().hashrate as f64),
                        };
                        let watts = super::records::observe_current(&rx, &sampler_registry);
                        if let Some(hs) = hs {
                            super::hashrate_history::record_global_with_power(now, hs, watts);
                        }
                        super::feed::record_energy_sample(now, watts);
                        // Consider the since-boot best after recording, so the newest
                        // sample is part of the sustained one-hour window.
                        let stages = boards
                            .iter()
                            .filter_map(|b| b.autotuner.as_ref())
                            .map(|a| a.stage.as_str());
                        super::records::observe_sustained_efficiency(now, stages);
                    }
                }
            }
        }
    });

    let app = build_router_with_state(SharedState {
        miner_telemetry_rx,
        board_registry,
        scheduler_cmd_tx,
        config_path: config.config_path,
        rebooting: config.rebooting,
        shutdown: shutdown.clone(),
        reboot_hook: control::system_reboot_hook(),
        invoke_reboot_hook_on_cancel: false,
    });

    let listener = TcpListener::bind(&config.bind_addr).await?;
    let actual_addr = listener.local_addr()?;

    info!(url = %format!("http://{}", actual_addr), "API server listening.");

    // Warn if binding to non-localhost addresses
    if !actual_addr.ip().is_loopback() {
        warn!(
            "API server is bound to a non-localhost address ({}). \
             This exposes the API and web UI to the network without authentication.",
            actual_addr.ip()
        );
    }

    // Run server with graceful shutdown
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown.cancelled().await;
        })
        .await?;

    Ok(())
}

/// Builds the application router with default control state (used by tests).
#[cfg(test)]
pub(crate) fn build_router(
    miner_telemetry_rx: watch::Receiver<MinerTelemetry>,
    board_registry: Arc<Mutex<BoardRegistry>>,
    scheduler_cmd_tx: mpsc::Sender<SchedulerCommand>,
) -> Router {
    build_router_with_state(SharedState {
        miner_telemetry_rx,
        board_registry,
        scheduler_cmd_tx,
        config_path: PathBuf::from(control::DEFAULT_CONFIG_PATH),
        rebooting: Arc::new(AtomicBool::new(false)),
        shutdown: CancellationToken::new(),
        reboot_hook: Arc::new(|| {}),
        invoke_reboot_hook_on_cancel: true,
    })
}

/// Build the application router with all API, UI, feed, and security middleware.
pub(crate) fn build_router_with_state(state: SharedState) -> Router {
    let (v0_router, api) = OpenApiRouter::new()
        .nest("/api/v0", v0::routes())
        .with_state(state.clone())
        .split_for_parts();

    let v1_and_ui = Router::new()
        .route("/", routing::get(ui::get_index))
        .route("/ui/style.css", routing::get(ui::get_style))
        .route("/ui/app.js", routing::get(ui::get_script))
        .route("/ui/theme.js", routing::get(ui::get_theme_script))
        .route("/ui/mujina-logo.svg", routing::get(ui::get_logo))
        .route("/favicon.png", routing::get(ui::get_favicon_png))
        .route("/favicon.svg", routing::get(ui::get_favicon_ico))
        .route("/favicon.ico", routing::get(ui::get_favicon_ico))
        .route("/api/v1/fan", routing::post(control::post_fan))
        .route("/api/v1/hashboard", routing::post(control::post_hashboard))
        .route(
            "/api/v1/power-price",
            routing::post(control::post_power_price),
        )
        .route("/api/v1/feed", routing::get(feed::get_feed))
        .route("/api/v1/config", routing::post(control::post_config))
        .route("/api/v1/reboot", routing::post(control::post_reboot))
        .route(
            "/api/v1/autotune/reset",
            routing::post(control::post_autotune_reset),
        )
        .route("/metrics", routing::get(feed::get_metrics))
        .with_state(state);

    v0_router
        .merge(v1_and_ui)
        .route("/api", routing::get(Redirect::permanent("/swagger-ui")))
        .merge(SwaggerUi::new("/swagger-ui").url("/api/v0/openapi.json", api))
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BODY_BYTES))
        .layer(middleware::from_fn(csrf_guard))
        .layer(middleware::from_fn(host_guard))
        .layer(middleware::from_fn(request_timeout))
        .layer(middleware::from_fn(security_headers))
        .layer(
            TraceLayer::new_for_http()
                .make_span_with(DefaultMakeSpan::new().level(Level::TRACE))
                .on_response(DefaultOnResponse::new().level(Level::TRACE)),
        )
}

/// Split a `Host` authority into its host part and optional port.
///
/// Returns `None` for malformed authorities (bad brackets, empty port,
/// non-numeric port).
fn split_host_port(authority: &str) -> Option<(&str, Option<&str>)> {
    if let Some(rest) = authority.strip_prefix('[') {
        // IPv6 literal: [addr] or [addr]:port
        let (addr, after) = rest.split_once(']')?;
        let port = match after {
            "" => None,
            _ => Some(after.strip_prefix(':')?),
        };
        if addr.is_empty() {
            None
        } else {
            Some((addr, port))
        }
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => Some((host, Some(port))),
            None => Some((authority, None)),
        }
    }
}

/// Whether a `Host` header names this miner in a way DNS rebinding cannot
/// forge: an IP literal, `localhost`, or a `.local` mDNS name, with an
/// optional numeric port. A rebinding attack arrives with the attacker's
/// own domain name in `Host`, which this rejects.
fn host_allowed(authority: &str) -> bool {
    use std::net::{Ipv4Addr, Ipv6Addr};

    let authority = authority.trim();
    if authority.is_empty() || authority.len() > 255 {
        return false;
    }
    let Some((host, port)) = split_host_port(authority) else {
        return false;
    };
    if let Some(port) = port
        && (port.is_empty()
            || !port.bytes().all(|b| b.is_ascii_digit())
            || port.parse::<u16>().is_err())
    {
        return false;
    }

    if authority.starts_with('[') {
        return host.parse::<Ipv6Addr>().is_ok();
    }
    if host.parse::<Ipv4Addr>().is_ok() {
        return true;
    }
    let lower = host.to_ascii_lowercase();
    if lower == "localhost" {
        return true;
    }
    // mDNS name: one or more DNS labels ending in ".local".
    let Some(labels) = lower.strip_suffix(".local") else {
        return false;
    };
    !labels.is_empty()
        && labels.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

/// Reject requests whose `Host` header is not an IP literal, `localhost`,
/// or a `.local` name (DNS-rebinding protection). The LAN UI stays
/// passwordless; a missing `Host` (HTTP/1.0 clients) is allowed.
async fn host_guard(req: Request<Body>, next: Next) -> Response {
    if let Some(host) = req.headers().get(header::HOST) {
        let allowed = host.to_str().is_ok_and(host_allowed);
        if !allowed {
            return StatusCode::MISDIRECTED_REQUEST.into_response();
        }
    }
    next.run(req).await
}

fn is_state_changing(method: &Method) -> bool {
    matches!(
        *method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    )
}

/// Extract `host[:port]` from an `http://` or `https://` Origin header.
fn origin_authority(origin: &str) -> Option<&str> {
    let rest = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))?;
    if rest.is_empty() || rest.contains('/') || rest.contains('@') || rest.contains('?') {
        return None;
    }
    Some(rest)
}

fn validate_csrf(headers: &HeaderMap) -> bool {
    // 1. Require an explicit custom header that simple cross-site requests cannot set.
    let action_ok = headers
        .get(CSRF_ACTION_HEADER)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim() == "1");
    if !action_ok {
        return false;
    }

    // 2. Reject cross-site browser fetches when Sec-Fetch-Site is present.
    if let Some(site) = headers.get("sec-fetch-site") {
        let Ok(site) = site.to_str() else {
            return false;
        };
        if !site.eq_ignore_ascii_case("same-origin") && !site.eq_ignore_ascii_case("none") {
            return false;
        }
    }

    // 3. When Origin is present, require its host[:port] to match the Host header.
    if let Some(origin) = headers.get(header::ORIGIN) {
        let Some(origin_host) = origin.to_str().ok().and_then(origin_authority) else {
            return false;
        };
        let Some(req_host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
            return false;
        };
        if !origin_host.eq_ignore_ascii_case(req_host.trim()) {
            return false;
        }
    }

    true
}

/// Enforce CSRF protection on all state-changing HTTP methods.
async fn csrf_guard(req: Request<Body>, next: Next) -> Response {
    if is_state_changing(req.method()) && !validate_csrf(req.headers()) {
        return StatusCode::FORBIDDEN.into_response();
    }
    next.run(req).await
}

/// Bound per-request handler execution time.
async fn request_timeout(req: Request<Body>, next: Next) -> Response {
    match tokio::time::timeout(REQUEST_TIMEOUT, next.run(req)).await {
        Ok(resp) => resp,
        Err(_) => {
            warn!("HTTP API request timed out.");
            StatusCode::GATEWAY_TIMEOUT.into_response()
        }
    }
}

/// Attach OWASP baseline security headers to every HTTP response.
async fn security_headers(req: Request<Body>, next: Next) -> Response {
    let path = req.uri().path().to_owned();
    let mut resp = next.run(req).await;
    let headers = resp.headers_mut();

    let is_ui = path == "/" || path.starts_with("/ui/");
    let csp = if is_ui {
        CSP_UI
    } else if path.starts_with("/swagger-ui") {
        CSP_SWAGGER
    } else {
        CSP_API
    };

    let referrer_policy = if is_ui {
        "no-referrer"
    } else {
        "strict-origin-when-cross-origin"
    };

    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(csp),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static(referrer_policy),
    );
    headers.insert(
        HeaderName::from_static("permissions-policy"),
        HeaderValue::from_static(PERMISSIONS_POLICY),
    );
    headers.insert(
        HeaderName::from_static("cross-origin-opener-policy"),
        HeaderValue::from_static("same-origin"),
    );
    headers.insert(
        HeaderName::from_static("cross-origin-resource-policy"),
        HeaderValue::from_static("same-origin"),
    );

    if path.starts_with("/api/") || path == "/metrics" {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }

    resp
}

#[cfg(test)]
mod tests {
    use http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    use super::*;
    use crate::api::commands::SchedulerCommand;
    use crate::api::registry::BoardRegistration;
    use crate::api_client::types::{BoardTelemetry, SourceTelemetry};

    /// Test fixtures returned by the router builder.
    struct TestFixtures {
        router: Router,
        /// Keep alive to prevent board watch channels from closing.
        _board_senders: Vec<watch::Sender<BoardTelemetry>>,
        /// Publish updated miner telemetry (e.g. after handling a command).
        _miner_tx: watch::Sender<MinerTelemetry>,
        /// Receives commands sent by PATCH handlers.
        cmd_rx: mpsc::Receiver<SchedulerCommand>,
    }

    fn build_test_router(
        miner_state: MinerTelemetry,
        board_states: Vec<BoardTelemetry>,
    ) -> TestFixtures {
        let (miner_tx, miner_rx) = watch::channel(miner_state);
        let (cmd_tx, cmd_rx) = mpsc::channel::<SchedulerCommand>(16);

        let mut registry = BoardRegistry::new();
        let mut board_senders = Vec::new();
        for state in board_states {
            let (tx, rx) = watch::channel(state);
            registry.push(BoardRegistration { telemetry_rx: rx });
            board_senders.push(tx);
        }

        TestFixtures {
            router: build_router(miner_rx, Arc::new(Mutex::new(registry)), cmd_tx),
            _board_senders: board_senders,
            _miner_tx: miner_tx,
            cmd_rx,
        }
    }

    async fn get_response(app: Router, uri: &str) -> Response {
        let req = Request::builder()
            .uri(uri)
            .body(axum::body::Body::empty())
            .unwrap();
        app.oneshot(req).await.unwrap()
    }

    async fn get(app: Router, uri: &str) -> (http::StatusCode, String) {
        let resp = get_response(app, uri).await;
        let status = resp.status();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    fn assert_security_headers(headers: &HeaderMap, expect_no_store: bool) {
        assert_eq!(headers.get("x-content-type-options").unwrap(), "nosniff");
        assert_eq!(headers.get("x-frame-options").unwrap(), "DENY");
        assert_eq!(
            headers.get("referrer-policy").unwrap(),
            "strict-origin-when-cross-origin"
        );
        assert!(headers.contains_key("content-security-policy"));
        assert!(headers.contains_key("permissions-policy"));
        assert_eq!(
            headers.get("cross-origin-opener-policy").unwrap(),
            "same-origin"
        );
        assert_eq!(
            headers.get("cross-origin-resource-policy").unwrap(),
            "same-origin"
        );
        assert!(!headers.contains_key("x-xss-protection"));
        if expect_no_store {
            assert_eq!(headers.get("cache-control").unwrap(), "no-store");
        }
    }

    #[tokio::test]
    async fn health_returns_ok_with_security_headers() {
        let fixtures = build_test_router(MinerTelemetry::default(), vec![]);
        let resp = get_response(fixtures.router.clone(), "/api/v0/health").await;
        assert_eq!(resp.status(), 200);
        assert_security_headers(resp.headers(), true);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(String::from_utf8(body.to_vec()).unwrap(), "OK");
    }

    #[tokio::test]
    async fn miner_includes_boards_and_sources() {
        let miner_state = MinerTelemetry {
            uptime_secs: 42,
            hashrate: 1_000_000,
            shares_submitted: 5,
            sources: vec![SourceTelemetry {
                name: "pool".into(),
                url: Some("stratum+tcp://localhost:3333".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let board = BoardTelemetry {
            name: "test-board".into(),
            model: "TestModel".into(),
            ..Default::default()
        };
        let fixtures = build_test_router(miner_state, vec![board]);

        let (status, body) = get(fixtures.router.clone(), "/api/v0/miner").await;
        assert_eq!(status, 200);

        let state: MinerTelemetry = serde_json::from_str(&body).unwrap();
        assert_eq!(state.uptime_secs, 42);
        assert_eq!(state.hashrate, 1_000_000);
        assert_eq!(state.shares_submitted, 5);
        assert_eq!(state.boards.len(), 1);
        assert_eq!(state.boards[0].name, "test-board");
        assert_eq!(state.sources.len(), 1);
        assert_eq!(state.sources[0].name, "pool");
    }

    #[tokio::test]
    async fn boards_returns_list() {
        let boards = vec![
            BoardTelemetry {
                name: "board-a".into(),
                model: "A".into(),
                ..Default::default()
            },
            BoardTelemetry {
                name: "board-b".into(),
                model: "B".into(),
                ..Default::default()
            },
        ];
        let fixtures = build_test_router(MinerTelemetry::default(), boards);

        let (status, body) = get(fixtures.router.clone(), "/api/v0/boards").await;
        assert_eq!(status, 200);

        let boards: Vec<BoardTelemetry> = serde_json::from_str(&body).unwrap();
        assert_eq!(boards.len(), 2);
        assert_eq!(boards[0].name, "board-a");
        assert_eq!(boards[1].name, "board-b");
    }

    #[tokio::test]
    async fn board_by_name_returns_match() {
        let board = BoardTelemetry {
            name: "bitaxe-abc123".into(),
            model: "Bitaxe".into(),
            serial: Some("abc123".into()),
            ..Default::default()
        };
        let fixtures = build_test_router(MinerTelemetry::default(), vec![board]);

        let (status, body) = get(fixtures.router.clone(), "/api/v0/boards/bitaxe-abc123").await;
        assert_eq!(status, 200);

        let board: BoardTelemetry = serde_json::from_str(&body).unwrap();
        assert_eq!(board.name, "bitaxe-abc123");
        assert_eq!(board.serial, Some("abc123".into()));
    }

    #[tokio::test]
    async fn board_chips_returns_per_chip_telemetry_and_hides_from_board_summary() {
        use crate::api_client::types::{ChainChipsTelemetry, ChipTelemetry};
        let board = BoardTelemetry {
            name: "antminer-s9".into(),
            model: "Antminer S9".into(),
            chip_telemetry: vec![ChainChipsTelemetry {
                chain: 6,
                running: true,
                freq_mhz: 450,
                ramping: false,
                voltage_v: 8.15,
                hashrate_hs: None,
                valid_work: None,
                below_target: 0,
                chips: vec![ChipTelemetry {
                    chip: 0,
                    freq_mhz: 425,
                    valid_nonces: 120,
                    duplicates: 11,
                    recent_duplicates: 11,
                    hw_errors: 0,
                    below_target: 0,
                    expected_nonces: 0,
                }],
            }],
            ..Default::default()
        };
        let fixtures = build_test_router(MinerTelemetry::default(), vec![board]);

        let (status, summary_body) =
            get(fixtures.router.clone(), "/api/v0/boards/antminer-s9").await;
        assert_eq!(status, 200);
        assert!(!summary_body.contains("chip_telemetry"));

        let (status, chips_body) =
            get(fixtures.router.clone(), "/api/v0/boards/antminer-s9/chips").await;
        assert_eq!(status, 200);
        let chains: Vec<ChainChipsTelemetry> = serde_json::from_str(&chips_body).unwrap();
        assert_eq!(chains.len(), 1);
        assert_eq!(chains[0].chain, 6);
        assert_eq!(chains[0].chips[0].chip, 0);
        assert_eq!(chains[0].chips[0].freq_mhz, 425);
        assert_eq!(chains[0].chips[0].valid_nonces, 120);

        let (status, _) = get(fixtures.router.clone(), "/api/v0/boards/nonexistent/chips").await;
        assert_eq!(status, 404);
        let (status, _) = get(fixtures.router.clone(), "/api/v0/boards/..bad/chips").await;
        assert_eq!(status, 400);
    }

    #[tokio::test]
    async fn board_by_name_returns_404_when_missing() {
        let fixtures = build_test_router(MinerTelemetry::default(), vec![]);
        let (status, _body) = get(fixtures.router.clone(), "/api/v0/boards/nonexistent").await;
        assert_eq!(status, 404);
    }

    #[tokio::test]
    async fn board_and_source_reject_traversal_names() {
        let fixtures = build_test_router(MinerTelemetry::default(), vec![]);
        for uri in [
            "/api/v0/boards/..foo",
            "/api/v0/boards/foo%252fbar",
            "/api/v0/sources/..bar",
            "/api/v0/sources/a%255cb",
        ] {
            let (status, _) = get(fixtures.router.clone(), uri).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "expected 400 for {uri}");
        }
    }

    #[tokio::test]
    async fn sources_returns_list() {
        let miner_state = MinerTelemetry {
            sources: vec![
                SourceTelemetry {
                    name: "pool-a".into(),
                    url: Some("stratum+tcp://a:3333".into()),
                    ..Default::default()
                },
                SourceTelemetry {
                    name: "pool-b".into(),
                    url: None,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let fixtures = build_test_router(miner_state, vec![]);

        let (status, body) = get(fixtures.router.clone(), "/api/v0/sources").await;
        assert_eq!(status, 200);

        let sources: Vec<SourceTelemetry> = serde_json::from_str(&body).unwrap();
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0].name, "pool-a");
        assert_eq!(sources[0].url.as_deref(), Some("stratum+tcp://a:3333"));
        assert_eq!(sources[1].name, "pool-b");
        assert_eq!(sources[1].url, None);
    }

    #[tokio::test]
    async fn source_by_name_returns_match() {
        let miner_state = MinerTelemetry {
            sources: vec![SourceTelemetry {
                name: "my-pool".into(),
                url: Some("stratum+tcp://pool:3333".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let fixtures = build_test_router(miner_state, vec![]);

        let (status, body) = get(fixtures.router.clone(), "/api/v0/sources/my-pool").await;
        assert_eq!(status, 200);

        let source: SourceTelemetry = serde_json::from_str(&body).unwrap();
        assert_eq!(source.name, "my-pool");
        assert_eq!(source.url.as_deref(), Some("stratum+tcp://pool:3333"));
    }

    #[tokio::test]
    async fn source_by_name_returns_404_when_missing() {
        let fixtures = build_test_router(MinerTelemetry::default(), vec![]);
        let (status, _body) = get(fixtures.router.clone(), "/api/v0/sources/nonexistent").await;
        assert_eq!(status, 404);
    }

    #[tokio::test]
    async fn source_difficulty_serializes_as_f64() {
        let miner_state = MinerTelemetry {
            sources: vec![SourceTelemetry {
                name: "pool".into(),
                difficulty: Some(2048.5),
                ..Default::default()
            }],
            ..Default::default()
        };
        let fixtures = build_test_router(miner_state, vec![]);

        let (status, body) = get(fixtures.router.clone(), "/api/v0/sources/pool").await;
        assert_eq!(status, 200);

        let source: SourceTelemetry = serde_json::from_str(&body).unwrap();
        assert_eq!(source.difficulty, Some(2048.5));
    }

    #[tokio::test]
    async fn unknown_route_returns_404_with_security_headers() {
        let fixtures = build_test_router(MinerTelemetry::default(), vec![]);
        let resp = get_response(fixtures.router.clone(), "/api/v0/nope").await;
        assert_eq!(resp.status(), 404);
        assert_security_headers(resp.headers(), true);
    }

    #[tokio::test]
    async fn disallowed_method_returns_405() {
        let fixtures = build_test_router(MinerTelemetry::default(), vec![]);
        let req = Request::builder()
            .method(Method::DELETE)
            .uri("/api/v0/miner")
            .header(CSRF_ACTION_HEADER, "1")
            .body(Body::empty())
            .unwrap();
        let resp = fixtures.router.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_security_headers(resp.headers(), true);
    }

    #[tokio::test]
    async fn patch_miner_enforces_csrf_and_accepts_valid_request() {
        let mut fixtures = build_test_router(MinerTelemetry::default(), vec![]);

        // Missing custom CSRF header -> 403.
        let req = Request::builder()
            .method(Method::PATCH)
            .uri("/api/v0/miner")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"paused":true}"#))
            .unwrap();
        let resp = fixtures.router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_security_headers(resp.headers(), true);

        // Cross-site Sec-Fetch-Site -> 403.
        let req = Request::builder()
            .method(Method::PATCH)
            .uri("/api/v0/miner")
            .header(header::CONTENT_TYPE, "application/json")
            .header(CSRF_ACTION_HEADER, "1")
            .header("sec-fetch-site", "cross-site")
            .body(Body::from(r#"{"paused":true}"#))
            .unwrap();
        let resp = fixtures.router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Origin / Host mismatch -> 403.
        let req = Request::builder()
            .method(Method::PATCH)
            .uri("/api/v0/miner")
            .header(header::CONTENT_TYPE, "application/json")
            .header(CSRF_ACTION_HEADER, "1")
            .header(header::HOST, "127.0.0.1:7785")
            .header(header::ORIGIN, "http://evil.example")
            .body(Body::from(r#"{"paused":true}"#))
            .unwrap();
        let resp = fixtures.router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Valid same-origin request -> 200.
        let cmd_handler = tokio::spawn(async move {
            if let Some(SchedulerCommand::PauseMining { reply }) = fixtures.cmd_rx.recv().await {
                let _ = reply.send(Ok(()));
            }
        });
        let req = Request::builder()
            .method(Method::PATCH)
            .uri("/api/v0/miner")
            .header(header::CONTENT_TYPE, "application/json")
            .header(CSRF_ACTION_HEADER, "1")
            .header("sec-fetch-site", "same-origin")
            .header(header::HOST, "127.0.0.1:7785")
            .header(header::ORIGIN, "http://127.0.0.1:7785")
            .body(Body::from(r#"{"paused":true}"#))
            .unwrap();
        let resp = fixtures.router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_security_headers(resp.headers(), true);
        cmd_handler.await.unwrap();
    }

    #[tokio::test]
    async fn patch_miner_rejects_oversized_body_and_unknown_fields() {
        let fixtures = build_test_router(MinerTelemetry::default(), vec![]);

        let huge = "a".repeat(MAX_REQUEST_BODY_BYTES + 128);
        let req = Request::builder()
            .method(Method::PATCH)
            .uri("/api/v0/miner")
            .header(header::CONTENT_TYPE, "application/json")
            .header(CSRF_ACTION_HEADER, "1")
            .body(Body::from(huge))
            .unwrap();
        let resp = fixtures.router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

        let req = Request::builder()
            .method(Method::PATCH)
            .uri("/api/v0/miner")
            .header(header::CONTENT_TYPE, "application/json")
            .header(CSRF_ACTION_HEADER, "1")
            .body(Body::from(r#"{"paused":true,"unknown":1}"#))
            .unwrap();
        let resp = fixtures.router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    fn sample_s9_telemetry() -> (MinerTelemetry, Vec<BoardTelemetry>) {
        use crate::api_client::types::{
            AutotunerChainStatus, AutotunerStatus, ChainChipsTelemetry, ChipTelemetry, Fan,
            PowerMeasurement, TemperatureSensor,
        };
        use crate::types::Temperature;

        let make_chain = |chain: u8, freq_mhz: u32| ChainChipsTelemetry {
            chain,
            running: true,
            freq_mhz,
            ramping: false,
            voltage_v: 8.20,
            hashrate_hs: Some(3_000_000_000_000),
            valid_work: None,
            below_target: 0,
            chips: (0..63)
                .map(|chip| ChipTelemetry {
                    chip,
                    freq_mhz: if chain == 6 && chip == 0 {
                        freq_mhz - 12
                    } else {
                        freq_mhz
                    },
                    valid_nonces: 100,
                    duplicates: 0,
                    recent_duplicates: 0,
                    hw_errors: 0,
                    below_target: 0,
                    expected_nonces: 0,
                })
                .collect(),
        };

        let board = BoardTelemetry {
            name: "antminer-s9".into(),
            model: "Antminer S9".into(),
            serial: Some("antminer-s9".into()),
            fans: vec![
                Fan {
                    name: "fan0".into(),
                    rpm: Some(2400),
                    percent: Some(40),
                    target_percent: None,
                },
                Fan {
                    name: "fan1".into(),
                    rpm: Some(2460),
                    percent: Some(40),
                    target_percent: None,
                },
            ],
            temperatures: vec![
                TemperatureSensor {
                    name: "j6-pcb".into(),
                    temperature: Some(Temperature::from_celsius(51.0)),
                },
                TemperatureSensor {
                    name: "j6-die".into(),
                    temperature: Some(Temperature::from_celsius(66.0)),
                },
                TemperatureSensor {
                    name: "j7-pcb".into(),
                    temperature: Some(Temperature::from_celsius(50.0)),
                },
                TemperatureSensor {
                    name: "j7-die".into(),
                    temperature: Some(Temperature::from_celsius(65.0)),
                },
                TemperatureSensor {
                    name: "j8-pcb".into(),
                    temperature: Some(Temperature::from_celsius(52.0)),
                },
                TemperatureSensor {
                    name: "j8-die".into(),
                    temperature: Some(Temperature::from_celsius(67.0)),
                },
            ],
            powers: vec![
                PowerMeasurement {
                    name: "j6".into(),
                    voltage_v: Some(8.20),
                    current_a: None,
                    power_w: None,
                },
                PowerMeasurement {
                    name: "j7".into(),
                    voltage_v: Some(8.20),
                    current_a: None,
                    power_w: None,
                },
                PowerMeasurement {
                    name: "j8".into(),
                    voltage_v: Some(8.20),
                    current_a: None,
                    power_w: None,
                },
            ],
            threads: vec![],
            chip_telemetry: vec![make_chain(6, 450), make_chain(7, 375), make_chain(8, 450)],
            autotuner: Some(AutotunerStatus {
                mode: "auto".into(),
                profile_mode: "efficiency".into(),
                stage: "locked".into(),
                profile_path: Some("/boot/mujina-tune.conf".into()),
                profile_loaded: true,
                profile_saved: false,
                profile_created_unix: None,
                chains: vec![
                    AutotunerChainStatus {
                        chain: 6,
                        stage: "locked".into(),
                        voltage_v: 8.20,
                        base_freq_mhz: 450,
                        trimmed_down_chips: 1,
                        nudged_up_chips: 0,
                        locked: true,
                        ..Default::default()
                    },
                    AutotunerChainStatus {
                        chain: 7,
                        stage: "locked".into(),
                        voltage_v: 8.20,
                        base_freq_mhz: 375,
                        trimmed_down_chips: 0,
                        nudged_up_chips: 0,
                        locked: true,
                        ..Default::default()
                    },
                    AutotunerChainStatus {
                        chain: 8,
                        stage: "locked".into(),
                        voltage_v: 8.20,
                        base_freq_mhz: 450,
                        trimmed_down_chips: 0,
                        nudged_up_chips: 0,
                        locked: true,
                        ..Default::default()
                    },
                ],
            }),
            fan_control: None,
            chains_off: Vec::new(),
        };

        let miner = MinerTelemetry {
            uptime_secs: 3600,
            hashrate: 9_157_000_000_000,
            shares_submitted: 42,
            shares_accepted: 40,
            shares_rejected: 2,
            shares_stale: 1,
            paused: false,
            boards: vec![],
            sources: vec![SourceTelemetry {
                name: "stratum-v1".into(),
                url: Some("stratum+tcp://pool.example.com:3333".into()),
                difficulty: Some(4096.0),
            }],
        };

        (miner, vec![board])
    }

    fn build_control_router(
        miner_state: MinerTelemetry,
        board_states: Vec<BoardTelemetry>,
        config_path: PathBuf,
        reboot_flag: Arc<AtomicBool>,
        shutdown: CancellationToken,
        reboot_hook: RebootHook,
    ) -> (
        Router,
        Vec<watch::Sender<BoardTelemetry>>,
        watch::Sender<MinerTelemetry>,
    ) {
        let (miner_tx, miner_rx) = watch::channel(miner_state);
        let (cmd_tx, _cmd_rx) = mpsc::channel::<SchedulerCommand>(16);

        let mut registry = BoardRegistry::new();
        let mut board_senders = Vec::new();
        for state in board_states {
            let (tx, rx) = watch::channel(state);
            registry.push(BoardRegistration { telemetry_rx: rx });
            board_senders.push(tx);
        }

        let router = build_router_with_state(SharedState {
            miner_telemetry_rx: miner_rx,
            board_registry: Arc::new(Mutex::new(registry)),
            scheduler_cmd_tx: cmd_tx,
            config_path,
            rebooting: reboot_flag,
            shutdown,
            reboot_hook,
            invoke_reboot_hook_on_cancel: true,
        });
        (router, board_senders, miner_tx)
    }

    #[test]
    fn unconfigured_miner_reports_awaiting_pool_setup() {
        use crate::api::feed::{MinerState, derive_miner_state};
        // Fresh install: no boards (kept off) and no job source, even long after start.
        let idle = MinerTelemetry {
            uptime_secs: 600,
            ..Default::default()
        };
        let (st, reason) = derive_miner_state(&idle, false);
        assert_eq!(st, MinerState::AwaitingPoolSetup);
        assert_eq!(st.label(), "Awaiting pool setup");
        assert!(reason.contains("No pool configured — enter a pool below to start mining"));

        // Reboot still takes precedence.
        let (st, _) = derive_miner_state(&idle, true);
        assert_eq!(st, MinerState::Rebooting);
    }

    #[test]
    fn miner_state_derivation_covers_all_states() {
        use crate::api::feed::{MinerState, derive_miner_state};
        use crate::types::Temperature;

        let (mut miner, mut boards) = sample_s9_telemetry();
        miner.boards = boards.clone();

        // Running, shown as "Hashing"; the API value stays "running".
        let (st, reason) = derive_miner_state(&miner, false);
        assert_eq!(st, MinerState::Running);
        assert_eq!((st.as_str(), st.label()), ("running", "Hashing"));
        assert!(reason.contains("3 chains"));

        // Rebooting takes precedence over everything
        let (st, _) = derive_miner_state(&miner, true);
        assert_eq!(st, MinerState::Rebooting);

        // Booting (pool configured, no boards yet, low uptime)
        let mut booting = MinerTelemetry {
            uptime_secs: 15,
            ..Default::default()
        };
        booting.sources = miner.sources.clone();
        let (st, _) = derive_miner_state(&booting, false);
        assert_eq!(st, MinerState::Booting);

        // No job source at all: awaiting pool setup.
        let (st, _) = derive_miner_state(
            &MinerTelemetry {
                uptime_secs: 15,
                ..Default::default()
            },
            false,
        );
        assert_eq!(st, MinerState::AwaitingPoolSetup);

        // Tuning chains (stage1)
        boards[0].autotuner.as_mut().unwrap().stage = "stage1_chain_sweep".into();
        miner.boards = boards.clone();
        let (st, _) = derive_miner_state(&miner, false);
        assert_eq!(st, MinerState::TuningChains);

        // Tuning chips (stage2)
        boards[0].autotuner.as_mut().unwrap().stage = "stage2_chip_trim".into();
        miner.boards = boards.clone();
        let (st, _) = derive_miner_state(&miner, false);
        assert_eq!(st, MinerState::TuningChips);

        // Degraded (one chain offline)
        boards[0].autotuner.as_mut().unwrap().stage = "locked".into();
        boards[0].chip_telemetry[1].running = false;
        miner.boards = boards.clone();
        let (st, reason) = derive_miner_state(&miner, false);
        assert_eq!(st, MinerState::Degraded);
        assert!(reason.contains("J7"));

        // Fault (thermal cutoff)
        boards[0].chip_telemetry[1].running = true;
        boards[0].temperatures[1].temperature = Some(Temperature::from_celsius(88.5));
        miner.boards = boards;
        let (st, reason) = derive_miner_state(&miner, false);
        assert_eq!(st, MinerState::Fault);
        assert!(reason.contains("Thermal"));
    }

    #[test]
    fn state_and_chain_feed_show_every_saved_profile_outcome() {
        use crate::api::feed::{MinerState, build_chain_feeds, derive_miner_state};

        let (mut miner, mut boards) = sample_s9_telemetry();
        // Puts J7 in a saved-profile start-up state at the given voltage.
        let set_j7 = |boards: &mut Vec<BoardTelemetry>, state: &str, volts: f32| {
            let at = boards[0].autotuner.as_mut().unwrap();
            let c = at.chains.iter_mut().find(|c| c.chain == 7).unwrap();
            c.voltage_v = volts;
            c.saved_voltage_v = Some(7.95);
            c.resume_state = Some(state.into());
            c.resume_reason = Some("J7 hashed below expected".into());
            c.resume_since_unix = Some(1_800_000_000);
        };
        let check = |miner: &MinerTelemetry| {
            let (st, reason) = derive_miner_state(miner, false);
            let j7 = build_chain_feeds(miner, &[]).remove(1);
            (st, reason, j7)
        };

        // Walking and held: nothing to warn about; the feed carries the fields.
        for state in ["walking", "held"] {
            set_j7(&mut boards, state, 8.0);
            miner.boards = boards.clone();
            let (st, _, j7) = check(&miner);
            assert_eq!(st, MinerState::Running, "{state}");
            assert_eq!(j7.status, "running");
            assert_eq!(j7.resume_state.as_deref(), Some(state));
            assert_eq!(j7.saved_voltage_v, Some(7.95));
            assert_eq!(
                j7.resume_reason.as_deref(),
                Some("J7 hashed below expected")
            );
            assert_eq!(j7.resume_since_unix, Some(1_800_000_000));
            assert!((j7.expected_ths - 2.69).abs() < 0.01, "{}", j7.expected_ths);
        }

        // Restarting: the miner is warming up and says which board.
        set_j7(&mut boards, "restarting", 8.2);
        miner.boards = boards.clone();
        let (st, reason, j7) = check(&miner);
        assert_eq!(st, MinerState::WarmingUp);
        assert_eq!(st.label(), "Warming up");
        assert_eq!(reason, "Restarting hashboard J7");
        assert_eq!(j7.status, "restarting");

        // Fallback and baseline: the plain warning, never "Hashing".
        set_j7(&mut boards, "fallback", 8.0);
        miner.boards = boards.clone();
        let (st, reason, j7) = check(&miner);
        assert_eq!(st, MinerState::Degraded);
        assert_eq!(
            reason,
            "Tuned settings didn't hold after restart: J7 is running at 8.00 V instead of 7.95 V"
        );
        assert_eq!(
            j7.status, "running",
            "the board itself hashes at full speed"
        );
        set_j7(&mut boards, "baseline", 8.2);
        miner.boards = boards.clone();
        let (st, reason, _) = check(&miner);
        assert_eq!(st, MinerState::Degraded);
        assert!(
            reason.ends_with("J7 is running at 8.20 V instead of 7.95 V"),
            "{reason}"
        );

        // Below expected after its restarts: warned, and the chain says so.
        set_j7(&mut boards, "below_expected", 8.2);
        miner.boards = boards.clone();
        let (st, reason, j7) = check(&miner);
        assert_eq!(st, MinerState::Degraded);
        assert!(
            reason.contains("J7 is still below expected speed"),
            "{reason}"
        );
        assert!(
            reason.ends_with(
                "Turn the miner off at the wall for about a minute, then turn it back on."
            ),
            "{reason}"
        );
        assert_eq!(j7.status, "below_expected");

        // Warming up: a chain without its first measured minute yet.
        set_j7(&mut boards, "held", 7.95);
        boards[0].chip_telemetry[2].hashrate_hs = None;
        miner.boards = boards.clone();
        let (st, reason, _) = check(&miner);
        assert_eq!(st, MinerState::WarmingUp);
        assert_eq!(reason, "Measuring hashrate on J8");

        // Below expected speed from measured nonces against the chip clocks.
        for c in &mut boards[0].chip_telemetry {
            c.hashrate_hs = Some(1_100_000_000_000);
        }
        miner.boards = boards.clone();
        let (st, reason, j7) = check(&miner);
        assert_eq!(st, MinerState::Degraded);
        assert_eq!(reason, "Running below expected speed: 3.3 of about 9 TH/s");
        assert_eq!(j7.status, "below_expected");

        // A board that is off is not expected to hash.
        boards[0].chip_telemetry[0].running = false;
        boards[0].chip_telemetry[1].hashrate_hs = Some(2_690_000_000_000);
        boards[0].chip_telemetry[2].hashrate_hs = Some(3_230_000_000_000);
        miner.boards = boards;
        let (st, reason, _) = check(&miner);
        assert_eq!(st, MinerState::Degraded);
        assert!(reason.contains("J6 offline"), "{reason}");
    }

    #[test]
    fn power_and_efficiency_model_matches_calibrated_s9i_target() {
        use crate::api::feed::estimate_power;

        let (mut miner, boards) = sample_s9_telemetry();
        let fans = boards[0].fans.clone();
        miner.boards = boards;

        let (power, chain_watts) = estimate_power(&miner, &fans);
        assert!(power.estimated);
        assert_eq!(chain_watts.len(), 3);
        // Calibrated target: ~695 W wall and ~76 J/TH at 450/375/450 MHz @ 8.20 V, 40% fans.
        assert!(
            (680.0..=710.0).contains(&power.wall_watts),
            "expected ~695 W, got {}",
            power.wall_watts
        );
        let eff = power.efficiency_j_per_th.expect("efficiency present");
        assert!((74.0..=78.0).contains(&eff), "expected ~76 J/TH, got {eff}");
    }

    /// The UI security headers, which a 304 must carry as well as a 200.
    fn assert_ui_security_headers(headers: &HeaderMap) {
        let csp = headers
            .get("content-security-policy")
            .unwrap()
            .to_str()
            .unwrap();
        assert!(csp.contains("script-src 'self'"));
        assert_eq!(headers.get("x-content-type-options").unwrap(), "nosniff");
        assert_eq!(headers.get("x-frame-options").unwrap(), "DENY");
        assert_eq!(headers.get("referrer-policy").unwrap(), "no-referrer");
        assert!(headers.contains_key("permissions-policy"));
        assert_eq!(
            headers.get("cross-origin-opener-policy").unwrap(),
            "same-origin"
        );
    }

    async fn get_with_tag(app: Router, uri: &str, if_none_match: &str) -> Response {
        let req = Request::builder()
            .uri(uri)
            .header(header::IF_NONE_MATCH, if_none_match)
            .body(axum::body::Body::empty())
            .unwrap();
        app.oneshot(req).await.unwrap()
    }

    /// The page, scripts and stylesheet are revalidated on every load with
    /// an ETag; a matching tag gets a bodiless 304, a stale one the full
    /// file. Images keep their one-day cache and get no ETag.
    #[tokio::test]
    async fn page_files_are_revalidated_with_an_etag_and_images_keep_their_cache() {
        let fixtures = build_test_router(MinerTelemetry::default(), vec![]);
        let app = fixtures.router;
        for uri in ["/", "/ui/app.js", "/ui/theme.js", "/ui/style.css"] {
            let resp = get_response(app.clone(), uri).await;
            assert_eq!(resp.status(), StatusCode::OK, "{uri}");
            assert_eq!(
                resp.headers().get("cache-control").unwrap(),
                "no-cache",
                "{uri}"
            );
            assert_ui_security_headers(resp.headers());
            let tag = resp
                .headers()
                .get("etag")
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned();
            assert!(
                tag.starts_with('"') && tag.ends_with('"') && tag.len() == 18,
                "{tag}"
            );
            let full = resp.into_body().collect().await.unwrap().to_bytes();
            assert!(!full.is_empty());

            // A match, in every form a browser or proxy may send it.
            let weak = format!("W/{tag}");
            let listed = format!("\"0000000000000000\", {tag}");
            for header in [tag.as_str(), weak.as_str(), listed.as_str(), "*"] {
                let resp = get_with_tag(app.clone(), uri, header).await;
                assert_eq!(resp.status(), StatusCode::NOT_MODIFIED, "{uri} {header}");
                assert_eq!(resp.headers().get("etag").unwrap(), tag.as_str());
                assert_eq!(resp.headers().get("cache-control").unwrap(), "no-cache");
                assert_ui_security_headers(resp.headers());
                let body = resp.into_body().collect().await.unwrap().to_bytes();
                assert!(body.is_empty(), "{uri}: a 304 has no body");
            }

            // A stale tag gets the whole file again.
            let resp = get_with_tag(app.clone(), uri, "\"0123456789abcdef\"").await;
            assert_eq!(resp.status(), StatusCode::OK, "{uri}");
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(body, full, "{uri}");
        }
        for uri in ["/ui/mujina-logo.svg", "/favicon.png", "/favicon.ico"] {
            let resp = get_with_tag(app.clone(), uri, "*").await;
            assert_eq!(resp.status(), StatusCode::OK, "{uri}");
            assert_eq!(
                resp.headers().get("cache-control").unwrap(),
                "public, max-age=86400",
                "{uri}"
            );
            assert!(!resp.headers().contains_key("etag"), "{uri}");
        }
        // API responses are unchanged.
        let resp = get_with_tag(app.clone(), "/api/v1/feed", "*").await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get("cache-control").unwrap(), "no-store");
    }

    #[tokio::test]
    async fn ui_index_and_assets_return_strict_csp_and_no_external_urls() {
        let fixtures = build_test_router(MinerTelemetry::default(), vec![]);

        let resp = get_response(fixtures.router.clone(), "/").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let headers = resp.headers();
        let csp = headers
            .get("content-security-policy")
            .unwrap()
            .to_str()
            .unwrap();
        assert!(csp.contains("default-src 'self'"));
        assert!(csp.contains("script-src 'self'"));
        assert!(!csp.contains("unsafe-inline"));
        assert!(!csp.contains("unsafe-eval"));
        assert_eq!(headers.get("x-content-type-options").unwrap(), "nosniff");
        assert_eq!(headers.get("x-frame-options").unwrap(), "DENY");
        assert_eq!(headers.get("referrer-policy").unwrap(), "no-referrer");

        let html = String::from_utf8(
            resp.into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(html.contains("Miner status"));
        assert!(!html.contains("Current State"));
        assert!(html.contains("/api/v1/feed"));
        assert!(html.contains("/metrics"));
        assert!(!html.contains("http://"));
        // The only external URL allowed is the footer link to the source
        // repository, which loads no resources.
        let repo_link = r#"href="https://github.com/RealBusinessCat/mujina" target="_blank" rel="noopener noreferrer""#;
        assert!(html.contains(repo_link));
        assert!(html.contains(
            r#"href="https://256foundation.org/" target="_blank" rel="noopener noreferrer""#
        ));
        // The header logo links to the Mujina site in a new tab.
        assert!(
            html.contains(
                r#"href="https://mujina.org/" target="_blank" rel="noopener noreferrer""#
            )
        );
        // Only the two footer links and the header logo link may be external URLs.
        assert_eq!(html.matches("https://").count(), 3);

        let (js_status, js_body) = get(fixtures.router.clone(), "/ui/app.js").await;
        assert_eq!(js_status, StatusCode::OK);
        assert!(!js_body.contains("innerHTML"));
        assert!(!js_body.contains("outerHTML"));
        assert!(!js_body.contains("eval("));
        assert!(!js_body.contains("http://"));
        assert!(!js_body.contains("https://"));

        let (css_status, css_body) = get(fixtures.router.clone(), "/ui/style.css").await;
        assert_eq!(css_status, StatusCode::OK);
        assert!(!css_body.contains("http://"));
        assert!(!css_body.contains("https://"));
    }

    #[tokio::test]
    async fn api_v1_feed_returns_all_sections_and_never_leaks_password() {
        let tmp = std::env::temp_dir().join(format!("mujina-feed-test-{}.env", std::process::id()));
        std::fs::write(
            &tmp,
            "MUJINA_POOL_URL=stratum+tcp://pool.example.com:3333\n\
             MUJINA_POOL_USER=worker.alpha\n\
             MUJINA_POOL_PASS=super-secret-pass-999\n\
             MUJINA_S9_AUTOTUNE=auto\n",
        )
        .unwrap();

        let (miner, boards) = sample_s9_telemetry();
        let (router, _b_tx, _m_tx) = build_control_router(
            miner,
            boards,
            tmp.clone(),
            Arc::new(AtomicBool::new(false)),
            CancellationToken::new(),
            Arc::new(|| {}),
        );

        let resp = get_response(router, "/api/v1/feed").await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_security_headers(resp.headers(), true);
        let body = String::from_utf8(
            resp.into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        let _ = std::fs::remove_file(&tmp);

        assert!(!body.contains("super-secret-pass-999"));
        let feed: crate::api::feed::LiveFeed = serde_json::from_str(&body).unwrap();
        assert_eq!(feed.state, crate::api::feed::MinerState::Running);
        assert!(feed.power.estimated);
        assert_eq!(feed.chains.len(), 3);
        assert_eq!(feed.chains[0].chips.len(), 63);
        assert_eq!(feed.fans.len(), 2);
        assert!(feed.config.pool_password_set);
        assert_eq!(feed.config.pool_user, "worker.alpha");
    }

    #[tokio::test]
    async fn metrics_returns_valid_prometheus_text_format() {
        let (miner, boards) = sample_s9_telemetry();
        let fixtures = build_test_router(miner, boards);

        let resp = get_response(fixtures.router, "/metrics").await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/plain; version=0.0.4; charset=utf-8"
        );
        assert_security_headers(resp.headers(), true);

        let body = String::from_utf8(
            resp.into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(body.contains("# TYPE mujina_miner_state gauge"));
        assert!(body.contains("mujina_miner_state{state=\"running\"} 1"));
        assert!(body.contains("mujina_power_watts{estimated=\"true\"}"));
        assert!(body.contains("mujina_efficiency_j_per_th{estimated=\"true\"}"));
        assert!(body.contains("mujina_chain_voltage_volts{chain=\"6\"} 8.20"));
        assert!(body.contains("mujina_fan_rpm{fan=\"fan0\"} 2400"));
        assert!(body.contains("mujina_autotuner_stage{stage=\"locked\"} 1"));
    }

    #[tokio::test]
    async fn post_config_validates_csrf_and_writes_atomically_preserving_keys() {
        let tmp = std::env::temp_dir().join(format!("mujina-cfg-test-{}.env", std::process::id()));
        std::fs::write(
            &tmp,
            "# Keep this comment\n\
             MUJINA_S9_ENABLE=1\n\
             MUJINA_POOL_URL=stratum+tcp://old.example.com:3333\n\
             MUJINA_POOL_USER=old.worker\n\
             MUJINA_POOL_PASS=existing-pass\n",
        )
        .unwrap();

        let (router, _b_tx, _m_tx) = build_control_router(
            MinerTelemetry::default(),
            vec![],
            tmp.clone(),
            Arc::new(AtomicBool::new(false)),
            CancellationToken::new(),
            Arc::new(|| {}),
        );

        // Missing Origin/Referer -> 403 even with X-Mujina-Action.
        let req = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/config")
            .header(header::CONTENT_TYPE, "application/json")
            .header(CSRF_ACTION_HEADER, "1")
            .header(header::HOST, "127.0.0.1:7785")
            .body(Body::from(
                r#"{"pool_url":"stratum+tcp://new.example.com:3333","pool_user":"w.1","autotune":"auto"}"#,
            ))
            .unwrap();
        let resp = router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Mismatched Origin -> 403.
        let req = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/config")
            .header(header::CONTENT_TYPE, "application/json")
            .header(CSRF_ACTION_HEADER, "1")
            .header(header::HOST, "127.0.0.1:7785")
            .header(header::ORIGIN, "http://evil.example")
            .body(Body::from(
                r#"{"pool_url":"stratum+tcp://new.example.com:3333","pool_user":"w.1","autotune":"auto"}"#,
            ))
            .unwrap();
        let resp = router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Invalid inputs (bad scheme, shell metachars, bad autotune, oversized).
        let bad_payloads = [
            r#"{"pool_url":"http://pool.example.com:3333","pool_user":"w.1","autotune":"auto"}"#,
            r#"{"pool_url":"stratum+tcp://pool.example.com:3333;id","pool_user":"w.1","autotune":"auto"}"#,
            r#"{"pool_url":"stratum+tcp://pool.example.com:3333","pool_user":"w.1$(reboot)","autotune":"auto"}"#,
            r#"{"pool_url":"stratum+tcp://pool.example.com:3333","pool_user":"w.1","pool_pass":"a|b","autotune":"auto"}"#,
            r#"{"pool_url":"stratum+tcp://pool.example.com:3333","pool_user":"w.1","autotune":"turbo"}"#,
        ];
        for payload in bad_payloads {
            let req = Request::builder()
                .method(Method::POST)
                .uri("/api/v1/config")
                .header(header::CONTENT_TYPE, "application/json")
                .header(CSRF_ACTION_HEADER, "1")
                .header(header::HOST, "127.0.0.1:7785")
                .header(header::ORIGIN, "http://127.0.0.1:7785")
                .body(Body::from(payload))
                .unwrap();
            let resp = router.clone().oneshot(req).await.unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "expected 400 for {payload}"
            );
        }

        // Valid save with blank password preserves existing password & unrelated keys.
        let req = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/config")
            .header(header::CONTENT_TYPE, "application/json")
            .header(CSRF_ACTION_HEADER, "1")
            .header("sec-fetch-site", "same-origin")
            .header(header::HOST, "127.0.0.1:7785")
            .header(header::ORIGIN, "http://127.0.0.1:7785")
            .body(Body::from(
                r#"{"pool_url":"stratum2+tcp://pool.example.com:3333","pool_user":"bc1qworker.s9","pool_pass":"","autotune":"auto"}"#,
            ))
            .unwrap();
        let resp = router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let saved = std::fs::read_to_string(&tmp).unwrap();
        let _ = std::fs::remove_file(&tmp);
        assert!(saved.contains("# Keep this comment"));
        assert!(saved.contains("MUJINA_S9_ENABLE=1"));
        assert!(saved.contains("MUJINA_POOL_URL=stratum2+tcp://pool.example.com:3333"));
        assert!(saved.contains("MUJINA_POOL_USER=bc1qworker.s9"));
        assert!(saved.contains("MUJINA_POOL_PASS=existing-pass"));
        assert!(saved.contains("MUJINA_S9_AUTOTUNE=auto"));
    }

    /// The power price: checked, saved beside the config, shown in the
    /// feed at once, cleared back to the default, and protected like the
    /// other settings.
    #[tokio::test]
    async fn power_price_is_checked_saved_and_cleared_back_to_the_default() {
        let dir = std::env::temp_dir().join(format!("mujina-price-api-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("mujina.env");
        let price_file = super::super::power_price::price_path_for_config(&config);
        let (router, _b, _m) = build_control_router(
            MinerTelemetry::default(),
            vec![],
            config.clone(),
            Arc::new(AtomicBool::new(false)),
            CancellationToken::new(),
            Arc::new(|| {}),
        );
        let post = |body: &'static str, site: &'static str| {
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/power-price")
                .header(header::CONTENT_TYPE, "application/json")
                .header(CSRF_ACTION_HEADER, "1")
                .header("sec-fetch-site", site)
                .header(header::HOST, "127.0.0.1:7785")
                .header(header::ORIGIN, "http://127.0.0.1:7785")
                .body(Body::from(body))
                .unwrap()
        };
        let feed_price = || {
            let feed =
                crate::api::feed::build_live_feed(&MinerTelemetry::default(), false, &config);
            (feed.power.price_usd_per_kwh, feed.power.price_is_default)
        };

        // A new miner uses the US average.
        assert_eq!(feed_price(), (0.18, true));

        let resp = router
            .clone()
            .oneshot(post(r#"{"usd_per_kwh":0.1234}"#, "same-origin"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(feed_price(), (0.1234, false));

        // Bad values get a 400 and leave the saved price alone.
        for bad in [
            r#"{"usd_per_kwh":-0.1}"#,
            r#"{"usd_per_kwh":10.5}"#,
            r#"{"usd_per_kwh":0.12345}"#,
            r#"{"usd_per_kwh":"0.2"}"#,
            r#"{"usd_per_kwh":NaN}"#,
            r#"{"usd_per_kwh":Infinity}"#,
            r#"{"usd_per_kwh":1e999}"#,
            r#"{}"#,
            "cheap",
        ] {
            let resp = router
                .clone()
                .oneshot(post(bad, "same-origin"))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{bad}");
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            let text = String::from_utf8(body.to_vec()).unwrap();
            assert!(
                text.contains("power price") || text.contains("usd_per_kwh"),
                "{bad}: {text}"
            );
            assert_eq!(feed_price(), (0.1234, false), "{bad}");
        }

        // A cross-site request is refused before it is read.
        let resp = router
            .clone()
            .oneshot(post(r#"{"usd_per_kwh":1}"#, "cross-site"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(feed_price(), (0.1234, false));

        // Saving exactly the default is a saved price; 0 is valid too.
        let resp = router
            .clone()
            .oneshot(post(r#"{"usd_per_kwh":0.18}"#, "same-origin"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(feed_price(), (0.18, false));
        let resp = router
            .clone()
            .oneshot(post(r#"{"usd_per_kwh":0}"#, "same-origin"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(feed_price(), (0.0, false));
        assert_eq!(
            crate::api::feed::build_live_feed(&MinerTelemetry::default(), false, &config)
                .power
                .cost_since_boot_usd,
            0.0
        );

        // The file is what survives a restart.
        assert!(price_file.exists());

        // Clearing removes the saved price and returns to the default.
        let resp = router
            .clone()
            .oneshot(post(r#"{"usd_per_kwh":null}"#, "same-origin"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(!price_file.exists());
        assert_eq!(feed_price(), (0.18, true));

        // Only POST is routed.
        let resp = get_response(router.clone(), "/api/v1/power-price").await;
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn post_reboot_requires_confirm_and_same_origin_and_invokes_hook() {
        let reboot_flag = Arc::new(AtomicBool::new(false));
        let hook_called = Arc::new(AtomicBool::new(false));
        let hook_called_clone = Arc::clone(&hook_called);
        let shutdown = CancellationToken::new();

        let (router, _b_tx, _m_tx) = build_control_router(
            MinerTelemetry::default(),
            vec![],
            PathBuf::from("/tmp/nonexistent-mujina-reboot-test.env"),
            Arc::clone(&reboot_flag),
            shutdown.clone(),
            Arc::new(move || {
                hook_called_clone.store(true, std::sync::atomic::Ordering::SeqCst);
            }),
        );

        // confirm: false -> 400.
        let req = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/reboot")
            .header(header::CONTENT_TYPE, "application/json")
            .header(CSRF_ACTION_HEADER, "1")
            .header(header::HOST, "127.0.0.1:7785")
            .header(header::ORIGIN, "http://127.0.0.1:7785")
            .body(Body::from(r#"{"confirm":false}"#))
            .unwrap();
        let resp = router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert!(!shutdown.is_cancelled());

        // Missing Origin -> 403.
        let req = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/reboot")
            .header(header::CONTENT_TYPE, "application/json")
            .header(CSRF_ACTION_HEADER, "1")
            .header(header::HOST, "127.0.0.1:7785")
            .body(Body::from(r#"{"confirm":true}"#))
            .unwrap();
        let resp = router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert!(!shutdown.is_cancelled());

        // Valid confirmed reboot -> 202, flips rebooting state, cancels shutdown, invokes mocked hook.
        let req = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/reboot")
            .header(header::CONTENT_TYPE, "application/json")
            .header(CSRF_ACTION_HEADER, "1")
            .header("sec-fetch-site", "same-origin")
            .header(header::HOST, "127.0.0.1:7785")
            .header(header::ORIGIN, "http://127.0.0.1:7785")
            .body(Body::from(r#"{"confirm":true}"#))
            .unwrap();
        let resp = router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        assert!(reboot_flag.load(std::sync::atomic::Ordering::SeqCst));

        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(shutdown.is_cancelled());
        assert!(hook_called.load(std::sync::atomic::Ordering::SeqCst));
    }

    fn switch_post(body: &str, origin: Option<&str>, csrf: bool) -> Request<Body> {
        let mut req = fan_post(body, origin, csrf);
        *req.uri_mut() = "/api/v1/hashboard".parse().unwrap();
        req
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn hashboard_switch_saves_one_setting_for_the_next_start() {
        use crate::api::feed::{MinerState, build_live_feed, derive_miner_state};

        let dir = std::env::temp_dir().join(format!("mujina-switch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mujina.env");
        let original = "# my miner\nMUJINA_POOL_URL=stratum+tcp://pool.example.com:3333\n\
                        MUJINA_POOL_USER=worker\n# keep this\nMUJINA_S9_AUTOTUNE=auto\n";
        std::fs::write(&path, original).unwrap();

        // J6 and J8 hashing, J7 switched off for this run.
        let (mut miner, mut boards) = sample_s9_telemetry();
        boards[0].chip_telemetry.remove(1);
        boards[0].chains_off = vec![7];
        miner.boards = boards.clone();
        let (router, _b, _m) = build_control_router(
            miner.clone(),
            boards.clone(),
            path.clone(),
            Arc::new(AtomicBool::new(false)),
            CancellationToken::new(),
            Arc::new(|| {}),
        );
        let ok = Some("http://127.0.0.1:7785");
        let send = |body: &'static str, origin: Option<&'static str>, csrf: bool| {
            let router = router.clone();
            async move {
                router
                    .oneshot(switch_post(body, origin, csrf))
                    .await
                    .unwrap()
            }
        };

        // Same request checks as the other POST endpoints.
        let body = r#"{"chain":6,"on":false,"confirm":true}"#;
        assert_eq!(send(body, ok, false).await.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            send(body, Some("http://evil.example"), true).await.status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(send(body, None, true).await.status(), StatusCode::FORBIDDEN);
        // Strict board id and fields; turning off needs confirmation.
        for bad in [
            r#"{"chain":5,"on":true}"#,
            r#"{"chain":999,"on":true}"#,
            r#"{"chain":"6","on":true}"#,
            r#"{"chain":6,"on":true,"extra":1}"#,
            r#"{"chain":6,"on":false}"#,
        ] {
            assert!(
                send(bad, ok, true).await.status().is_client_error(),
                "{bad}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            original,
            "nothing saved"
        );

        // Overlapping changes are refused cleanly.
        {
            let _held = crate::api::control::SWITCH_LOCK.lock().await;
            assert_eq!(send(body, ok, true).await.status(), StatusCode::CONFLICT);
        }

        // Off: only the one line is added; the running miner is unchanged.
        assert_eq!(send(body, ok, true).await.status(), StatusCode::OK);
        let saved = std::fs::read_to_string(&path).unwrap();
        assert_eq!(saved, format!("{original}MUJINA_S9_CHAINS_OFF=6\n"));
        let feed = build_live_feed(&miner, false, &path);
        let j6 = feed.hashboards.iter().find(|s| s.chain == 6).unwrap();
        assert!(j6.on && !j6.on_after_restart, "on now, off after restart");
        let j7 = feed.hashboards.iter().find(|s| s.chain == 7).unwrap();
        assert!(!j7.on && j7.on_after_restart, "off now, on after restart");
        assert_eq!(feed.hashboards.len(), 3);

        // Switching J6 back on clears the pending change and the line.
        assert_eq!(
            send(r#"{"chain":6,"on":true}"#, ok, true).await.status(),
            StatusCode::OK
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);

        // J7 off now is not a fault: it is left out of the state, the
        // expected hashrate and the chain table.
        let (st, reason) = derive_miner_state(&miner, false);
        assert_eq!(st, MinerState::Running, "{reason}");
        assert!(feed.chains.iter().all(|c| c.chain != 7));
        assert!(feed.power.wall_watts > 0.0);

        // Every board off: its own plain state, no fault, switches still there.
        let mut all_off = miner.clone();
        all_off.boards[0].chip_telemetry.clear();
        all_off.boards[0].chains_off = vec![6, 7, 8];
        let (st, reason) = derive_miner_state(&all_off, false);
        assert_eq!((st, st.label()), (MinerState::HashboardsOff, "Off"));
        assert!(reason.starts_with("All hashboards are off"), "{reason}");
        assert_eq!(build_live_feed(&all_off, false, &path).hashboards.len(), 3);

        // A failed save is reported, never shown as success.
        let (bad_router, _b, _m) = build_control_router(
            miner,
            boards,
            dir.clone(), // a directory, so reading and writing it fails
            Arc::new(AtomicBool::new(false)),
            CancellationToken::new(),
            Arc::new(|| {}),
        );
        let resp = bad_router
            .oneshot(switch_post(body, ok, true))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let text = String::from_utf8(
            resp.into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(
            text.contains("Failed to save the hashboard setting"),
            "{text}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn fan_post(body: &str, origin: Option<&str>, csrf: bool) -> Request<Body> {
        let mut b = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/fan")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::HOST, "127.0.0.1:7785");
        if csrf {
            b = b.header(CSRF_ACTION_HEADER, "1");
        }
        if let Some(o) = origin {
            b = b.header(header::ORIGIN, o);
        }
        b.body(Body::from(body.to_string())).unwrap()
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn fan_mode_endpoint_validates_and_records_requests() {
        crate::api::fan_control::reset_for_test();
        let (router, _b, _m) = build_control_router(
            MinerTelemetry::default(),
            vec![],
            PathBuf::from("/tmp/nonexistent-mujina-fan-test.env"),
            Arc::new(AtomicBool::new(false)),
            CancellationToken::new(),
            Arc::new(|| {}),
        );
        let ok_origin = Some("http://127.0.0.1:7785");

        // Missing CSRF header -> 403.
        let resp = router
            .clone()
            .oneshot(fan_post(r#"{"mode":"auto"}"#, ok_origin, false))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Cross-origin -> 403.
        let resp = router
            .clone()
            .oneshot(fan_post(
                r#"{"mode":"auto"}"#,
                Some("http://evil.example"),
                true,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // No Origin/Referer -> 403.
        let resp = router
            .clone()
            .oneshot(fan_post(r#"{"mode":"auto"}"#, None, true))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Invalid bodies -> 400.
        for body in [
            r#"{"mode":"manual"}"#,
            r#"{"mode":"manual","percent":5}"#,
            r#"{"mode":"manual","percent":101}"#,
            r#"{"mode":"turbo"}"#,
            r#"{"mode":"auto","percent":50}"#,
        ] {
            let resp = router
                .clone()
                .oneshot(fan_post(body, ok_origin, true))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{body}");
        }
        // Unknown fields are rejected.
        let resp = router
            .clone()
            .oneshot(fan_post(r#"{"mode":"auto","x":1}"#, ok_origin, true))
            .await
            .unwrap();
        assert!(resp.status().is_client_error());
        assert_eq!(crate::api::fan_control::latest_seq(), 0);

        // Manual request below the safe floor is clamped to 50 %.
        let resp = router
            .clone()
            .oneshot(fan_post(
                r#"{"mode":"manual","percent":20}"#,
                ok_origin,
                true,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["mode"], "manual");
        assert_eq!(v["percent"], 50);
        assert_eq!(v["clamped"], true);
        let mut seen = 0;
        assert_eq!(
            crate::api::fan_control::take_new(&mut seen),
            Some(crate::api::fan_control::FanModeRequest::Manual(50))
        );

        // Back to auto.
        let resp = router
            .clone()
            .oneshot(fan_post(r#"{"mode":"auto"}"#, ok_origin, true))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            crate::api::fan_control::take_new(&mut seen),
            Some(crate::api::fan_control::FanModeRequest::Auto)
        );
        crate::api::fan_control::reset_for_test();
    }

    #[tokio::test]
    async fn favicon_routes_serve_icons_without_404() {
        let fixtures = build_test_router(MinerTelemetry::default(), vec![]);
        for (path, content_type, magic) in [
            ("/favicon.png", "image/png", &b"\x89PNG"[..]),
            ("/favicon.ico", "image/x-icon", &b"\x00\x00\x01\x00"[..]),
            ("/favicon.svg", "image/x-icon", &b"\x00\x00\x01\x00"[..]),
        ] {
            let resp = get_response(fixtures.router.clone(), path).await;
            assert_eq!(resp.status(), StatusCode::OK, "{path}");
            assert_eq!(
                resp.headers().get(header::CONTENT_TYPE).unwrap(),
                content_type
            );
            assert_eq!(
                resp.headers().get(header::CACHE_CONTROL).unwrap(),
                "public, max-age=86400"
            );
            let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16)
                .await
                .unwrap();
            assert!(bytes.starts_with(magic), "{path}");
            // Compact embedded assets keep the binary small.
            assert!(bytes.len() < 16 * 1024, "{path} is {} bytes", bytes.len());
        }
        let (status, body) = get(fixtures.router.clone(), "/").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains(
            r#"<link rel="icon" type="image/png" sizes="64x64" href="/favicon.png?v=4">"#
        ));
    }

    #[test]
    fn host_header_allows_ip_literals_localhost_and_local_names() {
        for host in [
            "127.0.0.1",
            "127.0.0.1:7785",
            "192.0.2.10:80",
            "[::1]",
            "[::1]:7785",
            "[2001:db8::1]:7785",
            "localhost",
            "localhost:7785",
            "LOCALHOST:7785",
            "miner.local",
            "antminer-s9.local:7785",
            "a.b.local",
        ] {
            assert!(super::host_allowed(host), "{host} should be allowed");
        }
    }

    #[test]
    fn host_header_rejects_dns_names_and_malformed_authorities() {
        for host in [
            "",
            "evil.example",
            "evil.example:7785",
            "miner",
            "local",
            ".local",
            "-bad.local",
            "bad-.local",
            "bad_name.local",
            "localhost.evil.example",
            "127.0.0.1.evil.example",
            "127.0.0.1:",
            "127.0.0.1:99999",
            "127.0.0.1:abc",
            "[::1",
            "[::1]x",
            "[not-v6]",
            "::1",
            "user@127.0.0.1",
        ] {
            assert!(!super::host_allowed(host), "{host} should be rejected");
        }
    }

    #[tokio::test]
    async fn requests_with_foreign_host_header_are_rejected() {
        let fixtures = build_test_router(MinerTelemetry::default(), vec![]);
        for (host, expected) in [
            ("127.0.0.1:7785", StatusCode::OK),
            ("miner.local", StatusCode::OK),
            ("evil.example:7785", StatusCode::MISDIRECTED_REQUEST),
        ] {
            let req = Request::builder()
                .uri("/api/v0/health")
                .header(header::HOST, host)
                .body(axum::body::Body::empty())
                .unwrap();
            let resp = fixtures.router.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), expected, "Host: {host}");
        }
    }

    #[tokio::test]
    async fn autotune_reset_enforces_csrf_and_signals_reset() {
        let (router, _b, _m) = build_control_router(
            MinerTelemetry::default(),
            vec![],
            PathBuf::from("/tmp/nonexistent-mujina-retune-test.env"),
            Arc::new(AtomicBool::new(false)),
            CancellationToken::new(),
            Arc::new(|| {}),
        );
        let before = crate::api::autotune_reset::latest_seq();

        // Missing X-Mujina-Action -> 403, no reset.
        let req = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/autotune/reset")
            .header(header::HOST, "127.0.0.1:7785")
            .header(header::ORIGIN, "http://127.0.0.1:7785")
            .body(Body::empty())
            .unwrap();
        let resp = router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Cross-site fetch -> 403.
        let req = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/autotune/reset")
            .header(CSRF_ACTION_HEADER, "1")
            .header("sec-fetch-site", "cross-site")
            .header(header::HOST, "127.0.0.1:7785")
            .header(header::ORIGIN, "http://127.0.0.1:7785")
            .body(Body::empty())
            .unwrap();
        let resp = router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Foreign Origin -> 403.
        let req = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/autotune/reset")
            .header(CSRF_ACTION_HEADER, "1")
            .header(header::HOST, "127.0.0.1:7785")
            .header(header::ORIGIN, "http://evil.example")
            .body(Body::empty())
            .unwrap();
        let resp = router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Missing Origin and Referer -> 403.
        let req = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/autotune/reset")
            .header(CSRF_ACTION_HEADER, "1")
            .header(header::HOST, "127.0.0.1:7785")
            .body(Body::empty())
            .unwrap();
        let resp = router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(crate::api::autotune_reset::latest_seq(), before);

        // Valid request while autotuning is off -> 409 with a clear error,
        // and nothing is queued.
        let valid = || {
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/autotune/reset")
                .header(CSRF_ACTION_HEADER, "1")
                .header("sec-fetch-site", "same-origin")
                .header(header::HOST, "127.0.0.1:7785")
                .header(header::ORIGIN, "http://127.0.0.1:7785")
                .body(Body::empty())
                .unwrap()
        };
        use crate::api::autotune_reset::{ResetAvailability, set_availability};
        for state in [ResetAvailability::AutotuneOff, ResetAvailability::NoBoard] {
            set_availability(state);
            let resp = router.clone().oneshot(valid()).await.unwrap();
            assert_eq!(resp.status(), StatusCode::CONFLICT, "{state:?}");
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            assert!(String::from_utf8_lossy(&body).contains("\"error\""));
            assert_eq!(crate::api::autotune_reset::latest_seq(), before);
        }

        // Valid same-origin request with autotuning on -> 202 and the reset
        // sequence advances.
        set_availability(ResetAvailability::Ready);
        let req = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/autotune/reset")
            .header(CSRF_ACTION_HEADER, "1")
            .header("sec-fetch-site", "same-origin")
            .header(header::HOST, "127.0.0.1:7785")
            .header(header::ORIGIN, "http://127.0.0.1:7785")
            .body(Body::empty())
            .unwrap();
        let resp = router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        assert!(crate::api::autotune_reset::latest_seq() > before);
    }
}
