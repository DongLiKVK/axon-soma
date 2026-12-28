// Synoe V1.1 Live Read-Only Progress Dashboard (safe DOM APIs only, zero CDN)

const NEEDS_ME_ORDER = [
  'permission',
  'resource',
  'unknown_write',
  'acceptance_failed',
  'pending_merge_auth',
];

const NEEDS_ME_LABELS = {
  permission: '权限',
  resource: '资源',
  unknown_write: '未知写入',
  acceptance_failed: '验收失败',
  pending_merge_auth: '待合入授权',
};

const CONNECTION_META = {
  live: { label: '实时 (SSE)', icon: '●', cls: 'synoe-pill--ok' },
  polling: { label: '轮询', icon: '◐', cls: 'synoe-pill--info' },
  stale: { label: '陈旧', icon: '▲', cls: 'synoe-pill--warn' },
  disconnected: { label: '断开', icon: '■', cls: 'synoe-pill--err' },
  offline_snapshot: { label: '离线快照', icon: '◇', cls: 'synoe-pill--neutral' },
  demo: { label: '演示', icon: '◆', cls: 'synoe-pill--demo' },
};

const MILESTONE_ORDER = [
  'execution_completed',
  'candidate_produced',
  'tests_passed',
  'review_passed',
  'acceptance_passed',
  'delivered',
];

const MILESTONE_LABELS = {
  in_progress: '进行中',
  execution_completed: '执行完成',
  candidate_produced: '候选产生',
  tests_passed: '测试通过',
  review_passed: '审查通过',
  acceptance_passed: '验收通过',
  delivered: '已交付',
  artifact_exported: '补丁已交付',
  merged_and_reverified: '已合入并复验',
  stale_needs_reverify: '历史 / 待复验',
};

const PAGE_SIZE = 20;

const state = {
  mode: 'live',
  apiBase: '',
  view: 'progress',
  demoMode: false,
  realSnapshot: null,
  demoSnapshot: null,
  expandedPhases: new Set(['0', '0.5', 'phase-0', 'phase-0.5']),
  unboundOpen: false,
  selectedTaskId: null,
  highlightedPhaseId: null,
  statusFilter: 'all',
  sessionFilter: '',
  runFilter: '',
  searchQuery: '',
  page: 1,
  eventSource: null,
  lastEventId: '',
  docScrollY: 0,
  progressScrollY: 0,
  docAnnotated: false,
  connectionOverride: null,
};

function el(tag, attrs = {}, children = []) {
  const node = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (v === undefined || v === null || v === false) continue;
    if (k === 'className') {
      node.className = String(v);
    } else if (k === 'text') {
      node.textContent = String(v);
    } else if (k.startsWith('on') && typeof v === 'function') {
      node.addEventListener(k.slice(2).toLowerCase(), v);
    } else if (k === 'open' && tag === 'details') {
      node.open = Boolean(v);
    } else if (v === true) {
      node.setAttribute(k, '');
    } else {
      node.setAttribute(k, String(v));
    }
  }
  for (const child of children) {
    if (child === null || child === undefined || child === false) continue;
    if (typeof child === 'string' || typeof child === 'number') {
      node.appendChild(document.createTextNode(String(child)));
    } else {
      node.appendChild(child);
    }
  }
  return node;
}

function readJsonScript(id) {
  const node = document.getElementById(id);
  if (!node || !node.textContent) return null;
  try {
    const parsed = JSON.parse(node.textContent);
    return parsed && typeof parsed === 'object' ? parsed : null;
  } catch {
    return null;
  }
}

function fmtTime(ms) {
  if (ms === null || ms === undefined || ms === '') return '未提供';
  const d = typeof ms === 'number' ? new Date(ms) : new Date(String(ms));
  if (Number.isNaN(d.getTime())) return '未提供';
  return d.toLocaleString('zh-CN', { hour12: false });
}

function fmtDuration(ms) {
  if (typeof ms !== 'number' || !Number.isFinite(ms) || ms < 0) return '未提供';
  if (ms < 1000) return `${Math.round(ms)}ms`;
  const s = Math.floor(ms / 1000);
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  if (m < 60) return `${m}m ${s % 60}s`;
  const h = Math.floor(m / 60);
  return `${h}h ${m % 60}m`;
}

function makePill(text, cls = 'synoe-pill--neutral', icon = '') {
  const label = icon ? `${icon} ${text}` : text;
  return el('span', { className: `synoe-pill ${cls}`, text: label });
}

function isFileProtocol() {
  return window.location.protocol === 'file:' || state.mode === 'offline';
}

function getActiveSnapshot() {
  if (state.demoMode && state.demoSnapshot) return state.demoSnapshot;
  return state.realSnapshot || {};
}

function getNormalizedTasks(snap) {
  const boundRaw = Array.isArray(snap.boundTasks)
    ? snap.boundTasks
    : Array.isArray(snap.tasks)
      ? snap.tasks.filter((t) => t && t.bound !== false && (t.conditionId || t.phaseId))
      : Array.isArray(snap.jobs)
        ? snap.jobs.filter((j) => j && j.bound !== false && (j.conditionId || j.phaseId))
        : [];
  const unboundRaw = Array.isArray(snap.unboundJobs)
    ? snap.unboundJobs
    : Array.isArray(snap.jobs)
      ? snap.jobs.filter((j) => j && (j.bound === false || (!j.conditionId && !j.phaseId)))
      : [];
  return { bound: boundRaw, unbound: unboundRaw };
}

function getTaskKey(t) {
  return String(t?.logicalTaskId || t?.taskId || t?.jobId || t?.id || '');
}

function formatCost(task) {
  const usage = task?.usage;
  if (task?.costDisplay) return String(task.costDisplay);
  if (usage?.display) return String(usage.display);
  const tier = String(task?.costTier || usage?.costTier || '');
  const costKnown = task?.costKnown === true || usage?.costKnown === true;
  const usd = task?.costUsd ?? usage?.costUsd;
  if (costKnown && typeof usd === 'number' && Number.isFinite(usd)) {
    return `$${usd.toFixed(2)}`;
  }
  if (tier === 'free_pool') {
    return '免费池（未知账 / 未提供）';
  }
  return '未知账 / 未提供';
}

function classifyTaskFilterStatus(task) {
  const st = String(task?.status || '').toLowerCase();
  const ms = String(task?.milestone || '').toLowerCase();
  if (st === 'blocked' || task?.needsMe === true || task?.blockingState) return 'blocked';
  if (['running', 'queued', 'pending', 'in_progress', 'active'].includes(st)) return 'running';
  if (
    ['delivered', 'artifact_exported', 'merged_and_reverified'].includes(ms) ||
    (task?.verified === true && task?.independentVerification !== false && !task?.stale)
  ) {
    return 'delivered';
  }
  if (['completed', 'succeeded', 'success', 'done'].includes(st)) return 'pending_acceptance';
  return 'other';
}

