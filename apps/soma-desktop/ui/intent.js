window.makeEngineeringChat = function makeEngineeringChat({ send, events } = {}) {
  const pending = new Map();
  let activeSession = null;
  let revision = 0;

  function nonempty(value) {
    return typeof value === 'string' && value.trim().length > 0;
  }

  function timeline() {
    return typeof document === 'undefined' ? null : document.getElementById('engineering-timeline');
  }

  function selectSession(session) {
    if (session === activeSession) return;
    activeSession = session;
    revision++;
    const node = timeline();
    if (node) node.textContent = '';
  }

  async function submit(session, text, clientId) {
    if (!nonempty(session) || !nonempty(clientId) || typeof text !== 'string' ||
        typeof send !== 'function') return false;
    const command = text.trim();
    if (command !== '/工程 验证协议' && command !== '/工程 检查协议' && command.trim() !== '请让 Axon 验证协议并交给 Lydi 验收') return false;

    selectSession(session);
    let requests = pending.get(session);
    if (!requests) {
      requests = new Map();
      pending.set(session, requests);
    }
    if (requests.has(clientId)) return requests.get(clientId);

    // Register the promise before invoking send, even for synchronous callbacks.
    const request = Promise.resolve()
      .then(() => send(session, { action: 'contract-check', id: clientId }))
      .then(() => true)
      .finally(() => {
        requests.delete(clientId);
        if (!requests.size) pending.delete(session);
      });
    requests.set(clientId, request);
    return request;
  }

  async function restore(session) {
    if (!nonempty(session)) return false;
    selectSession(session);
    const current = ++revision;
    if (typeof events !== 'function') return false;
    const records = await events(session);
    if (current !== revision || !Array.isArray(records)) return false;

    const latest = new Map();
    for (const record of records) {
      if (!record || typeof record !== 'object' || Array.isArray(record) ||
          record.session !== session || !nonempty(record.id) || !nonempty(record.job) ||
          !nonempty(record.stage) || typeof record.detail !== 'string' ||
          !Number.isSafeInteger(record.seq) || record.seq < 0) continue;
      const previous = latest.get(record.id);
      if (!previous || record.seq > previous.seq) latest.set(record.id, record);
    }

    const node = timeline();
    if (!node || current !== revision) return;
    node.textContent = '';
    const ordered = Array.from(latest.values()).sort((a, b) => a.seq - b.seq);
    for (const { job, stage, detail } of ordered) {
      const row = document.createElement('div');
      row.textContent = `任务：${job} 阶段：${stage} 详情：${detail}`;
      node.appendChild(row);
    }
  }

  return { submit, restore };
};
