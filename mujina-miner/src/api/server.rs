//! HTTP server lifecycle and router construction.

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

use super::{
    commands::SchedulerCommand,
    registry::{BoardRegistration, BoardRegistry},
    v0,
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
const CSP_SWAGGER: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; font-src 'self'; connect-src 'self'; object-src 'none'; base-uri 'self'; form-action 'none'; frame-ancestors 'none'";
const PERMISSIONS_POLICY: &str = "camera=(), microphone=(), geolocation=(), payment=(), usb=()";

/// API server configuration.
#[derive(Debug, Clone)]
pub struct ApiConfig {
    /// Address and port to bind the API server to.
    pub bind_addr: String,
}

/// Shared application state available to all handlers.
#[derive(Clone)]
pub(crate) struct SharedState {
    pub miner_telemetry_rx: watch::Receiver<MinerTelemetry>,
    pub board_registry: Arc<Mutex<BoardRegistry>>,
    pub scheduler_cmd_tx: mpsc::Sender<SchedulerCommand>,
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

    let app = build_router(miner_telemetry_rx, board_registry, scheduler_cmd_tx);

    let listener = TcpListener::bind(&config.bind_addr).await?;
    let actual_addr = listener.local_addr()?;

    info!(url = %format!("http://{}", actual_addr), "API server listening.");

    // Warn if binding to non-localhost addresses
    if !actual_addr.ip().is_loopback() {
        warn!(
            "API server is bound to a non-localhost address ({}).              This exposes the API to the network without authentication.",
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

/// Build the application router with all API routes and security middleware.
pub(crate) fn build_router(
    miner_telemetry_rx: watch::Receiver<MinerTelemetry>,
    board_registry: Arc<Mutex<BoardRegistry>>,
    scheduler_cmd_tx: mpsc::Sender<SchedulerCommand>,
) -> Router {
    let state = SharedState {
        miner_telemetry_rx,
        board_registry,
        scheduler_cmd_tx,
    };

    let (router, api) = OpenApiRouter::new()
        .nest("/api/v0", v0::routes())
        .with_state(state)
        .split_for_parts();

    router
        .route("/", routing::get(Redirect::permanent("/swagger-ui")))
        .route("/api", routing::get(Redirect::permanent("/swagger-ui")))
        .merge(SwaggerUi::new("/swagger-ui").url("/api/v0/openapi.json", api))
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BODY_BYTES))
        .layer(middleware::from_fn(csrf_guard))
        .layer(middleware::from_fn(request_timeout))
        .layer(middleware::from_fn(security_headers))
        .layer(
            TraceLayer::new_for_http()
                .make_span_with(DefaultMakeSpan::new().level(Level::TRACE))
                .on_response(DefaultOnResponse::new().level(Level::TRACE)),
        )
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

    let csp = if path.starts_with("/swagger-ui") {
        CSP_SWAGGER
    } else {
        CSP_API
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
        HeaderValue::from_static("strict-origin-when-cross-origin"),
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

    if path.starts_with("/api/") {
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
                voltage_v: 8.15,
                chips: vec![ChipTelemetry {
                    chip: 0,
                    freq_mhz: 425,
                    valid_nonces: 120,
                    duplicates: 11,
                    hw_errors: 0,
                    below_target: 0,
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
}
