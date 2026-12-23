//! Embedded web UI: the miner dashboard with dark and light themes.
//!
//! All HTML, CSS, and JavaScript assets are embedded at compile time with
//! zero external CDNs, fonts, or scripts.

use std::sync::LazyLock;

use axum::{
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};

const INDEX_HTML: &str = include_str!("ui/index.html");
const STYLE_CSS: &str = include_str!("ui/style.css");
const APP_JS: &str = include_str!("ui/app.js");
const FAVICON_PNG: &[u8] = include_bytes!("ui/favicon.png");
const FAVICON_ICO: &[u8] = include_bytes!("ui/favicon.ico");
const LOGO_SVG: &str = include_str!("ui/mujina-logo.svg");
const THEME_JS: &str = include_str!("ui/theme.js");

const HTML_TYPE: &str = "text/html; charset=utf-8";
const CSS_TYPE: &str = "text/css; charset=utf-8";
const JS_TYPE: &str = "application/javascript; charset=utf-8";

/// The page, its scripts and its stylesheet are checked with the miner on
/// every load (`no-cache`), so a browser never keeps running an old page
/// after an update. The ETag makes that check cheap: an unchanged file
/// answers 304 with no body. Images keep their one-day cache.
const REVALIDATE: &str = "no-cache";

/// A strong ETag from a file's bytes (64-bit FNV-1a, in hex). It only has
/// to change when the file changes; it is not a security check.
fn content_tag(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("\"{hash:016x}\"")
}

// Each tag is worked out once, on first use.
static INDEX_TAG: LazyLock<String> = LazyLock::new(|| content_tag(INDEX_HTML.as_bytes()));
static STYLE_TAG: LazyLock<String> = LazyLock::new(|| content_tag(STYLE_CSS.as_bytes()));
static APP_TAG: LazyLock<String> = LazyLock::new(|| content_tag(APP_JS.as_bytes()));
static THEME_TAG: LazyLock<String> = LazyLock::new(|| content_tag(THEME_JS.as_bytes()));

/// True when the request's If-None-Match names this tag: `*`, the tag
/// itself, or its weak form `W/"…"`, alone or in a comma-separated list.
fn tag_matches(headers: &HeaderMap, tag: &str) -> bool {
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .any(|t| t == "*" || t.strip_prefix("W/").unwrap_or(t) == tag)
}

/// Serves one embedded text file with no-cache and its ETag, or a bodiless
/// 304 when the browser already has this version. The security headers
/// are added to both by the server's middleware.
fn revalidated(
    headers: &HeaderMap,
    body: &'static str,
    content_type: &'static str,
    tag: &str,
) -> Response {
    let tag_value = HeaderValue::from_str(tag).expect("hex ETag is a valid header value");
    let cache = (header::CACHE_CONTROL, HeaderValue::from_static(REVALIDATE));
    if tag_matches(headers, tag) {
        return (StatusCode::NOT_MODIFIED, [(header::ETAG, tag_value), cache]).into_response();
    }
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, HeaderValue::from_static(content_type)),
            (header::ETAG, tag_value),
            cache,
        ],
        body,
    )
        .into_response()
}

/// `GET /` — main status dashboard HTML.
pub async fn get_index(headers: HeaderMap) -> Response {
    revalidated(&headers, INDEX_HTML, HTML_TYPE, &INDEX_TAG)
}

/// `GET /ui/style.css` — embedded stylesheet.
pub async fn get_style(headers: HeaderMap) -> Response {
    revalidated(&headers, STYLE_CSS, CSS_TYPE, &STYLE_TAG)
}

/// `GET /ui/app.js` — embedded XSS-safe dashboard script.
pub async fn get_script(headers: HeaderMap) -> Response {
    revalidated(&headers, APP_JS, JS_TYPE, &APP_TAG)
}

/// `GET /ui/mujina-logo.svg` — Mujina wordmark shown in the header.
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

/// `GET /ui/theme.js` — applies the saved Light / Dark theme before first paint.
pub async fn get_theme_script(headers: HeaderMap) -> Response {
    revalidated(&headers, THEME_JS, JS_TYPE, &THEME_TAG)
}

