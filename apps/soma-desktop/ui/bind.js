(function bind() {
  'use strict';

  if (!window.SomaUI?.state) {
    window.setTimeout(bind, 50);
    return;
  }

  const chat = window.makeEngineeringChat({
    send: (session, { action, id }) => window.SomaAPI.engineering({ session, action, id }),
    events: session => window.SomaAPI.engineering({ session, action: 'history', id: '' })
  });
  const byId = id => document.getElementById(id);
  const active = () => window.SomaUI.state.activeSessionId;
  const pending = new Map();
  const timeline = document.createElement('pre');
  timeline.id = 'engineering-timeline';
  timeline.hidden = true;
  const preview = document.createElement('pre');
  for (const element of [timeline, preview]) {
    element.style.maxHeight = '110px';
    element.style.overflowY = 'auto';
  }
  let restoring = false;
  let restoreQueue = Promise.resolve();
  const message = error => error?.message || String(error || '工程请求失败');
  let view;

  function render(v) {
    if (view !== v || active() !== v.session) return;
    const form = byId('studio-composer-form');
    if (form && form.previousSibling !== timeline) form.parentNode.insertBefore(timeline, form);
    if (!timeline.parentNode) document.body.appendChild(timeline);
    const output = restoring ? preview : timeline;
    if (restoring) {
      timeline.hidden = true;
      timeline.parentNode.insertBefore(preview, timeline);
    } else if (preview.parentNode) {
      preview.parentNode.removeChild(preview);
    }
    output.textContent = [v.history, v.loadError, v.error].filter(Boolean).join('\n');
    output.hidden = !output.textContent.trim();
  }

  function restore(v, force = false) {
    if (!v.session || (v.loading && !force)) return;
    v.loading = true;
    const revision = ++v.revision;
    const current = () => view === v && active() === v.session && revision === v.revision;
    // Serialize writers to the shared DOM target and show only committed text.
    restoreQueue = restoreQueue.then(async () => {
      try {
        if (!current()) return;
        restoring = true;
        render(v);
        timeline.textContent = '';
        await chat.restore(v.session);
        if (!current()) return;
        // Read rendered div boundaries synchronously before the next paint.
        timeline.hidden = false;
        v.history = timeline.innerText;
        v.loadError = '';
      } catch (error) {
        if (current()) v.loadError = message(error);
      } finally {
        if (revision === v.revision) v.loading = false;
        timeline.hidden = true;
        timeline.textContent = '';
        restoring = false;
        render(sync());
      }
    });
  }

  function sync(refresh = false) {
    const session = active();
    if (!view || session !== view.session) {
      view = { session, revision: 0 };
      render(view);
      refresh = true;
    }
    if (refresh) restore(view);
    return view;
  }

  document.addEventListener('submit', async event => {
    if (event.target?.id !== 'studio-composer-form') return;
    const input = byId('studio-input');
    const draft = input?.value;
    const text = draft?.trim();
    if (text !== '/工程 验证协议' && text !== '/工程 检查协议' && text.trim() !== '请让 Axon 验证协议并交给 Lydi 验收') return;
    event.preventDefault();
    event.stopImmediatePropagation();

    const v = sync();
    const { session } = v;
    const { stagedAttachments, stagedTextAttachments } = window.SomaUI.state;
    const attached = [stagedAttachments, stagedTextAttachments].some(items => items?.length || items?.size);
    if (!session || attached) {
      v.error = session ? '工程命令不支持附件' : '请先选择会话';
      render(v);
      return;
    }
    if (pending.has(session)) return;
    try {
      const id = window.crypto.randomUUID();
      {
        const ui = window.SomaUI ??= {};
        const state = ui.state ??= {};
        if (!(state.engineeringSessions instanceof Set)) state.engineeringSessions = new Set();
        state.engineeringSessions.add(session);
      }
      pending.set(session, id);
      v.error = '';
      render(v);
      await chat.submit(session, text, id);
      if (view !== v || active() !== session) return;
      if (byId('studio-input') === input && input.value === draft) {
        input.value = '';
        input.dispatchEvent(new Event('input', { bubbles: true }));
      }
      restore(v, true);
    } catch (error) {
      v.error = message(error);
      render(v);
    } finally {
      pending.delete(session);
    }
  }, true);

  sync();
  window.setInterval(sync, 200);
  window.setInterval(() => sync(true), 3000);
})();
