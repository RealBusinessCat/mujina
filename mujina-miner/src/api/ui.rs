//! Embedded bare-bones Braiins-style dark web UI.
//!
//! All HTML, CSS, and JavaScript assets are embedded at compile time with
//! zero external CDNs, fonts, or scripts.

use axum::{
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};

const INDEX_HTML: &str = include_str!("ui/index.html");
const STYLE_CSS: &str = include_str!("ui/style.css");
const APP_JS: &str = include_str!("ui/app.js");
const FAVICON_PNG: &[u8] = include_bytes!("ui/favicon.png");
const FAVICON_ICO: &[u8] = include_bytes!("ui/favicon.ico");

/// `GET /` — main status dashboard HTML.
pub async fn get_index() -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        INDEX_HTML,
    )
        .into_response()
}

/// `GET /ui/style.css` — embedded stylesheet.
pub async fn get_style() -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        STYLE_CSS,
    )
        .into_response()
}

/// `GET /ui/app.js` — embedded XSS-safe dashboard script.
pub async fn get_script() -> Response {
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        APP_JS,
    )
        .into_response()
}

/// GET /favicon.png: 64x64 PNG favicon.
pub async fn get_favicon_png() -> Response {
    favicon_response("image/png", FAVICON_PNG)
}

/// GET /favicon.ico, and GET /favicon.svg for browsers or bookmarks that
/// still request the old SVG path: multi-size ICO favicon.
pub async fn get_favicon_ico() -> Response {
    favicon_response("image/x-icon", FAVICON_ICO)
}

fn favicon_response(content_type: &'static str, bytes: &'static [u8]) -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        bytes,
    )
        .into_response()
}
