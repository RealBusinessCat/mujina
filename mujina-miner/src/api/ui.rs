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

    /// The separate Pool & Tuning Settings pane is gone; its pool form now
    /// lives inside Pool & Shares, hidden until the Edit button is used.
    #[test]
    fn pool_settings_pane_is_folded_into_pool_and_shares() {
        assert!(!INDEX_HTML.contains("Pool and Tuning Settings"));
        assert!(!INDEX_HTML.contains("Pool &amp; Tuning Settings"));
        let panel = INDEX_HTML
            .split(r#"<section class="panel" aria-label="Pool and Shares">"#)
            .nth(1)
            .and_then(|rest| rest.split("</section>").next())
            .expect("Pool & Shares panel");
        assert!(panel.contains(r#"id="pool-edit-btn""#));
        assert!(
            panel.contains(
                r#"<form id="config-form" class="config-form" autocomplete="off" hidden>"#
            )
        );
        for id in [
            "cfg-pool-url",
            "cfg-pool-user",
            "cfg-pool-pass",
            "cfg-pool-authority",
            "cfg-fallback-url",
            "cfg-fallback-user",
            "cfg-fallback-pass",
            "cfg-fallback-authority",
            "save-config-btn",
            "cancel-config-btn",
        ] {
            assert!(panel.contains(&format!(r#"id="{id}""#)), "missing {id}");
        }
        // The old auto-fit strip grid and fallback cells are gone.
        assert!(!INDEX_HTML.contains("strip-grid"));
        assert!(!INDEX_HTML.contains("fallback-kv"));
        assert!(!STYLE_CSS.contains(".strip-grid"));
    }

    /// Read-only Pool & Shares: the connection badge is the first item of
    /// the primary row, and the fallback pool is its own row underneath
    /// with its own badge on the left, hidden when no fallback exists.
    #[test]
    fn pool_rows_put_status_badges_on_the_left() {
        let view = INDEX_HTML
            .split(r#"<div id="pool-view""#)
            .nth(1)
            .and_then(|rest| rest.split(r#"<form id="config-form""#).next())
            .expect("pool view");
        let primary = view.find(r#"id="pool-primary-row""#).expect("primary row");
        let badge = view
            .find(r#"id="pool-status-badge""#)
            .expect("primary badge");
        let active = view.find(r#"id="pool-active""#).expect("active pool");
        let fallback = view
            .find(r#"id="pool-fallback-row" hidden"#)
            .expect("fallback row");
        let fb_badge = view
            .find(r#"id="fallback-status-badge""#)
            .expect("fallback badge");
        let fb_url = view
            .find(r#"id="fallback-pool-url""#)
            .expect("fallback url");
        assert!(primary < badge && badge < active && active < fallback);
        assert!(fallback < fb_badge && fb_badge < fb_url);
        // The header no longer carries the badge; Edit sits top right.
        let header = INDEX_HTML
            .split(r#"<section class="panel" aria-label="Pool and Shares">"#)
            .nth(1)
            .and_then(|rest| rest.split(r#"<div id="pool-view""#).next())
            .expect("pool header");
        assert!(!header.contains("pool-status-badge"));
        assert!(header.contains(r#"id="pool-edit-btn""#));
        // Shared columns line the fallback row up under the primary row,
        // and pool URLs stay on one line on desktop widths.
        assert!(STYLE_CSS.contains("grid-template-columns: subgrid;"));
        assert!(STYLE_CSS.contains(".pool-url-kv .v {"));
        assert!(APP_JS.contains(r#"el("pool-fallback-row").hidden = !hasFallback;"#));
    }

    /// Edit opens the form, Cancel discards edits, and a successful save
    /// returns to the read-only view and shows the reboot prompt, whose
    /// Reboot Now button uses the shared confirmed reboot request.
    #[test]
    fn pool_edit_save_shows_reboot_prompt() {
        assert!(APP_JS.contains(r#"el("pool-edit-btn").addEventListener("click""#));
        assert!(APP_JS.contains(r#"el("cancel-config-btn").addEventListener("click""#));
        assert!(APP_JS.contains("setPoolEditing(true);"));
        assert!(APP_JS.contains("setPoolEditing(false);"));
        assert!(APP_JS.contains(r#"el("pool-reboot-prompt").hidden = false;"#));
        assert!(INDEX_HTML.contains("Pool settings saved. Reboot the miner to apply changes."));
        assert!(INDEX_HTML.contains(r#"id="pool-reboot-btn""#));
        assert!(INDEX_HTML.contains(r#"id="pool-reboot-dismiss""#));
        assert!(APP_JS.contains(r#"requestReboot(el("pool-reboot-btn"));"#));
        assert!(APP_JS.contains(r#"requestReboot(el("reboot-btn"));"#));
        assert!(APP_JS.contains(r#"body: JSON.stringify({ confirm: true }),"#));
        // Same save contract: blank passwords are sent and CSRF header kept.
        assert!(APP_JS.contains(r#"fetch("/api/v1/config"#));
        assert!(APP_JS.contains(r#""X-Mujina-Action": "1"#));
    }

    /// Both status helpers go through setStatus, which holds a green
    /// success message for 4.5 s, fades it (350 ms CSS transition), then
    /// clears its text and status class.
    #[test]
    fn success_status_messages_fade_and_clear() {
        assert!(
            APP_JS.contains(r#"setStatus(el("fan-control-status"), "action-status", msg, ok);"#)
        );
        assert!(APP_JS.contains(
            r#"setStatus(el("action-status"), "action-status pool-action-status", msg, ok);"#
        ));
        assert!(APP_JS.contains("const STATUS_HOLD_MS = 4500;"));
        assert!(APP_JS.contains("const STATUS_FADE_MS = 350;"));
        assert!(APP_JS.contains(
            r#"if (ok && msg && !msg.endsWith("...")) scheduleStatusClear(node, baseClass);"#
        ));
        assert!(APP_JS.contains(r#"node.classList.add("status-fading");"#));
        assert!(APP_JS.contains("timers.clear = window.setTimeout(clear, STATUS_FADE_MS);"));
        assert!(APP_JS.contains("}, STATUS_HOLD_MS);"));
        // Clearing resets the text and drops the ok/err/fading classes.
        assert!(APP_JS.contains("node.textContent = \"\";\n      node.className = baseClass;"));
        assert!(STYLE_CSS.contains(".action-status.status-fading {"));
        assert!(STYLE_CSS.contains("transition: opacity 350ms ease;"));
        assert!(STYLE_CSS.contains(
            "@media (prefers-reduced-motion: reduce) {\n  .action-status {\n    transition: none;"
        ));
        assert!(APP_JS.contains("if (reduceMotion) {\n        clear();\n        return;\n      }"));
    }

    /// Every new message for an element cancels that element's pending
    /// fade/clear first, so a newer message is never cleared early by an
    /// older timer. Errors are never scheduled to clear.
    #[test]
    fn new_status_message_resets_timer_and_errors_stay() {
        let set_status = APP_JS
            .split("function setStatus(node, baseClass, msg, ok) {")
            .nth(1)
            .and_then(|rest| rest.split("\n  }").next())
            .expect("setStatus body");
        let cancel = set_status.find("cancelStatusClear(node);").expect("cancel");
        let schedule = set_status
            .find("scheduleStatusClear(node, baseClass)")
            .expect("schedule");
        assert!(cancel < schedule);
        assert!(APP_JS.contains("window.clearTimeout(timers.fade);"));
        assert!(APP_JS.contains("window.clearTimeout(timers.clear);"));
        assert!(APP_JS.contains(r#"node.classList.remove("status-fading");"#));
        // The schedule call is guarded by "ok", so error messages stay.
        assert!(set_status.contains("if (ok &&"));
        // Timers are tracked per element.
        assert!(APP_JS.contains("statusTimers.set(node, timers);"));
        assert!(APP_JS.contains("statusTimers.get(node)"));
    }

    /// The actionable "Pool settings saved. Reboot the miner..." prompt is
    /// its own element with Reboot Now / Dismiss buttons; no timer hides it.
    #[test]
    fn pool_reboot_prompt_is_not_auto_hidden() {
        assert!(INDEX_HTML.contains(
            r#"<div id="pool-reboot-prompt" class="reboot-prompt" role="status" hidden>"#
        ));
        assert!(!APP_JS.contains(r#"setStatus(el("pool-reboot-prompt")"#));
        assert!(!APP_JS.contains(r#"scheduleStatusClear(el("pool-reboot-prompt")"#));
        // Only Edit (or its own Dismiss button) hides the prompt.
        let hides = APP_JS
            .matches(r#"el("pool-reboot-prompt").hidden = true;"#)
            .count();
        assert_eq!(hides, 2);
    }
}
