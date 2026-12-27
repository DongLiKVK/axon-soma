(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { el } = UI;

  const SVG_NS = "http://www.w3.org/2000/svg";

  function svgEl(tag, attrs, children) {
    const node = document.createElementNS(SVG_NS, tag);
    if (attrs) {
      for (const [k, v] of Object.entries(attrs)) {
        if (v !== null && v !== undefined) node.setAttribute(k, String(v));
      }
    }
    if (children) {
      for (const child of children) {
        if (child) node.appendChild(child);
      }
    }
    return node;
  }

  function parseMermaidFlowchart(codeText) {
    const lines = codeText.split("\n").map((l) => l.trim()).filter((l) => l && !l.startsWith("%%"));
    if (!lines.length) return null;
    const headMatch = /^(?:flowchart|graph)\s+(TD|TB|LR|RL|BT)?/i.exec(lines[0]);
    if (!headMatch) return null;
    const dir = (headMatch[1] || "TD").toUpperCase();
    const isHoriz = dir === "LR" || dir === "RL";

    const nodes = new Map();
    const edges = [];

    const ensureNode = (rawToken) => {
      const token = String(rawToken || "").trim();
      if (!token) return null;
      let m = /^([a-zA-Z0-9_.-]+)\s*\(\(([\s\S]*?)\)\)$/.exec(token);
      let id = token;
      let label = null;
      let shape = "rect";
      if (m) {
        id = m[1];
        label = m[2].replace(/^"|"$/g, "");
        shape = "circle";
      } else if ((m = /^([a-zA-Z0-9_.-]+)\s*\{([\s\S]*?)\}$/.exec(token))) {
        id = m[1];
        label = m[2].replace(/^"|"$/g, "");
        shape = "diamond";
      } else if ((m = /^([a-zA-Z0-9_.-]+)\s*\(([\s\S]*?)\)$/.exec(token))) {
        id = m[1];
        label = m[2].replace(/^"|"$/g, "");
        shape = "round";
      } else if ((m = /^([a-zA-Z0-9_.-]+)\s*\[([\s\S]*?)\]$/.exec(token))) {
        id = m[1];
        label = m[2].replace(/^"|"$/g, "");
        shape = "rect";
      } else if ((m = /^([a-zA-Z0-9_.-]+)$/.exec(token))) {
        id = m[1];
      } else {
        return null;
      }
      if (!nodes.has(id)) {
        nodes.set(id, { id, label: label || id, shape });
      } else if (label) {
        const existing = nodes.get(id);
        existing.label = label;
        existing.shape = shape;
      }
      return id;
    };

    const edgeRegex = /(-->|-.->|==>|--|---)(?:\|([^|]*)\|)?/;
    for (let i = 1; i < lines.length; i += 1) {
      const line = lines[i].replace(/;$/, "");
      if (/^(?:subgraph|end|classDef|class|style|linkStyle)\b/i.test(line)) continue;
      const em = edgeRegex.exec(line);
      if (em) {
        const left = line.slice(0, em.index).trim();
        const right = line.slice(em.index + em[0].length).trim();
        const fromId = ensureNode(left);
        const toId = ensureNode(right);
        if (fromId && toId) {
          edges.push({
            from: fromId,
            to: toId,
            label: em[2] ? em[2].trim() : "",
            dashed: em[1] === "-.->",
            thick: em[1] === "==>",
          });
        }
      } else {
        ensureNode(line);
      }
    }

    if (!nodes.size) return null;

    // Assign topological layers via BFS.
    const indeg = new Map();
    const adj = new Map();
    for (const id of nodes.keys()) {
      indeg.set(id, 0);
      adj.set(id, []);
    }
    for (const e of edges) {
      if (adj.has(e.from) && indeg.has(e.to)) {
        adj.get(e.from).push(e.to);
        indeg.set(e.to, indeg.get(e.to) + 1);
      }
    }
    const layer = new Map();
    const queue = [];
    for (const [id, d] of indeg.entries()) {
      if (d === 0) {
        layer.set(id, 0);
        queue.push(id);
      }
    }
    if (!queue.length) {
      const firstId = nodes.keys().next().value;
      layer.set(firstId, 0);
      queue.push(firstId);
    }
    const seen = new Set();
    while (queue.length) {
      const u = queue.shift();
      if (seen.has(u)) continue;
      seen.add(u);
      const nextLayer = (layer.get(u) || 0) + 1;
      for (const v of adj.get(u) || []) {
        if (!layer.has(v) || layer.get(v) < nextLayer) {
          if (nextLayer <= nodes.size) layer.set(v, nextLayer);
        }
        if (!seen.has(v)) queue.push(v);
      }
    }
    for (const id of nodes.keys()) {
      if (!layer.has(id)) layer.set(id, 0);
    }

    const groups = new Map();
    let maxLayer = 0;
    for (const [id, l] of layer.entries()) {
      if (!groups.has(l)) groups.set(l, []);
      groups.get(l).push(id);
      if (l > maxLayer) maxLayer = l;
    }

    const nodeW = 148;
    const nodeH = 44;
    const gapX = isHoriz ? 72 : 34;
    const gapY = isHoriz ? 30 : 54;
    const pad = 24;

    const coords = new Map();
    let maxRows = 1;
    for (const list of groups.values()) {
      if (list.length > maxRows) maxRows = list.length;
    }

    const totalLayers = maxLayer + 1;
    const width = isHoriz
      ? pad * 2 + totalLayers * nodeW + Math.max(0, totalLayers - 1) * gapX
      : pad * 2 + maxRows * nodeW + Math.max(0, maxRows - 1) * gapX;
    const height = isHoriz
      ? pad * 2 + maxRows * nodeH + Math.max(0, maxRows - 1) * gapY
      : pad * 2 + totalLayers * nodeH + Math.max(0, totalLayers - 1) * gapY;

    for (const [l, list] of groups.entries()) {
      const span = list.length;
      const effLayer = dir === "RL" || dir === "BT" ? maxLayer - l : l;
      list.forEach((id, idx) => {
        if (isHoriz) {
          const colH = span * nodeH + Math.max(0, span - 1) * gapY;
          const startY = (height - colH) / 2;
          coords.set(id, {
            x: pad + effLayer * (nodeW + gapX),
            y: startY + idx * (nodeH + gapY),
            w: nodeW,
            h: nodeH,
          });
        } else {
          const rowW = span * nodeW + Math.max(0, span - 1) * gapX;
          const startX = (width - rowW) / 2;
          coords.set(id, {
            x: startX + idx * (nodeW + gapX),
            y: pad + effLayer * (nodeH + gapY),
            w: nodeW,
            h: nodeH,
          });
        }
      });
    }

    const markerId = `soma-arrow-${Math.random().toString(36).slice(2, 8)}`;
    const defs = svgEl("defs", {}, [
      svgEl(
        "marker",
        {
          id: markerId,
          viewBox: "0 0 10 10",
          refX: 8.5,
          refY: 5,
          markerWidth: 6,
          markerHeight: 6,
          orient: "auto-start-reverse",
        },
        [svgEl("path", { d: "M 0 1 L 10 5 L 0 9 z", class: "mermaid-arrow" })]
      ),
    ]);

    const svgChildren = [defs];

    for (const e of edges) {
      const a = coords.get(e.from);
      const b = coords.get(e.to);
      if (!a || !b) continue;
      let x1 = a.x + a.w / 2;
      let y1 = a.y + a.h;
      let x2 = b.x + b.w / 2;
      let y2 = b.y;
      if (isHoriz) {
        x1 = a.x + a.w;
        y1 = a.y + a.h / 2;
        x2 = b.x;
        y2 = b.y + b.h / 2;
        if (b.x < a.x) {
          x1 = a.x;
          x2 = b.x + b.w;
        }
      } else if (b.y < a.y) {
        y1 = a.y;
        y2 = b.y + b.h;
      }
      const lineAttrs = {
        x1,
        y1,
        x2,
        y2,
        class: `mermaid-edge${e.thick ? " is-thick" : ""}`,
        "marker-end": `url(#${markerId})`,
      };
      if (e.dashed) lineAttrs["stroke-dasharray"] = "5 4";
      svgChildren.push(svgEl("line", lineAttrs));
      if (e.label) {
        const lx = (x1 + x2) / 2;
        const ly = (y1 + y2) / 2 - 4;
        const t = svgEl("text", { x: lx, y: ly, class: "mermaid-edge-label", "text-anchor": "middle" });
        t.textContent = e.label.slice(0, 20);
        svgChildren.push(t);
      }
    }

    for (const [id, info] of nodes.entries()) {
      const c = coords.get(id);
      if (!c) continue;
      const cx = c.x + c.w / 2;
      const cy = c.y + c.h / 2;
      let shapeEl;
      if (info.shape === "diamond") {
        const pts = `${cx},${c.y - 4} ${c.x + c.w},${cy} ${cx},${c.y + c.h + 4} ${c.x},${cy}`;
        shapeEl = svgEl("polygon", { points: pts, class: "mermaid-node-shape is-diamond" });
      } else if (info.shape === "circle") {
        shapeEl = svgEl("ellipse", { cx, cy, rx: c.w / 2 - 6, ry: c.h / 2 + 2, class: "mermaid-node-shape" });
      } else {
        shapeEl = svgEl("rect", {
          x: c.x,
          y: c.y,
          width: c.w,
          height: c.h,
          rx: info.shape === "round" ? 20 : 8,
          class: "mermaid-node-shape",
        });
      }
      const labelEl = svgEl("text", {
        x: cx,
        y: cy + 4,
        class: "mermaid-node-label",
        "text-anchor": "middle",
      });
      const shortLabel = info.label.length > 20 ? `${info.label.slice(0, 19)}…` : info.label;
      labelEl.textContent = shortLabel;
      svgChildren.push(svgEl("g", { class: "mermaid-node" }, [shapeEl, labelEl]));
    }

    return svgEl(
      "svg",
      {
        class: "mermaid-svg",
        viewBox: `0 0 ${Math.round(width)} ${Math.round(height)}`,
        width: Math.round(width),
        height: Math.round(height),
        role: "img",
        "aria-label": "Mermaid 流程图",
      },
      svgChildren
    );
  }

  function parseMermaidSequence(codeText) {
    const lines = codeText.split("\n").map((l) => l.trim()).filter((l) => l && !l.startsWith("%%"));
    if (!lines.length || !/^sequenceDiagram\b/i.test(lines[0])) return null;

    const participants = new Map();
    const messages = [];
    const addParticipant = (id, label) => {
      const clean = String(id || "").trim();
      if (!clean) return;
      if (!participants.has(clean)) {
        participants.set(clean, label ? String(label).trim() : clean);
      } else if (label) {
        participants.set(clean, String(label).trim());
      }
    };

    for (let i = 1; i < lines.length; i += 1) {
      const line = lines[i];
      const pm = /^(?:participant|actor)\s+([a-zA-Z0-9_.-]+)(?:\s+as\s+(.+))?$/i.exec(line);
      if (pm) {
        addParticipant(pm[1], pm[2]);
        continue;
      }
      const mm = /^([a-zA-Z0-9_.-]+)\s*(-->>|->>|-->|->)\s*([a-zA-Z0-9_.-]+)\s*:\s*(.*)$/.exec(line);
      if (mm) {
        addParticipant(mm[1]);
        addParticipant(mm[3]);
        messages.push({
          from: mm[1],
          to: mm[3],
          dashed: mm[2].startsWith("--"),
          text: mm[4].trim(),
        });
      }
    }

    if (!participants.size || !messages.length) return null;
    const ids = Array.from(participants.keys());
    const colGap = 150;
    const padX = 48;
    const topY = 20;
    const boxW = 112;
    const boxH = 34;
    const rowGap = 44;
    const width = Math.max(320, padX * 2 + (ids.length - 1) * colGap + boxW);
    const height = topY + boxH + 24 + messages.length * rowGap + 24;

    const xOf = new Map();
    ids.forEach((id, idx) => xOf.set(id, padX + boxW / 2 + idx * colGap));

    const markerId = `soma-seq-${Math.random().toString(36).slice(2, 8)}`;
    const defs = svgEl("defs", {}, [
      svgEl(
        "marker",
        {
          id: markerId,
          viewBox: "0 0 10 10",
          refX: 8.5,
          refY: 5,
          markerWidth: 6,
          markerHeight: 6,
          orient: "auto-start-reverse",
        },
        [svgEl("path", { d: "M 0 1 L 10 5 L 0 9 z", class: "mermaid-arrow" })]
      ),
    ]);
    const children = [defs];

    for (const id of ids) {
      const cx = xOf.get(id);
      children.push(
        svgEl("line", {
          x1: cx,
          y1: topY + boxH,
          x2: cx,
          y2: height - 12,
          class: "mermaid-lifeline",
        })
      );
      children.push(
        svgEl("rect", {
          x: cx - boxW / 2,
          y: topY,
          width: boxW,
          height: boxH,
          rx: 7,
          class: "mermaid-node-shape",
        })
      );
      const t = svgEl("text", { x: cx, y: topY + 21, class: "mermaid-node-label", "text-anchor": "middle" });
      t.textContent = participants.get(id).slice(0, 14);
      children.push(t);
    }

    messages.forEach((msg, idx) => {
      const y = topY + boxH + 34 + idx * rowGap;
      const x1 = xOf.get(msg.from);
      const x2 = xOf.get(msg.to);
      const attrs = {
        x1,
        y1: y,
        x2,
        y2: y,
        class: "mermaid-edge",
        "marker-end": `url(#${markerId})`,
      };
      if (msg.dashed) attrs["stroke-dasharray"] = "5 4";
      children.push(svgEl("line", attrs));
      const t = svgEl("text", {
        x: (x1 + x2) / 2,
        y: y - 7,
        class: "mermaid-edge-label",
        "text-anchor": "middle",
      });
      t.textContent = msg.text.slice(0, 28);
      children.push(t);
    });

    return svgEl(
      "svg",
      {
        class: "mermaid-svg",
        viewBox: `0 0 ${Math.round(width)} ${Math.round(height)}`,
        width: Math.round(width),
        height: Math.round(height),
        role: "img",
        "aria-label": "Mermaid 时序图",
      },
      children
    );
  }

  function buildMermaidBlock(codeText) {
    const svg = parseMermaidFlowchart(codeText) || parseMermaidSequence(codeText);
    if (!svg) return UI.buildPlainCodeBlock("mermaid", codeText);

    const copyBtn = el("button", { type: "button", className: "btn btn-ghost btn-xs code-copy-btn", text: "Copy" });
    copyBtn.addEventListener("click", () => {
      UI.copyCardText(codeText, copyBtn, "Copy", "已复制 Mermaid 源码");
    });

    const canvas = el("div", { className: "mermaid-canvas" }, [svg]);
    const pre = el("pre", { className: "code-block-pre is-hidden" });
    pre.textContent = codeText;

    let showingSource = false;
    const toggleBtn = el("button", {
      type: "button",
      className: "btn btn-ghost btn-xs mermaid-toggle-btn",
      text: "查看源码",
    });
    toggleBtn.addEventListener("click", () => {
      showingSource = !showingSource;
      canvas.classList.toggle("is-hidden", showingSource);
      pre.classList.toggle("is-hidden", !showingSource);
      toggleBtn.textContent = showingSource ? "查看图表" : "查看源码";
    });

    return el("div", { className: "code-block-wrap mermaid-block-wrap" }, [
      el("div", { className: "code-block-head" }, [
        el("span", { text: "mermaid · 离线渲染" }),
        el("div", { className: "code-head-actions" }, [toggleBtn, copyBtn]),
      ]),
      canvas,
      pre,
    ]);
  }

  Object.assign(UI, {
    svgEl,
    parseMermaidFlowchart,
    parseMermaidSequence,
    buildMermaidBlock,
  });
})();
