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
const LOGO_SVG: &str = include_str!("ui/mujina-logo.svg");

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

/// GET /ui/mujina-logo.svg: official Mujina wordmark shown in the header.
pub async fn get_logo() -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "image/svg+xml"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        LOGO_SVG,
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Both password inputs always show the plain "x" placeholder, and the
    /// script never rewrites it when a password is already saved.
    #[test]
    fn password_placeholders_stay_simple_x() {
        for id in ["cfg-pool-pass", "cfg-fallback-pass"] {
            let line = INDEX_HTML
                .lines()
                .find(|l| l.contains(&format!(r#"id="{id}""#)))
                .unwrap_or_else(|| panic!("missing input {id}"));
            assert!(line.contains(r#"placeholder="x""#), "{id}: {line}");
        }
        assert!(!INDEX_HTML.contains("Password saved"));
        assert!(!APP_JS.contains("Password saved"));
        assert!(!APP_JS.contains("leave blank to keep"));
        assert!(!APP_JS.contains("placeholder"));
    }

    /// After a save, the script clears both password fields, and blank
    /// values are still sent so the server keeps the saved passwords.
    #[test]
    fn blank_password_fields_are_submitted_unchanged() {
        assert!(APP_JS.contains(r#"pool_pass: el("cfg-pool-pass").value"#));
        assert!(APP_JS.contains(r#"fallback_pool_pass: el("cfg-fallback-pass").value"#));
    }

    /// Fan Apply shows busy feedback on the button and, on success, redraws
    /// the Cooling controls from the API response and holds that setting
    /// until the feed confirms it, so stale polls cannot snap it back.
    #[test]
    fn fan_apply_updates_cooling_controls_immediately() {
        assert!(APP_JS.contains(r#"btn.textContent = "Applying...""#));
        assert!(APP_JS.contains(r#"btn.textContent = "Apply""#));
        assert!(APP_JS.contains("fanPending = {"));
        assert!(APP_JS.contains("renderFanControl(fanControlReported);"));
        assert!(APP_JS.contains("fanPendingConfirmed(reported)"));
        assert!(APP_JS.contains("Date.now() > fanPending.until"));
    }

    /// Feed responses are numbered, and a response older than the one
    /// already rendered is dropped.
    #[test]
    fn stale_feed_responses_are_ignored() {
        assert!(APP_JS.contains("const seq = ++feedRequests;"));
        assert!(APP_JS.contains("if (seq < feedRendered) return;"));
    }

    /// The header has three zones in order: the Mujina logo link (top left,
    /// opening mujina.org in a new tab), the live Current State (top center),
    /// and the updated clock plus Reboot button (top right).
    #[test]
    fn header_has_logo_centered_state_and_controls() {
        let header = INDEX_HTML
            .split("<header class=\"topbar\">")
            .nth(1)
            .and_then(|rest| rest.split("</header>").next())
            .expect("topbar header");
        let logo = header.find("class=\"brand-logo\"").expect("logo link");
        let state = header.find("class=\"brand current-state\"").expect("state");
        let controls = header.find("class=\"refresh-controls\"").expect("controls");
        assert!(logo < state && state < controls);
        assert!(header.contains(
            "href=\"https://mujina.org/\" target=\"_blank\" rel=\"noopener noreferrer\""
        ));
        assert!(header.contains("<img src=\"/ui/mujina-logo.svg\" alt=\"Mujina\""));
        assert!(header.contains("id=\"last-updated\""));
        assert!(header.contains("id=\"reboot-btn\""));
        // Embedded, self-contained wordmark: vector paths, no external references.
        assert!(LOGO_SVG.starts_with("<svg xmlns=\"http://www.w3.org/2000/svg\""));
        assert!(!LOGO_SVG.contains("href"));
        assert!(!LOGO_SVG.contains("<script"));
        // Three-column grid keeps the state in the center zone.
        assert!(STYLE_CSS.contains("grid-template-columns: minmax(0, 1fr) auto minmax(0, 1fr);"));
    }

    /// The page points at the official Mujina favicon with cache-buster v=4.
    #[test]
    fn favicon_links_use_cache_buster_v4() {
        assert!(INDEX_HTML.contains("href=\"/favicon.png?v=4\""));
        assert!(INDEX_HTML.contains("href=\"/favicon.ico?v=4\""));
        assert!(!INDEX_HTML.contains("?v=3"));
        assert!(FAVICON_PNG.starts_with(b"\x89PNG"));
    }

    /// The Autotuner card button reads "Force New Autotune" (the old
    /// "Force Autotune" label is gone) and sits in the card's action row.
    #[test]
    fn autotuner_button_is_labeled_force_new_autotune() {
        assert!(INDEX_HTML.contains(r#"id="retune-btn""#));
        assert!(INDEX_HTML.contains(">Force New Autotune</button>"));
        assert!(!INDEX_HTML.contains(">Force Autotune</button>"));
        assert!(INDEX_HTML.contains(r#"class="stat-card stat-card-autotuner""#));
        assert!(INDEX_HTML.contains(r#"id="retune-confirm-btn""#));
        // The action row is pushed to the bottom right of the card.
        assert!(STYLE_CSS.contains(".stat-card-autotuner .stat-actions {"));
        assert!(STYLE_CSS.contains("justify-content: flex-end;"));
    }

    /// setupRetune lives inside the outer IIFE, so its helpers (el,
    /// setActionStatus) are in scope, and nothing follows the IIFE close.
    #[test]
    fn setup_retune_is_inside_outer_iife() {
        let setup = APP_JS
            .find("(function setupRetune() {")
            .expect("setupRetune");
        let close = APP_JS.rfind("})();").expect("IIFE close");
        assert!(setup < close, "setupRetune must come before the IIFE close");
        assert_eq!(
            APP_JS[close..].trim(),
            "})();",
            "no code after the IIFE close"
        );
        assert!(APP_JS.trim_end().ends_with("})();"));
    }
}
