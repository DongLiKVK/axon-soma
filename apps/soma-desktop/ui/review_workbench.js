(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { API, state, el, $, showToast, setupDialogLightDismiss } = UI;

  let confirmKind = null;
  let confirmFiles = [];
  let reviewReqSeq = 0;
  let deliveryOpSeq = 0;
  const expandedDiffFiles = new Map();

  function adaptCoreParsedFiles(coreFiles, changedFiles, rawDiff) {
    const statusByPath = new Map();
    if (typeof rawDiff === "string" && rawDiff) {
      for (const pf of parseUnifiedDiff(rawDiff, [])) {
        if (pf && pf.path && pf.status) {
          statusByPath.set(pf.path, pf.status);
        }
      }
    }
    const byPath = new Map();
    const out = [];
    for (const f of coreFiles) {
      if (!f || !f.path) continue;
      const hunks = Array.isArray(f.hunks)
        ? f.hunks.map((h) => ({
            header: h.header || "",
            lines: Array.isArray(h.lines)
              ? h.lines
                  .filter((ln) => ln && ln.kind !== "meta")
                  .map((ln) => ({
                    type: ln.kind === "add" ? "add" : ln.kind === "del" ? "del" : "ctx",
                    oldNum: ln.old_line ?? null,
                    newNum: ln.new_line ?? null,
                    text: ln.text ?? "",
                    raw:
                      ln.kind === "add"
                        ? `+${ln.text ?? ""}`
                        : ln.kind === "del"
                        ? `-${ln.text ?? ""}`
                        : ` ${ln.text ?? ""}`,
                  }))
              : [],
          }))
        : [];
      const adapted = {
        path: String(f.path),
        status: f.status || statusByPath.get(String(f.path)) || "M",
        additions: Number(f.additions) || 0,
        deletions: Number(f.deletions) || 0,
        hunks,
      };
      byPath.set(adapted.path, adapted);
      out.push(adapted);
    }
    if (Array.isArray(changedFiles)) {
      for (const rel of changedFiles) {
        const clean = String(rel || "").trim();
        if (!clean || byPath.has(clean)) continue;
        const stub = {
          path: clean,
          status: statusByPath.get(clean) || "M",
          additions: 0,
          deletions: 0,
          hunks: [],
        };
        byPath.set(clean, stub);
        out.push(stub);
      }
    }
    return out;
  }

  function normAnnId(ann) {
    return (ann && (ann.id || ann.annotation_id)) || "";
  }

  function parseUnifiedDiff(diffText, changedFiles) {
    const files = [];
    const byPath = new Map();
    const rawLines = String(diffText || "").split(/\r?\n/);
    if (rawLines.length && rawLines[rawLines.length - 1] === "") {
      rawLines.pop();
    }

    let current = null;
    let currentHunk = null;
    let inHunk = false;
    let sawDiffGit = false;
    let pendingOldPath = "";
    let pendingAdded = false;
    let oldLine = 0;
    let newLine = 0;
    let oldRem = 0;
    let newRem = 0;

    const ensureFile = (path, status, stripPrefix = true) => {
      const raw = String(path || "");
      const cleanPath = (stripPrefix ? raw.replace(/^[ab]\//, "") : raw).trim();
      if (!cleanPath || cleanPath === "/dev/null") return null;
      if (byPath.has(cleanPath)) return byPath.get(cleanPath);
      const f = {
        path: cleanPath,
        status: status || "M",
        additions: 0,
        deletions: 0,
        hunks: [],
      };
      byPath.set(cleanPath, f);
      files.push(f);
      return f;
    };

    for (const line of rawLines) {
      if (line.startsWith("\\ No newline")) {
        continue;
      }
      if (!inHunk) {
        if (line.startsWith("diff --git ")) {
          const m = /^diff --git a\/(.+?) b\/(.+)$/.exec(line);
          const path = m ? m[2] : line.slice(11).trim();
          current = ensureFile(path, "M", !m);
          currentHunk = null;
          sawDiffGit = true;
          pendingOldPath = "";
          pendingAdded = false;
          continue;
        }
        if (line.startsWith("new file mode ")) {
          if (current) current.status = "A";
          else pendingAdded = true;
          continue;
        }
        if (line.startsWith("deleted file mode ")) {
          if (current) current.status = "D";
          continue;
        }
        if (line.startsWith("--- ")) {
          const p = line.slice(4).trim();
          if (!sawDiffGit) {
            current = null;
            currentHunk = null;
            pendingOldPath = "";
            pendingAdded = false;
          }
          if (p === "/dev/null") {
            if (current) current.status = "A";
            else pendingAdded = true;
          } else {
            pendingOldPath = p;
          }
          sawDiffGit = false;
          continue;
        }
        if (line.startsWith("+++ ")) {
          const p = line.slice(4).trim();
          if (p === "/dev/null") {
            if (current) current.status = "D";
            else if (pendingOldPath) current = ensureFile(pendingOldPath, "D", true);
          } else if (!current) {
            current = ensureFile(p, pendingAdded ? "A" : "M", true);
          }
          pendingOldPath = "";
          pendingAdded = false;
          sawDiffGit = false;
          continue;
        }
        if (line.startsWith("@@ ")) {
          if (!current) current = ensureFile("diff", "M", false);
          const hm = /@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@(.*)/.exec(line);
          oldLine = hm ? Number(hm[1]) : 1;
          newLine = hm ? Number(hm[3]) : 1;
          oldRem = hm ? (hm[2] !== undefined ? Number(hm[2]) : 1) : Infinity;
          newRem = hm ? (hm[4] !== undefined ? Number(hm[4]) : 1) : Infinity;
          currentHunk = { header: line, lines: [] };
          current.hunks.push(currentHunk);
          inHunk = oldRem > 0 || newRem > 0;
          sawDiffGit = false;
          continue;
        }
        if (!currentHunk) {
          if (!current && (line.startsWith("+") || line.startsWith("-"))) {
            current = ensureFile("patch", "M", false);
            currentHunk = { header: "@@ patch @@", lines: [] };
            current.hunks.push(currentHunk);
            oldLine = 1;
            newLine = 1;
            oldRem = Infinity;
            newRem = Infinity;
            inHunk = true;
          } else {
            continue;
          }
        } else {
          continue;
        }
      }
      if (line.startsWith("+")) {
        currentHunk.lines.push({
          type: "add",
          oldNum: null,
          newNum: newLine,
          text: line.slice(1),
          raw: line,
        });
        newLine += 1;
        if (newRem > 0) newRem -= 1;
        current.additions += 1;
      } else if (line.startsWith("-")) {
        currentHunk.lines.push({
          type: "del",
          oldNum: oldLine,
          newNum: null,
          text: line.slice(1),
          raw: line,
        });
        oldLine += 1;
        if (oldRem > 0) oldRem -= 1;
        current.deletions += 1;
      } else {
        const text = line.startsWith(" ") ? line.slice(1) : line;
        currentHunk.lines.push({
          type: "ctx",
          oldNum: oldLine,
          newNum: newLine,
          text,
          raw: line,
        });
        oldLine += 1;
        newLine += 1;
        if (oldRem > 0) oldRem -= 1;
        if (newRem > 0) newRem -= 1;
      }
      if (oldRem === 0 && newRem === 0) {
        inHunk = false;
      }
    }

    if (Array.isArray(changedFiles)) {
      for (const rel of changedFiles) {
        ensureFile(rel, "M", false);
      }
    }
    return files;
  }

  function pairHunkLinesForSplit(lines) {
    const rows = [];
    let i = 0;
    while (i < lines.length) {
      const line = lines[i];
      if (line.type === "ctx") {
        rows.push({ left: line, right: line });
        i += 1;
        continue;
      }
      const dels = [];
      const adds = [];
      while (i < lines.length && lines[i].type === "del") {
        dels.push(lines[i]);
        i += 1;
      }
      while (i < lines.length && lines[i].type === "add") {
        adds.push(lines[i]);
        i += 1;
      }
      const maxLen = Math.max(dels.length, adds.length);
      for (let k = 0; k < maxLen; k += 1) {
        rows.push({
          left: dels[k] || null,
          right: adds[k] || null,
        });
      }
    }
    return rows;
  }

  function buildInlineAnnotationCards(anns) {
    const wrap = el("div", { className: "rw-inline-ann-list" });
    for (const ann of anns) {
      const id = normAnnId(ann);
      const range =
        ann.end_line && ann.end_line !== ann.start_line
          ? `L${ann.start_line}-L${ann.end_line}`
          : `L${ann.start_line}`;
      const delBtn = el("button", {
        type: "button",
        className: "btn btn-ghost btn-xs",
        text: "删除",
      });
      delBtn.addEventListener("click", async () => {
        if (!state.activeSessionId || !id) return;
        delBtn.disabled = true;
        try {
          await API.deleteAnnotation(state.activeSessionId, id);
          await UI.refreshAnnotations();
          showToast("已删除评审批注");
        } catch (err) {
          showToast(`删除失败: ${err.message}`, true);
          delBtn.disabled = false;
        }
      });
      wrap.appendChild(
        el("div", { className: "rw-inline-ann" }, [
          el("div", { className: "rw-inline-ann-head" }, [
            el("span", { className: "mono badge badge-amber", text: `${range}${ann.side ? ` · ${ann.side}` : ""}` }),
            delBtn,
          ]),
          el("div", { className: "rw-inline-ann-body", text: ann.comment }),
        ])
      );
    }
    return wrap;
  }

  function buildInlineComposer(editorState, onSave, onCancel) {
    const textarea = el("textarea", {
      className: "rw-inline-textarea",
      rows: 2,
      placeholder: `为 ${editorState.filePath}:${editorState.line} 添加评审批注…`,
    });
    if (typeof editorState.draftText === "string") {
      textarea.value = editorState.draftText;
    }
    textarea.addEventListener("input", () => {
      editorState.draftText = textarea.value;
    });
    const saveBtn = el("button", { type: "submit", className: "btn btn-primary btn-xs", text: "保存批注" });
    const cancelBtn = el("button", { type: "button", className: "btn btn-ghost btn-xs", text: "取消" });
    cancelBtn.addEventListener("click", () => {
      if (onCancel) onCancel(editorState);
    });
    const form = el("form", { className: "rw-inline-editor" }, [
      el("div", { className: "rw-inline-editor-meta mono", text: `${editorState.filePath} · L${editorState.line} (${editorState.side})` }),
      textarea,
      el("div", { className: "rw-inline-editor-actions" }, [cancelBtn, saveBtn]),
    ]);
    form.addEventListener("submit", async (e) => {
      e.preventDefault();
      const comment = textarea.value.trim();
      if (!comment) {
        textarea.focus();
        return;
      }
      saveBtn.disabled = true;
      try {
        await onSave(
          {
            file_path: editorState.filePath,
            start_line: editorState.line,
            end_line: editorState.line,
            side: editorState.side,
            comment,
            timestamp_ms: Date.now(),
          },
          editorState
        );
      } finally {
        saveBtn.disabled = false;
      }
    });
    queueMicrotask(() => textarea.focus());
    return form;
  }

  function buildSplitDiffView(unifiedDiff, opts) {
    const options = opts || {};
    const mode = options.mode === "unified" ? "unified" : "split";
    const maxLines = Number(options.maxLines || 600);
    const filePath = options.filePath || "";
    const annotations = Array.isArray(options.annotations) ? options.annotations : [];
    const onLineClick = typeof options.onLineClick === "function" ? options.onLineClick : null;
    const inlineEditor = options.inlineEditor || null;

    const container = el("div", { className: `diff-view diff-mode-${mode}` });
    const files = options.parsedFile
      ? [options.parsedFile]
      : parseUnifiedDiff(unifiedDiff || "", []);

    if (!files.length || files.every((f) => !f.hunks.length)) {
      container.appendChild(el("div", { className: "empty-hint diff-empty-msg", text: "暂无文本 Diff 内容。" }));
      return container;
    }

    const annByLine = new Map();
    for (const ann of annotations) {
      if (filePath && ann.file_path !== filePath) continue;
      const lineKey = Number(ann.start_line || 0);
      if (!annByLine.has(lineKey)) annByLine.set(lineKey, []);
      annByLine.get(lineKey).push(ann);
    }

    const scrollWrap = el("div", { className: "diff-scroll-wrap" });
    let renderedLines = 0;
    let totalLines = 0;
    let truncated = false;

    const makeLineNumCell = (num, side, isChanged) => {
      if (num === null || num === undefined) {
        return el("span", { className: "diff-num is-blank", text: "" });
      }
      if (onLineClick && isChanged) {
        const btn = el("button", {
          type: "button",
          className: "diff-num diff-num-btn mono",
          "data-line": String(num),
          "data-side": side,
          title: `点击为 L${num} 添加批注`,
          text: String(num),
        });
        btn.addEventListener("click", () => onLineClick({ filePath, line: num, side }));
        return btn;
      }
      return el("span", {
        className: "diff-num mono",
        "data-line": String(num),
        "data-side": side,
        tabindex: "-1",
        text: String(num),
      });
    };

    const appendLineExtras = (targetLine, targetSide) => {
      if (targetLine === null || targetLine === undefined) return;
      const matched = annByLine.get(targetLine);
      if (matched && matched.length) {
        const annsForSide = matched.filter((a) => !a.side || a.side === targetSide);
        if (annsForSide.length) {
          scrollWrap.appendChild(buildInlineAnnotationCards(annsForSide));
        }
      }
      if (
        inlineEditor &&
        inlineEditor.filePath === filePath &&
        inlineEditor.line === targetLine &&
        inlineEditor.side === targetSide
      ) {
        scrollWrap.appendChild(
          buildInlineComposer(inlineEditor, options.onSaveAnnotation, options.onCancelAnnotation)
        );
      }
    };

    for (const f of files) {
      if (!options.parsedFile && files.length > 1) {
        scrollWrap.appendChild(
          el("div", { className: "diff-file-banner mono" }, [
            el("span", { text: f.path }),
            el("span", { className: "diff-stat-pair" }, [
              el("span", { className: "diff-stat-add", text: `+${f.additions}` }),
              el("span", { className: "diff-stat-del", text: `-${f.deletions}` }),
            ]),
          ])
        );
      }
      for (const hunk of f.hunks) {
        scrollWrap.appendChild(el("div", { className: "diff-hunk-row mono", text: hunk.header }));
        if (mode === "split") {
          const splitRows = pairHunkLinesForSplit(hunk.lines);
          totalLines += splitRows.length;
          for (const row of splitRows) {
            if (renderedLines >= maxLines) {
              truncated = true;
              continue;
            }
            renderedLines += 1;
            const left = row.left;
            const right = row.right;
            const leftCls = left
              ? left.type === "del"
                ? "diff-cell diff-del"
                : "diff-cell diff-ctx"
              : "diff-cell diff-empty";
            const rightCls = right
              ? right.type === "add"
                ? "diff-cell diff-add"
                : "diff-cell diff-ctx"
              : "diff-cell diff-empty";
            const leftCode = left ? `${left.type === "del" ? "- " : "  "}${left.text}` : "";
            const rightCode = right ? `${right.type === "add" ? "+ " : "  "}${right.text}` : "";
            scrollWrap.appendChild(
              el("div", { className: "diff-split-grid" }, [
                makeLineNumCell(left && left.oldNum, "left", Boolean(left && left.type === "del")),
                el("code", { className: leftCls, text: leftCode }),
                makeLineNumCell(right && right.newNum, "right", Boolean(right && right.type === "add")),
                el("code", { className: rightCls, text: rightCode }),
              ])
            );
            if (left && left.oldNum !== null && left.type === "del") {
              appendLineExtras(left.oldNum, "left");
            }
            if (right && right.newNum !== null) {
              appendLineExtras(right.newNum, "right");
            }
          }
        } else {
          totalLines += hunk.lines.length;
          for (const line of hunk.lines) {
            if (renderedLines >= maxLines) {
              truncated = true;
              continue;
            }
            renderedLines += 1;
            const cls =
              line.type === "add"
                ? "diff-cell diff-add"
                : line.type === "del"
                  ? "diff-cell diff-del"
                  : "diff-cell diff-ctx";
            const prefix = line.type === "add" ? "+ " : line.type === "del" ? "- " : "  ";
            const activeSide = line.type === "del" ? "left" : "right";
            const activeLine = line.type === "del" ? line.oldNum : line.newNum;
            scrollWrap.appendChild(
              el("div", { className: "diff-unified-grid" }, [
                makeLineNumCell(line.oldNum, "left", line.type === "del"),
                makeLineNumCell(line.newNum, "right", line.type === "add"),
                el("code", { className: cls, text: `${prefix}${line.text}` }),
              ])
            );
            appendLineExtras(activeLine, activeSide);
          }
        }
      }
    }

    container.appendChild(scrollWrap);
    if (truncated) {
      const remaining = Math.max(0, totalLines - renderedLines);
      const expandBtn = el("button", {
        type: "button",
        className: "btn btn-ghost btn-xs diff-expand-btn",
        text: `展开剩余 ${remaining} 行`,
      });
      expandBtn.addEventListener("click", () => {
        const nextMax = totalLines + 50;
        if (typeof options.onExpand === "function") {
          options.onExpand(filePath, nextMax);
        }
        const expanded = buildSplitDiffView(unifiedDiff, {
          ...options,
          maxLines: nextMax,
        });
        container.replaceWith(expanded);
      });
      container.appendChild(expandBtn);
    }
    return container;
  }

  function statusBadgeClass(status) {
    if (status === "A") return "badge-emerald";
    if (status === "D") return "badge-rose";
    return "badge-amber";
  }

  function isNotGitError(err) {
    const msg = String((err && err.message) || err || "");
    return /not a git repository|不是\s*Git\s*仓库/i.test(msg);
  }

  function buildNonGitReviewData() {
    return {
      isGit: false,
      branch: "",
      headSha: "",
      clean: true,
      files: [],
      rawDiff: "",
    };
  }

  function applyNonGitUiState(commitBtn, prBtn, metaNode) {
    if (metaNode) metaNode.textContent = "非 Git 工作区";
    if (commitBtn) {
      commitBtn.disabled = true;
      commitBtn.title = "当前目录不是 Git 仓库，无法提交";
    }
    if (prBtn) {
      prBtn.disabled = true;
      prBtn.title = "当前目录不是 Git 仓库，无法生成 PR 草稿";
    }
  }

  function isReviewWorkspaceClean() {
    const data = state.reviewDiffData;
    if (!data) return false;
    const files = Array.isArray(data.files) ? data.files : [];
    return Boolean(data.clean) || files.length === 0;
  }

  function syncReviewCleanLayout() {
    const rwBody = document.querySelector("#review-workbench-dialog .rw-body");
    const cleanEmpty = $("rw-clean-empty-state");
    const diffPane = document.querySelector("#review-workbench-dialog .rw-diff-pane");
    const annStrip = document.querySelector("#review-workbench-dialog .rw-annotations-strip");
    const annList = $("rw-annotations-list");
    const stripTitle = annStrip ? annStrip.querySelector(".rw-pane-title") : null;
    const outBox = $("rw-delivery-output");

    const clean = isReviewWorkspaceClean();
    const isNonGit = Boolean(state.reviewDiffData && state.reviewDiffData.isGit === false);
    const annCount = Array.isArray(state.annotations) ? state.annotations.length : 0;
    const hasDeliveryOutput = Boolean(outBox && !outBox.classList.contains("is-hidden"));
    const hideStrip = clean && annCount === 0 && !hasDeliveryOutput;

    if (cleanEmpty) {
      const cleanTitle = cleanEmpty.querySelector(".rw-clean-title");
      const cleanDesc = cleanEmpty.querySelector(".rw-clean-desc");
      if (isNonGit) {
        if (cleanTitle) cleanTitle.textContent = "当前目录不是 Git 仓库";
        if (cleanDesc) cleanDesc.textContent = "无法查看代码差异、提交或生成 PR 草稿；对话、文件与终端等其余功能仍可正常使用。";
      } else {
        if (cleanTitle) cleanTitle.textContent = "工作区干净";
        if (cleanDesc) cleanDesc.textContent = "当前没有未提交变更。有文件改动后，可在这里查看差异并添加行级批注。";
      }
    }

    if (rwBody) rwBody.classList.toggle("is-clean", clean);
    if (cleanEmpty) cleanEmpty.classList.toggle("is-hidden", !clean);
    if (diffPane) diffPane.classList.toggle("is-hidden", hideStrip);
    if (annStrip) annStrip.classList.toggle("is-hidden", hideStrip);
    if (stripTitle) stripTitle.classList.toggle("is-hidden", clean && annCount === 0);
    if (annList) annList.classList.toggle("is-hidden", clean && annCount === 0);
  }

  function syncReviewAnnotationsUi(items) {
    const list = Array.isArray(items) ? items : state.annotations || [];
    state.annotations = list;
    const count = list.length;

    const topCount = $("topbar-review-count");
    if (topCount) {
      topCount.textContent = String(count);
      topCount.classList.toggle("is-hidden", count === 0);
    }
    const navBadge = $("nav-review-badge");
    if (navBadge) {
      navBadge.textContent = String(count);
      navBadge.classList.toggle("is-hidden", count === 0);
    }
    const feedBtn = $("btn-rw-feed-annotations");
    if (feedBtn) {
      feedBtn.textContent = `将 ${count} 条评审意见回喂 Agent 修复`;
      feedBtn.disabled = count === 0;
      feedBtn.classList.toggle("is-hidden", count === 0);
    }
    const clearBtn = $("btn-rw-clear-annotations");
    if (clearBtn) {
      clearBtn.disabled = count === 0;
      clearBtn.classList.toggle("is-hidden", count === 0);
    }

    renderReviewAnnotationsSummary(list);
    syncReviewCleanLayout();

    const dlg = $("review-workbench-dialog");
    if (dlg && dlg.open) {
      renderReviewFileTree();
      renderReviewDiffViewport();
    }
  }

  function renderReviewAnnotationsSummary(items) {
    const box = $("rw-annotations-list");
    if (!box) return;
    box.replaceChildren();
    if (!items.length) {
      box.appendChild(
        el("div", { className: "empty-hint", text: "点击右侧任意变更行号即可添加行级评审批注。" })
      );
      return;
    }
    for (const ann of items) {
      const id = normAnnId(ann);
      const range =
        ann.end_line && ann.end_line !== ann.start_line
          ? `${ann.start_line}-${ann.end_line}`
          : String(ann.start_line);
      const jumpBtn = el("button", {
        type: "button",
        className: "rw-ann-jump mono",
        text: `${ann.file_path}:${range}`,
      });
      jumpBtn.addEventListener("click", () => {
        state.reviewSelectedFile = ann.file_path;
        const targetLine = Number(ann.start_line || 0);
        const targetSide = ann.side || "";
        renderReviewFileTree();
        renderReviewDiffViewport();
        if (targetLine > 0) {
          const findTarget = () => {
            const viewport = $("rw-diff-viewer");
            if (!viewport) return null;
            const selector = targetSide
              ? `.diff-num[data-line="${targetLine}"][data-side="${targetSide}"]`
              : `.diff-num[data-line="${targetLine}"]`;
            return (
              viewport.querySelector(selector) ||
              viewport.querySelector(`.diff-num[data-line="${targetLine}"]`)
            );
          };
          let target = findTarget();
          const viewport = $("rw-diff-viewer");
          if (!target && viewport && viewport.querySelector(".diff-expand-btn")) {
            expandedDiffFiles.set(ann.file_path, Number.MAX_SAFE_INTEGER);
            renderReviewDiffViewport();
            target = findTarget();
          }
          if (target) {
            if (typeof target.scrollIntoView === "function") {
              target.scrollIntoView({ block: "center" });
            }
            if (typeof target.focus === "function") {
              target.focus({ preventScroll: true });
            }
          }
        }
      });
      const delBtn = el("button", {
        type: "button",
        className: "btn btn-ghost btn-xs",
        text: "删除",
      });
      delBtn.addEventListener("click", async () => {
        if (!state.activeSessionId || !id) return;
        try {
          await API.deleteAnnotation(state.activeSessionId, id);
          await UI.refreshAnnotations();
        } catch (err) {
          showToast(err.message, true);
        }
      });
      box.appendChild(
        el("div", { className: "rw-ann-chip" }, [
          jumpBtn,
          el("span", { className: "rw-ann-chip-text truncate", text: ann.comment }),
          delBtn,
        ])
      );
    }
  }

  function renderReviewFileTree() {
    const tree = $("rw-file-tree");
    if (!tree) return;
    tree.replaceChildren();
    const data = state.reviewDiffData;
    const files = data && Array.isArray(data.files) ? data.files : [];
    if (!files.length) {
      tree.appendChild(
        el("div", {
          className: "empty-hint",
          text: data && data.isGit === false ? "当前目录不是 Git 仓库。" : "工作区暂无未提交变更。",
        })
      );
      return;
    }

    const annCounts = new Map();
    for (const ann of state.annotations || []) {
      annCounts.set(ann.file_path, (annCounts.get(ann.file_path) || 0) + 1);
    }

    for (const f of files) {
      const active = f.path === state.reviewSelectedFile;
      const annCount = annCounts.get(f.path) || 0;
      const btn = el(
        "button",
        {
          type: "button",
          className: `rw-file-item${active ? " is-active" : ""}`,
        },
        [
          el("span", { className: `badge ${statusBadgeClass(f.status)} rw-file-status`, text: f.status }),
          el("span", { className: "rw-file-path mono truncate", text: f.path, title: f.path }),
          el("span", { className: "rw-file-stats mono" }, [
            el("span", { className: "diff-stat-add", text: `+${f.additions}` }),
            el("span", { className: "diff-stat-del", text: `-${f.deletions}` }),
            annCount > 0 ? el("span", { className: "badge badge-amber", text: `${annCount}` }) : null,
          ]),
        ]
      );
      btn.addEventListener("click", () => {
        state.reviewSelectedFile = f.path;
        state.reviewInlineEditor = null;
        renderReviewFileTree();
        renderReviewDiffViewport();
      });
      tree.appendChild(btn);
    }
  }

  function renderReviewDiffViewport() {
    const viewport = $("rw-diff-viewer");
    if (!viewport) return;
    viewport.replaceChildren();
    const data = state.reviewDiffData;
    const files = data && Array.isArray(data.files) ? data.files : [];
    if (!files.length) {
      viewport.appendChild(
        el("div", {
          className: "empty-hint",
          text: data && data.isGit === false ? "当前目录不是 Git 仓库，无法查看差异。" : "工作区干净，暂无差异可评审。",
        })
      );
      return;
    }
    let selected = files.find((f) => f.path === state.reviewSelectedFile);
    if (!selected) {
      selected = files[0];
      state.reviewSelectedFile = selected.path;
    }

    const header = el("div", { className: "rw-diff-file-head" }, [
      el("span", { className: `badge ${statusBadgeClass(selected.status)}`, text: selected.status }),
      el("span", { className: "mono truncate", text: selected.path }),
      el("span", { className: "diff-stat-pair mono" }, [
        el("span", { className: "diff-stat-add", text: `+${selected.additions}` }),
        el("span", { className: "diff-stat-del", text: `-${selected.deletions}` }),
      ]),
    ]);
    viewport.appendChild(header);

    const view = buildSplitDiffView("", {
      mode: state.reviewDiffMode,
      parsedFile: selected,
      filePath: selected.path,
      annotations: state.annotations || [],
      maxLines: expandedDiffFiles.get(selected.path) || 600,
      inlineEditor: state.reviewInlineEditor,
      onExpand: (fp, nextMax) => {
        if (fp) expandedDiffFiles.set(fp, nextMax);
      },
      onLineClick: ({ filePath, line, side }) => {
        state.reviewInlineEditor = { filePath, line, side, draftText: "" };
        renderReviewDiffViewport();
      },
      onSaveAnnotation: async (payload, editorRef) => {
        if (!state.activeSessionId) return;
        try {
          await API.addAnnotation(state.activeSessionId, payload);
          if (state.reviewInlineEditor === editorRef) {
            state.reviewInlineEditor = null;
          }
          await UI.refreshAnnotations();
          showToast(`已暂存批注：${payload.file_path}:${payload.start_line}`);
        } catch (err) {
          showToast(`批注保存失败: ${err.message}`, true);
        }
      },
      onCancelAnnotation: (editorRef) => {
        if (!editorRef || state.reviewInlineEditor === editorRef) {
          state.reviewInlineEditor = null;
          renderReviewDiffViewport();
        }
      },
    });
    viewport.appendChild(view);
  }

  function syncDiffModeButtons() {
    document.querySelectorAll("[data-diff-mode]").forEach((btn) => {
      btn.classList.toggle("is-active", btn.dataset.diffMode === state.reviewDiffMode);
      btn.setAttribute("aria-pressed", String(btn.dataset.diffMode === state.reviewDiffMode));
    });
  }

  async function refreshReviewWorkbench() {
    const reqSeq = ++reviewReqSeq;
    const metaNode = $("rw-meta-summary");
    const commitBtn = $("btn-rw-open-commit");
    const prBtn = $("btn-rw-open-pr-draft");
    if (metaNode) metaNode.textContent = "正在读取工作区 Diff…";
    try {
      const res = await API.getWorkspaceDiff();
      if (reqSeq !== reviewReqSeq) return;
      const isGit = !(res && res.is_git === false);
      if (!isGit) {
        state.reviewDiffData = buildNonGitReviewData();
        state.reviewSelectedFile = null;
        state.reviewInlineEditor = null;
        if (typeof UI.updateChatTaskSummaryBar === "function") {
          UI.updateChatTaskSummaryBar();
        }
        applyNonGitUiState(commitBtn, prBtn, metaNode);
        syncDiffModeButtons();
        syncReviewCleanLayout();
        renderReviewFileTree();
        renderReviewDiffViewport();
        return;
      }
      const rawDiff = (res && (res.diff_text || res.unified_diff || res.diff)) || "";
      const changedFiles = (res && Array.isArray(res.changed_files) && res.changed_files) || [];
      const coreFiles =
        res && Array.isArray(res.parsed_files) && res.parsed_files.length > 0
          ? res.parsed_files
          : null;
      const files = coreFiles
        ? adaptCoreParsedFiles(coreFiles, changedFiles, rawDiff)
        : parseUnifiedDiff(rawDiff, changedFiles);
      const totalAdd =
        res && res.summary && Number.isFinite(res.summary.additions)
          ? res.summary.additions
          : files.reduce((acc, f) => acc + f.additions, 0);
      const totalDel =
        res && res.summary && Number.isFinite(res.summary.deletions)
          ? res.summary.deletions
          : files.reduce((acc, f) => acc + f.deletions, 0);
      state.reviewDiffData = {
        isGit: true,
        branch: (res && res.branch) || "HEAD",
        headSha: (res && res.head_sha) || "",
        clean: Boolean(res && res.clean),
        files,
        rawDiff,
      };
      if (typeof UI.updateChatTaskSummaryBar === "function") {
        UI.updateChatTaskSummaryBar();
      }
      if (!state.reviewSelectedFile || !files.some((f) => f.path === state.reviewSelectedFile)) {
        state.reviewSelectedFile = files.length ? files[0].path : null;
      }
      const hasCommitChanges = !state.reviewDiffData.clean && files.length > 0;
      if (commitBtn) {
        commitBtn.disabled = !hasCommitChanges;
        commitBtn.title = hasCommitChanges ? "" : "当前工作区无未提交变更";
      }
      if (prBtn) {
        prBtn.disabled = false;
        prBtn.title = "";
      }
      if (metaNode) {
        metaNode.textContent = `${state.reviewDiffData.branch}${state.reviewDiffData.headSha ? ` @ ${state.reviewDiffData.headSha}` : ""} · ${files.length} 文件 · +${totalAdd} / -${totalDel}`;
      }
      syncDiffModeButtons();
      syncReviewCleanLayout();
      renderReviewFileTree();
      renderReviewDiffViewport();
    } catch (err) {
      if (reqSeq !== reviewReqSeq) return;
      if (isNotGitError(err)) {
        state.reviewDiffData = buildNonGitReviewData();
        state.reviewSelectedFile = null;
        state.reviewInlineEditor = null;
        if (typeof UI.updateChatTaskSummaryBar === "function") {
          UI.updateChatTaskSummaryBar();
        }
        applyNonGitUiState(commitBtn, prBtn, metaNode);
        syncDiffModeButtons();
        syncReviewCleanLayout();
        renderReviewFileTree();
        renderReviewDiffViewport();
        return;
      }
      state.reviewDiffData = null;
      state.reviewSelectedFile = null;
      state.reviewInlineEditor = null;
      if (typeof UI.updateChatTaskSummaryBar === "function") {
        UI.updateChatTaskSummaryBar();
      }
      if (commitBtn) {
        commitBtn.disabled = true;
        commitBtn.title = "工作区 Diff 读取失败";
      }
      if (prBtn) {
        prBtn.disabled = true;
        prBtn.title = "工作区 Diff 读取失败";
      }
      syncReviewCleanLayout();
      renderReviewFileTree();
      renderReviewDiffViewport();
      if (metaNode) metaNode.textContent = `读取失败: ${err.message}`;
      showToast(`读取工作区 Diff 失败: ${err.message}`, true);
    }
  }

  async function openReviewWorkbench() {
    const dlg = $("review-workbench-dialog");
    if (!dlg || typeof dlg.showModal !== "function") return;
    if (!dlg.open) dlg.showModal();
    await Promise.allSettled([refreshReviewWorkbench(), UI.refreshAnnotations()]);
  }

  function openDeliveryConfirmDialog(kind) {
    const dlg = $("review-confirm-dialog");
    if (!dlg || typeof dlg.showModal !== "function") return;
    if (!state.reviewDiffData) {
      showToast("工作区 Diff 尚未加载或读取失败，请刷新后重试", true);
      return;
    }
    if (state.reviewDiffData.isGit === false) {
      showToast("当前目录不是 Git 仓库，无法执行提交或生成 PR 草稿", true);
      return;
    }
    const normalizedKind = kind === "pr_draft" ? "pr_draft" : "commit";
    const files = Array.isArray(state.reviewDiffData.files)
      ? state.reviewDiffData.files.map((f) => f.path)
      : [];
    if (normalizedKind === "commit" && (state.reviewDiffData.clean || files.length === 0)) {
      showToast("当前工作区无未提交变更，无需提交", true);
      return;
    }
    deliveryOpSeq += 1;
    confirmKind = normalizedKind;
    confirmFiles = files;

    const title = $("rw-confirm-title");
    const desc = $("rw-confirm-desc");
    const commitFields = $("rw-confirm-commit-fields");
    const prFields = $("rw-confirm-pr-fields");
    const submitBtn = $("btn-rw-confirm-submit");
    const filesBox = $("rw-confirm-files");
    if (submitBtn) submitBtn.disabled = false;

    if (filesBox) {
      filesBox.textContent = files.length ? files.join("\n") : "（当前无未提交变更文件）";
    }
    if (confirmKind === "commit") {
      if (title) title.textContent = "确认本地提交（不执行 push）";
      if (desc) desc.textContent = "将以下变更提交到当前本地分支；本操作绝不会自动推送到远程仓库。";
      if (commitFields) commitFields.classList.remove("is-hidden");
      if (prFields) prFields.classList.add("is-hidden");
      if (submitBtn) submitBtn.textContent = "确认提交 Commit";
    } else {
      if (title) title.textContent = "确认生成 PR 草稿（不执行 push）";
      if (desc) desc.textContent = "根据当前分支差异生成本地 Pull Request 草稿 Markdown，不会推送或创建远端 PR。";
      if (commitFields) commitFields.classList.add("is-hidden");
      if (prFields) prFields.classList.remove("is-hidden");
      if (submitBtn) submitBtn.textContent = "确认生成 PR Draft";
    }
    if (!dlg.open) dlg.showModal();
  }

  function bindReviewWorkbenchEvents() {
    const rwDlg = $("review-workbench-dialog");
    const confirmDlg = $("review-confirm-dialog");
    setupDialogLightDismiss(rwDlg);
    setupDialogLightDismiss(confirmDlg);
    if (rwDlg) {
      rwDlg.addEventListener("close", () => {
        rwDlg.returnValue = "";
      });
    }
    if (confirmDlg) {
      confirmDlg.addEventListener("close", () => {
        confirmDlg.returnValue = "";
      });
    }

    const closeBtn = $("btn-close-review-workbench");
    if (closeBtn && rwDlg) closeBtn.addEventListener("click", () => rwDlg.close());

    const topbarBtn = $("btn-topbar-review");
    if (topbarBtn) topbarBtn.addEventListener("click", openReviewWorkbench);
    const navBtn = $("nav-review");
    if (navBtn) navBtn.addEventListener("click", openReviewWorkbench);
    const drawerBtn = $("btn-open-review-workbench");
    if (drawerBtn) drawerBtn.addEventListener("click", openReviewWorkbench);

    const refreshBtn = $("btn-rw-refresh");
    if (refreshBtn) refreshBtn.addEventListener("click", refreshReviewWorkbench);
    const emptyRefreshBtn = $("btn-rw-empty-refresh");
    if (emptyRefreshBtn) emptyRefreshBtn.addEventListener("click", refreshReviewWorkbench);

    document.querySelectorAll("[data-diff-mode]").forEach((btn) => {
      btn.addEventListener("click", () => {
        state.reviewDiffMode = btn.dataset.diffMode === "unified" ? "unified" : "split";
        syncDiffModeButtons();
        renderReviewDiffViewport();
      });
    });

    const feedBtn = $("btn-rw-feed-annotations");
    if (feedBtn) {
      feedBtn.addEventListener("click", async () => {
        if (!state.activeSessionId || !(state.annotations && state.annotations.length)) return;
        feedBtn.disabled = true;
        try {
          const dryRun = !(state.gateway && state.gateway.configured);
          const res = await API.feedAnnotations(state.activeSessionId, {
            dry_run: dryRun,
            stream: !dryRun,
            clear_after_feed: true,
            timestamp_ms: Date.now(),
          });
          await UI.refreshAnnotations();
          if (rwDlg && rwDlg.open) rwDlg.close();
          const isDryRun = res && typeof res.dry_run === "boolean" ? res.dry_run : dryRun;
          if (isDryRun) {
            showToast("未配置网关：已完成评审意见回喂预演（dry-run）");
          } else {
            showToast("已将评审意见回喂 Agent 修复");
          }
        } catch (err) {
          showToast(`回喂失败: ${err.message}`, true);
        } finally {
          feedBtn.disabled = !(state.annotations && state.annotations.length);
        }
      });
    }

    const clearBtn = $("btn-rw-clear-annotations");
    if (clearBtn) {
      clearBtn.addEventListener("click", async () => {
        if (!state.activeSessionId) return;
        try {
          await API.clearAnnotations(state.activeSessionId);
          await UI.refreshAnnotations();
          showToast("已清空暂存批注");
        } catch (err) {
          showToast(err.message, true);
        }
      });
    }

    const commitBtn = $("btn-rw-open-commit");
    if (commitBtn) commitBtn.addEventListener("click", () => openDeliveryConfirmDialog("commit"));
    const prBtn = $("btn-rw-open-pr-draft");
    if (prBtn) prBtn.addEventListener("click", () => openDeliveryConfirmDialog("pr_draft"));

    const confirmCancel = $("btn-rw-confirm-cancel");
    if (confirmCancel && confirmDlg) {
      confirmCancel.addEventListener("click", () => confirmDlg.close("cancel"));
    }

    const confirmForm = $("rw-confirm-form");
    if (confirmForm) {
      confirmForm.addEventListener("submit", async (e) => {
        e.preventDefault();
        const opId = ++deliveryOpSeq;
        const outBox = $("rw-delivery-output");
        const submitBtn = $("btn-rw-confirm-submit");
        if (submitBtn) submitBtn.disabled = true;
        try {
          if (confirmKind === "commit") {
            const msg = ($("rw-commit-message") && $("rw-commit-message").value.trim()) || "";
            if (!msg) {
              showToast("请输入提交说明", true);
              if ($("rw-commit-message")) $("rw-commit-message").focus();
              return;
            }
            const res = await API.commitWorkspace({
              message: msg,
              files: confirmFiles,
              confirmed: true,
            });
            if (outBox) {
              outBox.textContent = JSON.stringify(res, null, 2);
              outBox.classList.remove("is-hidden");
            }
            if (opId === deliveryOpSeq && $("rw-commit-message")) $("rw-commit-message").value = "";
            if (opId === deliveryOpSeq && confirmDlg && confirmDlg.open) confirmDlg.close("confirmed");
            syncReviewCleanLayout();
            showToast("已完成本地提交（未 push）");
            await refreshReviewWorkbench();
          } else {
            const baseBranch = ($("rw-pr-base") && $("rw-pr-base").value.trim()) || null;
            const title = ($("rw-pr-title") && $("rw-pr-title").value.trim()) || null;
            const res = await API.createPrDraft({
              base_branch: baseBranch,
              title,
              confirmed: true,
            });
            if (outBox) {
              outBox.textContent = (res && res.body_markdown) || JSON.stringify(res, null, 2);
              outBox.classList.remove("is-hidden");
            }
            if (opId === deliveryOpSeq && confirmDlg && confirmDlg.open) confirmDlg.close("confirmed");
            syncReviewCleanLayout();
            showToast("已生成 PR 草稿");
          }
        } catch (err) {
          showToast(`操作失败: ${err.message}`, true);
        } finally {
          if (opId === deliveryOpSeq && submitBtn) submitBtn.disabled = false;
        }
      });
    }
  }

  Object.assign(UI, {
    parseUnifiedDiff,
    buildSplitDiffView,
    openReviewWorkbench,
    refreshReviewWorkbench,
    syncReviewAnnotationsUi,
    bindReviewWorkbenchEvents,
  });
})();
