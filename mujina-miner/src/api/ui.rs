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
