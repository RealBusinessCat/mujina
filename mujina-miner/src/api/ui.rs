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
const FAVICON_SVG: &str = include_str!("ui/favicon.svg");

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

/// GET /favicon.svg and GET /favicon.ico: built-in SVG favicon.
///
/// Browsers request /favicon.ico on their own, so both paths serve the
/// same embedded SVG and neither returns 404.
pub async fn get_favicon() -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "image/svg+xml"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        FAVICON_SVG,
    )
        .into_response()
}