function getConnectionInfo(snap) {
  if (state.demoMode) return { key: 'demo', ...CONNECTION_META.demo };
  if (state.connectionOverride && CONNECTION_META[state.connectionOverride]) {
    return { key: state.connectionOverride, ...CONNECTION_META[state.connectionOverride] };
  }
  if (isFileProtocol()) return { key: 'offline_snapshot', ...CONNECTION_META.offline_snapshot };
  const raw = String(snap?.connectionState || snap?.syncMeta?.connectionState || 'polling').toLowerCase();
  return { key: CONNECTION_META[raw] ? raw : 'polling', ...(CONNECTION_META[raw] || CONNECTION_META.polling) };
}

function filterBoundTasks(tasks) {
  const q = state.searchQuery.trim().toLowerCase();
  return tasks.filter((t) => {
    if (state.sessionFilter && String(t.sessionId || '') !== state.sessionFilter) return false;
    if (state.runFilter && String(t.runId || '') !== state.runFilter) return false;
    if (state.statusFilter !== 'all' && classifyTaskFilterStatus(t) !== state.statusFilter) return false;
    if (q) {
      const hay = [
        t.taskId,
        t.jobId,
        t.id,
        t.title,
        t.reason,
        t.conditionId,
        t.milestoneId,
        t.phaseId,
        t.subStageId,
        t.worktreeId,
        t.model,
        t.slotId,
      ]
        .filter(Boolean)
        .join(' ')
        .toLowerCase();
      if (!hay.includes(q)) return false;
    }
    return true;
  });
}

function getNeedsMeBuckets(snap, allTasks) {
  const buckets = {};
  for (const cat of NEEDS_ME_ORDER) buckets[cat] = [];
  const rawGroups = snap?.needsMeGroups || snap?.needsMe?.groups;
  if (rawGroups && typeof rawGroups === 'object' && !Array.isArray(rawGroups)) {
    for (const cat of NEEDS_ME_ORDER) {
      const arr = rawGroups[cat];
      if (Array.isArray(arr)) buckets[cat] = arr;
    }
    return buckets;
  }
  const items = Array.isArray(snap?.needsMe?.items)
    ? snap.needsMe.items
    : Array.isArray(snap?.needsMe)
      ? snap.needsMe
      : allTasks.filter((t) => t?.needsMe || t?.status === 'blocked' || t?.blockingState);
  for (const item of items) {
    const rawCat = String(item?.category || item?.needsMeCategory || item?.blockingState || 'permission').toLowerCase();
    const cat = NEEDS_ME_ORDER.includes(rawCat) ? rawCat : 'permission';
    buckets[cat].push(item);
  }
  return buckets;
}

function isPhaseUnrefined(phase) {
  const id = String(phase?.id ?? '').replace(/^phase-/i, '');
  if (phase?.scopeStatus === 'scope_to_be_refined') return true;
  if (phase?.scopeLabel === '范围待细化') return true;
  return ['1', '2', '3', '4', '5'].includes(id) && (phase?.denominator === null || phase?.denominator === undefined);
}

function getPhases(snap) {
  if (Array.isArray(snap?.phases) && snap.phases.length > 0) return snap.phases;
  return [
    { id: '0', title: 'Phase 0 · 地基控制与验收最小链', scopeStatus: 'defined', numerator: 0, denominator: 0, subStages: [] },
    { id: '0.5', title: 'Phase 0.5 · 最小算力防线', scopeStatus: 'defined', numerator: 0, denominator: 0, subStages: [] },
    { id: '1', title: 'Phase 1 · 可靠自主开发', scopeStatus: 'scope_to_be_refined', denominator: null },
    { id: '2', title: 'Phase 2 · 完整 Miton', scopeStatus: 'scope_to_be_refined', denominator: null },
    { id: '3', title: 'Phase 3 · 长时无人值守', scopeStatus: 'scope_to_be_refined', denominator: null },
    { id: '4', title: 'Phase 4 · Mneme 与技能', scopeStatus: 'scope_to_be_refined', denominator: null },
    { id: '5', title: 'Phase 5 · 可控自举', scopeStatus: 'scope_to_be_refined', denominator: null },
  ];
}

function phaseDisplayId(phase) {
  const raw = String(phase?.id ?? '');
  return raw.startsWith('phase-') ? raw.slice(6) : raw;
}

function renderTopbar(snap) {
  const host = document.getElementById('synoe-topbar');
  if (!host) return;
  const conn = getConnectionInfo(snap);
  const projectName = String(snap?.projectName || 'Synoe V1.1');
  const sessions = Array.isArray(snap?.sessions) ? snap.sessions : [];
  const runs = Array.isArray(snap?.runs) ? snap.runs : [];
  const syncMs = snap?.lastSyncAtMs ?? snap?.syncMeta?.lastSyncAtMs ?? snap?.generatedAtMs;
  const bizMs = snap?.lastBusinessProgressAtMs ?? snap?.syncMeta?.lastBusinessProgressAtMs;
  const sourceLabel = state.demoMode
    ? '独立演示夹具（未污染真实进度）'
    : isFileProtocol()
      ? '离线快照文件'
      : String(snap?.syncMeta?.axonSource || snap?.axonSource || 'Axon 127.0.0.1:4771 只读');

  const sessionSel = el(
    'select',
    {
      className: 'synoe-select',
      'aria-label': '会话筛选',
      'data-filter': 'session',
      onChange: (e) => {
        state.sessionFilter = e.target.value;
        state.page = 1;
        renderAll();
      },
    },
    [el('option', { value: '', text: '全部会话' }), ...sessions.map((s) => el('option', { value: s, text: s }))],
  );
  sessionSel.value = state.sessionFilter;

  const runSel = el(
    'select',
    {
      className: 'synoe-select',
      'aria-label': '运行筛选',
      'data-filter': 'run',
      onChange: (e) => {
        state.runFilter = e.target.value;
        state.page = 1;
        renderAll();
      },
    },
    [el('option', { value: '', text: '全部运行' }), ...runs.map((r) => el('option', { value: r, text: r }))],
  );
  runSel.value = state.runFilter;

  const row1 = el('div', { className: 'synoe-topbar-row' }, [
    el('div', { className: 'synoe-brand' }, [
      el('span', { className: 'synoe-brand-title', text: 'Synoe V1.1' }),
      el('span', { className: 'synoe-project-badge', text: projectName }),
      state.demoMode ? makePill('演示模式', 'synoe-pill--demo', '◆') : null,
    ]),
    el('div', { className: 'synoe-topbar-controls' }, [
      el('div', { className: 'synoe-view-switcher', role: 'tablist', 'aria-label': '视图切换' }, [
        el('button', {
          type: 'button',
          role: 'tab',
          className: `synoe-view-btn${state.view === 'progress' ? ' is-active' : ''}`,
          'data-view': 'progress',
          'aria-selected': state.view === 'progress' ? 'true' : 'false',
          text: '开发进度',
          onClick: () => switchView('progress'),
        }),
        el('button', {
          type: 'button',
          role: 'tab',
          className: `synoe-view-btn${state.view === 'architecture' ? ' is-active' : ''}`,
          'data-view': 'architecture',
          'aria-selected': state.view === 'architecture' ? 'true' : 'false',
          text: '架构正文',
          onClick: () => switchView('architecture'),
        }),
      ]),
      el('button', {
        type: 'button',
        className: `synoe-demo-btn${state.demoMode ? ' is-active' : ''}`,
        'data-action': 'toggle-demo',
        'aria-pressed': state.demoMode ? 'true' : 'false',
        text: state.demoMode ? '退出演示模式' : '演示模式',
        onClick: () => toggleDemoMode(),
      }),
    ]),
  ]);

  const row2 = el('div', { className: 'synoe-topbar-meta' }, [
    el('div', { className: 'synoe-filter-group' }, [
      el('label', { className: 'synoe-select-label', text: '会话' }),
      sessionSel,
      el('label', { className: 'synoe-select-label', text: '运行' }),
      runSel,
      state.sessionFilter || state.runFilter || state.searchQuery
        ? el('button', {
            type: 'button',
            className: 'synoe-clear-filter-btn',
            text: '清除筛选',
            onClick: () => {
              state.sessionFilter = '';
              state.runFilter = '';
              state.searchQuery = '';
              state.page = 1;
              renderAll();
            },
          })
        : null,
    ]),
    el('div', { className: 'synoe-status-strip' }, [
      el('span', { className: 'synoe-source-badge', text: `来源：${sourceLabel}` }),
      makePill(conn.label, conn.cls, conn.icon),
      el('span', { className: 'synoe-time-item' }, [
        el('span', { text: '最后同步 ' }),
        el('span', { className: 'synoe-time-value synoe-mono', text: fmtTime(syncMs) }),
      ]),
      el('span', { className: 'synoe-time-item' }, [
        el('span', { text: '最近业务进展 ' }),
        el('span', { className: 'synoe-time-value synoe-mono', text: bizMs ? fmtTime(bizMs) : '未提供（心跳不冒充进展）' }),
      ]),
    ]),
  ]);

  host.replaceChildren(el('div', { className: 'synoe-topbar-inner' }, [row1, row2]));
}

