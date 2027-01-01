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
  let lastSuccessAt = null;
  let hadPriorSuccess = false;
  let metricsState = "idle";
  let recoveredTimer = null;
  const lastBaseTitles = {
    cpu: "CPU 占用",
    mem: "内存占用",
    disk: "磁盘剩余空间",
    gpu: "GPU 占用",
  };

  function pad2(n) {
    return String(n).padStart(2, "0");
  }

  function formatClockHHMM(ts) {
    if (!Number.isFinite(ts)) return "--:--";
    const d = new Date(ts);
    return `${pad2(d.getHours())}:${pad2(d.getMinutes())}`;
  }

  function formatClockHHMMSS(ts) {
    if (!Number.isFinite(ts)) return "--:--:--";
    const d = new Date(ts);
    return `${pad2(d.getHours())}:${pad2(d.getMinutes())}:${pad2(d.getSeconds())}`;
  }

  function setStatusTag(text, visible, title) {
    const tag = $("sysmetrics-status-tag");
    if (!tag) return;
    if (visible && text) {
      tag.textContent = String(text);
      tag.title = title ? String(title) : String(text);
      tag.classList.remove("is-hidden");
    } else {
      tag.textContent = "";
      tag.removeAttribute("title");
      tag.classList.add("is-hidden");
    }
  }

  function setCardMetricsState(nextState) {
    metricsState = nextState;
    const card = $("sysmetrics-card");
    if (card) {
      card.dataset.metricsState = nextState;
    }
  }

  function clearRecoveredTimer() {
    if (recoveredTimer !== null) {
      clearTimeout(recoveredTimer);
      recoveredTimer = null;
    }
  }

  function setRowUnavailable(rowEl, valEl, barEl, valText, titleText) {
    if (rowEl) {
      rowEl.classList.add("is-unavailable");
      rowEl.title = titleText;
    }
    if (valEl) valEl.textContent = valText;
    setBarState(barEl, 0);
  }

  function annotateStaleTooltips(stampText) {
    const suffix = ` · 已过期（上次采样 ${stampText}）`;
    const cpuRow = $("sysmetrics-row-cpu");
    const memRow = $("sysmetrics-row-mem");
    const diskRow = $("sysmetrics-row-disk");
    const gpuRow = $("sysmetrics-row-gpu");
    if (cpuRow) cpuRow.title = `${lastBaseTitles.cpu}${suffix}`;
    if (memRow) memRow.title = `${lastBaseTitles.mem}${suffix}`;
    if (diskRow) diskRow.title = `${lastBaseTitles.disk}${suffix}`;
    if (gpuRow) gpuRow.title = `${lastBaseTitles.gpu}${suffix}`;
  }

  function handleMetricsFailure(reasonText) {
    clearRecoveredTimer();
    const dot = $("sysmetrics-dot");
    if (dot) {
      dot.classList.remove("is-ok", "is-warm", "is-hot");
    }
    const detailReason = cleanLabelText(reasonText, "性能采样请求失败");
    const metaEl = $("sysmetrics-details-meta");

    if (hadPriorSuccess && lastSuccessAt !== null) {
      const hhmm = formatClockHHMM(lastSuccessAt);
      const hhmmss = formatClockHHMMSS(lastSuccessAt);
      setCardMetricsState("stale");
      setStatusTag(
        `过期 ${hhmm}`,
        true,
        `${detailReason} · 当前展示 ${hhmmss} 的缓存采样值`
      );
      annotateStaleTooltips(hhmmss);
      if (metaEl) metaEl.textContent = `采样失败 · 显示 ${hhmm} 缓存值`;
      return;
    }

    setCardMetricsState("error");
    setStatusTag("采样失败", true, `${detailReason} · 尚无可用采样数据`);
    setRowUnavailable(
      $("sysmetrics-row-cpu"),
      $("sysmetrics-cpu-val"),
      $("sysmetrics-cpu-bar"),
      "—",
      `CPU 采样失败：${detailReason}`
    );
    setRowUnavailable(
      $("sysmetrics-row-mem"),
      $("sysmetrics-mem-val"),
      $("sysmetrics-mem-bar"),
      "—",
      `内存采样失败：${detailReason}`
    );
    setRowUnavailable(
      $("sysmetrics-row-disk"),
      $("sysmetrics-disk-val"),
      $("sysmetrics-disk-bar"),
      "—",
      `磁盘采样失败：${detailReason}`
    );
    const gpuRow = $("sysmetrics-row-gpu");
    if (gpuRow) gpuRow.classList.remove("is-hidden");
    setRowUnavailable(
      gpuRow,
      $("sysmetrics-gpu-val"),
      $("sysmetrics-gpu-bar"),
      "—",
      `GPU 采样失败：${detailReason}`
    );
    const compact = $("sysmetrics-compact");
    if (compact) compact.textContent = "— · —";
    if (metaEl) metaEl.textContent = "性能采样暂不可用";
  }

  function toFiniteNumber(v) {
    if (v === null || v === undefined || v === "" || typeof v === "boolean") return null;
    const n = Number(v);
    return Number.isFinite(n) ? n : null;
  }

  function clampPct(v) {
    const n = toFiniteNumber(v);
    if (n === null) return 0;
    return Math.max(0, Math.min(100, n));
  }

  function pushPoint(list, value) {
    const n = toFiniteNumber(value);
    if (n === null) return;
    list.push(clampPct(n));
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
    const n = toFiniteNumber(pct);
    const safe = n !== null ? clampPct(n) : 0;
    fillEl.style.width = `${safe.toFixed(1)}%`;
    fillEl.classList.toggle("is-hot", n !== null && safe >= 85);
    fillEl.classList.toggle("is-warm", n !== null && safe >= 70 && safe < 85);
  }

  function fmtGbFromMb(mb) {
    const n = toFiniteNumber(mb);
    if (n === null) return "—";
    const gb = n / 1024;
    if (!Number.isFinite(gb) || gb < 0) return "—";
    return gb >= 100 ? `${Math.round(gb)}` : gb.toFixed(1);
  }

  function fmtCompactGbFromMb(mb) {
    const n = toFiniteNumber(mb);
    if (n === null) return "—";
    const gb = n / 1024;
    if (!Number.isFinite(gb) || gb < 0) return "—";
    return gb >= 10 ? `${Math.round(gb)}` : gb.toFixed(1);
  }

  function cleanLabelText(val, fallback) {
    if (typeof val !== "string") return fallback;
    const t = val.trim();
    if (!t || t === "null" || t === "undefined" || t === "NaN") return fallback;
    return t;
  }

  function applyCollapsed(collapsed) {
    const card = $("sysmetrics-card");
    const toggle = $("btn-sysmetrics-toggle");
    const drawer = $("sysmetrics-details-drawer");
    if (!card) return;
    const flag = Boolean(collapsed);
    card.setAttribute("data-collapsed", String(flag));
    if (toggle) toggle.setAttribute("aria-expanded", String(!flag));
    if (drawer) {
      drawer.hidden = flag;
      drawer.classList.toggle("is-hidden", flag);
    }
  }

  function renderMetrics(data) {
    if (!data || typeof data !== "object") {
      handleMetricsFailure("返回数据为空");
      return;
    }

    const dot = $("sysmetrics-dot");
    const compact = $("sysmetrics-compact");

    const cpuRaw = toFiniteNumber(data.cpu_percent);
    const memRaw = toFiniteNumber(data.memory_percent);
    const diskRaw = toFiniteNumber(data.disk_used_percent);
    const diskFreeCheck = toFiniteNumber(data.disk_free_gb);
    const memUsedCheck = toFiniteNumber(data.memory_used_mb);
    const memTotalCheck = toFiniteNumber(data.memory_total_mb);
    const gObj = data.gpu && typeof data.gpu === "object" ? data.gpu : null;
    const gUtilCheck = gObj ? toFiniteNumber(gObj.util_percent) : null;

    const hasCpu = cpuRaw !== null;
    const hasMem = memRaw !== null || (memUsedCheck !== null && memTotalCheck !== null && memTotalCheck > 0);
    const hasDisk = diskRaw !== null || (diskFreeCheck !== null && diskFreeCheck >= 0);
    const hasGpu = gUtilCheck !== null;

    if (!hasCpu && !hasMem && !hasDisk && !hasGpu) {
      handleMetricsFailure("未返回有效指标");
      return;
    }

    const prevMetricsState = metricsState;
    lastSuccessAt = Date.now();
    hadPriorSuccess = true;
    const sampleStamp = formatClockHHMMSS(lastSuccessAt);

    const cpuPct = cpuRaw !== null ? clampPct(cpuRaw) : null;
    const memPct = memRaw !== null ? clampPct(memRaw) : null;
    const diskPct = diskRaw !== null ? clampPct(diskRaw) : null;

    if (cpuPct !== null) pushPoint(cpuHistory, cpuPct);
    if (memPct !== null) pushPoint(memHistory, memPct);

    const cpuLine = $("sysmetrics-spark-cpu");
    const memLine = $("sysmetrics-spark-mem");
    if (cpuLine) cpuLine.setAttribute("points", buildPolylinePoints(cpuHistory));
    if (memLine) memLine.setAttribute("points", buildPolylinePoints(memHistory));

    const cpuVal = $("sysmetrics-cpu-val");
    const cpuRow = $("sysmetrics-row-cpu");
    const cpuCores = toFiniteNumber(data.cpu_cores);
    if (cpuPct !== null) {
      const cpuTitle = cpuCores !== null && cpuCores > 0
        ? `CPU 占用 · ${Math.round(cpuCores)} 逻辑核心 · 采样 ${sampleStamp}`
        : `CPU 占用 · 采样 ${sampleStamp}`;
      lastBaseTitles.cpu = cpuCores !== null && cpuCores > 0
        ? `CPU 占用 · ${Math.round(cpuCores)} 逻辑核心`
        : "CPU 占用";
      if (cpuRow) {
        cpuRow.classList.remove("is-unavailable");
        cpuRow.title = cpuTitle;
      }
      if (cpuVal) cpuVal.textContent = `${Math.round(cpuPct)}%`;
      setBarState($("sysmetrics-cpu-bar"), cpuPct);
    } else {
      lastBaseTitles.cpu = "CPU 暂无采样数据";
      setRowUnavailable(cpuRow, cpuVal, $("sysmetrics-cpu-bar"), "暂无", "CPU 暂无采样数据");
    }

    const memUsedMb = memUsedCheck;
    const memTotalMb = memTotalCheck;
    const memVal = $("sysmetrics-mem-val");
    const memRow = $("sysmetrics-row-mem");
    if (hasMem) {
      let memBase = "内存占用";
      if (memPct !== null && memUsedMb !== null && memTotalMb !== null && memTotalMb > 0) {
        memBase = `内存占用 ${memPct.toFixed(1)}% (${fmtGbFromMb(memUsedMb)} / ${fmtGbFromMb(memTotalMb)} GiB)`;
      } else if (memPct !== null) {
        memBase = `内存占用 ${memPct.toFixed(1)}%`;
      }
      lastBaseTitles.mem = memBase;
      if (memRow) {
        memRow.classList.remove("is-unavailable");
        memRow.title = `${memBase} · 采样 ${sampleStamp}`;
      }
      if (memVal) {
        if (memUsedMb !== null && memTotalMb !== null && memTotalMb > 0) {
          const totalLabel = memTotalMb >= 1024 ? `${Math.round(memTotalMb / 1024)}` : fmtGbFromMb(memTotalMb);
          memVal.textContent = `${fmtCompactGbFromMb(memUsedMb)}/${totalLabel}G`;
        } else if (memPct !== null) {
          memVal.textContent = `${Math.round(memPct)}%`;
        }
      }
      setBarState($("sysmetrics-mem-bar"), memPct);
    } else {
      lastBaseTitles.mem = "内存暂无采样数据";
      setRowUnavailable(memRow, memVal, $("sysmetrics-mem-bar"), "暂无", "内存暂无采样数据");
    }

    const diskRow = $("sysmetrics-row-disk");
    const diskLabel = $("sysmetrics-disk-label");
    const diskVal = $("sysmetrics-disk-val");
    const diskName = cleanLabelText(data.disk_label, "");
    const diskFreeGb = diskFreeCheck;
    const diskTotalGb = toFiniteNumber(data.disk_total_gb);
    if (diskLabel) {
      diskLabel.textContent = diskName ? `磁盘 ${diskName}` : "磁盘";
    }
    if (hasDisk) {
      let diskBase = diskName ? `磁盘 ${diskName} 剩余空间` : "磁盘剩余空间";
      if (diskFreeGb !== null && diskTotalGb !== null && diskTotalGb > 0) {
        const pctText = diskPct !== null ? ` · 已用 ${Math.round(diskPct)}%` : "";
        diskBase = `磁盘${diskName ? ` ${diskName}` : ""} 剩余 ${diskFreeGb.toFixed(1)} / ${diskTotalGb.toFixed(1)} GiB${pctText}`;
      }
      lastBaseTitles.disk = diskBase;
      if (diskRow) {
        diskRow.classList.remove("is-unavailable");
        diskRow.title = `${diskBase} · 采样 ${sampleStamp}`;
      }
      if (diskVal) {
        if (diskFreeGb !== null && diskFreeGb >= 0) {
          diskVal.textContent = `${diskFreeGb >= 100 ? Math.round(diskFreeGb) : diskFreeGb.toFixed(1)}G 剩`;
        } else if (diskPct !== null) {
          diskVal.textContent = `${Math.round(diskPct)}%`;
        }
      }
      setBarState($("sysmetrics-disk-bar"), diskPct);
    } else {
      lastBaseTitles.disk = diskName ? `磁盘 ${diskName} 暂无采样数据` : "磁盘暂无采样数据";
      setRowUnavailable(
        diskRow,
        diskVal,
        $("sysmetrics-disk-bar"),
        "暂无",
        lastBaseTitles.disk
      );
    }

    // Keep GPU cell permanently visible so the 2x2 grid never shifts vertically.
    const gpuRow = $("sysmetrics-row-gpu");
    const gpuVal = $("sysmetrics-gpu-val");
    const gpuBar = $("sysmetrics-gpu-bar");
    let gpuPeak = 0;
    let gpuDetailSummary = "无 GPU";
    if (gpuRow) gpuRow.classList.remove("is-hidden");

    const g = gObj;
    const gUtilRaw = gUtilCheck;
    if (g && gUtilRaw !== null) {
      const gUtil = clampPct(gUtilRaw);
      const gMemPctRaw = toFiniteNumber(g.mem_percent);
      const gMemPct = gMemPctRaw !== null ? clampPct(gMemPctRaw) : 0;
      const gMemUsed = toFiniteNumber(g.mem_used_mb);
      const gMemTotal = toFiniteNumber(g.mem_total_mb);
      const gTemp = toFiniteNumber(g.temp_c);
      const gName = cleanLabelText(g.name, "GPU");
      gpuPeak = Math.max(gUtil, gMemPct);
      const tempPart = gTemp !== null ? ` · ${Math.round(gTemp)}°C` : "";
      const memTitlePart =
        gMemUsed !== null && gMemTotal !== null && gMemTotal > 0
          ? ` · 显存 ${fmtGbFromMb(gMemUsed)}/${fmtGbFromMb(gMemTotal)} GiB`
          : gMemUsed !== null
            ? ` · 显存 ${fmtGbFromMb(gMemUsed)} GiB`
            : "";
      const gpuBase = `${gName} · 占用 ${Math.round(gUtil)}%${memTitlePart}${tempPart}`;
      lastBaseTitles.gpu = gpuBase;
      if (gpuRow) {
        gpuRow.classList.remove("is-unavailable");
        gpuRow.title = `${gpuBase} · 采样 ${sampleStamp}`;
      }
      if (gpuVal) {
        const memShort = gMemUsed !== null ? ` · ${fmtCompactGbFromMb(gMemUsed)}G` : "";
        gpuVal.textContent = `${Math.round(gUtil)}%${memShort}`;
      }
      gpuDetailSummary = `${gName} ${Math.round(gUtil)}%${tempPart}`;
      setBarState(gpuBar, gUtil);
    } else {
      const rawErr = cleanLabelText(
        (g && (g.error || g.reason)) || data.gpu_error || data.gpu_reason,
        ""
      );
      const rawStatus = cleanLabelText(g && g.status, "");
      const detailReason = rawErr || rawStatus || "未检测到可用 GPU 或暂无采样数据";
      lastBaseTitles.gpu = `GPU ${rawErr ? "暂无数据" : "不可用"}：${detailReason}`;
      if (gpuRow) {
        gpuRow.classList.add("is-unavailable");
        gpuRow.title = lastBaseTitles.gpu;
      }
      if (gpuVal) {
        gpuVal.textContent = rawErr ? "暂无数据" : "无 GPU";
      }
      gpuDetailSummary = rawErr ? "GPU 暂无数据" : "无 GPU";
      setBarState(gpuBar, 0);
    }

    const missingCore = [];
    if (!hasCpu) missingCore.push("CPU");
    if (!hasMem) missingCore.push("内存");
    if (!hasDisk) missingCore.push("磁盘");
    const nextHealthyState = missingCore.length > 0 ? "partial" : "ok";

    const applyHealthyState = () => {
      setCardMetricsState(nextHealthyState);
      if (nextHealthyState === "partial") {
        setStatusTag(
          "部分缺失",
          true,
          `部分指标缺失：${missingCore.join("、")}`
        );
      } else {
        setStatusTag("", false);
      }
    };

    if (prevMetricsState === "stale" || prevMetricsState === "error") {
      clearRecoveredTimer();
      setCardMetricsState("recovered");
      setStatusTag("已恢复", true, `性能采样已恢复（${sampleStamp}）`);
      recoveredTimer = setTimeout(() => {
        recoveredTimer = null;
        if (metricsState === "recovered") applyHealthyState();
      }, 2500);
    } else if (metricsState !== "recovered") {
      applyHealthyState();
    }

    const metaEl = $("sysmetrics-details-meta");
    if (metaEl) {
      const cText = cpuPct !== null ? `${Math.round(cpuPct)}%` : "—";
      const mText = memPct !== null ? `${Math.round(memPct)}%` : "—";
      const suffix = missingCore.length ? ` · 缺失 ${missingCore.join("/")}` : "";
      metaEl.textContent = `CPU ${cText} · 内存 ${mText} · ${gpuDetailSummary}${suffix}`;
    }

    const peak = Math.max(cpuPct ?? 0, memPct ?? 0, diskPct ?? 0, gpuPeak);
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
    } catch (err) {
      const msg = err && err.message ? err.message : "性能采样请求失败";
      handleMetricsFailure(msg);
    } finally {
      inFlight = false;
    }
  }

  function initSystemMetricsCard() {
    const card = $("sysmetrics-card");
    if (!card || initialized) return;
    initialized = true;

    let savedCollapsed = true;
    try {
      const stored = localStorage.getItem(STORAGE_KEY);
      if (stored === "false") savedCollapsed = false;
      else if (stored === "true") savedCollapsed = true;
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
      clearRecoveredTimer();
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
