(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { API, $ } = UI;

  const STORAGE_KEY = "soma.sysmetrics.collapsed";
  const POLL_INTERVAL_MS = 2500;
  const MAX_POINTS = 24;
  const SVG_W = 180;
  const SVG_H = 26;
  const PAD_Y = 2;

  const cpuHistory = [];
  const memHistory = [];
  let pollTimer = null;
  let inFlight = false;
  let initialized = false;

  function clampPct(v) {
    const n = Number(v);
    if (!Number.isFinite(n)) return 0;
    return Math.max(0, Math.min(100, n));
  }

  function pushPoint(list, value) {
    if (!Number.isFinite(value)) return;
    list.push(clampPct(value));
    if (list.length > MAX_POINTS) list.shift();
  }

  function buildPolylinePoints(list) {
    if (!list.length) return "";
    if (list.length === 1) {
      const y = SVG_H - PAD_Y - (list[0] / 100) * (SVG_H - PAD_Y * 2);
      return `0,${y.toFixed(1)} ${SVG_W},${y.toFixed(1)}`;
    }
    const step = SVG_W / (MAX_POINTS - 1);
    const offset = SVG_W - (list.length - 1) * step;
    const pts = [];
    for (let i = 0; i < list.length; i += 1) {
      const x = offset + i * step;
      const y = SVG_H - PAD_Y - (list[i] / 100) * (SVG_H - PAD_Y * 2);
      pts.push(`${x.toFixed(1)},${y.toFixed(1)}`);
    }
    return pts.join(" ");
  }

  function setBarState(fillEl, pct) {
    if (!fillEl) return;
    const safe = Number.isFinite(pct) ? clampPct(pct) : 0;
    fillEl.style.width = `${safe.toFixed(1)}%`;
    fillEl.classList.toggle("is-hot", safe >= 85);
    fillEl.classList.toggle("is-warm", safe >= 70 && safe < 85);
  }

  function fmtGbFromMb(mb) {
    const gb = Number(mb) / 1024;
    if (!Number.isFinite(gb)) return "—";
    return gb >= 100 ? `${Math.round(gb)}` : gb.toFixed(gb >= 10 ? 1 : 1);
  }

  function applyCollapsed(collapsed) {
    const card = $("sysmetrics-card");
    const toggle = $("btn-sysmetrics-toggle");
    if (!card) return;
    const flag = Boolean(collapsed);
    card.setAttribute("data-collapsed", String(flag));
    if (toggle) toggle.setAttribute("aria-expanded", String(!flag));
  }

  function renderMetrics(data) {
    if (!data || typeof data !== "object") return;

    const dot = $("sysmetrics-dot");
    const compact = $("sysmetrics-compact");

    const cpuPct = Number.isFinite(Number(data.cpu_percent)) ? clampPct(data.cpu_percent) : null;
    const memPct = Number.isFinite(Number(data.memory_percent)) ? clampPct(data.memory_percent) : null;
    const diskPct = Number.isFinite(Number(data.disk_used_percent)) ? clampPct(data.disk_used_percent) : null;

    if (cpuPct !== null) pushPoint(cpuHistory, cpuPct);
    if (memPct !== null) pushPoint(memHistory, memPct);

    const cpuLine = $("sysmetrics-spark-cpu");
    const memLine = $("sysmetrics-spark-mem");
    if (cpuLine) cpuLine.setAttribute("points", buildPolylinePoints(cpuHistory));
    if (memLine) memLine.setAttribute("points", buildPolylinePoints(memHistory));

    const cpuVal = $("sysmetrics-cpu-val");
    const cpuRow = $("sysmetrics-row-cpu");
    if (cpuVal) cpuVal.textContent = cpuPct !== null ? `${Math.round(cpuPct)}%` : "—";
    if (cpuRow) {
      cpuRow.title = data.cpu_cores ? `CPU 占用 · ${data.cpu_cores} 逻辑核心` : "CPU 占用";
    }
    setBarState($("sysmetrics-cpu-bar"), cpuPct);

    const memVal = $("sysmetrics-mem-val");
    const memRow = $("sysmetrics-row-mem");
    if (memVal) {
      if (data.memory_used_mb != null && data.memory_total_mb != null) {
        memVal.textContent = `${fmtGbFromMb(data.memory_used_mb)}/${Math.round(data.memory_total_mb / 1024)}G`;
      } else if (memPct !== null) {
        memVal.textContent = `${Math.round(memPct)}%`;
      } else {
        memVal.textContent = "—";
      }
    }
    if (memRow && memPct !== null) {
      memRow.title = `内存占用 ${memPct.toFixed(1)}% (${fmtGbFromMb(data.memory_used_mb)} / ${fmtGbFromMb(data.memory_total_mb)} GiB)`;
    }
    setBarState($("sysmetrics-mem-bar"), memPct);

    const diskRow = $("sysmetrics-row-disk");
    const diskLabel = $("sysmetrics-disk-label");
    const diskVal = $("sysmetrics-disk-val");
    if (diskLabel) {
      diskLabel.textContent = data.disk_label ? `DISK ${data.disk_label}` : "DISK";
    }
    if (diskVal) {
      if (data.disk_free_gb != null) {
        const free = Number(data.disk_free_gb);
        diskVal.textContent = `${free >= 100 ? Math.round(free) : free.toFixed(1)}G 剩`;
      } else {
        diskVal.textContent = "—";
      }
    }
    if (diskRow && data.disk_free_gb != null && data.disk_total_gb != null) {
      const pctText = diskPct !== null ? `已用 ${diskPct.toFixed(0)}%` : "";
      diskRow.title = `磁盘 ${data.disk_label || ""} 剩余 ${Number(data.disk_free_gb).toFixed(1)} / ${Number(data.disk_total_gb).toFixed(1)} GiB ${pctText}`.trim();
    }
    setBarState($("sysmetrics-disk-bar"), diskPct);

    const gpuRow = $("sysmetrics-row-gpu");
    const gpuVal = $("sysmetrics-gpu-val");
    let gpuPeak = 0;
    if (data.gpu && typeof data.gpu === "object" && Number.isFinite(Number(data.gpu.util_percent))) {
      const g = data.gpu;
      const gUtil = clampPct(g.util_percent);
      const gMemPct = Number.isFinite(Number(g.mem_percent)) ? clampPct(g.mem_percent) : 0;
      gpuPeak = Math.max(gUtil, gMemPct);
      if (gpuRow) {
        gpuRow.classList.remove("is-hidden");
        const tempPart = g.temp_c != null ? ` · ${Math.round(Number(g.temp_c))}°C` : "";
        gpuRow.title = `${g.name || "GPU"} · 显存 ${fmtGbFromMb(g.mem_used_mb)}/${fmtGbFromMb(g.mem_total_mb)} GiB${tempPart}`;
      }
      if (gpuVal) {
        const tempText = g.temp_c != null ? ` ${Math.round(Number(g.temp_c))}°` : "";
        gpuVal.textContent = `${Math.round(gUtil)}% · ${fmtGbFromMb(g.mem_used_mb)}G${tempText}`;
      }
      setBarState($("sysmetrics-gpu-bar"), gUtil);
    } else if (gpuRow) {
      gpuRow.classList.add("is-hidden");
    }

    const peak = Math.max(cpuPct || 0, memPct || 0, diskPct || 0, gpuPeak);
    if (dot) {
      dot.classList.toggle("is-hot", peak >= 85);
      dot.classList.toggle("is-warm", peak >= 70 && peak < 85);
      dot.classList.toggle("is-ok", peak < 70 && (cpuPct !== null || memPct !== null));
    }

    if (compact) {
      const cText = cpuPct !== null ? `${Math.round(cpuPct)}%` : "—";
      const mText = memPct !== null ? `${Math.round(memPct)}%` : "—";
      compact.textContent = `${cText} · ${mText}`;
    }
  }

  async function refreshSystemMetrics() {
    if (inFlight || document.hidden) return;
    if (!API || typeof API.getSystemMetrics !== "function") return;
    inFlight = true;
    try {
      const data = await API.getSystemMetrics();
      renderMetrics(data);
    } catch {
      const dot = $("sysmetrics-dot");
      if (dot) {
        dot.classList.remove("is-ok", "is-warm", "is-hot");
      }
    } finally {
      inFlight = false;
    }
  }

  function initSystemMetricsCard() {
    const card = $("sysmetrics-card");
    if (!card || initialized) return;
    initialized = true;

    let savedCollapsed = false;
    try {
      savedCollapsed = localStorage.getItem(STORAGE_KEY) === "true";
    } catch {}
    applyCollapsed(savedCollapsed);

    const toggle = $("btn-sysmetrics-toggle");
    if (toggle) {
      toggle.addEventListener("click", () => {
        const next = card.getAttribute("data-collapsed") !== "true";
        applyCollapsed(next);
        try {
          localStorage.setItem(STORAGE_KEY, String(next));
        } catch {}
      });
    }

    document.addEventListener("visibilitychange", () => {
      if (!document.hidden) refreshSystemMetrics();
    });

    refreshSystemMetrics();
    pollTimer = setInterval(refreshSystemMetrics, POLL_INTERVAL_MS);
    window.addEventListener("beforeunload", () => {
      if (pollTimer) {
        clearInterval(pollTimer);
        pollTimer = null;
      }
    });
  }

  Object.assign(UI, {
    initSystemMetricsCard,
    refreshSystemMetrics,
  });
})();
