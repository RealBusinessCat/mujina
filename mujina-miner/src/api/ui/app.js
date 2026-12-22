(() => {
  "use strict";

  const REFRESH_MS = 5000;
  let paused = false;
  let formInitialized = false;
  let timerId = null;
  let fanFormDirty = false;
  let fanSelectedMode = null;

  const el = (id) => document.getElementById(id);

  function formatDifficulty(d) {
    if (typeof d !== "number" || !Number.isFinite(d) || d <= 0) {
      return "—";
    }
    const units = [[1e15, "P"], [1e12, "T"], [1e9, "G"], [1e6, "M"], [1e3, "K"]];
    for (const [scale, suffix] of units) {
      if (d >= scale) {
        const v = d / scale;
        return (v >= 100 ? v.toFixed(0) : v.toFixed(2)) + " " + suffix;
      }
    }
    return d >= 100 ? d.toFixed(0) : d.toFixed(1);
  }

  function formatUptime(secs) {
    if (typeof secs !== "number" || !Number.isFinite(secs) || secs < 0) {
      return "—";
    }
    const s = Math.floor(secs);
    const d = Math.floor(s / 86400);
    const h = Math.floor((s % 86400) / 3600);
    const m = Math.floor((s % 3600) / 60);
    const r = s % 60;
    if (d > 0) return d + "d " + h + "h " + m + "m";
    if (h > 0) return h + "h " + m + "m " + r + "s";
    return m + "m " + r + "s";
  }

  function formatAutotunerStage(at) {
    if (!at) return "Off";
    switch (at.stage) {
      case "stage1_chain_sweep":
        return "Stage 1: Chains";
      case "stage2_chip_trim":
        return "Stage 2: Chips";
      case "locked":
        return at.profile_loaded ? "Locked (saved)" : "Locked";
      case "disabled":
        return "Disabled";
      default:
        return at.stage || "—";
    }
  }

  function makeCell(text, className) {
    const td = document.createElement("td");
    td.textContent = text;
    if (className) td.className = className;
    return td;
  }

  function setBadge(node, label, stateClass) {
    node.textContent = label;
    node.className = "badge " + stateClass;
  }

  function renderChains(chains) {
    const tbody = el("chains-tbody");
    tbody.replaceChildren();

    if (!Array.isArray(chains) || chains.length === 0) {
      const tr = document.createElement("tr");
      const td = document.createElement("td");
      td.colSpan = 9;
      td.className = "muted center";
      td.textContent = "No hashboard chains reported.";
      tr.appendChild(td);
      tbody.appendChild(tr);
      return;
    }

    for (const ch of chains) {
      const tr = document.createElement("tr");
      tr.appendChild(makeCell("J" + ch.chain, "mono"));

      const statusTd = document.createElement("td");
      const badge = document.createElement("span");
      const cls =
        ch.status === "running"
          ? "badge-running"
          : ch.status === "tuning"
            ? "badge-tuning_chains"
            : "badge-fault";
      setBadge(badge, ch.status, cls);
      statusTd.appendChild(badge);
      tr.appendChild(statusTd);

      tr.appendChild(makeCell(Number(ch.voltage_v).toFixed(2) + " V", "mono"));
      tr.appendChild(makeCell(ch.base_freq_mhz + " MHz", "mono"));
      tr.appendChild(makeCell(Number(ch.hashrate_ths).toFixed(2) + " TH/s", "mono"));
      tr.appendChild(makeCell(Number(ch.estimated_watts).toFixed(0) + " W", "mono"));

      const pcb = ch.pcb_temp_c == null ? "—" : Number(ch.pcb_temp_c).toFixed(1) + "°C";
      const die = ch.die_temp_c == null ? "—" : Number(ch.die_temp_c).toFixed(1) + "°C";
      tr.appendChild(makeCell(pcb + " / " + die, "mono"));

      tr.appendChild(
        makeCell(ch.valid_nonces + " / " + ch.duplicates + " / " + ch.hw_errors, "mono")
      );

      const trimText =
        ch.trimmed_down_chips > 0 || ch.nudged_up_chips > 0
          ? "-" + ch.trimmed_down_chips + " / +" + ch.nudged_up_chips
          : "—";
      tr.appendChild(makeCell(trimText, "mono"));
      tbody.appendChild(tr);
    }
  }

  function renderFans(fans) {
    const strip = el("fans-strip");
    strip.replaceChildren();

    if (!Array.isArray(fans) || fans.length === 0) {
      const span = document.createElement("span");
      span.className = "muted";
      span.textContent = "No fan telemetry available.";
      strip.appendChild(span);
      return;
    }

    for (const fan of fans) {
      const card = document.createElement("div");
      card.className = "fan-card" + (fan.rpm === 0 ? " fan-stalled" : "");

      const title = document.createElement("span");
      title.className = "muted small";
      title.textContent = fan.name.toUpperCase();

      const val = document.createElement("span");
      val.className = "mono";
      const rpm = fan.rpm == null ? "—" : fan.rpm === 0 ? "0 RPM (stopped)" : fan.rpm + " RPM";
      const pct = fan.percent == null ? "—" : fan.percent + "% PWM";
      val.textContent = rpm + " (" + pct + ")";

      card.appendChild(title);
      card.appendChild(val);
      strip.appendChild(card);
    }
  }

  function renderChipGrids(chains) {
    const container = el("chip-grids");
    container.replaceChildren();

    if (!Array.isArray(chains) || chains.length === 0) {
      const span = document.createElement("span");
      span.className = "muted";
      span.textContent = "No chip telemetry available.";
      container.appendChild(span);
      return;
    }

    for (const ch of chains) {
      const row = document.createElement("div");
      row.className = "chip-chain-row";

      const label = document.createElement("div");
      label.className = "chip-chain-label mono";
      label.textContent =
        "Chain J" + ch.chain + " — " + ch.chips.length + " chips @ " + ch.base_freq_mhz + " MHz base";
      row.appendChild(label);

      const matrix = document.createElement("div");
      matrix.className = "chip-matrix";

      for (const chip of ch.chips) {
        const cell = document.createElement("div");
        const health =
          chip.health === "error" ||
          chip.health === "lagging" ||
          chip.health === "trimmed"
            ? chip.health
            : "clean";
        cell.className = "chip-cell chip-" + health;
        cell.textContent = String(chip.chip);
        cell.title =
          "Chain J" +
          ch.chain +
          " Chip #" +
          chip.chip +
          " | " +
          chip.freq_mhz +
          " MHz | valid=" +
          chip.valid_nonces +
          " dupes=" +
          chip.duplicates +
          " hw_err=" +
          chip.hw_errors +
          " (" +
          health +
          ")";
        matrix.appendChild(cell);
      }

      row.appendChild(matrix);
      container.appendChild(row);
    }
  }

  function renderFeed(feed) {
    const allowedStates = new Set([
      "booting",
      "tuning_chains",
      "tuning_chips",
      "running",
      "degraded",
      "fault",
      "rebooting",
    ]);
    const st = allowedStates.has(feed.state) ? feed.state : "booting";
    setBadge(el("state-badge"), feed.state_label || st, "badge-" + st);
    el("state-reason").textContent = feed.state_reason || "";

    el("stat-hashrate").textContent = Number(feed.hashrate_ths || 0).toFixed(2) + " TH/s";

    const isEst = feed.power && feed.power.estimated;
    el("stat-power-label").textContent = isEst ? "Est. Power" : "Power";
    el("stat-power").textContent =
      feed.power && typeof feed.power.wall_watts === "number"
        ? feed.power.wall_watts.toFixed(0) + " W"
        : "— W";

    el("stat-eff-label").textContent = isEst ? "Est. Efficiency" : "Efficiency";
    el("stat-eff").textContent =
      feed.power && typeof feed.power.efficiency_j_per_th === "number"
        ? feed.power.efficiency_j_per_th.toFixed(1) + " J/TH"
        : "— J/TH";
    el("stat-eff-best").textContent =
      feed.power && typeof feed.power.best_efficiency_j_per_th === "number"
        ? feed.power.best_efficiency_j_per_th.toFixed(1) + " J/TH"
        : "— J/TH";

    el("record-best-share-session").textContent = formatDifficulty(feed.best_share_difficulty_session);
    el("record-best-share-all").textContent = formatDifficulty(feed.best_share_difficulty_all_time);
    el("record-blocks-found").textContent =
      typeof feed.blocks_found === "number" ? String(feed.blocks_found) : "0";

    el("power-note").textContent = feed.power && feed.power.note ? feed.power.note : "";
    el("stat-uptime").textContent = formatUptime(feed.uptime_secs);
    el("stat-autotuner").textContent = formatAutotunerStage(feed.autotuner);

    const pool = feed.pool || {};
    el("pool-url").textContent = pool.url || "(dummy / not configured)";
    el("pool-worker").textContent = pool.worker || "—";
    el("pool-diff").textContent = pool.difficulty == null ? "—" : String(pool.difficulty);

    const shares = pool.shares || {};
    const sub = shares.submitted == null ? "0" : String(shares.submitted);
    const acc = shares.accepted == null ? "—" : String(shares.accepted);
    const rej = shares.rejected == null ? "—" : String(shares.rejected);
    const stale = shares.stale == null ? "—" : String(shares.stale);
    el("pool-shares").textContent = sub + " / " + acc + " / " + rej + " / " + stale;

    if (pool.connected) {
      setBadge(el("pool-status-badge"), "Connected", "badge-running");
    } else if (!pool.url) {
      setBadge(el("pool-status-badge"), "Dummy", "badge-degraded");
    } else {
      setBadge(el("pool-status-badge"), "Disconnected", "badge-fault");
    }

    renderChains(feed.chains || []);
    renderFans(feed.fans || []);
    renderFanControl(feed.fan_control);

    const fmtWindow = (v) => (typeof v === "number" && Number.isFinite(v) ? v.toFixed(2) : "—");
    el("stat-hashrate-windows").textContent =
      fmtWindow(feed.hashrate_5m_ths) +
      " / " +
      fmtWindow(feed.hashrate_1h_ths) +
      " / " +
      fmtWindow(feed.hashrate_24h_ths) +
      " TH/s";
    renderChipGrids(feed.chains || []);

    if (feed.config) {
      el("config-path").textContent = feed.config.config_path || "";
      if (!formInitialized) {
        el("cfg-pool-url").value = feed.config.pool_url || "";
        el("cfg-pool-user").value = feed.config.pool_user || "";
        el("cfg-autotune").value = feed.config.autotune || "off";
        el("cfg-pool-pass").placeholder = feed.config.pool_password_set
          ? "Password saved (leave blank to keep)"
          : "x";
        formInitialized = true;
      }
    }

    el("last-updated").textContent = "Updated: " + new Date().toLocaleTimeString();
  }

  async function refresh() {
    if (paused) return;
    try {
      const resp = await fetch("/api/v1/feed", { cache: "no-store" });
      if (!resp.ok) {
        throw new Error("HTTP " + resp.status);
      }
      const data = await resp.json();
      renderFeed(data);
    } catch (_err) {
      setBadge(el("state-badge"), "Offline", "badge-fault");
      el("state-reason").textContent = "Unable to reach miner API";
    }
  }

  function setFanButtons(mode) {
    el("fan-mode-auto").classList.toggle("active", mode === "auto");
    el("fan-mode-manual").classList.toggle("active", mode === "manual");
    const manual = mode === "manual";
    el("fan-manual-range").disabled = !manual;
    el("fan-manual-percent").disabled = !manual;
  }

  function renderFanControl(fc) {
    const label = el("fan-mode-label");
    if (!fc) {
      label.textContent = "not reported";
      return;
    }
    const pwm = typeof fc.pwm_percent === "number" ? fc.pwm_percent + "% PWM" : "—";
    let text =
      fc.mode === "manual"
        ? "Manual " + (fc.manual_percent == null ? "—" : fc.manual_percent + "%")
        : "Auto";
    text += " (now " + pwm + ")";
    if (fc.safety_override) text += " — safety override: fans forced to 100%";
    label.textContent = text;

    if (typeof fc.min_manual_percent === "number") {
      el("fan-manual-range").min = String(fc.min_manual_percent);
      el("fan-manual-percent").min = String(fc.min_manual_percent);
    }
    if (typeof fc.max_manual_percent === "number") {
      el("fan-manual-range").max = String(fc.max_manual_percent);
      el("fan-manual-percent").max = String(fc.max_manual_percent);
    }

    // Keep the controls in sync with the miner unless the user is editing.
    if (!fanFormDirty) {
      fanSelectedMode = fc.mode === "manual" ? "manual" : "auto";
      const pct =
        fc.manual_percent != null
          ? fc.manual_percent
          : typeof fc.pwm_percent === "number"
            ? fc.pwm_percent
            : 70;
      el("fan-manual-range").value = String(pct);
      el("fan-manual-percent").value = String(pct);
    }
    setFanButtons(fanSelectedMode || fc.mode);
  }

  function setFanStatus(msg, ok) {
    const node = el("fan-control-status");
    node.textContent = msg;
    node.className = "action-status " + (ok ? "status-ok" : "status-err");
  }

  el("fan-mode-auto").addEventListener("click", () => {
    fanSelectedMode = "auto";
    fanFormDirty = true;
    setFanButtons("auto");
  });
  el("fan-mode-manual").addEventListener("click", () => {
    fanSelectedMode = "manual";
    fanFormDirty = true;
    setFanButtons("manual");
  });
  el("fan-manual-range").addEventListener("input", () => {
    fanFormDirty = true;
    fanSelectedMode = "manual";
    setFanButtons("manual");
    el("fan-manual-percent").value = el("fan-manual-range").value;
  });
  el("fan-manual-percent").addEventListener("input", () => {
    fanFormDirty = true;
    fanSelectedMode = "manual";
    setFanButtons("manual");
    el("fan-manual-range").value = el("fan-manual-percent").value;
  });

  el("fan-apply-btn").addEventListener("click", async () => {
    const mode = fanSelectedMode || "auto";
    const payload = { mode: mode };
    if (mode === "manual") {
      const pct = Number(el("fan-manual-percent").value);
      const min = Number(el("fan-manual-percent").min || 50);
      const max = Number(el("fan-manual-percent").max || 100);
      if (!Number.isInteger(pct) || pct < min || pct > max) {
        setFanStatus("Enter a whole fan speed between " + min + "% and " + max + "%.", false);
        return;
      }
      payload.percent = pct;
    }
    const btn = el("fan-apply-btn");
    btn.disabled = true;
    setFanStatus("Applying...", true);
    try {
      const resp = await fetch("/api/v1/fan", {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          "X-Mujina-Action": "1",
        },
        body: JSON.stringify(payload),
      });
      const body = await resp.json().catch(() => ({}));
      if (!resp.ok) {
        setFanStatus(body.error || "Failed to change fan mode (HTTP " + resp.status + ")", false);
      } else {
        setFanStatus(body.message || "Fan mode updated.", true);
        fanFormDirty = false;
        refresh();
      }
    } catch (_err) {
      setFanStatus("Network error while changing fan mode.", false);
    } finally {
      btn.disabled = false;
    }
  });

  function setActionStatus(msg, ok) {
    const node = el("action-status");
    node.textContent = msg;
    node.className = "action-status " + (ok ? "status-ok" : "status-err");
  }

  el("toggle-refresh").addEventListener("click", () => {
    paused = !paused;
    el("toggle-refresh").textContent = paused ? "Resume" : "Pause";
    if (!paused) {
      refresh();
    }
  });

  el("config-form").addEventListener("submit", async (ev) => {
    ev.preventDefault();
    const saveBtn = el("save-config-btn");
    saveBtn.disabled = true;
    setActionStatus("Saving...", true);

    const payload = {
      pool_url: el("cfg-pool-url").value.trim(),
      pool_user: el("cfg-pool-user").value.trim(),
      pool_pass: el("cfg-pool-pass").value,
      autotune: el("cfg-autotune").value,
    };

    try {
      const resp = await fetch("/api/v1/config", {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          "X-Mujina-Action": "1",
        },
        body: JSON.stringify(payload),
      });
      const body = await resp.json().catch(() => ({}));
      if (!resp.ok) {
        setActionStatus(body.error || "Failed to save settings (HTTP " + resp.status + ")", false);
      } else {
        el("cfg-pool-pass").value = "";
        setActionStatus(body.message || "Settings saved.", true);
      }
    } catch (_err) {
      setActionStatus("Network error while saving settings.", false);
    } finally {
      saveBtn.disabled = false;
    }
  });

  el("reboot-btn").addEventListener("click", async () => {
    const ok = window.confirm(
      "Shut down hashboards cleanly and reboot this Antminer S9 now?"
    );
    if (!ok) return;

    const btn = el("reboot-btn");
    btn.disabled = true;
    setActionStatus("Initiating graceful reboot...", true);

    try {
      const resp = await fetch("/api/v1/reboot", {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          "X-Mujina-Action": "1",
        },
        body: JSON.stringify({ confirm: true }),
      });
      const body = await resp.json().catch(() => ({}));
      if (!resp.ok) {
        setActionStatus(body.error || "Reboot failed (HTTP " + resp.status + ")", false);
        btn.disabled = false;
      } else {
        setBadge(el("state-badge"), "Rebooting", "badge-rebooting");
        el("state-reason").textContent = body.message || "Shutting down hashboards cleanly...";
        setActionStatus(body.message || "Rebooting...", true);
      }
    } catch (_err) {
      setActionStatus("Network error while requesting reboot.", false);
      btn.disabled = false;
    }
  });

  refresh();
  timerId = window.setInterval(refresh, REFRESH_MS);
  window.addEventListener("beforeunload", () => {
    if (timerId !== null) window.clearInterval(timerId);
  });
})();
