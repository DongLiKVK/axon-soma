(() => {
  'use strict';

  function parseCommand(text) {
    if (text === '请让 Axon 验证协议并交给 Lydi 验收' || text === '/工程 验证协议' || text === '/工程 检查协议') return {action: 'contract-check'};
    if (text === '请让 Axon 验证代码并交给 Lydi 验收' || text === '/工程 验证代码' || text === '/工程 检查代码') return {action: 'cargo-check'};
    const m = /^\/工程\s+(?:检查代码|验证代码)\s+([A-Za-z0-9_-]{1,64})$/.exec(text);
    return m ? {action: 'cargo-check', spec: m[1]} : null;
  }

  function start() {
    const UI = window.SomaUI;
    const stream = document.getElementById('event-stream');
    if (!UI?.state || !stream) return setTimeout(start, 50);

    const timeline = document.createElement('section');
    timeline.id = 'engineering-timeline';
    timeline.className = 'studio-only';
    timeline.hidden = true;
    stream.parentNode.insertBefore(timeline, stream.nextSibling);

    const validId = value => typeof value === 'string' && value.trim().length > 0;
    const requests = new Map();
    const submissions = new Map();
    let active, generation = 0, signature = '', cursor = 0, backgroundBusy = false;

    function render(rows) {
      const groups = new Map();
      for (const row of rows) {
        if (!groups.has(row.id)) groups.set(row.id, []);
        groups.get(row.id).push(row);
      }
      for (const group of groups.values()) group.sort((a, b) => a.seq - b.seq);
      const next = JSON.stringify([...groups]);
      if (signature === next) return;

      const expanded = new Map();
      for (const card of timeline.children) {
        expanded.set(card.dataset.taskId, Array.from(card.querySelectorAll('details'), d => d.open));
      }
      const cards = [];
      for (const [id, group] of groups) {
        const card = window.somaTaskCard(group);
        card.dataset.taskId = id;
        const previous = expanded.get(id);
        if (previous) card.querySelectorAll('details').forEach((detail, i) => {
          if (i < previous.length) detail.open = previous[i];
        });
        cards.push(card);
      }
      const scroll = [];
      for (let node = timeline; node; node = node.parentElement) {
        scroll.push([node, node.scrollTop, node.scrollLeft]);
      }
      timeline.replaceChildren(...cards);
      timeline.hidden = !cards.length;
      for (const [node, top, left] of scroll) {
        node.scrollTop = top;
        node.scrollLeft = left;
      }
      signature = next;
    }

    async function history(session, force = false) {
      if (!validId(session) || (!force && requests.has(session))) return;
      const token = {};
      const view = generation;
      requests.set(session, token);
      try {
        const result = await window.SomaAPI.engineering({session, action: 'history', id: ''});
        if (requests.get(session) !== token) return;
        const data = Array.isArray(result) ? result : result?.rows;
        if (result?.ok === false || !Array.isArray(data)) throw new Error('工程历史格式错误');
        const rows = data.filter(row => row?.session === session && validId(row.id) &&
          Number.isSafeInteger(row.seq) && row.seq >= 0);
        window.somaTaskNotify(session, rows);
        if (rows.length) {
          const state = UI.state;
          if (!(state.engineeringSessions instanceof Set)) {
            state.engineeringSessions = new Set(state.engineeringSessions || []);
          }
          if (!state.engineeringSessions.has(session)) {
            state.engineeringSessions.add(session);
            UI.renderSessions();
          }
        }
        if (view === generation && session === active && session === UI.state.activeSessionId) {
          render(rows);
        }
      } catch (error) {
        console.error('读取工程历史失败', error);
      } finally {
        if (requests.get(session) === token) requests.delete(session);
      }
    }

    function syncSession() {
      const session = UI.state.activeSessionId;
      if (session === active) return false;
      active = session;
      generation++;
      timeline.hidden = true;
      timeline.replaceChildren();
      signature = '';
      history(session, true);
      return true;
    }

    function watch() {
      syncSession();
      if (window.requestAnimationFrame) window.requestAnimationFrame(watch);
      else setTimeout(watch, 50);
    }
    watch();
    setInterval(async () => {
      if (!syncSession()) history(active);
      if (backgroundBusy) return;
      const sessions = [...new Set((UI.state.sessions || []).map(s => s?.session_id)
        .filter(id => validId(id) && id !== active))];
      if (!sessions.length) return;
      cursor %= sessions.length;
      backgroundBusy = true;
      try {
        await history(sessions[cursor++]);
      } finally {
        backgroundBusy = false;
      }
    }, 3000);

    const attached = () => [UI.state.stagedAttachments, UI.state.stagedTextAttachments]
      .some(items => items && (items.length || items.size));

    document.addEventListener('submit', async event => {
      if (event.target.id !== 'studio-composer-form') return;
      const input = document.getElementById('studio-input');
      if (input?.tagName !== 'TEXTAREA') return;
      const draft = input.value;
      const text = draft.trim();
      const parsed = parseCommand(text);
      if (!parsed) return;
      if (attached()) {
        event.preventDefault();
        event.stopImmediatePropagation();
        UI.showToast('请先移除附件，再提交工程检查');
        return;
      }
      event.preventDefault();
      event.stopImmediatePropagation();
      syncSession();
      const session = UI.state.activeSessionId;
      if (!validId(session)) {
        UI.showToast('请先选择会话');
        return;
      }
      const key = JSON.stringify([session, text]);
      if (submissions.has(key)) return;
      const view = generation;
      let edited = false;
      const markEdited = () => { edited = true; };
      input.addEventListener('input', markEdited);
      submissions.set(key, true);
      UI.state.engineeringSessions ??= new Set();
      UI.state.engineeringSessions.add(session);
      UI.renderSessions();
      try {
        const payload = {session, action: parsed.action, id: crypto.randomUUID(), command: text};
        if (parsed.spec) payload.spec = parsed.spec;
        const result = await window.SomaAPI.engineering(payload);
        if (result === false || result?.ok === false || result?.error) throw new Error('工程请求未成功');
        if (!edited && view === generation && session === UI.state.activeSessionId &&
            input === document.getElementById('studio-input') && input.value === draft && !attached()) {
          input.value = '';
          input.dispatchEvent(new Event('input', {bubbles: true}));
        }
        history(session, true);
      } catch (error) {
        UI.showToast('提交工程检查失败，请重试');
      } finally {
        input.removeEventListener('input', markEdited);
        submissions.delete(key);
      }
    }, true);
  }

  start();
})();
