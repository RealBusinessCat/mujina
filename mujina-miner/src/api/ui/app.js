(() => {
  "use strict";

  const REFRESH_MS = 5000;
  let formInitialized = false;
  // Last saved pool settings reported by the feed (never includes passwords).
  let savedConfig = null;
  let timerId = null;
  let fanFormDirty = false;
  let fanSelectedMode = null;
  // Last fan control state reported by the feed (used to redraw at once).
  let fanControlReported = null;
  // Fan setting accepted by the API but not yet reported by the feed. The
  // board applies a request on its next 2 s monitor tick, so feed polls
  // can still report the old mode for a few seconds after Apply.
  let fanPending = null;
  // Counts feed requests so an older response can never overwrite a newer one.
  let feedRequests = 0;
  let feedRendered = 0;
  // How long to keep showing an applied setting the feed has not confirmed.
  const FAN_PENDING_MAX_MS = 15000;

  const el = (id) => document.getElementById(id);

  // Display preference: 666 is shown as its nearest neighbour.
  // A number whose whole part would read 666 shows the closest value that
  // doesn't: 665 (665.9 with one decimal) below 666, 667 (667.0) at or
  // above it. 6.66, 66.6 and 1666 are left alone. Display only.
  function fmtNum(value, decimals) {
    const text = Number(value).toFixed(decimals);
    if (!/^-?666(\.|$)/.test(text)) return text;
    const below = Math.abs(value) < 666;
    const neighbour = below ? 666 - Math.pow(10, -decimals) : 667;
    return (value < 0 ? "-" : "") + neighbour.toFixed(decimals);
  }

  // Counts and other plain numbers, with the same display preference.
  function fmtCount(value) {
    return Number.isInteger(value) ? fmtNum(value, 0) : String(value);
  }

  function formatDifficulty(d) {
    if (typeof d !== "number" || !Number.isFinite(d) || d <= 0) {
      return "—";
    }
    const units = [[1e15, "P"], [1e12, "T"], [1e9, "G"], [1e6, "M"], [1e3, "K"]];
    for (const [scale, suffix] of units) {
      if (d >= scale) {
        const v = d / scale;
        return (v >= 100 ? fmtNum(v, 0) : fmtNum(v, 2)) + " " + suffix;
      }
    }
    return d >= 100 ? fmtNum(d, 0) : fmtNum(d, 1);
  }

  // Boot time anchored on first sight: uptime_secs and the poll time each
  // carry up to a second of jitter, so keep the first estimate unless the
  // new one moves by more than a few seconds (a reboot or clock change).
  let bootAnchorMs = null;
  const BOOT_ANCHOR_SLACK_MS = 5000;
  function formatBootTime(secs) {
    if (typeof secs !== "number" || !Number.isFinite(secs) || secs < 0) {
      bootAnchorMs = null;
      return "—";
    }
    const estimate = Date.now() - secs * 1000;
    if (bootAnchorMs === null || Math.abs(estimate - bootAnchorMs) > BOOT_ANCHOR_SLACK_MS) {
      bootAnchorMs = estimate;
    }
    return new Date(bootAnchorMs).toLocaleString(undefined, {
      month: "short",
      day: "numeric",
      hour: "2-digit",
      minute: "2-digit",
      hour12: false,
    });
  }

  // Energy since boot: Wh below 1 kWh, otherwise kWh.
  function formatEnergy(kwh) {
    if (typeof kwh !== "number" || !Number.isFinite(kwh) || kwh < 0) {
      return "—";
    }
    if (kwh < 1) {
      return fmtNum(kwh * 1000, 0) + " Wh";
    }
    return fmtNum(kwh, 2) + " kWh";
  }

  // Cost in US dollars: "$0.00" for nothing, "<$0.01" under a cent.
  function formatCost(usd) {
    if (typeof usd !== "number" || !Number.isFinite(usd) || usd < 0) return "";
    if (usd === 0) return "$0.00";
    if (usd < 0.01) return "<$0.01";
    return "$" + fmtNum(usd, 2);
  }

  // "1.2 kWh · $0.14": the energy since boot and its estimated cost.
  function formatEnergyAndCost(power) {
    const energy = formatEnergy(power ? power.energy_kwh : null);
    const cost = power ? formatCost(power.cost_since_boot_usd) : "";
    return energy === "—" || !cost ? energy : energy + " · " + cost;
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

  // Saved-profile start-up problems per chain, such as
  // "J7 at 8.20 V instead of 7.95 V". Shown in both the Miner status and
  // Autotuner boxes, so "Locked (saved)" never hides them.
  function resumeProblems(at) {
    const out = [];
    for (const c of (at && at.chains) || []) {
      const now = fmtNum(Number(c.voltage_v), 2) + " V";
      const saved = typeof c.saved_voltage_v === "number" ? fmtNum(c.saved_voltage_v, 2) + " V" : "";
      if (c.resume_state === "restarting") out.push("J" + c.chain + " restarting");
      else if (c.resume_state === "fallback" || c.resume_state === "baseline")
        out.push("J" + c.chain + " at " + now + " instead of " + saved);
      else if (c.resume_state === "below_expected") out.push("J" + c.chain + " below expected speed");
    }
    return out;
  }

  function formatAutotunerStage(at) {
    if (!at) return "Off";
    const problems = resumeProblems(at).filter((p) => !p.endsWith("restarting"));
    switch (at.stage) {
      case "resuming":
        return "Resuming saved profile";
      case "stage1_chain_sweep":
        return "Stage 1: Chains";
      case "stage2_chip_trim":
        return "Stage 2: Chips";
      case "locked":
        if (problems.length) return "Tuned settings didn't hold";
        return at.profile_loaded ? "Locked (saved)" : "Locked";
      case "disabled":
        return "Disabled";
      default:
        return at.stage || "—";
    }
  }

  // Saved profile creation time, in 24-hour local browser time.
  function formatProfileTime(at) {
    if (!at || !at.profile_created_unix) return "";
    const d = new Date(at.profile_created_unix * 1000);
    if (Number.isNaN(d.getTime())) return "";
    const when = d.toLocaleString(undefined, {
      year: "numeric",
      month: "short",
      day: "2-digit",
      hour: "2-digit",
      minute: "2-digit",
      hour12: false,
    });
    return "Profile saved " + when;
  }

  // Autotuner box subline: start-up problems first, then the profile time.
  function autotunerSubline(at) {
    const problems = resumeProblems(at);
    const when = formatProfileTime(at);
    return problems.length ? problems.join(", ") + (when ? " · " + when : "") : when;
  }

  // True when the Miner status reason (feed.state_reason) already names
  // this board's start-up problem. resume_warning in feed.rs writes
  // "Tuned settings didn't hold after restart: J8 is running at ..." (or
  // "J8 is still below expected ..."); it never mentions a restarting
  // board.
  function reasonCoversChain(reason, c) {
    return typeof reason === "string" &&
      reason.startsWith("Tuned settings didn't hold after restart:") &&
      c.resume_state !== "restarting" &&
      reason.includes("J" + c.chain + " is ");
  }

  // Autotuning details for the Miner status section at the top. The
  // "Saved profile:" line lists only the boards the reason above leaves
  // out, so a problem is not said twice.
  function autotuneDetail(at, reason) {
    if (!at) return "";
    const chains = at.chains || [];
    const done = chains.filter((c) => c.locked).length;
    const progress = chains.length ? " (" + done + "/" + chains.length + " chains locked)" : "";
    if (at.stage === "stage1_chain_sweep") {
      const sweeping = chains
        .filter((c) => !c.locked)
        .map((c) => "J" + c.chain + " " + fmtNum(Number(c.voltage_v), 2) + " V / " + fmtCount(c.base_freq_mhz) + " MHz");
      return "Stage 1: chain voltage/clock sweep" + progress + (sweeping.length ? ": " + sweeping.join(", ") : "");
    }
    if (at.stage === "stage2_chip_trim") {
      const trimmed = chains.reduce((n, c) => n + (c.trimmed_down_chips || 0), 0);
      const nudged = chains.reduce((n, c) => n + (c.nudged_up_chips || 0), 0);
      return "Stage 2: per-chip trim" + progress + ", " + trimmed + " trimmed down, " + nudged + " nudged up";
    }
    const left = chains.filter((c) => !reasonCoversChain(reason, c));
    const problems = resumeProblems({ chains: left });
    if (problems.length) return "Saved profile: " + problems.join(", ");
    return "";
  }

  function makeCell(text, className) {
    const td = document.createElement("td");
    td.textContent = text;
    if (className) td.className = className;
    return td;
  }

  // Every status badge starts with a capital letter ("Hashing", "Off",
  // "Below expected"), whatever the internal state name is. Display only:
  // the feed, metrics and comparisons keep the lowercase names.
  function badgeText(label) {
    const s = String(label == null ? "" : label);
    return s.charAt(0).toUpperCase() + s.slice(1);
  }

  function setBadge(node, label, stateClass) {
    node.textContent = badgeText(label);
    node.className = "badge " + stateClass;
  }

  // Numeric readouts pop briefly when a live poll changes them. The first
  // render only hydrates, so the page does not pop as a whole on load.
  let metricsHydrated = false;
  const lastMetricText = new Map();

  function popMetric(node) {
    const display = window.getComputedStyle(node).display;
    if (display === "inline" || display === "table-cell") {
      node.style.display = "inline-block";
    }
    node.classList.remove("metric-pop");
    // Force a reflow so the animation restarts on back-to-back changes.
    void node.offsetWidth;
    node.classList.add("metric-pop");
  }

  function setMetricText(node, text) {
    if (!node || node.textContent === text) {
      return;
    }
    node.textContent = text;
    if (metricsHydrated) {
      popMetric(node);
    }
  }

  // For readouts that are rebuilt on every poll: pop when the text under
  // key differs from the previous poll.
  function trackRebuiltMetric(node, key, text) {
    const prev = lastMetricText.get(key);
    lastMetricText.set(key, text);
    if (metricsHydrated && prev !== undefined && prev !== text) {
      popMetric(node);
    }
  }

  function metricCell(key, text) {
    // Animate an inline-block span inside the cell, not the table cell
    // itself: scaling a td grows it from its edge and looks like a slide.
    const td = makeCell("", "mono");
    const span = document.createElement("span");
    span.className = "metric-value";
    span.textContent = text;
    td.appendChild(span);
    trackRebuiltMetric(span, key, text);
    return td;
  }

  function renderChains(chains, hashboards) {
    const tbody = el("chains-tbody");
    // Rows are rebuilt every poll; a switch that had focus gets it back.
    const focused = document.activeElement;
    tbody.replaceChildren();
    const boards = new Map((hashboards || []).map((b) => [b.chain, b]));
    const live = new Map((Array.isArray(chains) ? chains : []).map((c) => [c.chain, c]));
    // Every board gets a row: the switch list keeps a board that is off
    // even when the telemetry no longer reports it.
    const ids = [...new Set([...boards.keys(), ...live.keys()])].sort((a, b) => a - b);

    if (ids.length === 0) {
      const tr = document.createElement("tr");
      const td = document.createElement("td");
      td.colSpan = 9;
      td.className = "muted center";
      td.textContent = "No hashboard chains reported.";
      tr.appendChild(td);
      tbody.appendChild(tr);
      return;
    }

    for (const id of ids) {
      const b = boards.get(id);
      const ch = live.get(id);
      const tr = document.createElement("tr");
      tr.appendChild(boardCell(id, b));
      if (b && !b.on) {
        // Off for this run: no rates or temperatures, old or new.
        tr.append(badgeCell("off", "badge-muted"), restCell("Switched off: no power, no work"));
      } else if (!ch) {
        tr.append(badgeCell("no data", "badge-muted"), restCell("No telemetry from this board yet"));
      } else {
        chainCells(tr, ch);
      }
      tbody.appendChild(tr);
    }
    if (focused && focused.classList && focused.classList.contains("switch") && focused.isConnected) {
      focused.focus({ preventScroll: true });
    }
  }

  // First cell: the board name, its switch and the pending-change note.
  function boardCell(id, b) {
    const td = makeCell("", "mono hb-cell");
    const name = document.createElement("span");
    name.className = "hb-name";
    name.textContent = "J" + id;
    td.appendChild(name);
    if (b) {
      const sw = boardSwitch(b.chain);
      td.append(sw.btn, sw.note);
    }
    return td;
  }

  function badgeCell(label, cls) {
    const td = document.createElement("td");
    const badge = document.createElement("span");
    setBadge(badge, label, cls);
    td.appendChild(badge);
    return td;
  }

  // The rest of a row with no live numbers, across the seven data columns.
  function restCell(text) {
    const td = makeCell(text, "muted");
    td.colSpan = 7;
    return td;
  }

  // Status and numbers for a board that is reporting.
  function chainCells(tr, ch) {
    const statusTd = document.createElement("td");
    const badge = document.createElement("span");
    // Chain status label and colour; a slow or restarting board never
    // gets the healthy colour.
    const chainBadges = {
      running: ["hashing", "badge-running"],
      tuning: ["tuning", "badge-tuning_chains"],
      warming_up: ["warming up", "badge-booting"],
      restarting: ["restarting", "badge-booting"],
      below_expected: ["below expected", "badge-degraded"],
    };
    const [label, cls] = chainBadges[ch.status] || [ch.status, "badge-fault"];
    setBadge(badge, label, cls);
    statusTd.appendChild(badge);
    tr.appendChild(statusTd);

    tr.appendChild(metricCell("chain" + ch.chain + ":v", fmtNum(Number(ch.voltage_v), 2) + " V"));
    tr.appendChild(metricCell("chain" + ch.chain + ":f", fmtCount(ch.base_freq_mhz) + " MHz"));
    // Measured from this chain's own nonces; null for the first 30 s.
    const ths = ch.hashrate_ths == null ? "measuring" : fmtNum(Number(ch.hashrate_ths), 2) + " TH/s";
    tr.appendChild(metricCell("chain" + ch.chain + ":ths", ths));
    tr.appendChild(metricCell("chain" + ch.chain + ":w", fmtNum(Number(ch.estimated_watts), 0) + " W"));

    const pcb = ch.pcb_temp_c == null ? "—" : Number(ch.pcb_temp_c).toFixed(1) + "°C";
    const die = ch.die_temp_c == null ? "—" : Number(ch.die_temp_c).toFixed(1) + "°C";
    tr.appendChild(metricCell("chain" + ch.chain + ":temp", pcb + " / " + die));

    tr.appendChild(
      metricCell(
        "chain" + ch.chain + ":nonces",
        ch.valid_nonces + " / " + ch.duplicates + " / " + ch.hw_errors
      )
    );

    const trimText =
      ch.trimmed_down_chips > 0 || ch.nudged_up_chips > 0
        ? "-" + ch.trimmed_down_chips + " / +" + ch.nudged_up_chips
        : "—";
    tr.appendChild(makeCell(trimText, "mono"));
  }

  // Fan tiles are kept between polls (keyed by fan name) so the spinning
  // icon keeps its phase instead of restarting every refresh.
  const fanTiles = new Map();
  // Built in two parts so the served script contains no literal URL.
  const SVG_NS = "http:" + "//www.w3.org/2000/svg";

  // Small four-blade fan icon drawn inline (no external assets).
  function makeFanIcon() {
    const svg = document.createElementNS(SVG_NS, "svg");
    svg.setAttribute("viewBox", "0 0 24 24");
    svg.setAttribute("class", "fan-icon");
    svg.setAttribute("aria-hidden", "true");
    const blade = "M12 12 C 10.5 8, 11 3.5, 14.5 3 C 18 2.6, 18.8 6.5, 16 9 C 14.8 10.1, 13.4 11.2, 12 12 Z";
    for (let i = 0; i < 4; i++) {
      const path = document.createElementNS(SVG_NS, "path");
      path.setAttribute("d", blade);
      path.setAttribute("transform", "rotate(" + i * 90 + " 12 12)");
      svg.appendChild(path);
    }
    const hub = document.createElementNS(SVG_NS, "circle");
    hub.setAttribute("cx", "12");
    hub.setAttribute("cy", "12");
    hub.setAttribute("r", "2");
    svg.appendChild(hub);
    return svg;
  }

  // One turn every 2.4 s at low RPM, down to 0.7 s at 6000 RPM and above.
  function fanSpinSeconds(rpm) {
    const t = Math.min(Math.max(rpm, 0), 6000) / 6000;
    return (2.4 - 1.7 * t).toFixed(2);
  }

  function renderFans(fans) {
    const strip = el("fans-strip");

    if (!Array.isArray(fans) || fans.length === 0) {
      strip.replaceChildren();
      fanTiles.clear();
      const span = document.createElement("span");
      span.className = "muted";
      span.textContent = "No fan telemetry available.";
      strip.appendChild(span);
      return;
    }

    const names = fans.map((fan) => fan.name).join(",");
    if (strip.dataset.fans !== names) {
      strip.replaceChildren();
      fanTiles.clear();
      strip.dataset.fans = names;
      for (const fan of fans) {
        const card = document.createElement("div");
        card.className = "fan-card";
        const icon = makeFanIcon();
        const title = document.createElement("span");
        title.className = "muted small fan-name";
        title.textContent = fan.name.toUpperCase();
        const val = document.createElement("span");
        val.className = "mono fan-rpm";
        const pct = document.createElement("span");
        pct.className = "muted small fan-pct";
        card.append(icon, title, val, pct);
        strip.appendChild(card);
        fanTiles.set(fan.name, { card, icon, val, pct });
      }
    }

    for (const fan of fans) {
      const tile = fanTiles.get(fan.name);
      const spinning = typeof fan.rpm === "number" && fan.rpm > 0;
      tile.card.className = "fan-card" + (fan.rpm === 0 ? " fan-stalled" : "");
      tile.icon.classList.toggle("spinning", spinning);
      if (spinning) {
        tile.icon.style.animationDuration = fanSpinSeconds(fan.rpm) + "s";
      }
      const rpm = fan.rpm == null ? "—" : fan.rpm === 0 ? "0 RPM" : fmtCount(fan.rpm) + " RPM";
      if (tile.val.textContent !== rpm) {
        tile.val.textContent = rpm;
        trackRebuiltMetric(tile.val, "fan:" + fan.name, rpm);
      }
      tile.pct.textContent = fan.rpm === 0 ? "stopped" : fan.percent == null ? "—" : fan.percent + "% PWM";
    }
  }

  // Last seen state of each chip, keyed "chain:chip", so a cell pulses
  // once when its health, clock or counters changed since the last poll.
  const chipSeen = new Map();

  function chipSignature(chip, health) {
    return [health, chip.freq_mhz, chip.valid_nonces, chip.duplicates, chip.hw_errors].join("|");
  }

  function renderChipGrids(chains) {
    const container = el("chip-grids");

    if (!Array.isArray(chains) || chains.length === 0) {
      container.replaceChildren();
      delete container.dataset.layout;
      const span = document.createElement("span");
      span.className = "muted";
      span.textContent = "No chip telemetry available.";
      container.appendChild(span);
      return;
    }

    // Reuse the existing cells when the layout is unchanged so the slow
    // continuous pulse on non-clean chips keeps its phase between polls.
    const layout = chains.map((ch) => ch.chain + ":" + ch.chips.length).join(",");
    const reuse = container.dataset.layout === layout;
    if (!reuse) {
      container.replaceChildren();
      container.dataset.layout = layout;
    }

    chains.forEach((ch, chainIndex) => {
      let row, label, matrix;
      if (reuse) {
        row = container.children[chainIndex];
        label = row.children[0];
        matrix = row.children[1];
      } else {
        row = document.createElement("div");
        row.className = "chip-chain-row";
        label = document.createElement("div");
        label.className = "chip-chain-label mono";
        row.appendChild(label);
        matrix = document.createElement("div");
        matrix.className = "chip-matrix";
        row.appendChild(matrix);
        container.appendChild(row);
      }
      label.textContent =
        "Chain J" + ch.chain + " — " + fmtCount(ch.chips.length) + " chips @ " + fmtCount(ch.base_freq_mhz) + " MHz base";

      ch.chips.forEach((chip, chipIndex) => {
        const cell = reuse ? matrix.children[chipIndex] : document.createElement("div");
        const health =
          chip.health === "error" ||
          chip.health === "lagging" ||
          chip.health === "trimmed"
            ? chip.health
            : "clean";
        cell.className = "chip-cell chip-" + health;
        const key = ch.chain + ":" + chip.chip;
        const sig = chipSignature(chip, health);
        const prev = chipSeen.get(key);
        if (prev !== undefined && prev !== sig) {
          // Restart the one-shot flash even if the class is still set.
          cell.classList.remove("chip-pulse");
          void cell.offsetWidth;
          cell.classList.add("chip-pulse");
        }
        chipSeen.set(key, sig);
        cell.textContent = String(chip.chip);
        cell.title =
          "Chain J" +
          ch.chain +
          " Chip #" +
          chip.chip +
          " | " +
          fmtCount(chip.freq_mhz) +
          " MHz | valid=" +
          fmtCount(chip.valid_nonces) +
          " dupes=" +
          fmtCount(chip.duplicates) +
          " hw_err=" +
          fmtCount(chip.hw_errors) +
          // Share of its expected nonces over about the last 10 minutes,
          // which is what "lagging" is judged on.
          (typeof chip.recent_share === "number"
            ? " recent=" + Math.round(chip.recent_share * 100) + "%"
            : "") +
          " (" +
          health +
          ")";
        if (!reuse) matrix.appendChild(cell);
      });
    });
  }

  // Tab title: the active pool's worker in full (the feed gives the
  // fallback's when that pool is active, and the primary's when the
  // fallback has none), or "Mujina S9" without one, then " — " and the
  // status words, for example "rigalpha — Degraded".
  function tabTitle(pool, status) {
    const worker = pool && typeof pool.worker === "string" ? pool.worker.trim() : "";
    return (worker || "Mujina S9") + " — " + status;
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
      "awaiting_pool_setup",
      "warming_up",
      "hashboards_off",
    ]);
    const st = allowedStates.has(feed.state) ? feed.state : "booting";
    setBadge(el("state-badge"), feed.state_label || st, "badge-" + st);
    // The tab title names the active pool's worker, then the status, for
    // tab strips and screen readers (set as text only, never as HTML).
    document.title = tabTitle(feed.pool, feed.state_label || st);
    el("state-reason").textContent = feed.state_reason || "";
    el("state-dot").className = "state-dot dot-" + st;
    const detail = autotuneDetail(feed.autotuner, feed.state_reason);
    el("state-autotune").textContent = detail;
    el("state-autotune").hidden = !detail;

    setMetricText(el("stat-hashrate"), fmtNum(Number(feed.hashrate_ths || 0), 2) + " TH/s");

    const isEst = feed.power && feed.power.estimated;
    el("stat-power-label").textContent = isEst ? "Est. Power" : "Power";
    setMetricText(el("stat-power"),
      feed.power && typeof feed.power.wall_watts === "number"
        ? fmtNum(feed.power.wall_watts, 0) + " W"
        : "— W");

    setMetricText(el("stat-energy"), formatEnergyAndCost(feed.power));
    renderPowerPrice(feed.power);

    el("stat-eff-label").textContent = isEst ? "Est. Efficiency" : "Efficiency";
    setMetricText(el("stat-eff"),
      feed.power && typeof feed.power.efficiency_j_per_th === "number"
        ? fmtNum(feed.power.efficiency_j_per_th, 1) + " J/TH"
        : "— J/TH");
    const fmtEff = (v) => (typeof v === "number" && Number.isFinite(v) ? fmtNum(v, 1) : "—");
    setMetricText(el("stat-eff-windows"), feed.power
      ? fmtEff(feed.power.efficiency_5m_j_per_th) +
        " / " +
        fmtEff(feed.power.efficiency_1h_j_per_th) +
        " / " +
        fmtEff(feed.power.efficiency_24h_j_per_th) +
        " J/TH"
      : "— / — / — J/TH");
    setMetricText(el("stat-eff-best"),
      feed.power && typeof feed.power.best_efficiency_j_per_th === "number"
        ? fmtNum(feed.power.best_efficiency_j_per_th, 1) + " J/TH"
        : "— J/TH");

    setMetricText(el("record-best-share-session"), formatDifficulty(feed.best_share_difficulty_session));
    setMetricText(el("record-best-share-all"), formatDifficulty(feed.best_share_difficulty_all_time));
    setMetricText(el("record-blocks-found"),
      typeof feed.blocks_found === "number" ? fmtCount(feed.blocks_found) : "0");

    // Share outcome stats for the records card.
    const poolShares = (feed.pool && feed.pool.shares) || {};
    const accepted = typeof poolShares.accepted === "number" ? poolShares.accepted : null;
    const rejected = typeof poolShares.rejected === "number" ? poolShares.rejected : null;
    const staleShares = typeof poolShares.stale === "number" ? poolShares.stale : null;
    const answered = (accepted || 0) + (rejected || 0);
    setMetricText(el("record-accept-rate"),
      accepted !== null && answered > 0 ? fmtNum((accepted / answered) * 100, 1) + " %" : "—");
    setMetricText(el("record-share-counts"),
      accepted === null && rejected === null
        ? "—"
        : fmtCount(accepted || 0) + " / " + fmtCount(rejected || 0) + " / " + fmtCount(staleShares || 0));
    const poolDiff = feed.pool ? feed.pool.difficulty : null;
    setMetricText(el("record-pool-diff"),
      typeof poolDiff === "number" ? formatDifficulty(poolDiff) : "—");

    el("power-note").textContent = feed.power && feed.power.note ? feed.power.note : "";
    setMetricText(el("stat-uptime"), formatUptime(feed.uptime_secs));
    setMetricText(el("stat-booted"), formatBootTime(feed.uptime_secs));
    el("stat-autotuner").textContent = formatAutotunerStage(feed.autotuner);
    el("stat-autotune-profile").textContent = autotunerSubline(feed.autotuner);

    const pool = feed.pool || {};
    el("pool-url").textContent = pool.url || "(not configured)";
    const fb = fallbackView(pool, feed.config);
    el("pool-active").textContent =
      pool.active === "fallback"
        ? "Fallback (primary down)"
        : fb.standby
          ? "Primary (fallback standing by)"
          : "Primary";
    el("pool-worker").textContent = pool.worker || "—";
    // A pool the daemon refused to start (invalid settings); plain text only.
    el("pool-setup-error").textContent = pool.setup_error || "";
    el("pool-setup-error").hidden = !pool.setup_error;
    el("pool-fallback-row").hidden = !fb.show;
    if (fb.show) {
      el("fallback-pool-url").textContent = fb.url;
      el("fallback-pool-worker").textContent = fb.worker || "—";
      // The fallback badge sits on the left of its own row.
      setBadge(el("fallback-status-badge"), fb.badge[0], fb.badge[1]);
      el("fallback-role").textContent = fb.role;
      el("fallback-saved-note").textContent = fb.note;
      el("fallback-saved-note").hidden = !fb.note;
    }
    setMetricText(el("pool-diff"), pool.difficulty == null ? "—" : fmtCount(pool.difficulty));

    const shares = pool.shares || {};
    const sub = shares.submitted == null ? "0" : fmtCount(shares.submitted);
    const acc = shares.accepted == null ? "—" : fmtCount(shares.accepted);
    const rej = shares.rejected == null ? "—" : fmtCount(shares.rejected);
    const stale = shares.stale == null ? "—" : fmtCount(shares.stale);
    setMetricText(el("pool-shares"), sub + " / " + acc + " / " + rej + " / " + stale);

    if (pool.connected) {
      setBadge(el("pool-status-badge"), "Connected", "badge-running");
    } else if (!pool.url) {
      setBadge(el("pool-status-badge"), "Not configured", "badge-muted");
    } else {
      setBadge(el("pool-status-badge"), "Disconnected", "badge-fault");
    }

    renderChains(feed.chains || [], feed.hashboards);
    renderHashboardSwitches(feed.hashboards || []);
    renderFans(feed.fans || []);
    renderFanControl(feed.fan_control);

    const fmtWindow = (v) => (typeof v === "number" && Number.isFinite(v) ? fmtNum(v, 2) : "—");
    setMetricText(el("stat-hashrate-windows"),
      fmtWindow(feed.hashrate_5m_ths) +
      " / " +
      fmtWindow(feed.hashrate_1h_ths) +
      " / " +
      fmtWindow(feed.hashrate_24h_ths) +
      " TH/s");
    renderChipGrids(feed.chains || []);

    if (feed.config) {
      savedConfig = feed.config;
      // Fill the form once; afterwards only Edit or Cancel reload it, so
      // polls never overwrite what the user is typing.
      if (!formInitialized) {
        fillPoolForm();
        formInitialized = true;
      }
    }

    el("last-updated").textContent = "Updated: " + new Date().toLocaleTimeString(undefined, {
      hour: "2-digit",
      minute: "2-digit",
      second: "2-digit",
      hour12: false,
    });
    metricsHydrated = true;
  }

  async function refresh() {
    const seq = ++feedRequests;
    try {
      const resp = await fetch("/api/v1/feed", { cache: "no-store" });
      if (!resp.ok) {
        throw new Error("HTTP " + resp.status);
      }
      const data = await resp.json();
      // Skip this response if a newer request was already rendered.
      if (seq < feedRendered) return;
      feedRendered = seq;
      renderFeed(data);
    } catch (_err) {
      setBadge(el("state-badge"), "Offline", "badge-fault");
      el("state-dot").className = "state-dot dot-fault";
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

  // True once the feed reports the mode (and manual speed) that was applied.
  function fanPendingConfirmed(fc) {
    if (!fc || fc.mode !== fanPending.mode) return false;
    return fanPending.mode !== "manual" || fc.manual_percent === fanPending.percent;
  }

  function renderFanControl(reported) {
    const label = el("fan-mode-label");
    fanControlReported = reported;
    if (!reported) {
      label.textContent = "not reported";
      return;
    }
    let fc = reported;
    if (fanPending) {
      if (fanPendingConfirmed(reported) || Date.now() > fanPending.until) {
        fanPending = null;
      } else {
        // Still waiting for the board: show the applied setting, not the old one.
        fc = Object.assign({}, reported, {
          mode: fanPending.mode,
          manual_percent: fanPending.mode === "manual" ? fanPending.percent : null,
        });
      }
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

  // Green success confirmations fade out and clear after a few seconds so
  // no stale message lingers. Errors stay visible until the next update.
  const STATUS_HOLD_MS = 4500;
  const STATUS_FADE_MS = 350;
  // Pending fade/clear timers, one pair per status element.
  const statusTimers = new Map();

  // Cancel any pending fade or clear for this element, and undo a fade
  // that is already in progress.
  function cancelStatusClear(node) {
    const timers = statusTimers.get(node);
    if (timers) {
      window.clearTimeout(timers.fade);
      window.clearTimeout(timers.clear);
      statusTimers.delete(node);
    }
    node.classList.remove("status-fading");
  }

  // Schedule a success message to fade out, then clear its text and class.
  function scheduleStatusClear(node, baseClass) {
    const reduceMotion = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
    const clear = () => {
      node.textContent = "";
      node.className = baseClass;
      statusTimers.delete(node);
    };
    const timers = { fade: null, clear: null };
    timers.fade = window.setTimeout(() => {
      if (reduceMotion) {
        clear();
        return;
      }
      node.classList.add("status-fading");
      timers.clear = window.setTimeout(clear, STATUS_FADE_MS);
    }, STATUS_HOLD_MS);
    statusTimers.set(node, timers);
  }

  // Show a status message. baseClass keeps the element's layout classes
  // (for example "action-status pool-action-status").
  function setStatus(node, baseClass, msg, ok) {
    cancelStatusClear(node);
    node.textContent = msg;
    node.className = baseClass + (msg ? " " + (ok ? "status-ok" : "status-err") : "");
    // Only finished success messages auto-clear. In-progress messages
    // (ending in "...") stay until their result replaces them.
    if (ok && msg && !msg.endsWith("...")) scheduleStatusClear(node, baseClass);
  }

  function setFanStatus(msg, ok) {
    setStatus(el("fan-control-status"), "action-status", msg, ok);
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
    btn.textContent = "Applying...";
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
        // The API only records the request; the feed catches up on a later
        // board tick. Show the accepted setting now and hold it until the
        // feed confirms it (or the hold expires).
        const appliedMode = body.mode === "manual" || body.mode === "auto" ? body.mode : mode;
        fanPending = {
          mode: appliedMode,
          percent: typeof body.percent === "number"
            ? body.percent
            : typeof payload.percent === "number"
              ? payload.percent
              : null,
          until: Date.now() + FAN_PENDING_MAX_MS,
        };
        fanSelectedMode = appliedMode;
        renderFanControl(fanControlReported);
        refresh();
      }
    } catch (_err) {
      setFanStatus("Network error while changing fan mode.", false);
    } finally {
      btn.disabled = false;
      btn.textContent = "Apply";
    }
  });

  function setActionStatus(msg, ok) {
    setStatus(el("action-status"), "action-status pool-action-status", msg, ok);
  }

  // Copy the saved pool settings into the edit form. Password inputs stay
  // blank: a blank password on save keeps the saved one.
  function fillPoolForm() {
    const cfg = savedConfig || {};
    el("cfg-pool-url").value = cfg.pool_url || "";
    el("cfg-pool-user").value = cfg.pool_user || "";
    el("cfg-fallback-url").value = cfg.fallback_pool_url || "";
    el("cfg-fallback-user").value = cfg.fallback_pool_user || "";
    el("cfg-pool-authority").value = cfg.pool_authority_pubkey || "";
    el("cfg-fallback-authority").value = cfg.fallback_pool_authority_pubkey || "";
    el("cfg-pool-pass").value = "";
    el("cfg-fallback-pass").value = "";
  }

  // Switch Pool & Shares between the read-only rows and the edit form.
  function setPoolEditing(editing) {
    el("pool-view").hidden = editing;
    el("config-form").hidden = !editing;
    el("pool-edit-btn").hidden = editing;
  }

  el("pool-edit-btn").addEventListener("click", () => {
    fillPoolForm();
    el("pool-reboot-prompt").hidden = true;
    setActionStatus("", true);
    setPoolEditing(true);
    el("cfg-pool-url").focus();
  });

  el("cancel-config-btn").addEventListener("click", () => {
    fillPoolForm();
    setActionStatus("", true);
    setPoolEditing(false);
  });

  el("pool-reboot-dismiss").addEventListener("click", () => {
    el("pool-reboot-prompt").hidden = true;
  });

  el("config-form").addEventListener("submit", async (ev) => {
    ev.preventDefault();
    const saveBtn = el("save-config-btn");
    saveBtn.disabled = true;
    saveBtn.textContent = "Saving...";
    setActionStatus("", true);

    const payload = {
      pool_url: el("cfg-pool-url").value.trim(),
      pool_user: el("cfg-pool-user").value.trim(),
      pool_pass: el("cfg-pool-pass").value,
      // Empty URL clears the fallback pool; empty worker reuses the primary's.
      fallback_pool_url: el("cfg-fallback-url").value.trim(),
      fallback_pool_user: el("cfg-fallback-user").value.trim(),
      fallback_pool_pass: el("cfg-fallback-pass").value,
      pool_authority_pubkey: el("cfg-pool-authority").value.trim(),
      fallback_pool_authority_pubkey: el("cfg-fallback-authority").value.trim(),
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
        // Stay in edit mode so the user can fix the problem.
        setActionStatus(body.error || "Failed to save settings (HTTP " + resp.status + ")", false);
      } else {
        // Remember what was saved until the next feed poll confirms it.
        savedConfig = Object.assign({}, savedConfig, {
          pool_url: payload.pool_url,
          pool_user: payload.pool_user,
          fallback_pool_url: payload.fallback_pool_url,
          fallback_pool_user: payload.fallback_pool_user,
          pool_authority_pubkey: payload.pool_authority_pubkey,
          fallback_pool_authority_pubkey: payload.fallback_pool_authority_pubkey,
        });
        fillPoolForm();
        setPoolEditing(false);
        el("pool-reboot-prompt").hidden = false;
        refresh();
      }
    } catch (_err) {
      setActionStatus("Network error while saving settings.", false);
    } finally {
      saveBtn.disabled = false;
      saveBtn.textContent = "Save";
    }
  });

  // Power price field. The miner saves it and reports it in the feed with
  // whether it is the default (US average). The refresh fills the field
  // only while it has no focus and no unsaved edit; Escape puts the saved
  // value back. Saves on Enter or on leaving the field.
  const priceInput = el("power-price");
  let priceShown = "";
  let priceDirty = false;
  let priceSaving = false;

  // Up to four decimals, without trailing zeros, through the shared
  // number formatter.
  function priceText(usd) {
    return fmtNum(usd, 4).replace(/\.?0+$/, "") || "0";
  }

  function renderPowerPrice(power) {
    if (!power || typeof power.price_usd_per_kwh !== "number") return;
    priceShown = priceText(power.price_usd_per_kwh);
    // Exactly one of the two label words is shown.
    el("power-price-note").hidden = !power.price_is_default;
    el("power-price-name").hidden = power.price_is_default;
    if (priceDirty || document.activeElement === priceInput) return;
    priceInput.value = priceShown;
  }

  function setPriceStatus(msg, ok) {
    setStatus(el("power-price-status"), "action-status small", msg, ok);
  }

  async function savePowerPrice() {
    if (!priceDirty || priceSaving) return;
    const text = priceInput.value.trim();
    // Empty means: remove the saved price and use the US average.
    if (text !== "" && !/^(\d+\.?\d*|\.\d+)$/.test(text)) {
      setPriceStatus("Enter the price in dollars per kWh, or leave it empty for the US average.", false);
      return;
    }
    priceSaving = true;
    try {
      const resp = await fetch("/api/v1/power-price", {
        method: "POST",
        headers: { "Content-Type": "application/json", "X-Mujina-Action": "1" },
        body: JSON.stringify({ usd_per_kwh: text === "" ? null : Number(text) }),
      });
      const body = await resp.json().catch(() => ({}));
      if (resp.ok) {
        // An edit made while the save was in flight stays unsaved.
        priceDirty = priceInput.value.trim() !== text;
        setPriceStatus(body.message || "Saved.", true);
        refresh();
      } else {
        setPriceStatus(body.error || "Failed to save the power price (HTTP " + resp.status + ")", false);
      }
    } catch (_err) {
      setPriceStatus("Network error while saving the power price.", false);
    } finally {
      priceSaving = false;
    }
  }

  priceInput.addEventListener("input", () => {
    priceDirty = priceInput.value.trim() !== priceShown;
  });
  priceInput.addEventListener("keydown", (e) => {
    if (e.key === "Enter") {
      e.preventDefault();
      savePowerPrice();
    } else if (e.key === "Escape") {
      priceInput.value = priceShown;
      priceDirty = false;
      setPriceStatus("", true);
    }
  });
  priceInput.addEventListener("blur", () => savePowerPrice());

  // Hashboard switches, one per board, shown in the board's table row. A
  // change is saved at once and takes effect the next time the miner
  // starts; until then the note in the row says so. Each switch is built
  // once and moved into the rebuilt row, so it keeps its state and focus
  // across the 5 s refresh.
  let switchSaving = false;
  const boardSwitches = new Map();

  function boardSwitch(chain) {
    let sw = boardSwitches.get(chain);
    if (sw) return sw;
    const btn = document.createElement("button");
    btn.type = "button";
    btn.className = "switch";
    btn.id = "hb-switch-" + chain;
    btn.setAttribute("role", "switch");
    btn.setAttribute("aria-label", "Hashboard J" + chain);
    btn.setAttribute("aria-describedby", "hb-note-" + chain);
    const track = document.createElement("span");
    track.className = "switch-track";
    track.setAttribute("aria-hidden", "true");
    track.appendChild(document.createElement("span")).className = "switch-thumb";
    const text = document.createElement("span");
    text.className = "switch-text";
    btn.append(track, text);
    btn.addEventListener("click", () => toggleHashboard(chain, btn));
    const note = document.createElement("span");
    note.className = "hb-switch-note muted small";
    note.id = "hb-note-" + chain;
    sw = { btn, note };
    boardSwitches.set(chain, sw);
    return sw;
  }

  // Updates every switch and the pending-change bar from the feed.
  function renderHashboardSwitches(boards) {
    if (switchSaving) return;
    for (const b of boards) {
      const sw = boardSwitch(b.chain);
      setSwitch(sw.btn, b.on_after_restart);
      // The switch shows the saved setting; the note shows what runs now.
      sw.note.textContent =
        b.on === b.on_after_restart
          ? ""
          : b.on
            ? "On now, off after restart"
            : "Off now, on after restart";
    }
    const pending = boards.some((b) => b.on !== b.on_after_restart);
    const prompt = el("hashboard-pending");
    // The prompt going away (switch flipped back) also drops an armed
    // "For real?", returning focus to the switches if it was in the prompt.
    if (!pending && !prompt.hidden) {
      const hadFocus = prompt.contains(document.activeElement);
      applyConfirm.disarm(false);
      if (hadFocus) {
        const first = el("chains-tbody").querySelector(".switch");
        if (first) first.focus();
      }
    }
    prompt.hidden = !pending;
  }

  function setSwitch(btn, on) {
    btn.setAttribute("aria-checked", on ? "true" : "false");
    btn.querySelector(".switch-text").textContent = on ? "On" : "Off";
  }

  // Saves one switch. Turning a board off asks first; a failed save puts
  // the switch back and says why.
  async function toggleHashboard(chain, btn) {
    if (switchSaving) return;
    const wasOn = btn.getAttribute("aria-checked") === "true";
    const turnOn = !wasOn;
    if (!turnOn && !window.confirm(
      "Turn hashboard J" + chain + " off? It stops hashing the next time the miner starts."
    )) {
      return;
    }
    switchSaving = true;
    const all = document.querySelectorAll("#chains-tbody .switch");
    all.forEach((b) => { b.disabled = true; });
    btn.querySelector(".switch-text").textContent = "Saving…";
    try {
      const resp = await fetch("/api/v1/hashboard", {
        method: "POST",
        headers: { "Content-Type": "application/json", "X-Mujina-Action": "1" },
        body: JSON.stringify({ chain: chain, on: turnOn, confirm: !turnOn }),
      });
      const body = await resp.json().catch(() => ({}));
      if (resp.ok) {
        setSwitch(btn, turnOn);
        setStatus(el("hashboard-status"), "action-status", body.message || "Saved.", true);
      } else {
        setSwitch(btn, wasOn);
        setStatus(el("hashboard-status"), "action-status",
          body.error || "Failed to save the hashboard setting (HTTP " + resp.status + ")", false);
      }
    } catch (_err) {
      setSwitch(btn, wasOn);
      setStatus(el("hashboard-status"), "action-status", "Network error while saving the switch.", false);
    } finally {
      switchSaving = false;
      all.forEach((b) => { b.disabled = false; });
      btn.focus();
      refresh();
    }
  }

  // What the fallback pool row shows, from the pool the running miner has
  // loaded (pool.fallback_*) and the one saved in the env file (cfg). A
  // loaded fallback is shown with its real status, because that is what
  // the miner would use; a saved one that differs, or was cleared, gets a
  // note, as it only applies after a reboot. A blank saved fallback worker
  // means the primary's worker. Passwords are not compared (never sent to
  // the page). Without the saved settings (cfg null) only the loaded pool
  // is shown, as before.
  function fallbackView(pool, cfg) {
    const loaded = pool.fallback_url || "";
    const view = { show: false, url: "", worker: "", badge: ["—", "badge-muted"], role: "Fallback", note: "", standby: false };
    if (loaded) {
      const st = pool.fallback_status || "";
      view.show = true;
      view.standby = true;
      view.url = loaded;
      view.worker = pool.fallback_worker || "";
      view.badge = {
        active: ["Active", "badge-running"],
        standby: ["Standby", "badge-muted"],
        disconnected: ["Disconnected", "badge-fault"],
      }[st] || ["—", "badge-muted"];
      view.role = st === "active" ? "Fallback (mining)" : "Fallback";
    }
    if (!cfg) return view;
    const saved = cfg.fallback_pool_url || "";
    const savedWorker = cfg.fallback_pool_user || cfg.pool_user || "";
    if (!loaded && saved) {
      // Saved but not loaded yet: show it, without claiming a standby.
      view.show = true;
      view.url = saved;
      view.worker = savedWorker;
      view.badge = ["Not loaded", "badge-muted"];
      view.role = "Fallback (saved)";
      view.note = "Applies after reboot";
    } else if (loaded && !saved) {
      view.note = "Removed after reboot";
    } else if (loaded && (saved !== loaded || savedWorker !== view.worker)) {
      view.note = "Saved: " + saved + (savedWorker ? " (" + savedWorker + ")" : "") + ". Applies after reboot";
    }
    return view;
  }

  // Ask the browser's confirm box, then request a graceful reboot. Used by
  // the header Reboot Miner button and the pool prompt's Reboot Now button.
  function requestReboot(btn, question) {
    const ok = window.confirm(
      question || "Shut down hashboards cleanly and reboot this Antminer S9 now?"
    );
    if (ok) sendReboot(btn);
  }

  // Request a graceful reboot without asking again. The caller has
  // already confirmed (browser box or an inline "For real?").
  async function sendReboot(btn) {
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
  }

  el("pool-reboot-btn").addEventListener("click", () => {
    requestReboot(el("pool-reboot-btn"));
  });

  el("reboot-btn").addEventListener("click", () => {
    requestReboot(el("reboot-btn"));
  });

  // How long an inline "For real?" / "Nevermind" pair stays up.
  const INLINE_CONFIRM_MS = 15000;

  // Inline two-step confirmation shared by Force New Autotune and the
  // hashboard Apply now button. The first click swaps the trigger for a
  // "For real?" button and a "Nevermind" button, and moves focus to
  // Nevermind. Nevermind, or INLINE_CONFIRM_MS passing, puts the trigger
  // back and sends nothing. Focus returns to the trigger, but on a
  // timeout only when it was on one of the two buttons, so focus is never
  // taken from elsewhere. Only "For real?" calls onConfirm, once.
  function inlineConfirm(trigger, confirmBtn, cancelBtn, onConfirm) {
    let timer = null;
    function disarm(restoreFocus) {
      if (timer) clearTimeout(timer);
      timer = null;
      confirmBtn.hidden = true;
      cancelBtn.hidden = true;
      trigger.hidden = false;
      if (restoreFocus) trigger.focus();
    }
    trigger.addEventListener("click", () => {
      trigger.hidden = true;
      confirmBtn.hidden = false;
      cancelBtn.hidden = false;
      cancelBtn.focus();
      timer = setTimeout(() => {
        const active = document.activeElement;
        disarm(active === confirmBtn || active === cancelBtn);
      }, INLINE_CONFIRM_MS);
    });
    cancelBtn.addEventListener("click", () => disarm(true));
    confirmBtn.addEventListener("click", () => {
      disarm(true);
      onConfirm();
    });
    return { disarm };
  }

  // Apply now reboots the whole miner; the prompt text beside it says so.
  const applyConfirm = inlineConfirm(
    el("hashboard-apply-btn"),
    el("hashboard-apply-confirm-btn"),
    el("hashboard-apply-cancel-btn"),
    () => sendReboot(el("hashboard-apply-btn"))
  );

  refresh();
  timerId = window.setInterval(refresh, REFRESH_MS);
  window.addEventListener("beforeunload", () => {
    if (timerId !== null) window.clearInterval(timerId);
  });

  // Force New Autotune: the first click shows "For real?" and "Nevermind"
  // for INLINE_CONFIRM_MS (15 s); only "For real?" sends the request.
  (function setupRetune() {
    const btn = el("retune-btn");
    inlineConfirm(btn, el("retune-confirm-btn"), el("retune-cancel-btn"), async () => {
      btn.disabled = true;
      try {
        const resp = await fetch("/api/v1/autotune/reset", {
          method: "POST",
          headers: { "X-Mujina-Action": "1" },
        });
        const body = await resp.json().catch(() => ({}));
        if (!resp.ok) {
          setActionStatus(body.error || "Fresh autotune failed (HTTP " + resp.status + ")", false);
        } else {
          setActionStatus(body.message || "Fresh autotune started.", true);
        }
      } catch (_err) {
        setActionStatus("Network error while requesting fresh autotune.", false);
      } finally {
        btn.disabled = false;
      }
    });
  })();
})();
