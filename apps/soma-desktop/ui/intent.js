window.somaTaskCard = function (rows) {
  'use strict';

  const stages = new Map([
    ['queued', ['排队中', '请等待 Axon 开始处理。']],
    ['remote', ['远端检查完成', '请等待后续执行结果。']],
    ['planning', ['执行中', 'Axon 正在执行，请等待结果。']],
    ['pending', ['待验收', '请等待 Lydi 独立验收。']],
    ['accepted', ['验收通过', '验收已通过，可查看凭证。']],
    ['returned', ['已退回', '请核对退回原因，修正后重新提交。']],
    ['manual', ['转人工', '请人工核对任务状态与凭证。']]
  ]);

  function element(tag, className, text) {
    const node = document.createElement(tag);
    if (className) node.className = className;
    if (text != null) node.textContent = String(text);
    return node;
  }

  const last = rows[rows.length - 1];
  const [label, action] = stages.get(last.stage) || ['状态未知', '请核对任务状态。'];
  const writebackError = last.stage === 'manual' && rows.some(row => row.stage === 'pending');
  const article = element('article', 'ec-task');
  article.id = 'ec-' + rows[0].id;

  // Optional observations may be absent from a later status update.
  let command, usage, elapsed, proof, spec, ortuVersion = 0, maxAttempt = 1;
  for (let i = rows.length - 1; i >= 0; i--) {
    const row = rows[i];
    if (!command && typeof row.command === 'string' && row.command.trim()) {
      command = row.command;
    }
    if (!spec && typeof row.spec === 'string' && row.spec.trim()) spec = row.spec.trim();
    if (Number.isInteger(row.ortu_version) && row.ortu_version > ortuVersion) ortuVersion = row.ortu_version;
    if (Number.isInteger(row.attempt) && row.attempt > maxAttempt) maxAttempt = row.attempt;
    if (elapsed == null && /^(?:\d+)(?:\.\d+)?$/.test(String(row.elapsed_ms)) &&
        Number.isFinite(Number(row.elapsed_ms))) {
      elapsed = Number(row.elapsed_ms);
    }
    if (typeof row.detail !== 'string') continue;
    if (!usage) {
      const match = /\bused\s*[:=]?\s*(\d+(?:,\d{3})*)\s*\/\s*(\d+(?:,\d{3})*)\b/i.exec(row.detail);
      if (match) usage = match[1] + '/' + match[2];
    }
    if (!proof) {
      const match = /\b(?:proof(?:[ _-]*(?:hash|sha256))?|sha256)\b[\s:="'：]*(?:sha256:)?([a-f0-9]{4,128})\b/i.exec(row.detail);
      if (match) proof = match[1];
    }
  }

  if (command) article.appendChild(element('div', 'ec-user', command));
  const card = element('div', 'ec-card');
  card.style.borderRadius = '16px';
  article.appendChild(card);
  const head = element('div', 'ec-head');
  const isCargo = rows.some(r => r.action === 'cargo-check' || r.policy === 'cargo-v1') || (typeof command === 'string' && /(?:检查代码|验证代码)/.test(command));
  const titleText = isCargo ? (spec ? '代码验收 · ' + spec : '代码验收') : '协议验证';
  head.appendChild(element('strong', null, titleText));
  const status = element('span', 'ec-status', label);
  status.setAttribute('data-stage', last.stage);
  head.appendChild(status);
  card.appendChild(head);
  const summaryText = writebackError ? '回写异常，需人工核对' : (isCargo && last.stage === 'returned' ? 'Lydi 已退回候选，Ortu 正在生成整改单并驱动自动返工。' : action);
  card.appendChild(element('p', 'ec-summary', summaryText));

  const meta = ['执行方：Axon'];
  if (last.stage === 'accepted' || last.stage === 'returned') {
    meta.push('Lydi 独立判定：' + label);
  }
  if (maxAttempt > 1) meta.push('轮次：第 ' + maxAttempt + ' 轮');
  if (ortuVersion > 0) meta.push('Ortu 整改单：v' + ortuVersion);
  if (usage) meta.push('Token：' + usage);
  const model = rows.find(r=>r.model)?.model;
  if (model) meta.push(model);
  if (elapsed != null) meta.push('耗时：' + (elapsed / 1000).toFixed(1) + ' s');
  card.appendChild(element('div', 'ec-meta', meta.join(' · ')));

  const details = element('details');
  details.appendChild(element('summary', null, '查看过程与凭证'));
  const sequence = rows.map(row => {
    const stage = stages.get(row.stage);
    return stage ? stage[0] : '状态未知';
  });
  details.appendChild(element('div', null, sequence.join(' → ')));
  const jobs = new Set(rows.map(row => row.job).filter(job => job != null && String(job).trim()));
  if (jobs.size) details.appendChild(element('div', null, '作业 ID：' + Array.from(jobs).join('、')));
  details.appendChild(element('div', null, '任务 ID：' + rows[0].id));
  if (proof) details.appendChild(element('div', null, '凭证哈希：' + proof));
  card.appendChild(details);
  return article;
};

(() => {
  function readSeq(session) {
    try {
      const raw = localStorage.getItem("soma.ec.v1." + session);
      if (raw === null || raw === "") return -1;
      const n = Number(raw);
      return Number.isFinite(n) ? Math.floor(n) : -1;
    } catch (err) {
      return -1;
    }
  }
  function markRead(session, seq) {
    const n = Number(seq);
    if (!Number.isFinite(n)) return;
    if (n <= readSeq(session)) return;
    try {
      localStorage.setItem("soma.ec.v1." + session, String(Math.floor(n)));
    } catch (err) {
      return;
    }
  }
  const seen = new Map(), pending = new Map();
  const stages = new Set(['accepted', 'manual', 'returned']);
  const active = () => window.SomaUI.state.activeSessionId;
  const button = document.createElement('button');
  button.id = 'ec-notice';
  button.type = 'button';
  function render() {
    const current = active();
    const noticeEntry = pending.get(current);
    if (noticeEntry != null) markRead(current, typeof noticeEntry === "object" ? noticeEntry.seq : noticeEntry);
    pending.delete(current);
    if (!pending.size) return button.remove();
    const [session, row] = Array.from(pending).pop();
    button.textContent = `${pending.size} 个会话待查看`;
    button.onclick = async () => {
      await window.SomaUI.selectSession(session);
      render();
      setTimeout(() => {
        if (active() === session) document.getElementById('ec-' + row.id)?.scrollIntoView();
      }, 150);
    };
    const anchor = document.getElementById('btn-quick-new-chat');
    if (anchor && anchor.previousSibling !== button) anchor.before(button);
  }
  window.somaTaskNotify = (session, rows) => {
    let latest;
    for (const row of rows) {
      if (Number(row.seq) > (seen.get(session) ?? -Infinity)) {
        seen.set(session, Number(row.seq));
        latest = row;
      }
    }
    if (latest) {
      if (session === active()) {
        markRead(session, latest.seq);
        pending.delete(session);
      } else if (stages.has(latest.stage) && Number(latest.seq) > readSeq(session)) {
        pending.set(session, latest);
      }
    }
    render();
  };
})();
