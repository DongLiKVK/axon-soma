(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { el, showToast } = UI;

  function safeLinkHref(raw) {
    const s = String(raw || "").trim();
    if (!s) return null;
    if (/^https?:\/\/\S+$/i.test(s)) return s;
    if (s.startsWith("#") || (s.startsWith("/") && !s.startsWith("//"))) return s;
    return null;
  }

  const KNOWN_ROOT_FILES = new Set([
    "cargo.toml",
    "cargo.lock",
    "readme.md",
    "agents.md",
    "gemini.md",
    "package.json",
    "package-lock.json",
    "pnpm-lock.yaml",
    "tsconfig.json",
    "makefile",
    "dockerfile",
    "license",
  ]);

  function extractWorkspaceFileRef(codeText) {
    let raw = String(codeText || "").trim();
    if (!raw || raw.length > 220) return null;
    if (/\s/.test(raw) || raw.includes("://") || raw.includes("..") || raw.startsWith("-") || raw.startsWith("/")) {
      return null;
    }
    raw = raw.replace(/^@+/, "").replace(/^\.\//, "").replace(/\\/g, "/");
    let line = 0;
    const hashMatch = /#L(\d+)(?:-L?\d+)?(?:C\d+)?$/i.exec(raw);
    if (hashMatch) {
      line = Number(hashMatch[1]) || 0;
      raw = raw.slice(0, hashMatch.index);
    } else {
      const colonMatch = /:(\d+)(?::\d+|-\d+)?$/.exec(raw);
      if (colonMatch) {
        line = Number(colonMatch[1]) || 0;
        raw = raw.slice(0, colonMatch.index);
      }
    }
    if (!raw || raw.startsWith("/") || raw.endsWith("/") || raw.includes("..")) return null;
    if (/^[a-zA-Z]:/.test(raw)) return null;
    if (!/^[a-zA-Z0-9_.\-/]+$/.test(raw)) return null;
    const hasSlash = raw.includes("/");
    const base = hasSlash ? raw.split("/").pop() : raw;
    if (!base) return null;
    const isKnownRoot = KNOWN_ROOT_FILES.has(base.toLowerCase());
    const hasExt = /\.[a-zA-Z0-9]{1,8}$/.test(base);
    if (!hasSlash && !isKnownRoot) return null;
    if (hasSlash && !hasExt && !isKnownRoot) return null;
    return { path: raw, line };
  }

  function makeChatLink(label, href) {
    const isHttp = /^https?:/i.test(String(href || ""));
    const isLoopback =
      isHttp &&
      typeof UI.isLoopbackPreviewUrl === "function" &&
      UI.isLoopbackPreviewUrl(href);
    const a = el("a", {
      className: "rich-link",
      text: label,
      href,
      target: isHttp ? "_blank" : null,
      rel: isHttp ? "noopener noreferrer" : null,
      title: isLoopback ? "点击在右侧浏览器预览（Ctrl+点击外部打开）" : null,
    });
    if (isHttp) {
      a.addEventListener("click", (e) => {
        if (
          typeof UI.isLoopbackPreviewUrl === "function" &&
          UI.isLoopbackPreviewUrl(href) &&
          typeof UI.openUrlInCompanion === "function" &&
          !e.ctrlKey &&
          !e.metaKey &&
          !e.shiftKey &&
          e.button === 0
        ) {
          e.preventDefault();
          UI.openUrlInCompanion(href);
        }
      });
    }
    return a;
  }

  function buildFileLinkButton(label, ref, extraClass) {
    const cls = extraClass ? `${extraClass} md-file-link` : "md-file-link";
    const attrs = {
      type: "button",
      className: cls,
      text: label,
      "data-file-path": ref.path,
      "data-line": ref.line > 0 ? String(ref.line) : "",
      title: ref.line > 0 ? `打开 ${ref.path} 第 ${ref.line} 行` : `打开 ${ref.path}`,
    };
    const btn = el("button", attrs);
    btn.addEventListener("click", () => {
      if (typeof UI.openFileInCompanion === "function") {
        UI.openFileInCompanion(ref.path, { line: ref.line });
      } else {
        const copyTarget = ref.line > 0 ? `${ref.path}:${ref.line}` : ref.path;
        copyCardText(copyTarget, null, "", `已复制路径: ${copyTarget}`);
      }
    });
    return btn;
  }

  function appendPlainTextWithFileLinks(target, text) {
    const seg = String(text || "");
    if (!seg) return;
    const fileRefRe =
      /(?:\.\/)?[a-zA-Z0-9_.-]+(?:\/[a-zA-Z0-9_.-]+)*\.[a-zA-Z0-9]{1,8}(?::\d+(?:[:-]\d+)?|#L\d+(?:-L?\d+)?(?:C\d+)?)/gi;
    let last = 0;
    let fm;
    while ((fm = fileRefRe.exec(seg)) !== null) {
      const candidate = fm[0];
      const before = fm.index > 0 ? seg[fm.index - 1] : "";
      const beforeTwo = fm.index >= 2 ? seg.slice(fm.index - 2, fm.index) : "";
      const beforeThree = fm.index >= 3 ? seg.slice(fm.index - 3, fm.index) : "";
      if (
        beforeThree === "://" ||
        beforeTwo === "//" ||
        (before && /[a-zA-Z0-9_./:@-]/.test(before))
      ) {
        continue;
      }
      const ref = extractWorkspaceFileRef(candidate);
      if (!ref) continue;
      if (fm.index > last) {
        target.appendChild(document.createTextNode(seg.slice(last, fm.index)));
      }
      target.appendChild(buildFileLinkButton(candidate, ref, ""));
      last = fileRefRe.lastIndex;
    }
    if (last < seg.length) {
      target.appendChild(document.createTextNode(seg.slice(last)));
    }
  }

  function appendInlineRich(target, text) {
    const raw = String(text || "");
    const pattern =
      /(`[^`]+`|\[[^\]]+\]\([^)\s]+\)|\*\*(?!\s+\*\*)(?:[^*]|\*(?!\*))+?\*\*|~~[^~]+~~|\*[^*\s][^*]*\*|\$[^$\s](?:[^$]*[^$\s])?\$|https?:\/\/[^\s<>()]+[^\s<>().,;:!?'"])/g;
    let lastIdx = 0;
    let m;
    while ((m = pattern.exec(raw)) !== null) {
      const token = m[0];
      if (token.startsWith("$") && token.endsWith("$")) {
        const nextChar = raw[pattern.lastIndex] || "";
        const prevChar = m.index > 0 ? raw[m.index - 1] : "";
        if (/\d/.test(nextChar) || /\d/.test(prevChar)) {
          continue;
        }
      }
      if (m.index > lastIdx) {
        appendPlainTextWithFileLinks(target, raw.slice(lastIdx, m.index));
      }
      if (token.startsWith("`")) {
        const inner = token.slice(1, -1);
        const ref = extractWorkspaceFileRef(inner);
        if (ref) {
          target.appendChild(buildFileLinkButton(inner, ref, "rich-inline-code rich-file-link"));
        } else {
          target.appendChild(el("code", { className: "rich-inline-code", text: inner }));
        }
      } else if (token.startsWith("[")) {
        const lm = /^\[([^\]]+)\]\(([^)\s]+)\)$/.exec(token);
        const href = lm ? safeLinkHref(lm[2]) : null;
        if (lm && href) {
          target.appendChild(makeChatLink(lm[1], href));
        } else {
          target.appendChild(document.createTextNode(token));
        }
      } else if (token.startsWith("**")) {
        const strong = el("strong");
        appendInlineRich(strong, token.slice(2, -2));
        target.appendChild(strong);
      } else if (token.startsWith("~~")) {
        const del = el("del", { className: "rich-del" });
        appendInlineRich(del, token.slice(2, -2));
        target.appendChild(del);
      } else if (token.startsWith("*")) {
        const em = el("em");
        appendInlineRich(em, token.slice(1, -1));
        target.appendChild(em);
      } else if (token.startsWith("$") && token.endsWith("$")) {
        target.appendChild(UI.buildMathNode(token.slice(1, -1), false));
      } else if (token.startsWith("http://") || token.startsWith("https://")) {
        target.appendChild(makeChatLink(token, token));
      } else {
        target.appendChild(document.createTextNode(token));
      }
      lastIdx = pattern.lastIndex;
    }
    if (lastIdx < raw.length) {
      appendPlainTextWithFileLinks(target, raw.slice(lastIdx));
    }
  }

  function flashCopyButton(btn, originalLabel) {
    if (!btn) return;
    btn.textContent = "✓ 已复制";
    btn.classList.add("is-copied");
    clearTimeout(btn._copyResetTimer);
    btn._copyResetTimer = setTimeout(() => {
      btn.textContent = originalLabel;
      btn.classList.remove("is-copied");
    }, 1600);
  }

  async function copyCardText(text, btn, originalLabel, toastMsg) {
    const ok =
      typeof UI.copyTextWithFallback === "function"
        ? await UI.copyTextWithFallback(text)
        : navigator.clipboard && typeof navigator.clipboard.writeText === "function"
          ? await navigator.clipboard.writeText(text).then(() => true).catch(() => false)
          : false;
    if (ok) {
      if (btn) flashCopyButton(btn, originalLabel);
      if (toastMsg && typeof showToast === "function") showToast(toastMsg);
    } else if (typeof showToast === "function") {
      showToast("复制失败", true);
    }
  }

  function buildPlainCodeBlock(lang, codeText) {
    const copyBtn = el("button", { type: "button", className: "btn btn-ghost btn-xs code-copy-btn", text: "Copy" });
    copyBtn.addEventListener("click", () => {
      copyCardText(codeText, copyBtn, "Copy", "已复制代码块");
    });
    const isDiff =
      lang.toLowerCase() === "diff" ||
      codeText.split("\n").some((l) => l.startsWith("@@ ") || l.startsWith("+++ ") || l.startsWith("--- "));
    const pre = el("pre", { className: "code-block-pre" });
    if (isDiff) {
      for (const line of codeText.split("\n")) {
        const cls = line.startsWith("+")
          ? "diff-line diff-add"
          : line.startsWith("-")
            ? "diff-line diff-del"
            : line.startsWith("@@")
              ? "diff-line diff-hunk"
              : "diff-line";
        pre.appendChild(el("span", { className: cls, text: line }));
      }
    } else {
      UI.appendHighlightedCode(pre, lang, codeText);
    }
    return el("div", { className: "code-block-wrap" }, [
      el("div", { className: "code-block-head" }, [
        el("span", { text: lang || (isDiff ? "diff" : "code") }),
        copyBtn,
      ]),
      pre,
    ]);
  }

  function buildCodeBlock(lang, codeText) {
    if (String(lang || "").trim().toLowerCase() === "mermaid") {
      return UI.buildMermaidBlock(codeText);
    }
    return buildPlainCodeBlock(lang || "", codeText);
  }

  function splitTableCells(line) {
    let trimmed = line.trim();
    if (trimmed.startsWith("|")) trimmed = trimmed.slice(1);
    if (trimmed.endsWith("|")) trimmed = trimmed.slice(0, -1);
    const cells = [];
    let cur = "";
    for (let i = 0; i < trimmed.length; i += 1) {
      if (trimmed[i] === "\\" && trimmed[i + 1] === "|") {
        cur += "|";
        i += 1;
      } else if (trimmed[i] === "|") {
        cells.push(cur.trim());
        cur = "";
      } else {
        cur += trimmed[i];
      }
    }
    cells.push(cur.trim());
    return cells;
  }

  function parseTableAlignment(sepLine) {
    const cells = splitTableCells(sepLine);
    if (!cells.length) return null;
    const aligns = [];
    for (const c of cells) {
      if (!/^:?-{3,}:?$/.test(c)) return null;
      if (c.startsWith(":") && c.endsWith(":")) aligns.push("center");
      else if (c.endsWith(":")) aligns.push("right");
      else aligns.push("left");
    }
    return aligns;
  }

  function renderPlainBlocks(container, text) {
    const lines = String(text || "").split("\n");
    const listStack = []; // [{ tag, el, indent, lastLi }]
    const flushLists = (targetIndent) => {
      while (listStack.length > 0 && (targetIndent === undefined || listStack[listStack.length - 1].indent > targetIndent)) {
        const top = listStack.pop();
        if (listStack.length === 0) container.appendChild(top.el);
      }
    };

    let quoteLines = [];
    const flushQuote = () => {
      if (!quoteLines.length) return;
      const q = el("blockquote", { className: "rich-quote" });
      quoteLines.forEach((ql, idx) => {
        if (idx > 0) q.appendChild(document.createElement("br"));
        appendInlineRich(q, ql);
      });
      container.appendChild(q);
      quoteLines = [];
    };

    let i = 0;
    while (i < lines.length) {
      const rawLine = lines[i].trimEnd();
      const trimmed = rawLine.trim();

      if (!trimmed) {
        flushQuote();
        flushLists(undefined);
        i += 1;
        continue;
      }

      // Multi-line display math: $$ ... $$
      if (trimmed.startsWith("$$")) {
        flushQuote();
        flushLists(undefined);
        const sameLineClose = trimmed.indexOf("$$", 2);
        if (sameLineClose !== -1) {
          container.appendChild(UI.buildMathNode(trimmed.slice(2, sameLineClose), true));
          const trailing = trimmed.slice(sameLineClose + 2).trim();
          if (trailing) {
            lines[i] = trailing;
          } else {
            i += 1;
          }
          continue;
        }
        const buf = [trimmed.slice(2)];
        i += 1;
        while (i < lines.length) {
          const cur = lines[i].trimEnd();
          const closeIdx = cur.indexOf("$$");
          if (closeIdx !== -1) {
            buf.push(cur.slice(0, closeIdx));
            const trailing = cur.slice(closeIdx + 2).trim();
            if (trailing) {
              lines[i] = trailing;
            } else {
              i += 1;
            }
            break;
          }
          buf.push(cur);
          i += 1;
        }
        container.appendChild(UI.buildMathNode(buf.join("\n"), true));
        continue;
      }

      // GFM Table: header row + separator row
      if (rawLine.includes("|") && i + 1 < lines.length && lines[i + 1].includes("|")) {
        const aligns = parseTableAlignment(lines[i + 1]);
        if (aligns) {
          flushQuote();
          flushLists(undefined);
          const headerCells = splitTableCells(rawLine);
          const theadRow = el("tr");
          aligns.forEach((align, idx) => {
            const th = el("th");
            if (align !== "left") th.style.textAlign = align;
            appendInlineRich(th, headerCells[idx] || "");
            theadRow.appendChild(th);
          });
          const tbody = el("tbody");
          i += 2;
          while (i < lines.length && lines[i].trim() && lines[i].includes("|")) {
            const rowCells = splitTableCells(lines[i]);
            const tr = el("tr");
            aligns.forEach((align, idx) => {
              const td = el("td");
              if (align !== "left") td.style.textAlign = align;
              appendInlineRich(td, rowCells[idx] || "");
              tr.appendChild(td);
            });
            tbody.appendChild(tr);
            i += 1;
          }
          const table = el("table", { className: "rich-table" }, [el("thead", {}, [theadRow]), tbody]);
          const colCount = Math.max(aligns.length, headerCells.length);
          const wrapper = el(
            "div",
            {
              className: colCount >= 4 ? "table-wrapper md-table-wide" : "table-wrapper",
              tabindex: "0",
              role: "region",
              "aria-label": "Markdown 数据表",
            },
            [table]
          );
          container.appendChild(wrapper);
          continue;
        }
      }

      // Blockquote
      if (trimmed.startsWith(">")) {
        flushLists(undefined);
        quoteLines.push(trimmed.replace(/^>\s?/, ""));
        i += 1;
        continue;
      }
      flushQuote();

      // Horizontal rule
      if (/^\s*(?:---|\*\*\*|___)\s*$/.test(rawLine)) {
        flushLists(undefined);
        container.appendChild(el("hr", { className: "rich-hr" }));
        i += 1;
        continue;
      }

      // Nested UL / OL & task list items
      const expanded = rawLine.replace(/\t/g, "  ");
      const listMatch = /^(\s*)([-*]|\d+\.)\s+(.*)$/.exec(expanded);
      if (listMatch) {
        const indent = listMatch[1].length;
        const marker = listMatch[2];
        const tag = marker === "-" || marker === "*" ? "ul" : "ol";
        const bodyText = listMatch[3];

        while (listStack.length > 0 && listStack[listStack.length - 1].indent > indent) {
          const popped = listStack.pop();
          if (listStack.length === 0) container.appendChild(popped.el);
        }
        let top = listStack[listStack.length - 1];
        if (!top || indent > top.indent) {
          const newList = el(tag, { className: tag === "ol" ? "rich-list rich-ol" : "rich-list" });
          if (top && top.lastLi) top.lastLi.appendChild(newList);
          top = { tag, el: newList, indent, lastLi: null };
          listStack.push(top);
        } else if (top.tag !== tag) {
          const popped = listStack.pop();
          if (listStack.length === 0) container.appendChild(popped.el);
          const parent = listStack[listStack.length - 1];
          const newList = el(tag, { className: tag === "ol" ? "rich-list rich-ol" : "rich-list" });
          if (parent && parent.lastLi) parent.lastLi.appendChild(newList);
          top = { tag, el: newList, indent, lastLi: null };
          listStack.push(top);
        }

        const taskMatch = /^\[([ xX])\]\s+(.*)$/.exec(bodyText);
        const li = el("li");
        if (taskMatch) {
          li.className = "rich-task-item";
          const cb = el("input", {
            type: "checkbox",
            className: "rich-task-check",
            checked: taskMatch[1].toLowerCase() === "x",
            disabled: true,
            "aria-label": taskMatch[1].toLowerCase() === "x" ? "已完成" : "未完成",
          });
          li.appendChild(cb);
          const span = el("span");
          appendInlineRich(span, taskMatch[2]);
          li.appendChild(span);
        } else {
          appendInlineRich(li, bodyText);
        }
        top.el.appendChild(li);
        top.lastLi = li;
        i += 1;
        continue;
      }

      flushLists(undefined);

      const hMatch = /^(#{1,6})\s+(.*)$/.exec(trimmed);
      if (hMatch) {
        const level = Math.min(4, hMatch[1].length);
        const heading = el("div", { className: `rich-heading rich-h${level}` });
        appendInlineRich(heading, hMatch[2]);
        container.appendChild(heading);
        i += 1;
        continue;
      }

      const p = el("p", { className: "rich-p" });
      appendInlineRich(p, trimmed);
      container.appendChild(p);
      i += 1;
    }

    flushQuote();
    flushLists(undefined);
  }

  const incrementalRenderCache = new WeakMap();

  function splitMarkdownBlocks(fullText) {
    const raw = String(fullText || "").replace(/\r\n/g, "\n");
    if (!raw.trim()) return [];
    const lines = raw.split("\n");
    const blocks = [];
    let i = 0;

    while (i < lines.length) {
      const rawLine = lines[i].trimEnd();
      const trimmed = rawLine.trim();

      if (!trimmed) {
        i += 1;
        continue;
      }

      // Fenced code block (``` or ~~~)
      const fenceOpen = /^(`{3,}|~{3,})([^\n]*)$/.exec(trimmed);
      if (fenceOpen) {
        const fenceChars = fenceOpen[1];
        const fenceChar = fenceChars[0];
        const fenceLen = fenceChars.length;
        const lang = fenceOpen[2].trim().split(/\s+/)[0] || "";
        const startIdx = i;
        const codeLines = [];
        i += 1;
        while (i < lines.length) {
          const curTrimmed = lines[i].trim();
          const closeMatch = new RegExp(`^${fenceChar}{${fenceLen},}$`).test(curTrimmed);
          if (closeMatch) {
            i += 1;
            break;
          }
          codeLines.push(lines[i]);
          i += 1;
        }
        blocks.push({
          type: "code",
          lang,
          code: codeLines.join("\n"),
          raw: lines.slice(startIdx, i).join("\n"),
        });
        continue;
      }

      // Display math block: $$ ... $$
      if (trimmed.startsWith("$$")) {
        const startIdx = i;
        const sameLineClose = trimmed.indexOf("$$", 2);
        if (sameLineClose !== -1) {
          const expr = trimmed.slice(2, sameLineClose).trim();
          const trailing = trimmed.slice(sameLineClose + 2).trim();
          blocks.push({
            type: "math",
            expr,
            raw: trailing ? trimmed.slice(0, sameLineClose + 2) : lines[i],
          });
          if (trailing) {
            lines[i] = trailing;
          } else {
            i += 1;
          }
          continue;
        }
        const buf = [trimmed.slice(2)];
        i += 1;
        let closedTrailing = "";
        let rawCloseLine = "";
        let rawSliceEnd = i;
        while (i < lines.length) {
          const cur = lines[i].trimEnd();
          const closeIdx = cur.indexOf("$$");
          if (closeIdx !== -1) {
            buf.push(cur.slice(0, closeIdx));
            closedTrailing = cur.slice(closeIdx + 2).trim();
            if (closedTrailing) {
              rawCloseLine = cur.slice(0, closeIdx + 2);
              rawSliceEnd = i;
            } else {
              i += 1;
              rawSliceEnd = i;
            }
            break;
          }
          buf.push(cur);
          i += 1;
          rawSliceEnd = i;
        }
        const rawText = closedTrailing
          ? [...lines.slice(startIdx, rawSliceEnd), rawCloseLine].join("\n")
          : lines.slice(startIdx, rawSliceEnd).join("\n");
        blocks.push({
          type: "math",
          expr: buf.join("\n").trim(),
          raw: rawText,
        });
        if (closedTrailing) {
          lines[i] = closedTrailing;
        }
        continue;
      }

      // GFM Table
      if (rawLine.includes("|") && i + 1 < lines.length && lines[i + 1].includes("|")) {
        const aligns = parseTableAlignment(lines[i + 1]);
        if (aligns) {
          const startIdx = i;
          i += 2;
          while (i < lines.length) {
            const t = lines[i].trim();
            if (!t || !lines[i].includes("|") || /^(`{3,}|~{3,})/.test(t) || t.startsWith("$$")) {
              break;
            }
            i += 1;
          }
          blocks.push({
            type: "table",
            raw: lines.slice(startIdx, i).join("\n"),
          });
          continue;
        }
      }

      // Heading
      if (/^#{1,6}\s+/.test(trimmed)) {
        blocks.push({
          type: "heading",
          raw: rawLine,
        });
        i += 1;
        continue;
      }

      // Horizontal rule
      if (/^\s*(?:---|\*\*\*|___)\s*$/.test(rawLine)) {
        blocks.push({
          type: "hr",
          raw: rawLine,
        });
        i += 1;
        continue;
      }

      // Blockquote
      if (trimmed.startsWith(">")) {
        const startIdx = i;
        i += 1;
        while (i < lines.length && lines[i].trim().startsWith(">")) {
          i += 1;
        }
        blocks.push({
          type: "quote",
          raw: lines.slice(startIdx, i).join("\n"),
        });
        continue;
      }

      // List (UL / OL / nested / task list)
      const expanded = rawLine.replace(/\t/g, "  ");
      const firstListMatch = /^(\s*)([-*]|\d+\.)\s+/.exec(expanded);
      if (firstListMatch) {
        const startIdx = i;
        const rootIndent = firstListMatch[1].length;
        const rootTag = firstListMatch[2] === "-" || firstListMatch[2] === "*" ? "ul" : "ol";
        i += 1;
        while (i < lines.length) {
          const curRaw = lines[i].trimEnd();
          if (!curRaw.trim()) break;
          const curExp = curRaw.replace(/\t/g, "  ");
          const lm = /^(\s*)([-*]|\d+\.)\s+/.exec(curExp);
          if (!lm) break;
          const curIndent = lm[1].length;
          const curTag = lm[2] === "-" || lm[2] === "*" ? "ul" : "ol";
          if (curIndent <= rootIndent && curTag !== rootTag) break;
          i += 1;
        }
        blocks.push({
          type: "list",
          raw: lines.slice(startIdx, i).join("\n"),
        });
        continue;
      }

      // Paragraph (consecutive plain lines until blank line or another block opener)
      const startIdx = i;
      i += 1;
      while (i < lines.length) {
        const nextRaw = lines[i].trimEnd();
        const nextTrim = nextRaw.trim();
        if (!nextTrim) break;
        if (
          /^(`{3,}|~{3,})/.test(nextTrim) ||
          nextTrim.startsWith("$$") ||
          /^#{1,6}\s+/.test(nextTrim) ||
          /^\s*(?:---|\*\*\*|___)\s*$/.test(nextRaw) ||
          nextTrim.startsWith(">") ||
          /^(\s*)([-*]|\d+\.)\s+/.test(nextRaw.replace(/\t/g, "  "))
        ) {
          break;
        }
        if (nextRaw.includes("|") && i + 1 < lines.length && lines[i + 1].includes("|") && parseTableAlignment(lines[i + 1])) {
          break;
        }
        i += 1;
      }
      blocks.push({
        type: "paragraph",
        raw: lines.slice(startIdx, i).join("\n"),
      });
    }

    return blocks;
  }

  function renderMarkdownBlock(block) {
    if (block.type === "code") {
      return buildCodeBlock(block.lang || "", block.code || "");
    }
    if (block.type === "math") {
      return UI.buildMathNode(block.expr || "", true);
    }
    if (block.type === "paragraph") {
      const p = el("p", { className: "rich-p" });
      const pLines = String(block.raw || "").split("\n");
      pLines.forEach((line, idx) => {
        if (idx > 0) p.appendChild(document.createElement("br"));
        appendInlineRich(p, line.trim());
      });
      return p;
    }
    const scratch = document.createElement("div");
    renderPlainBlocks(scratch, block.raw);
    if (scratch.childNodes.length === 1) {
      return scratch.firstChild;
    }
    const wrapper = el("div", { className: "md-block" });
    while (scratch.firstChild) {
      wrapper.appendChild(scratch.firstChild);
    }
    return wrapper;
  }

  function renderRichTextIncremental(container, fullText) {
    if (!container) return;
    const raw = String(fullText || "");
    const parsedBlocks = splitMarkdownBlocks(raw);
    if (!parsedBlocks.length) {
      container.replaceChildren();
      incrementalRenderCache.set(container, { blocks: [] });
      return;
    }

    const cached = incrementalRenderCache.get(container) || { blocks: [] };
    const freezeLimit = Math.max(0, parsedBlocks.length - 2);
    const nextBlocks = [];

    for (let i = 0; i < parsedBlocks.length; i += 1) {
      const blk = parsedBlocks[i];
      const key = `${blk.type}\0${blk.raw}`;
      const prev = i < cached.blocks.length ? cached.blocks[i] : null;
      const existingChild = container.childNodes[i] || null;

      if (
        i < freezeLimit &&
        prev &&
        prev.key === key &&
        prev.node &&
        prev.node.parentNode === container &&
        existingChild === prev.node
      ) {
        nextBlocks.push(prev);
        continue;
      }

      const node = renderMarkdownBlock(blk);
      if (existingChild) {
        container.replaceChild(node, existingChild);
      } else {
        container.appendChild(node);
      }
      nextBlocks.push({ key, node });
    }

    while (container.childNodes.length > nextBlocks.length) {
      container.removeChild(container.lastChild);
    }

    incrementalRenderCache.set(container, { blocks: nextBlocks });
  }

  function renderRichText(container, text) {
    incrementalRenderCache.delete(container);
    container.replaceChildren();
    const raw = String(text || "");
    const fence = /```([a-zA-Z0-9_-]*)\n([\s\S]*?)```/g;
    let last = 0;
    let m;
    while ((m = fence.exec(raw)) !== null) {
      if (m.index > last) renderPlainBlocks(container, raw.slice(last, m.index));
      container.appendChild(buildCodeBlock(m[1] || "", m[2].replace(/\n$/, "")));
      last = fence.lastIndex;
    }
    if (last < raw.length) renderPlainBlocks(container, raw.slice(last));
  }

  Object.assign(UI, {
    safeLinkHref,
    extractWorkspaceFileRef,
    appendInlineRich,
    flashCopyButton,
    copyCardText,
    buildPlainCodeBlock,
    buildCodeBlock,
    renderPlainBlocks,
    splitMarkdownBlocks,
    renderRichTextIncremental,
    renderRichText,
  });
})();