function renderBanners(snap) {
  const banners = [];
  if (isFileProtocol()) {
    banners.push(
      el('div', { className: 'synoe-banner synoe-banner--offline', role: 'status' }, [
        el('strong', { text: '◇ 离线快照模式：' }),
        el('span', { text: '当前通过静态文件打开，仅展示内嵌脱敏快照与完整 V1.1 架构正文，未连接本机实时服务。启动实时看板请运行：' }),
        el('code', { className: 'synoe-banner-code', text: 'pwsh tools/synoe-progress/start-dashboard.ps1' }),
      ]),
    );
  }
  if (state.demoMode) {
    banners.push(
      el('div', { className: 'synoe-banner synoe-banner--demo', role: 'status' }, [
        el('strong', { text: '◆ 当前处于独立演示模式：' }),
        el('span', { text: '以下任务与验收状态仅来自测试夹具，绝不会写入或污染真实开发进度。' }),
      ]),
    );
  }
  if (state.sessionFilter || state.runFilter) {
    banners.push(
      el('div', { className: 'synoe-banner synoe-banner--filter', role: 'status' }, [
        el('strong', { text: '筛选提示：' }),
        el('span', { text: '会话/运行筛选仅过滤下方当前执行列表，上方项目级阶段通过数保持不变。' }),
      ]),
    );
  }
  return banners;
}

function renderSummaryCards(snap, bound, unbound, needsMeTotal) {
  const totalPhases = Number(snap?.summary?.totalPhases ?? snap?.totalPhases ?? 7);
  const passedPhases = Number(snap?.summary?.passedPhasesCount ?? snap?.passedPhasesCount ?? 0);
  const verifiedConds = Number(snap?.summary?.verifiedApplicableConditions ?? 0);
  const definedConds = Number(snap?.summary?.definedApplicableConditions ?? 0);
  const staleCount = Number(snap?.summary?.staleEvidenceCount ?? bound.filter((t) => t?.stale).length);

  return el('section', { className: 'synoe-summary-grid', 'aria-label': '项目级总览' }, [
    el('div', { className: 'synoe-card' }, [
      el('div', { className: 'synoe-card-kicker', text: '已通过阶段数' }),
      el('div', { className: 'synoe-card-metric synoe-mono', text: `${passedPhases} / ${totalPhases}` }),
      el('div', { className: 'synoe-card-sub', text: '禁止平均七阶段为产品总完成率；全部必选条件、依赖与实测均通过才计入。' }),
    ]),
    el('div', { className: 'synoe-card' }, [
      el('div', { className: 'synoe-card-kicker', text: '独立验收放行条件' }),
      el('div', { className: 'synoe-card-metric synoe-mono', text: definedConds > 0 ? `${verifiedConds} / ${definedConds}` : '未定义' }),
      el('div', { className: 'synoe-card-sub', text: '按条件 ID 去重；缺证据、未知、失败、阻塞或仅执行结束均不计入分子。' }),
    ]),
    el('div', { className: 'synoe-card' }, [
      el('div', { className: 'synoe-card-kicker', text: '绑定任务 / 未绑定作业' }),
      el('div', { className: 'synoe-card-metric synoe-mono', text: `${bound.length} / ${unbound.length}` }),
      el('div', { className: 'synoe-card-sub', text: '未绑定作业与产品进度隔离展示，不自动归属阶段。' }),
    ]),
    el('div', { className: 'synoe-card' }, [
      el('div', { className: 'synoe-card-kicker', text: '待处理 / 过期证据' }),
      el('div', { className: 'synoe-card-metric synoe-mono', text: `${needsMeTotal} / ${staleCount}` }),
      el('div', { className: 'synoe-card-sub', text: '候选摘要或基线变化后旧证据标为历史 / 待复验（stale）。' }),
    ]),
  ]);
}

