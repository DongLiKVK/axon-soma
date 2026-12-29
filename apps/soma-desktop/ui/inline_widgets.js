(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const API = UI.API || window.SomaAPI;

  let todoCollapsed = false;
  const questionCards = new Map();
  let lastTrackedSessionId = null;
  let todoRefreshSeq = 0;
  let questionRefreshSeq = 0;

  function clearQuestionCards() {
    questionCards.clear();
  }

  function syncQuestionCardsSession(sessionId) {
    const nextSid = sessionId || null;
    if (lastTrackedSessionId !== nextSid) {
      questionCards.clear();
      lastTrackedSessionId = nextSid;
    }
  }

  function pruneDetachedQuestionCards() {
    for (const [key, node] of questionCards.entries()) {
      if (!node || !node.isConnected) {
        questionCards.delete(key);
      }
    }
  }

  function getState() {
    return UI.state || {};
  }

  function makeNode(tag, className, text) {
    const node = document.createElement(tag);
    if (className) node.className = className;
    if (text !== undefined && text !== null) node.textContent = String(text);
    return node;
  }

  function toast(msg, isError) {
    if (typeof UI.showToast === "function") {
      UI.showToast(msg, Boolean(isError));
    }
  }

  function normalizeTodoStatus(raw) {
    const val = String(raw || "pending").toLowerCase();
    if (val === "in_progress" || val === "in-progress") return "in_progress";
    if (val === "completed" || val === "done") return "completed";
    return "pending";
  }

  function statusGlyph(status) {
    if (status === "completed") return "✓";
    if (status === "in_progress") return "◐";
    return "○";
  }

  function statusLabel(status) {
    if (status === "completed") return "已完成";
    if (status === "in_progress") return "进行中";
    return "待处理";
  }

  function ensureTodoDock() {
    let dock = document.getElementById("todo-panel-dock");
    if (dock) return dock;

    const anchor =
      document.getElementById("studio-composer") ||
      document.getElementById("composer-wrap") ||
      document.querySelector(".composer-wrap");
    if (!anchor || !anchor.parentNode) return null;

    dock = makeNode("section", "todo-panel-dock studio-only is-hidden");
    dock.id = "todo-panel-dock";
    dock.setAttribute("aria-label", "当前任务清单");
    anchor.parentNode.insertBefore(dock, anchor);
    return dock;
  }

  function renderTodoPanel(todos) {
    const list = Array.isArray(todos) ? todos : [];
    const dock = ensureTodoDock();
    if (!dock) return null;

    if (list.length === 0) {
      dock.replaceChildren();
      dock.classList.add("is-hidden");
      return dock;
    }

    let pendingCount = 0;
    let inProgressCount = 0;
    let completedCount = 0;
    const normalized = list.map((item, idx) => {
      const status = normalizeTodoStatus(item && item.status);
      if (status === "completed") completedCount += 1;
      else if (status === "in_progress") inProgressCount += 1;
      else pendingCount += 1;
      return {
        id: item && item.id ? String(item.id) : `todo-${idx + 1}`,
        content: item && item.content ? String(item.content) : "",
        status,
      };
    });

    dock.classList.remove("is-hidden");
    dock.classList.toggle("is-collapsed", todoCollapsed);

    const headerBtn = makeNode("button", "todo-panel-head");
    headerBtn.type = "button";
    headerBtn.setAttribute("aria-expanded", String(!todoCollapsed));

    const headLeft = makeNode("div", "todo-panel-head-left");
    headLeft.appendChild(makeNode("span", "todo-panel-title", "任务清单"));
    headLeft.appendChild(
      makeNode("span", "todo-panel-progress mono", `${completedCount}/${normalized.length}`)
    );

    const counts = makeNode("div", "todo-panel-counts");
    if (inProgressCount > 0) {
      counts.appendChild(
        makeNode("span", "todo-count-chip is-in-progress", `进行中 ${inProgressCount}`)
      );
    }
    if (pendingCount > 0) {
      counts.appendChild(
        makeNode("span", "todo-count-chip is-pending", `待处理 ${pendingCount}`)
      );
    }
    if (completedCount > 0) {
      counts.appendChild(
        makeNode("span", "todo-count-chip is-completed", `已完成 ${completedCount}`)
      );
    }

    const chevron = makeNode("span", "todo-panel-chevron", todoCollapsed ? "▸" : "▾");
    chevron.setAttribute("aria-hidden", "true");

    headerBtn.appendChild(headLeft);
    headerBtn.appendChild(counts);
    headerBtn.appendChild(chevron);

    const rowsWrap = makeNode("ul", "todo-panel-list");
    if (todoCollapsed) {
      rowsWrap.classList.add("is-hidden");
    }

    for (const item of normalized) {
      const li = makeNode("li", `todo-panel-row is-${item.status}`);
      li.dataset.todoId = item.id;
      li.dataset.status = item.status;

      const glyph = makeNode("span", `todo-row-glyph is-${item.status}`, statusGlyph(item.status));
      glyph.setAttribute("aria-hidden", "true");

      const text = makeNode("span", "todo-row-text", item.content);
      const badge = makeNode("span", `todo-row-status is-${item.status}`, statusLabel(item.status));

      li.appendChild(glyph);
      li.appendChild(text);
      li.appendChild(badge);
      rowsWrap.appendChild(li);
    }

    headerBtn.addEventListener("click", () => {
      todoCollapsed = !todoCollapsed;
      dock.classList.toggle("is-collapsed", todoCollapsed);
      rowsWrap.classList.toggle("is-hidden", todoCollapsed);
      headerBtn.setAttribute("aria-expanded", String(!todoCollapsed));
      chevron.textContent = todoCollapsed ? "▸" : "▾";
    });

    dock.replaceChildren(headerBtn, rowsWrap);
    return dock;
  }

  async function refreshTodoPanel(sessionId) {
    const st = getState();
    syncQuestionCardsSession(st.activeSessionId);
    const sid = sessionId || st.activeSessionId;
    const seq = ++todoRefreshSeq;
    if (!sid || !API || typeof API.listTodos !== "function") {
      renderTodoPanel([]);
      return [];
    }
    try {
      const todos = await API.listTodos(sid);
      const curSt = getState();
      if (seq !== todoRefreshSeq || curSt.activeSessionId !== sid) return [];
      const list = Array.isArray(todos) ? todos : [];
      renderTodoPanel(list);
      return list;
    } catch {
      return [];
    }
  }

  function renderUserQuestionCard(question) {
    if (!question || !question.question_id) return null;
    const stream = document.getElementById("event-stream");
    if (!stream) return null;

    const st = getState();
    syncQuestionCardsSession(st.activeSessionId);
    pruneDetachedQuestionCards();

    const qid = String(question.question_id);
    const existing =
      questionCards.get(qid) ||
      stream.querySelector(`.question-composer-card[data-question-id="${CSS.escape(qid)}"]`);
    if (existing && existing.isConnected) {
      return existing;
    }

    const sid = question.session_id || st.activeSessionId;
    const options = Array.isArray(question.options)
      ? question.options.map((opt) => String(opt || "").trim()).filter(Boolean)
      : [];
    const allowFreeform = question.allow_freeform !== false || options.length === 0;

    let selectedOption = "";
    let resolved = false;
    let submitting = false;

    const card = makeNode("article", "feed-card question-composer-card");
    card.dataset.questionId = qid;
    card.setAttribute("role", "region");
    card.setAttribute("aria-label", "澄清问题确认");

    const head = makeNode("div", "question-composer-head");
    const headLeft = makeNode("div", "question-composer-head-left");
    headLeft.appendChild(makeNode("span", "badge badge-amber", "需要你的确认"));
    const statusBadge = makeNode("span", "badge badge-subtle question-status-badge", "待回答");
    head.appendChild(headLeft);
    head.appendChild(statusBadge);
    card.appendChild(head);

    const title = makeNode("div", "question-composer-title", question.question || "请确认以下问题");
    card.appendChild(title);

    if (question.context && String(question.context).trim()) {
      card.appendChild(
        makeNode("div", "question-composer-context", String(question.context).trim())
      );
    }

    const optionButtons = [];
    if (options.length > 0) {
      const optList = makeNode("div", "question-options-list");
      optList.setAttribute("role", "group");
      optList.setAttribute("aria-label", "可选项");

      for (const optText of options) {
        const btn = makeNode("button", "question-option-btn", optText);
        btn.type = "button";
        btn.setAttribute("aria-pressed", "false");
        btn.addEventListener("click", () => {
          if (resolved || submitting) return;
          selectedOption = selectedOption === optText ? "" : optText;
          for (const ob of optionButtons) {
            const active = ob.dataset.optionValue === selectedOption;
            ob.classList.toggle("is-selected", active);
            ob.setAttribute("aria-pressed", String(active));
          }
          if (selectedOption && freeformInput) {
            freeformInput.value = "";
          }
          hintNode.textContent = "";
        });
        btn.dataset.optionValue = optText;
        optionButtons.push(btn);
        optList.appendChild(btn);
      }
      card.appendChild(optList);
    }

    let freeformInput = null;
    if (allowFreeform) {
      const inputWrap = makeNode("div", "question-freeform-wrap");
      freeformInput = makeNode("input", "question-freeform-input");
      freeformInput.type = "text";
      freeformInput.placeholder =
        options.length > 0 ? "或输入自定义回答…" : "请输入你的回答…";
      freeformInput.setAttribute("aria-label", "自定义回答");
      freeformInput.addEventListener("input", () => {
        if (resolved || submitting) return;
        if (freeformInput.value.trim()) {
          selectedOption = "";
          for (const ob of optionButtons) {
            ob.classList.remove("is-selected");
            ob.setAttribute("aria-pressed", "false");
          }
        }
        hintNode.textContent = "";
      });
      freeformInput.addEventListener("keydown", (ev) => {
        if (ev.isComposing || ev.keyCode === 229) return;
        if (ev.key === "Enter" && !ev.shiftKey) {
          ev.preventDefault();
          void handleSubmit();
        }
      });
      inputWrap.appendChild(freeformInput);
      card.appendChild(inputWrap);
    }

    const actions = makeNode("div", "question-composer-actions");
    const hintNode = makeNode("span", "question-composer-hint", "");
    const submitBtn = makeNode("button", "btn btn-primary btn-xs question-submit-btn", "提交回答");
    submitBtn.type = "button";
    actions.appendChild(hintNode);
    actions.appendChild(submitBtn);
    card.appendChild(actions);

    const resolvedSummary = makeNode("div", "question-resolved-summary is-hidden");
    card.appendChild(resolvedSummary);

    function setControlsDisabled(disabled) {
      for (const ob of optionButtons) ob.disabled = disabled;
      if (freeformInput) freeformInput.disabled = disabled;
      submitBtn.disabled = disabled;
    }

    function lockResolved(answerText) {
      resolved = true;
      submitting = false;
      questionCards.delete(qid);
      setControlsDisabled(true);
      card.classList.add("is-resolved");
      statusBadge.textContent = "已回答";
      statusBadge.className = "badge badge-emerald question-status-badge";
      submitBtn.textContent = "已提交";
      hintNode.textContent = "";
      resolvedSummary.textContent = `已选择 / 回复：${answerText}`;
      resolvedSummary.classList.remove("is-hidden");
    }

    async function handleSubmit() {
      if (resolved || submitting) return;
      const freeformText = freeformInput ? freeformInput.value.trim() : "";
      const answer = freeformText || selectedOption.trim();
      if (!answer) {
        hintNode.textContent = "请先选择一个选项或输入回答";
        return;
      }
      const targetSid = sid || getState().activeSessionId;
      if (!targetSid || !API || typeof API.answerQuestion !== "function") {
        hintNode.textContent = "当前会话未就绪";
        return;
      }

      submitting = true;
      setControlsDisabled(true);
      submitBtn.textContent = "提交中…";
      hintNode.textContent = "";

      try {
        await API.answerQuestion(targetSid, {
          question_id: qid,
          answer,
          continue_turn: true,
          timestamp_ms: Date.now(),
        });
        lockResolved(answer);
        toast("已提交回答，继续执行");
      } catch (err) {
        submitting = false;
        setControlsDisabled(false);
        submitBtn.textContent = "提交回答";
        const msg = err && err.message ? err.message : "提交失败";
        hintNode.textContent = msg;
        toast(`提交回答失败: ${msg}`, true);
      }
    }

    submitBtn.addEventListener("click", () => {
      void handleSubmit();
    });

    stream.appendChild(card);
    questionCards.set(qid, card);

    if (typeof UI.syncWelcomeVisibility === "function") {
      if (st) st.hasConversation = true;
      UI.syncWelcomeVisibility();
    }
    if (typeof UI.scrollStreamToBottom === "function") {
      UI.scrollStreamToBottom(false);
    }
    return card;
  }

  async function refreshPendingQuestion(sessionId) {
    const st = getState();
    syncQuestionCardsSession(st.activeSessionId);
    const sid = sessionId || st.activeSessionId;
    const seq = ++questionRefreshSeq;
    if (!sid || !API || typeof API.getPendingQuestion !== "function") {
      return null;
    }
    try {
      const question = await API.getPendingQuestion(sid);
      const curSt = getState();
      if (seq !== questionRefreshSeq || curSt.activeSessionId !== sid) return null;
      if (question && question.question_id) {
        renderUserQuestionCard(question);
        return question;
      }
      return null;
    } catch {
      return null;
    }
  }

  Object.assign(UI, {
    renderTodoPanel,
    refreshTodoPanel,
    renderUserQuestionCard,
    refreshPendingQuestion,
    clearQuestionCards,
  });
})();
