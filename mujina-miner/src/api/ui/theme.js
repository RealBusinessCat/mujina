(() => {
  "use strict";

  // Light / Dark theme. Dark is the default: only an explicitly stored
  // "light" value switches to light (the system preference is not used).
  const STORAGE_KEY = "mujina-theme";
  const root = document.documentElement;

  function readStoredTheme() {
    try {
      return window.localStorage.getItem(STORAGE_KEY) === "light" ? "light" : "dark";
    } catch (err) {
      // Storage can be blocked (private mode, policy); fall back to dark.
      return "dark";
    }
  }

  function storeTheme(theme) {
    try {
      window.localStorage.setItem(STORAGE_KEY, theme);
    } catch (err) {
      // Not persisted, but the page still switches for this visit.
    }
  }

  // Keep the footer toggle's label, icon state and pressed state in sync.
  function syncToggle(theme) {
    const btn = document.getElementById("theme-toggle");
    if (!btn) return;
    const light = theme === "light";
    btn.setAttribute("aria-pressed", light ? "true" : "false");
    btn.setAttribute("aria-label", light ? "Switch to dark mode" : "Switch to light mode");
    document.getElementById("theme-toggle-label").textContent = light ? "Dark mode" : "Light mode";
  }

  function applyTheme(theme) {
    root.dataset.theme = theme;
    syncToggle(theme);
  }

  // Runs in <head> before the stylesheet, so the saved theme paints first.
  applyTheme(readStoredTheme());

  document.addEventListener("DOMContentLoaded", () => {
    syncToggle(root.dataset.theme === "light" ? "light" : "dark");
    const btn = document.getElementById("theme-toggle");
    if (!btn) return;
    btn.addEventListener("click", () => {
      const next = root.dataset.theme === "light" ? "dark" : "light";
      storeTheme(next);
      applyTheme(next);
    });
  });
})();