/// `GET /favicon.png` — 64x64 PNG favicon.
pub async fn get_favicon_png() -> Response {
    favicon_response("image/png", FAVICON_PNG)
}

/// `GET /favicon.ico` and `GET /favicon.svg` — multi-size ICO favicon (the
/// SVG path is kept for browsers or bookmarks that still request it).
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
    /// opening mujina.org in a new tab), the live Miner status (top center),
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
        assert!(header.contains("<svg class=\"brand-wordmark\""));
        assert!(header.contains("aria-label=\"Mujina\""));
        assert!(header.contains("id=\"last-updated\""));
        assert!(header.contains("id=\"reboot-btn\""));
        // Embedded, self-contained wordmark: vector paths, no external references.
        assert!(LOGO_SVG.starts_with("<svg xmlns=\"http://www.w3.org/2000/svg\""));
        assert!(!LOGO_SVG.contains("href"));
        assert!(!LOGO_SVG.contains("<script"));
        // Three-column grid keeps the state in the center zone.
        assert!(STYLE_CSS.contains("grid-template-columns: minmax(0, 1fr) auto minmax(0, 1fr);"));
    }

    /// The page points at the Mujina favicon with cache-buster v=4.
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
        assert!(APP_JS.contains(r#"el("pool-fallback-row").hidden = !fb.show;"#));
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

    /// The footer has a Light / Dark toggle button after the footer links.
    #[test]
    fn footer_has_theme_toggle() {
        let footer = INDEX_HTML
            .split("<footer class=\"footer\">")
            .nth(1)
            .and_then(|rest| rest.split("</footer>").next())
            .expect("footer");
        let foundation = footer.find("footer-foundation").expect("foundation link");
        let toggle = footer.find(r#"id="theme-toggle""#).expect("theme toggle");
        assert!(foundation < toggle);
        assert!(footer.contains(r#"<button id="theme-toggle" type="button" class="theme-toggle""#));
        assert!(footer.contains(r#"aria-pressed="false""#));
        assert!(footer.contains(r#"<span id="theme-toggle-label">Light mode</span>"#));
    }

    /// The theme script is an external same-origin file loaded in <head>
    /// before the stylesheet, and the page has no inline script (strict CSP).
    #[test]
    fn theme_script_loads_before_css_and_no_inline_scripts() {
        let theme = INDEX_HTML
            .find(r#"<script src="/ui/theme.js"></script>"#)
            .expect("theme.js");
        let css = INDEX_HTML
            .find(r#"href="/ui/style.css""#)
            .expect("style.css");
        let head_end = INDEX_HTML.find("</head>").expect("head end");
        assert!(theme < css && css < head_end);
        // Every script tag references an external src.
        for tag in INDEX_HTML.split("<script").skip(1) {
            let open = tag.split('>').next().unwrap_or("");
            assert!(open.contains("src="), "inline script: {open}");
        }
        assert!(!INDEX_HTML.contains("onclick"));
        assert!(!INDEX_HTML.contains("style="));
    }

    /// Dark is the default: only a stored "light" value selects light, and
    /// the system color scheme is never consulted.
    #[test]
    fn theme_defaults_to_dark_unless_light_is_stored() {
        assert!(THEME_JS.contains(r#"const STORAGE_KEY = "mujina-theme";"#));
        assert!(THEME_JS.contains(
            r#"window.localStorage.getItem(STORAGE_KEY) === "light" ? "light" : "dark""#
        ));
        assert!(!THEME_JS.contains("prefers-color-scheme"));
        assert!(!THEME_JS.contains("matchMedia"));
        assert!(THEME_JS.contains("root.dataset.theme = theme;"));
        // Runs immediately, not deferred until DOMContentLoaded.
        let immediate = THEME_JS
            .find("applyTheme(readStoredTheme());")
            .expect("apply");
        let ready = THEME_JS.find("DOMContentLoaded").expect("ready");
        assert!(immediate < ready);
        assert!(!INDEX_HTML.contains("data-theme="));
    }

    /// Clicking the toggle flips the theme, persists it, and updates the
    /// button label and aria-pressed; storage access is wrapped in try/catch.
    #[test]
    fn theme_toggle_persists_and_updates_button() {
        assert!(THEME_JS.contains(r#"document.getElementById("theme-toggle")"#));
        assert!(THEME_JS.contains(r#"root.dataset.theme === "light" ? "dark" : "light""#));
        assert!(THEME_JS.contains("storeTheme(next);"));
        assert!(THEME_JS.contains("window.localStorage.setItem(STORAGE_KEY, theme);"));
        assert!(
            THEME_JS.contains(r#"btn.setAttribute("aria-pressed", light ? "true" : "false");"#)
        );
        assert!(THEME_JS.contains(r#"light ? "Dark mode" : "Light mode""#));
        assert_eq!(THEME_JS.matches("try {").count(), 2);
        assert_eq!(THEME_JS.matches("catch (err)").count(), 2);
        assert!(!THEME_JS.contains("innerHTML"));
        assert!(!THEME_JS.contains("eval("));
    }

    /// Light theme overrides exist for the palette, status colors and the
    /// Mujina wordmark brand reds; the wordmark is inline and uses currentColor.
    #[test]
    fn light_theme_css_overrides_and_wordmark_colors() {
        let light = STYLE_CSS
            .split(r#":root[data-theme="light"] {"#)
            .nth(1)
            .and_then(|rest| rest.split('}').next())
            .expect("light theme block");
        for decl in [
            "--bg: #f6f8fa;",
            "--panel: #ffffff;",
            "--text: #1f2328;",
            "--muted: #59636e;",
            "--border: #d0d7de;",
            "--status-green: #1a7f37;",
            "--status-red: #cf222e;",
            "--brand: #8e332b;",
            "color-scheme: light;",
        ] {
            assert!(light.contains(decl), "missing {decl}");
        }
        assert!(STYLE_CSS.contains("--brand: #d05555;"));
        assert!(STYLE_CSS.contains("fill: var(--brand);"));
        assert!(!STYLE_CSS.contains("prefers-color-scheme"));
        // Inline wordmark: no fill attribute, so CSS controls its color.
        assert!(INDEX_HTML.contains(r#"class="brand-wordmark""#));
        assert!(!INDEX_HTML.contains("#d05555"));
        // Dark-only hardcoded status colors now go through variables.
        for old in [
            "color: #56d364;",
            "color: #79c0ff;",
            "color: #ff7b72;",
            "color: #e3b341;",
        ] {
            assert!(!STYLE_CSS.contains(old), "hardcoded {old}");
        }
    }

    /// Saved-profile problems show in the Miner status and Autotuner boxes,
    /// and a slow, warming or restarting board never gets the healthy badge.
    #[test]
    fn resume_problems_are_never_hidden_by_locked_saved() {
        assert!(INDEX_HTML.contains(">Miner status<"));
        assert!(!INDEX_HTML.contains("Current State"));
        // The Miner status box no longer repeats the profile save time.
        assert!(!APP_JS.contains("return formatProfileTime(at);"));
        assert!(APP_JS.contains(r#"if (problems.length) return "Tuned settings didn't hold";"#));
        assert!(
            APP_JS.contains(
                r#"if (problems.length) return "Saved profile: " + problems.join(", ");"#
            )
        );
        // "Saved profile:" lists only the boards the Miner status reason
        // leaves out: a fallback the reason names is hidden, a restarting
        // board (never in the reason) stays, and any other reason, or
        // none, hides nothing.
        assert!(
            APP_JS.contains(r#"const detail = autotuneDetail(feed.autotuner, feed.state_reason);"#)
        );
        assert!(
            APP_JS.contains(r#"const left = chains.filter((c) => !reasonCoversChain(reason, c));"#)
        );
        assert!(
            APP_JS.contains(r#"reason.startsWith("Tuned settings didn't hold after restart:") &&"#)
        );
        assert!(APP_JS.contains(r#"c.resume_state !== "restarting" &&"#));
        assert!(APP_JS.contains(r#"reason.includes("J" + c.chain + " is ");"#));
        assert!(APP_JS.contains(r#"el("state-autotune").hidden = !detail;"#));
        assert!(STYLE_CSS.contains("[hidden] {"));
        // The page matches the wording resume_warning writes.
        let feed_rs = include_str!("feed.rs");
        assert!(feed_rs.contains(r#""Tuned settings didn't hold after restart: {}","#));
        assert!(feed_rs.contains(r#""J{} is running at {:.2} V instead of {saved:.2} V","#));
        assert!(feed_rs.contains(r#""J{} is still below expected speed at"#));
        assert!(APP_JS.contains(
            r#"el("stat-autotune-profile").textContent = autotunerSubline(feed.autotuner);"#
        ));
        for state in ["fallback", "baseline", "below_expected", "restarting"] {
            assert!(APP_JS.contains(&format!(r#""{state}""#)), "{state}");
        }
        assert!(APP_JS.contains(r#"below_expected: ["below expected", "badge-degraded"]"#));
        assert!(APP_JS.contains(r#"restarting: ["restarting", "badge-booting"]"#));
        assert!(APP_JS.contains(r#"warming_up: ["warming up", "badge-booting"]"#));
        assert!(APP_JS.contains(r#""warming_up","#));
        assert!(STYLE_CSS.contains(".dot-warming_up"));
        assert!(STYLE_CSS.contains(".badge-warming_up"));
    }

    /// A healthy chain and miner read "Hashing"; the internal value stays.
    #[test]
    fn healthy_status_reads_hashing() {
        assert!(APP_JS.contains(r#"running: ["hashing", "badge-running"]"#));
        assert!(
            APP_JS.contains(r#"document.title = tabTitle(feed.pool, feed.state_label || st);"#)
        );
        assert!(APP_JS.contains(r#"return (worker || "Mujina S9") + " — " + status;"#));
        // Text only: the title is never built as HTML.
        assert!(!APP_JS.contains("title>\" +"));
        assert!(INDEX_HTML.contains("<title>Mujina S9 — Miner status</title>"));
        assert!(!INDEX_HTML.contains(">Running<"));
    }

    /// Displayed numbers go through the shared 666 formatter, power first.
    #[test]
    fn displayed_numbers_use_the_666_formatter() {
        assert!(APP_JS.contains("// Display preference: 666 is shown as its nearest neighbour."));
        for use_site in [
            r#"fmtNum(feed.power.wall_watts, 0) + " W""#,
            r#"fmtNum(Number(ch.estimated_watts), 0) + " W""#,
            r#"fmtNum(Number(feed.hashrate_ths || 0), 2) + " TH/s""#,
            r#"fmtNum(kwh * 1000, 0) + " Wh""#,
            r#"fmtNum(feed.power.efficiency_j_per_th, 1) + " J/TH""#,
            r#"fmtCount(ch.base_freq_mhz) + " MHz""#,
            r#"fmtCount(shares.accepted)"#,
        ] {
            assert!(APP_JS.contains(use_site), "{use_site}");
        }
        // Power, hashrate and efficiency are never formatted around it.
        assert!(!APP_JS.contains("wall_watts.toFixed"));
        assert!(!APP_JS.contains("hashrate_ths).toFixed"));
    }

    /// Every status badge is shown with a capital first letter, made in
    /// one place (setBadge); the state names themselves stay lowercase.
    #[test]
    fn status_badges_start_with_a_capital_letter() {
        assert!(APP_JS.contains("return s.charAt(0).toUpperCase() + s.slice(1);"));
        assert!(APP_JS.contains("node.textContent = badgeText(label);"));
        assert_eq!(
            APP_JS.matches(r#"className = "badge ""#).count(),
            1,
            "one badge writer"
        );
        // Internal names (compared elsewhere) are unchanged.
        assert!(APP_JS.contains(r#"running: ["hashing", "badge-running"]"#));
        assert!(APP_JS.contains(r#"chainBadges[ch.status] || [ch.status, "badge-fault"]"#));
    }

    /// From 761 px up the shared spacing values are trimmed so the page
    /// fits a 1440 px tall screen; phones keep the original values, and no
    /// fixed page height is set.
    #[test]
    fn desktop_spacing_is_trimmed_through_shared_values_only() {
        let desktop = STYLE_CSS
            .split(
                "@media (min-width: 761px) {
  :root {",
            )
            .nth(1)
            .and_then(|r| r.split("}").next())
            .expect("desktop spacing block");
        for (name, phone) in [
            ("--page-pad", "16px"),
            ("--section-gap", "14px"),
            ("--panel-pad-y", "14px"),
            ("--cell-pad-y", "8px"),
            ("--chip-cell-h", "16px"),
        ] {
            assert!(STYLE_CSS.contains(&format!("  {name}: {phone};")), "{name}");
            assert!(desktop.contains(&format!("{name}: ")), "{name}");
        }
        assert!(STYLE_CSS.contains("padding: var(--panel-pad-y) 16px;"));
        assert!(STYLE_CSS.contains("height: var(--chip-cell-h);"));
        assert!(!STYLE_CSS.contains("100vh"), "no fixed page height");
    }

    /// Cooling is only as wide as four fan tiles; Best Share & Blocks gets
    /// the rest, and on narrow screens both stack at full width.
    #[test]
    fn cooling_pane_is_four_fan_tiles_wide() {
        assert!(STYLE_CSS.contains("grid-template-columns: auto minmax(0, 1fr);"));
        assert!(STYLE_CSS.contains("width: calc(4 * var(--fan-tile) + 3 * var(--fan-gap));"));
        let cooling_rule = STYLE_CSS.find("width: calc(4 * var(--fan-tile)").unwrap();
        // The stacked rule comes after the width rule, so it wins.
        let phone = cooling_rule
            + STYLE_CSS[cooling_rule..]
                .find("@media (max-width: 760px) {")
                .expect("stacked rule after the width");
        assert!(STYLE_CSS[phone..].contains("box-sizing: border-box;\n    width: auto;"));
        assert!(!STYLE_CSS.contains(
            "#fan-mode-label {
  min-width: 0;
  white-space: nowrap;"
        ));
    }

    /// Pool & Shares columns share spare width evenly (every track is
    /// minmax(min, auto)); no single column takes it all.
    #[test]
    fn pool_columns_share_spare_width_evenly() {
        let rule = STYLE_CSS
            .split(
                ".pool-rows {
  display: grid;
  grid-template-columns:",
            )
            .nth(1)
            .and_then(|r| r.split(';').next())
            .expect("pool-rows columns");
        let tracks: Vec<&str> = rule
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        assert_eq!(tracks.len(), 6, "{rule}");
        for t in tracks {
            assert!(t.starts_with("minmax(") && t.ends_with(", auto)"), "{t}");
            assert!(!t.contains("fr"), "{t}");
        }
    }

    /// A fallback pool saved in the env file but not loaded by the running
    /// miner is still shown ("Not loaded", "Applies after reboot"); a saved
    /// one that differs or was cleared gets a note while the loaded one
    /// keeps its real status; the standby text needs a loaded fallback.
    #[test]
    fn saved_fallback_pool_is_shown_until_it_is_loaded() {
        assert!(APP_JS.contains("const fb = fallbackView(pool, feed.config);"));
        assert!(APP_JS.contains(
            r#": fb.standby
          ? "Primary (fallback standing by)""#
        ));
        assert!(
            APP_JS.contains(r#"if (!cfg) return view;"#),
            "no config: as before"
        );
        assert!(APP_JS.contains(r#"cfg.fallback_pool_user || cfg.pool_user || """#));
        assert!(APP_JS.contains(r#"view.badge = ["Not loaded", "badge-muted"];"#));
        assert!(APP_JS.contains(r#"view.note = "Applies after reboot";"#));
        assert!(APP_JS.contains(r#"view.note = "Removed after reboot";"#));
        assert!(APP_JS.contains(r#"saved !== loaded || savedWorker !== view.worker"#));
        assert!(APP_JS.contains(r#"". Applies after reboot""#));
        assert!(
            INDEX_HTML
                .contains(r#"<div id="fallback-saved-note" class="pool-saved-note" hidden></div>"#)
        );
        let view = APP_JS
            .split("function fallbackView(")
            .nth(1)
            .and_then(|r| {
                r.split(
                    "
  }
",
                )
                .next()
            })
            .expect("fallbackView");
        assert!(!view.contains("pass"), "passwords are never compared");
    }

    /// Force New Autotune and Apply now share one inline "For real?" /
    /// "Nevermind" helper: Nevermind is a plain secondary button, the pair
    /// hides after 15 s, focus moves to Nevermind and back to the trigger,
    /// and only "For real?" sends anything. Apply now no longer asks the
    /// browser box as well; the other reboot buttons still do.
    #[test]
    fn nevermind_puts_the_confirmations_back_without_sending() {
        for (trigger, yes, no) in [
            ("retune-btn", "retune-confirm-btn", "retune-cancel-btn"),
            (
                "hashboard-apply-btn",
                "hashboard-apply-confirm-btn",
                "hashboard-apply-cancel-btn",
            ),
        ] {
            assert!(INDEX_HTML.contains(&format!(r#"id="{trigger}""#)));
            assert!(INDEX_HTML.contains(&format!(
                r#"<button id="{yes}" type="button" class="btn btn-danger btn-small" hidden>For real?</button>"#
            )));
            assert!(INDEX_HTML.contains(&format!(
                r#"<button id="{no}" type="button" class="btn btn-secondary btn-small" hidden>Nevermind</button>"#
            )));
            assert!(APP_JS.contains(&format!(r#"el("{no}")"#)));
        }
        assert!(APP_JS.contains("const INLINE_CONFIRM_MS = 15000;"));
        assert!(APP_JS.contains("}, INLINE_CONFIRM_MS);"));
        assert!(!APP_JS.contains("6000);"), "the old 6 s timer is gone");
        assert!(APP_JS.contains("cancelBtn.focus();"));
        assert!(APP_JS.contains(r#"cancelBtn.addEventListener("click", () => disarm(true));"#));
        assert!(APP_JS.contains("disarm(active === confirmBtn || active === cancelBtn);"));
        // Only the confirm button runs the action.
        assert_eq!(APP_JS.matches("onConfirm();").count(), 1);
        assert_eq!(APP_JS.matches("function inlineConfirm(").count(), 1);
        assert!(!APP_JS.contains("Apply the hashboard switches now?"));
        assert!(APP_JS.contains("if (ok) sendReboot(btn);"));
    }

    /// The hashboard switches are real switches that save for the next
    /// start, say so, confirm before turning a board off, and reuse the
    /// reboot flow for "Apply now".
    #[test]
    fn hashboard_switches_are_accessible_and_apply_at_the_next_start() {
        assert!(APP_JS.contains(r#"btn.setAttribute("role", "switch");"#));
        assert!(APP_JS.contains(r#"btn.setAttribute("aria-label", "Hashboard J" + chain);"#));
        assert!(APP_JS.contains(r#"btn.setAttribute("aria-checked", on ? "true" : "false");"#));
        assert!(APP_JS.contains(r#"textContent = on ? "On" : "Off";"#));
        assert!(
            APP_JS.contains(r#"btn.type = "button";"#),
            "a native button, not a checkbox"
        );
        assert!(!APP_JS.contains(r#"type = "checkbox""#));
        assert!(APP_JS.contains(r#""On now, off after restart""#));
        assert!(APP_JS.contains(r#""Off now, on after restart""#));
        assert!(APP_JS.contains("It stops hashing the next time the miner starts."));
        assert!(APP_JS.contains(r#"fetch("/api/v1/hashboard""#));
        assert!(
            APP_JS.contains("setSwitch(btn, wasOn);"),
            "reverts on failure"
        );
        assert!(APP_JS.contains(r#"() => sendReboot(el("hashboard-apply-btn"))"#));
        assert!(INDEX_HTML.contains("all hashboards stop for about a minute"));
        assert!(INDEX_HTML.contains(r#"<button id="hashboard-apply-btn" type="button" class="btn btn-danger btn-small">Apply now</button>"#));
        assert!(INDEX_HTML.contains("Applies at next start."));
        assert!(STYLE_CSS.contains(".switch:focus-visible"));
        assert!(STYLE_CSS.contains(r#".switch[aria-checked="true"] .switch-track"#));
        assert!(APP_JS.contains(r#"badgeCell("off", "badge-muted")"#));
        assert!(APP_JS.contains(r#""hashboards_off","#));
    }

    /// Each switch sits in its board's row beside the name: no separate
    /// switch line, a 44 px target, and an off board keeps its row (and
    /// switch) with no stale numbers.
    #[test]
    fn hashboard_switches_sit_in_their_board_rows() {
        assert!(!INDEX_HTML.contains("hashboard-switches"));
        assert!(APP_JS.contains("tr.appendChild(boardCell(id, b));"));
        assert!(APP_JS.contains("td.append(sw.btn, sw.note);"));
        assert!(APP_JS.contains(r##"document.querySelectorAll("#chains-tbody .switch")"##));
        assert!(APP_JS.contains("focused.focus({ preventScroll: true });"));
        assert!(APP_JS.contains(r#"restCell("Switched off: no power, no work")"#));
        // Off wins over any telemetry still reported for the board.
        let off = APP_JS.find("if (b && !b.on) {").expect("off branch");
        let live = APP_JS.find("chainCells(tr, ch);").expect("live branch");
        assert!(off < live);
        assert!(STYLE_CSS.contains(".hb-cell .switch {\n  min-height: 44px;"));
        // The pending-change bar stays.
        assert!(INDEX_HTML.contains(r#"id="hashboard-pending""#));
        assert!(INDEX_HTML.contains(r#"id="hashboard-apply-cancel-btn""#));
    }

    /// Rows are always in connector order (J6, J7, J8), numerically, from
    /// every board the feed names, whatever each board's state.
    #[test]
    fn hashboard_rows_are_in_connector_order() {
        assert!(APP_JS.contains(
            "const ids = [...new Set([...boards.keys(), ...live.keys()])].sort((a, b) => a - b);"
        ));
        assert!(
            !APP_JS.contains("offBoards"),
            "no special case that appends off boards last"
        );
    }

    /// The power price field: a labelled decimal field at the bottom right
    /// of Est. Power, the price and its default flag from the feed (no
    /// price written into the page), and the cost beside the energy.
    #[test]
    fn power_price_field_and_cost_since_boot() {
        assert!(INDEX_HTML.contains(
            r#"<label for="power-price" class="muted small"><span id="power-price-note" hidden>US average</span><span id="power-price-name">Power price</span>, $ per kWh</label>"#
        ));
        assert!(INDEX_HTML.contains(r#"inputmode="decimal""#));
        assert!(INDEX_HTML.contains(
            r#"aria-label="Power price, $ per kWh" aria-describedby="power-price-note power-price-status""#
        ));
        let field = INDEX_HTML
            .split(r#"<input id="power-price""#)
            .nth(1)
            .and_then(|rest| rest.split('>').next())
            .expect("price field");
        assert!(!field.contains("placeholder"), "no example price");
        assert!(STYLE_CSS.contains(".stat-card-power .stat-actions {\n  margin-top: auto;"));
        // No price number in the page itself; it comes from the feed.
        for text in [APP_JS, INDEX_HTML] {
            assert!(!text.contains("0.18"));
            assert!(!text.contains("0.181"));
        }
        assert!(APP_JS.contains("el(\"power-price-note\").hidden = !power.price_is_default;"));
        // Exactly one of "US average" and "Power price" is shown.
        assert!(APP_JS.contains("el(\"power-price-name\").hidden = power.price_is_default;"));
        // An edit made while a save is in flight stays unsaved.
        assert!(APP_JS.contains("priceDirty = priceInput.value.trim() !== text;"));
        assert!(!APP_JS.contains("priceDirty = false;\n        setPriceStatus(body.message"));
        // The refresh never overwrites a focused or edited field.
        assert!(
            APP_JS.contains("if (priceDirty || document.activeElement === priceInput) return;")
        );
        assert!(APP_JS.contains(r#"} else if (e.key === "Escape") {"#));
        assert!(APP_JS.contains(r#"priceInput.addEventListener("blur", () => savePowerPrice());"#));
        assert!(APP_JS.contains(
            r#"body: JSON.stringify({ usd_per_kwh: text === "" ? null : Number(text) }),"#
        ));
        // Cost text: $0.00 for nothing, <$0.01 under a cent, the shared
        // formatter otherwise.
        assert!(APP_JS.contains(r#"if (usd === 0) return "$0.00";"#));
        assert!(APP_JS.contains(r#"if (usd < 0.01) return "<$0.01";"#));
        assert!(APP_JS.contains(r#"return "$" + fmtNum(usd, 2);"#));
        assert!(APP_JS.contains(r#"energy + " · " + cost"#));
    }
}