function renderConditionRow(cond) {
  const passed = cond.passed === true;
  const stale = cond.stale === true;
  const badge = passed
    ? makePill('独立验收通过', 'synoe-pill--ok', '✓')
    : stale
      ? makePill('历史 / 待复验（证据过期 / stale）', 'synoe-pill--warn', '⚠')
      : cond.status === 'in_progress'
        ? makePill('进行中 / 待验收', 'synoe-pill--info', '◐')
        : makePill('未验证', 'synoe-pill--neutral', '○');

  const depsText = Array.isArray(cond.dependsOn) && cond.dependsOn.length > 0 ? `依赖：${cond.dependsOn.join(', ')}` : '无前置依赖';
  const legacyBadge = cond.id === 'G-0C-STOP-NO-NEW-DISPATCH'
    ? makePill('旧批次 1a 仅关联此项', 'synoe-pill--info', '↪')
    : cond.legacy1aAllowed === false
      ? null
      : null;

  return el('li', { className: 'synoe-cond-row', 'data-gate-id': cond.id }, [
    el('div', { className: 'synoe-cond-main' }, [
      el('span', { className: 'synoe-mono', text: cond.id }),
      el('span', { className: 'synoe-cond-title', text: cond.title || cond.label || '' }),
      el('div', { className: 'synoe-cond-meta', text: `${depsText}${cond.applicabilityRationale ? ` · ${cond.applicabilityRationale}` : ''}${cond.sourceChapter ? ` · 来源 #${cond.sourceChapter}` : ''}` }),
    ]),
    el('div', { className: 'synoe-pill-wrap' }, [legacyBadge, badge]),
  ]);
}

function renderMatrixSection(snap) {
  const matrix = Array.isArray(snap?.acceptanceMatrix) ? snap.acceptanceMatrix : [];
  if (matrix.length === 0) return null;
  const cards = matrix.map((m) => {
    const isM09 = m.id === 'M09' || m.concurrencySplit === true;
    const statusPill = m.passed
      ? makePill('已通过', 'synoe-pill--ok', '✓')
      : m.status === 'partial'
        ? makePill('部分通过', 'synoe-pill--info', '◐')
        : makePill('待验证', 'synoe-pill--neutral', '○');
    const splitEl = isM09
      ? el('div', { className: 'synoe-split-row' }, [
          makePill(
            `M09a 已定义反例 (defined_counterexample)：${m.subCheckStates?.defined_counterexample?.verified ? '已通过' : '待验证'}`,
            m.subCheckStates?.defined_counterexample?.verified ? 'synoe-pill--ok' : 'synoe-pill--neutral',
          ),
          makePill(
            `M09b 真实并发已通过 (real_concurrency_passed)：${m.subCheckStates?.real_concurrency_passed?.verified ? '已通过' : '待验证'}`,
            m.subCheckStates?.real_concurrency_passed?.verified ? 'synoe-pill--ok' : 'synoe-pill--warn',
          ),
        ])
      : null;

    return el('div', { className: 'synoe-matrix-card', 'data-matrix-id': m.id }, [
      el('div', { className: 'synoe-matrix-top' }, [
        el('span', { className: 'synoe-matrix-id synoe-mono', text: m.id }),
        statusPill,
      ]),
      el('div', { className: 'synoe-matrix-title', text: m.title || m.scenario || '' }),
      el('div', { className: 'synoe-cond-meta', text: `条件：${(m.conditionIds || []).join(', ') || '未定义'} · ${m.passedCount ?? 0}/${m.totalCount ?? 0}` }),
      splitEl,
    ]);
  });

  return el('div', { className: 'synoe-matrix-wrap' }, [
    el('div', { className: 'synoe-matrix-head' }, [
      el('strong', { text: '第 19.3 节验收矩阵（M01–M10）' }),
      el('span', { className: 'synoe-cond-meta', text: 'M09 明确拆分 M09a（已定义反例）与 M09b（真实并发已通过）' }),
    ]),
    el('div', { className: 'synoe-matrix-grid' }, cards),
  ]);
}

function renderRoadmapSection(snap) {
  const phases = getPhases(snap);
  const subStages = Array.isArray(snap?.subStages) ? snap.subStages : [];

  const phaseItems = phases.map((phase) => {
    const pid = phaseDisplayId(phase);
    const key = String(phase.id ?? pid);
    const unrefined = isPhaseUnrefined(phase);
    const isOpen = state.expandedPhases.has(key) || state.expandedPhases.has(pid);
    const denom = phase.denominator ?? phase.totalCount;
    const num = phase.numerator ?? phase.verifiedCount ?? 0;
    const ratioText = unrefined || denom === null || denom === undefined ? '未定义' : `${num} / ${denom}`;
    const phaseSubs = Array.isArray(phase.subStages) && phase.subStages.length > 0
      ? phase.subStages
      : subStages.filter((ss) => String(ss.phaseId || '').replace(/^phase-/i, '') === pid);

    const statusBadge = unrefined
      ? makePill('范围待细化', 'synoe-pill--warn', '◇')
      : phase.passed
        ? makePill('阶段已通过', 'synoe-pill--ok', '✓')
        : makePill('推进中', 'synoe-pill--info', '◐');

    const detailsNode = el(
      'details',
      {
        className: `synoe-phase-item${state.highlightedPhaseId === pid ? ' is-highlighted' : ''}`,
        'data-phase-id': pid,
        open: isOpen,
      },
      [
        el(
          'summary',
          {
            className: 'synoe-phase-head synoe-phase-toggle',
            onClick: (e) => {
              e.preventDefault();
              if (state.expandedPhases.has(key) || state.expandedPhases.has(pid)) {
                state.expandedPhases.delete(key);
                state.expandedPhases.delete(pid);
              } else {
                state.expandedPhases.add(key);
                state.expandedPhases.add(pid);
              }
              renderAll();
            },
          },
          [
            el('span', { className: 'synoe-caret', text: isOpen ? '▾' : '▸' }),
            el('span', { className: 'synoe-phase-id synoe-mono', text: `Phase ${pid}` }),
            el('span', { className: 'synoe-phase-title', text: phase.title || '' }),
            el('span', { className: 'synoe-phase-right' }, [
              statusBadge,
              el('span', { className: 'synoe-phase-ratio synoe-mono', text: ratioText }),
            ]),
          ],
        ),
        el('div', { className: 'synoe-phase-body' }, [
          el('div', { className: 'synoe-pill-wrap' }, [
            el('span', { className: 'synoe-cond-meta', text: phase.goal || phase.description || '' }),
            el('button', {
              type: 'button',
              className: 'synoe-anchor-link',
              text: '跳转第 19 章 ↗',
              onClick: () => jumpToDocAnchor('sec19'),
            }),
          ]),
          phaseSubs.length > 0
            ? el(
                'div',
                {},
                phaseSubs.map((ss) => {
                  const conds = Array.isArray(ss.conditions) ? ss.conditions : [];
                  return el('div', { className: 'synoe-substage-card', 'data-substage-id': ss.id }, [
                    el('div', { className: 'synoe-substage-head' }, [
                      el('strong', { className: 'synoe-mono', text: `${ss.id} · ${ss.title || ''}` }),
                      el('span', { className: 'synoe-mono', text: `${ss.verifiedCount ?? ss.numerator ?? 0} / ${ss.totalCount ?? ss.denominator ?? conds.length}` }),
                    ]),
                    conds.length > 0
                      ? el('ul', { className: 'synoe-cond-list' }, conds.map(renderConditionRow))
                      : el('div', { className: 'synoe-cond-meta', text: '暂无已定义条件' }),
                  ]);
                }),
              )
            : el('div', { className: 'synoe-cond-meta', text: unrefined ? '范围待细化：当前不计入分母，也不计算完成率。' : '暂无子阶段明细。' }),
        ]),
      ],
    );
    return detailsNode;
  });

  // Note: Ensure 0E appears clearly as explicitly tracked placeholder if manifest defines 0A-0D only
  const has0E = subStages.some((s) => s.id === '0E');
  const note0E = !has0E
    ? el('div', { className: 'synoe-cond-meta', text: '说明：V1.1 第 19.2 节定义子阶段为 0A、0B、0C、0D、0.5A、0.5B；当前无 0E 强制阶段。' })
    : null;

  return el('section', { id: 'roadmap', className: 'synoe-section roadmap', 'data-section': 'roadmap' }, [
    el('div', { className: 'synoe-section-header' }, [
      el('h2', { className: 'synoe-section-title', text: '阶段路线图（Phase 0 ～ 5）' }),
      el('button', {
        type: 'button',
        className: 'synoe-anchor-link',
        text: '对照第 19 章原文 ↗',
        onClick: () => jumpToDocAnchor('sec19'),
      }),
    ]),
    el('div', { className: 'synoe-section-body' }, [
      el('div', { className: 'synoe-phase-list' }, phaseItems),
      note0E,
      renderMatrixSection(snap),
    ]),
  ]);
}

function renderNeedsMeSection(buckets, totalCount) {
  // STRICTLY READ-ONLY: ZERO button, a, input elements inside #needs-me!
  const groups = NEEDS_ME_ORDER.map((cat) => {
    const items = buckets[cat] || [];
    return el('div', { className: 'synoe-needsme-group', 'data-category': cat }, [
      el('div', { className: 'synoe-needsme-group-head' }, [
        el('span', { text: NEEDS_ME_LABELS[cat] }),
        makePill(String(items.length), items.length > 0 ? 'synoe-pill--warn' : 'synoe-pill--neutral'),
      ]),
      items.length === 0
        ? el('div', { className: 'synoe-needsme-empty', text: '无待处理项' })
        : el(
            'div',
            {},
            items.map((item) =>
              el(
                'div',
                {
                  className: 'synoe-needsme-item',
                  'data-task-id': item.taskId || item.jobId || '',
                  tabindex: '0',
                  onClick: () => {
                    const key = getTaskKey(item);
                    if (key) {
                      state.selectedTaskId = key;
                      renderAll();
                    }
                  },
                },
                [
                  el('div', { className: 'synoe-cond-title', text: item.title || item.taskId || item.jobId || '未命名事项' }),
                  el('div', { className: 'synoe-cond-meta', text: item.summary || item.reason || '等待人工处理（仅只读提示）' }),
                  el('div', { className: 'synoe-cond-meta', text: `影响范围：${item.conditionId || item.scope || '未提供'} · 建议：${item.suggestion || '请在宿主客户端或授权流程中核实处理'}` }),
                ],
              ),
            ),
          ),
    ]);
  });

  return el('section', { id: 'needs-me', className: 'synoe-section', 'data-panel': 'needs-me', 'data-section': 'needs-me' }, [
    el('div', { className: 'synoe-section-header' }, [
      el('h2', { className: 'synoe-section-title', text: `需要我处理（只读提示 · ${totalCount}）` }),
      makePill('无批准/付款/派工/重试/合入按钮', 'synoe-pill--neutral', '🔒'),
    ]),
    el('div', { className: 'synoe-section-body' }, [
      el('div', { className: 'synoe-needsme-grid' }, groups),
    ]),
  ]);
}

function renderMilestoneChain(task) {
  const chain = Array.isArray(task?.milestoneChain) && task.milestoneChain.length >= 6
    ? task.milestoneChain
    : MILESTONE_ORDER.map((id) => ({
        id,
        label: MILESTONE_LABELS[id] || id,
        reached: false,
        stale: Boolean(task?.stale),
      }));

  return el(
    'div',
    { className: 'synoe-milestone-chain', 'data-milestone-chain': getTaskKey(task) },
    chain.map((step, idx) => {
      const label = step.id === 'delivered' && task?.deliveryLabel
        ? `${step.label || MILESTONE_LABELS[step.id]}（${task.deliveryLabel}）`
        : step.label || MILESTONE_LABELS[step.id] || step.id;
      const cls = [
        'synoe-milestone-step',
        'milestone-chain-step',
        step.reached ? 'is-reached' : '',
        step.stale ? 'is-stale' : '',
        step.current ? 'is-current' : '',
      ]
        .filter(Boolean)
        .join(' ');
      const stateText = step.stale
        ? '历史 / 待复验（证据过期 / stale）'
        : step.reached
          ? '✓ 已达成'
          : '○ 未达成';

      return el('div', { className: cls, 'data-chain-step': step.id, 'data-stale': step.stale ? 'true' : 'false' }, [
        el('span', { className: 'synoe-milestone-idx synoe-mono', text: `${idx + 1}` }),
        el('span', { className: 'synoe-milestone-name', text: label }),
        el('span', { className: 'synoe-cond-meta', text: stateText }),
      ]);
    }),
  );
}

function renderTaskDetailPanel(task) {
  if (!task) {
    return el('aside', { className: 'synoe-detail-sticky synoe-section' }, [
      el('div', { className: 'synoe-section-header' }, [
        el('h2', { className: 'synoe-section-title', text: '任务详情' }),
      ]),
      el('div', { className: 'synoe-detail-empty', text: '点击左侧任意任务查看 Task → Attempt 时间线、真实作业号、工作树标识、用量与六项验收证据。' }),
    ]);
  }

  const msLabel = task.milestoneLabel || MILESTONE_LABELS[task.milestone] || '未提供';
  const deliveryText = task.deliveryMode === 'merged_and_reverified'
    ? '已合入并复验'
    : task.deliveryMode === 'artifact_exported'
      ? '补丁已交付'
      : '未交付';
  const staleBanner = task.stale
    ? el('div', { className: 'synoe-banner synoe-banner--offline', 'data-stale': 'true' }, [
        el('strong', { text: '⚠ 历史 / 待复验（证据过期 / stale）：' }),
        el('span', { text: task.staleReason || '候选摘要或基线已变化，旧验收证据已失效，请等待复验。' }),
      ])
    : null;

  const kvEntries = [
    ['逻辑任务 / Task ID', task.logicalTaskId || task.taskId || '未提供'],
    ['真实作业号 / Job ID', task.jobId || task.id || '未提供'],
    ['关联放行条件', task.conditionId || '未绑定'],
    ['尝试序号 / Attempt', task.attemptId || (task.attempt ? `#${task.attempt}` : '未提供')],
    ['工作树标识', task.worktreeId || '未提供'],
    ['基线 / Baseline', task.baselineCommit || '未提供'],
    ['候选摘要 / Digest', task.candidateDigest || '未提供'],
    ['模型 / 槽位', [task.model, task.slotId].filter(Boolean).join(' · ') || '未提供'],
    ['用量与费用', formatCost(task)],
    ['里程碑 / 交付', `${msLabel} · ${deliveryText}`],
    ['运行状态 / 时长', `${task.status || '未提供'} · ${fmtDuration(task.elapsedMs)}`],
    ['最近更新', fmtTime(task.updatedAtMs ?? task.updatedAt)],
  ];

  const files = Array.isArray(task.changedFiles) ? task.changedFiles : [];
  const timeline = Array.isArray(task.attemptTimeline) ? task.attemptTimeline : [];

  return el('aside', { className: 'synoe-detail-sticky synoe-section', 'data-panel': 'task-detail' }, [
    el('div', { className: 'synoe-section-header' }, [
      el('h2', { className: 'synoe-section-title', text: '任务详情' }),
      task.legacyId === '1a' ? makePill('旧批次 1a', 'synoe-pill--info') : null,
    ]),
    el('div', { className: 'synoe-section-body' }, [
      el('div', { className: 'synoe-cond-title', text: task.title || getTaskKey(task) }),
      task.reason ? el('div', { className: 'synoe-cond-meta', text: `说明：${task.reason}` }) : null,
      staleBanner,
      el(
        'div',
        { className: 'synoe-kv-grid' },
        kvEntries.map(([label, val]) =>
          el('div', { className: 'synoe-kv' }, [
            el('div', { className: 'synoe-kv-label', text: label }),
            el('div', { className: 'synoe-kv-val synoe-mono', text: String(val) }),
          ]),
        ),
      ),
      el('div', { className: 'synoe-subhead', text: '六项验收证据链' }),
      renderMilestoneChain(task),
      files.length > 0
        ? el('div', {}, [
            el('div', { className: 'synoe-subhead', text: '工作树变更文件' }),
            el(
              'ul',
              { className: 'synoe-file-list' },
              files.map((f) => el('li', { className: 'synoe-file-item synoe-mono', text: `${task.worktreeId || 'wt'} :: ${f}` })),
            ),
          ])
        : null,
      timeline.length > 0
        ? el('div', {}, [
            el('div', { className: 'synoe-subhead', text: 'Task → Attempt 时间线' }),
            el(
              'div',
              { className: 'synoe-timeline' },
              timeline.map((ev) =>
                el('div', { className: 'synoe-attempt-card' }, [
                  el('div', { className: 'synoe-pill-wrap' }, [
                    el('span', { className: 'synoe-mono', text: `${ev.attemptId || `att-${ev.attempt ?? 0}`} · seq ${ev.seq ?? 0}` }),
                    makePill(
                      ev.verified ? '已验证' : String(ev.status || '事件'),
                      ev.verified ? 'synoe-pill--ok' : 'synoe-pill--neutral',
                    ),
                  ]),
                  ev.candidateDigest
                    ? el('div', { className: 'synoe-cond-meta synoe-mono', text: `摘要：${ev.candidateDigest}` })
                    : null,
                  ev.reason ? el('div', { className: 'synoe-cond-meta', text: ev.reason }) : null,
                  el('div', { className: 'synoe-cond-meta synoe-mono', text: fmtTime(ev.timestampMs) }),
                ]),
              ),
            ),
          ])
        : null,
    ]),
  ]);
}

function renderTaskCard(task) {
  const key = getTaskKey(task);
  const selected = state.selectedTaskId === key;
  const fState = classifyTaskFilterStatus(task);
  const statusBadge = fState === 'running'
    ? makePill('运行中', 'synoe-pill--info', '◐')
    : fState === 'blocked'
      ? makePill('阻塞', 'synoe-pill--err', '■')
      : fState === 'delivered'
        ? makePill(task.deliveryLabel || '已交付', 'synoe-pill--ok', '✓')
        : fState === 'pending_acceptance'
          ? makePill('待验收', 'synoe-pill--warn', '▲')
          : makePill(String(task.status || '未知'), 'synoe-pill--neutral');

  const stalePill = task.stale
    ? makePill('历史 / 待复验（证据过期 / stale）', 'synoe-pill--warn', '⚠')
    : null;

  const deliveryPill =
    task.deliveryLabel && fState !== 'delivered'
      ? makePill(task.deliveryLabel, 'synoe-pill--info', '◇')
      : null;

  const miniDots = el(
    'div',
    { className: 'synoe-mini-chain', 'aria-label': '六项证据进度' },
    (Array.isArray(task.milestoneChain) && task.milestoneChain.length >= 6
      ? task.milestoneChain
      : MILESTONE_ORDER.map((id) => ({ id, reached: false, stale: Boolean(task.stale) }))
    ).map((step) =>
      el('span', {
        className: `synoe-mini-dot${step.reached ? ' is-reached' : ''}${step.stale ? ' is-stale' : ''}`,
        title: step.label || step.id,
      }),
    ),
  );

  return el(
    'div',
    {
      className: `synoe-task-card${selected ? ' is-selected' : ''}`,
      'data-task-id': key,
      tabindex: '0',
      role: 'button',
      onClick: () => {
        state.selectedTaskId = key;
        renderAll();
      },
      onKeydown: (e) => {
        if (e.key === 'Enter' || e.key === ' ') {
          e.preventDefault();
          state.selectedTaskId = key;
          renderAll();
        }
      },
    },
    [
      el('div', { className: 'synoe-task-top' }, [
        el('div', { className: 'synoe-task-title', text: task.title || key }),
        el('div', { className: 'synoe-pill-wrap' }, [stalePill, deliveryPill, statusBadge]),
      ]),
      el('div', { className: 'synoe-task-meta' }, [
        el('span', { className: 'synoe-mono', text: task.jobId || key }),
        task.conditionId ? el('span', { className: 'synoe-mono', text: task.conditionId }) : null,
        task.worktreeId ? el('span', { className: 'synoe-mono', text: task.worktreeId }) : null,
        el('span', { className: 'cost-cell', 'data-cost': 'true', text: formatCost(task) }),
      ]),
      miniDots,
    ],
  );
}

function renderWorkspaceSection(bound, unbound) {
  const filtered = filterBoundTasks(bound);
  const totalPages = Math.max(1, Math.ceil(filtered.length / PAGE_SIZE));
  if (state.page > totalPages) state.page = totalPages;
  if (state.page < 1) state.page = 1;
  const start = (state.page - 1) * PAGE_SIZE;
  const pageItems = filtered.slice(start, start + PAGE_SIZE);

  const selectedTask =
    [...bound, ...unbound].find((t) => getTaskKey(t) === state.selectedTaskId) ||
    pageItems[0] ||
    null;

  const filterTabs = [
    ['all', '全部'],
    ['running', '运行中'],
    ['blocked', '阻塞'],
    ['pending_acceptance', '待验收'],
    ['delivered', '已交付'],
  ];

  const searchInput = el('input', {
    type: 'search',
    className: 'synoe-select',
    placeholder: '搜索任务 / 条件 / 作业号...',
    'aria-label': '搜索任务',
    'data-filter': 'search',
    value: state.searchQuery,
    onInput: (e) => {
      state.searchQuery = e.target.value;
      state.page = 1;
      const caretPos = e.target.selectionStart;
      renderAll();
      const ref = document.querySelector('input[data-filter="search"]');
      if (ref) {
        ref.focus();
        if (typeof caretPos === 'number') ref.setSelectionRange(caretPos, caretPos);
      }
    },
  });

  const unboundBox = el(
    'details',
    {
      id: 'unbound-jobs',
      className: 'synoe-unbound-box unbound-jobs',
      'data-section': 'unbound',
      open: state.unboundOpen,
    },
    [
      el(
        'summary',
        {
          className: 'synoe-unbound-head',
          onClick: (e) => {
            e.preventDefault();
            state.unboundOpen = !state.unboundOpen;
            renderAll();
          },
        },
        [
          el('span', { text: `${state.unboundOpen ? '▾' : '▸'} 未绑定 / 隔离作业（不计入阶段进度）` }),
          makePill(String(unbound.length), 'synoe-pill--neutral'),
        ],
      ),
      el(
        'div',
        { className: 'synoe-unbound-body' },
        unbound.length === 0
          ? [el('div', { className: 'synoe-cond-meta', text: '当前无未绑定作业。' })]
          : unbound.slice(0, 50).map(renderTaskCard),
      ),
    ],
  );

  const listPane = el('section', { className: 'synoe-section', 'data-panel': 'execution' }, [
    el('div', { className: 'synoe-section-header' }, [
      el('h2', { className: 'synoe-section-title', text: `当前执行（已绑定 ${filtered.length}）` }),
      el('div', { className: 'synoe-pill-wrap' }, [searchInput]),
    ]),
    el('div', { className: 'synoe-section-body' }, [
      el(
        'div',
        { className: 'synoe-tabs', role: 'tablist', 'aria-label': '执行状态筛选' },
        filterTabs.map(([id, label]) =>
          el('button', {
            type: 'button',
            className: `synoe-tab-btn${state.statusFilter === id ? ' is-active' : ''}`,
            'data-status-filter': id,
            text: label,
            onClick: () => {
              state.statusFilter = id;
              state.page = 1;
              renderAll();
            },
          }),
        ),
      ),
      pageItems.length === 0
        ? el('div', { className: 'synoe-detail-empty', text: '当前筛选下无绑定任务。' })
        : el('div', { className: 'synoe-task-list' }, pageItems.map(renderTaskCard)),
      el('div', { className: 'synoe-pagination' }, [
        el('span', { className: 'synoe-cond-meta synoe-mono', text: `第 ${state.page} / ${totalPages} 页 · 共 ${filtered.length} 条` }),
        el('div', { className: 'synoe-page-actions' }, [
          el('button', {
            type: 'button',
            className: 'synoe-btn',
            'data-page': 'prev',
            disabled: state.page <= 1,
            text: '上一页',
            onClick: () => {
              if (state.page > 1) {
                state.page -= 1;
                renderAll();
              }
            },
          }),
          el('button', {
            type: 'button',
            className: 'synoe-btn',
            'data-page': 'next',
            disabled: state.page >= totalPages,
            text: '下一页',
            onClick: () => {
              if (state.page < totalPages) {
                state.page += 1;
                renderAll();
              }
            },
          }),
        ]),
      ]),
      unboundBox,
    ]),
  ]);

  return el('div', { className: 'synoe-workspace-grid' }, [listPane, renderTaskDetailPanel(selectedTask)]);
}

function renderProgressView(snap) {
  const host = document.getElementById('synoe-progress-view');
  if (!host) return;
  const { bound, unbound } = getNormalizedTasks(snap);
  const buckets = getNeedsMeBuckets(snap, [...bound, ...unbound]);
  const needsMeTotal = NEEDS_ME_ORDER.reduce((acc, k) => acc + (buckets[k]?.length || 0), 0);

  host.replaceChildren(
    el('main', { className: 'synoe-main', 'data-panel': 'progress' }, [
      ...renderBanners(snap),
      renderSummaryCards(snap, bound, unbound, needsMeTotal),
      renderRoadmapSection(snap),
      renderNeedsMeSection(buckets, needsMeTotal),
      renderWorkspaceSection(bound, unbound),
    ]),
  );
}

function injectDocAnnotations(snap) {
  // Remove old annotations before refreshing so updates stay idempotent
  for (const old of document.querySelectorAll('.synoe-doc-annot')) {
    old.remove();
  }
  const phases = getPhases(snap);
  const sec19 = document.getElementById('sec19');
  if (sec19) {
    const annot = el('div', { className: 'synoe-doc-annot' }, [
      el('div', { className: 'synoe-doc-annot-head' }, [
        el('strong', { text: '实时阶段进度关联（点击返回筛选后的看板）' }),
        el('span', { className: 'synoe-mono', text: `已通过阶段数 ${snap?.summary?.passedPhasesCount ?? snap?.passedPhasesCount ?? 0} / 7` }),
      ]),
      el(
        'div',
        { className: 'synoe-doc-annot-pills' },
        phases.map((p) => {
          const pid = phaseDisplayId(p);
          const unrefined = isPhaseUnrefined(p);
          const text = unrefined
            ? `Phase ${pid} · 范围待细化`
            : `Phase ${pid} · ${p.numerator ?? p.verifiedCount ?? 0}/${p.denominator ?? p.totalCount ?? 0}`;
          return el('button', {
            type: 'button',
            className: 'synoe-doc-phase-btn',
            text,
            onClick: () => {
              state.highlightedPhaseId = pid;
              state.expandedPhases.add(pid);
              state.expandedPhases.add(`phase-${pid}`);
              switchView('progress');
            },
          });
        }),
      ),
    ]);
    sec19.insertAdjacentElement('afterend', annot);
  }

  const sec12 = document.getElementById('sec12');
  if (sec12) {
    const staleCount = snap?.summary?.staleEvidenceCount ?? 0;
    const annot = el('div', { className: 'synoe-doc-annot' }, [
      el('div', { className: 'synoe-doc-annot-head' }, [
        el('strong', { text: '独立验收证据摘要' }),
        makePill(`过期证据 ${staleCount}`, staleCount > 0 ? 'synoe-pill--warn' : 'synoe-pill--ok'),
      ]),
      el('div', { className: 'synoe-doc-annot-summary', text: '补丁已交付（artifact_exported）与已合入并复验（merged_and_reverified）分别计数；候选摘要或基线变化时旧证据标为历史 / 待复验。' }),
    ]);
    sec12.insertAdjacentElement('afterend', annot);
  }

  const mappedChapters = [
    ['sec8', '状态契约章节已映射至 Task → Attempt 时间线与事件去重规则'],
    ['sec10', '实时性章节已映射至 SSE 推送延迟与心跳/业务进展分离统计'],
    ['sec18', '存量代码章节仅按显式授权范围关联（旧批次 1a 仅关联 G-0C-STOP-NO-NEW-DISPATCH）'],
    ['sec20', '研发组织章节已映射至只读观察边界与 Codex 独立验收待办'],
  ];
  for (const [id, msg] of mappedChapters) {
    const h = document.getElementById(id);
    if (!h) continue;
    const annot = el('div', { className: 'synoe-doc-annot' }, [
      el('div', { className: 'synoe-doc-annot-summary', text: `进度关联：${msg}` }),
    ]);
    h.insertAdjacentElement('afterend', annot);
  }
}

function updateViewVisibility() {
  const progEl = document.getElementById('synoe-progress-view');
  const docEl = document.getElementById('synoe-doc-view');
  if (progEl) progEl.classList.toggle('synoe-hidden', state.view !== 'progress');
  if (docEl) docEl.classList.toggle('synoe-hidden', state.view !== 'architecture');
}

function switchView(nextView, anchorId = null) {
  if (state.view === 'progress') {
    state.progressScrollY = window.scrollY;
  } else {
    state.docScrollY = window.scrollY;
  }
  state.view = nextView === 'architecture' ? 'architecture' : 'progress';
  updateViewVisibility();
  renderTopbar(getActiveSnapshot());
  if (state.view === 'architecture') {
    if (anchorId) {
      const target = document.getElementById(anchorId);
      if (target) target.scrollIntoView({ behavior: 'auto', block: 'start' });
    } else {
      window.scrollTo({ top: state.docScrollY, behavior: 'auto' });
    }
  } else {
    if (/^#(sec\d+|home)$/i.test(window.location.hash)) {
      window.history.replaceState(null, '', `${window.location.pathname}${window.location.search}`);
    }
    window.scrollTo({ top: state.progressScrollY, behavior: 'auto' });
  }
}

function jumpToDocAnchor(anchorId) {
  switchView('architecture', anchorId);
  if (anchorId && window.location.hash !== `#${anchorId}`) {
    window.history.replaceState(null, '', `#${anchorId}`);
  }
}

async function toggleDemoMode() {
  if (!state.demoMode && !state.demoSnapshot) {
    if (!isFileProtocol()) {
      try {
        const res = await fetch(`${state.apiBase}/api/demo`);
        if (res.ok) state.demoSnapshot = await res.json();
      } catch {
        // Fallback to embedded demo snapshot below
      }
    }
    if (!state.demoSnapshot) {
      state.demoSnapshot = readJsonScript('synoe-demo-snapshot');
    }
  }
  state.demoMode = !state.demoMode;
  state.page = 1;
  renderAll();
}

function renderAll() {
  const scrollX = window.scrollX;
  const scrollY = window.scrollY;
  const snap = getActiveSnapshot();
  renderTopbar(snap);
  renderProgressView(snap);
  injectDocAnnotations(snap);
  updateViewVisibility();
  // Preserve scroll position on incremental updates
  window.scrollTo(scrollX, scrollY);
}

function applyIncomingSnapshot(payload) {
  if (!payload || typeof payload !== 'object') return;
  const next = payload.snapshot && typeof payload.snapshot === 'object' ? payload.snapshot : payload;
  if (next && typeof next === 'object') {
    state.realSnapshot = next;
    state.connectionOverride = null;
    if (!state.demoMode) renderAll();
  }
}

async function fetchSnapshot() {
  if (isFileProtocol()) return;
  try {
    const res = await fetch(`${state.apiBase}/api/snapshot`, { cache: 'no-store' });
    if (!res.ok) {
      state.connectionOverride = 'stale';
      renderTopbar(getActiveSnapshot());
      return;
    }
    const data = await res.json();
    applyIncomingSnapshot(data);
  } catch {
    state.connectionOverride = 'disconnected';
    renderTopbar(getActiveSnapshot());
  }
}

function connectSse() {
  if (isFileProtocol() || typeof EventSource !== 'function') return;
  if (state.eventSource) {
    try { state.eventSource.close(); } catch { /* ignore */ }
    state.eventSource = null;
  }
  const qs = state.lastEventId ? `?since=${encodeURIComponent(state.lastEventId)}` : '';
  const es = new EventSource(`${state.apiBase}/api/events${qs}`);
  state.eventSource = es;

  const handleMsg = (ev) => {
    if (ev.lastEventId) state.lastEventId = String(ev.lastEventId);
    if (!ev.data) return;
    try {
      const parsed = JSON.parse(ev.data);
      if (parsed && parsed.type === 'resync') {
        fetchSnapshot();
      } else {
        applyIncomingSnapshot(parsed);
      }
    } catch {
      // Ignore malformed heartbeat payload
    }
  };

  es.addEventListener('snapshot', handleMsg);
  es.addEventListener('update', handleMsg);
  es.addEventListener('message', handleMsg);
  es.addEventListener('resync', () => { fetchSnapshot(); });
  es.addEventListener('error', () => {
    if (!state.demoMode) {
      state.connectionOverride = 'stale';
      renderTopbar(getActiveSnapshot());
    }
  });
}

function handleHashChange() {
  const hash = window.location.hash.replace(/^#/, '');
  if (/^sec\d+$/i.test(hash) || hash === 'home') {
    switchView('architecture', hash);
  }
}

function bootstrap() {
  const app = document.getElementById('synoe-app');
  if (!app) return;
  state.mode = app.getAttribute('data-mode') || (window.location.protocol === 'file:' ? 'offline' : 'live');
  state.apiBase = (app.getAttribute('data-api-base') || '').replace(/\/+$/, '');
  state.realSnapshot = readJsonScript('synoe-initial-snapshot') || {};
  state.demoSnapshot = readJsonScript('synoe-demo-snapshot');

  const initialHash = window.location.hash.replace(/^#/, '');
  if (/^sec\d+$/i.test(initialHash)) {
    state.view = 'architecture';
  }
  window.addEventListener('hashchange', handleHashChange);

  renderAll();
  if (state.view === 'architecture' && initialHash) {
    const target = document.getElementById(initialHash);
    if (target) target.scrollIntoView({ behavior: 'auto', block: 'start' });
  }

  if (!isFileProtocol()) {
    fetchSnapshot();
    connectSse();
  }
}

if (document.readyState === 'loading') {
  document.addEventListener('DOMContentLoaded', bootstrap, { once: true });
} else {
  bootstrap();
}
