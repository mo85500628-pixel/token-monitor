// Core API bridge, shared state, formatters, navigation, and inspector drawer
export const callbacks = {
  loadData: async () => {},
  render: () => {},
  loadSettings: async () => {},
  openQuickClassifyDrawer: async () => {},
};

const UI_VERSION = '5.2.0';
const VIEW_TITLES = {
  overview: '概览',
  activity: '热力图与趋势',
  breakdown: '模型与项目',
  gateway: '网关与遥测',
  'gateway-shield': '三层省钱引擎',
  ecosystem: 'MCP · Hooks 联动',
  sessions: '会话与归因',
  xray: '黑匣子与 X-Ray',
  finops: '降本雷达与沙盘',
  roi: 'Git 真实 ROI',
  wrapped: 'AI 编程战报',
  tools: '9router 与数据导出',
  settings: '偏好设置',
};

const VIEW_GROUPS = {
  activity: [
    { id: 'activity', label: '热力图与趋势' },
    { id: 'breakdown', label: '模型与项目' },
  ],
  gateway: [
    { id: 'gateway', label: '网关与遥测' },
    { id: 'gateway-shield', label: '三层省钱引擎' },
    { id: 'ecosystem', label: 'MCP · Hooks 联动' },
  ],
  sessions: [
    { id: 'sessions', label: '会话与归因' },
    { id: 'xray', label: '黑匣子与 X-Ray' },
  ],
  finops: [
    { id: 'finops', label: '降本雷达与沙盘' },
    { id: 'roi', label: 'Git 真实 ROI' },
  ],
  wrapped: [
    { id: 'wrapped', label: 'AI 编程战报' },
    { id: 'tools', label: '9router 与数据导出' },
  ],
};

const VIEW_PARENT = {};
for (const [parent, tabs] of Object.entries(VIEW_GROUPS)) {
  for (const t of tabs) VIEW_PARENT[t.id] = parent;
}

const tauriInvoke = window.__TAURI__?.core?.invoke || null;
const tauriListen = window.__TAURI__?.event?.listen || null;
const hasTauri = typeof tauriInvoke === 'function';

async function fetchJson(url, method = 'GET', body = undefined) {
  const opts = { method, cache: 'no-store' };
  if (body !== undefined) {
    opts.headers = { 'Content-Type': 'application/json' };
    opts.body = JSON.stringify(body);
  }
  const res = await fetch(url, opts);
  const data = await res.json().catch(() => ({}));
  if (!res.ok && data.ok === undefined) return { ok: false, error: 'HTTP ' + res.status };
  return data;
}

async function safeInvoke(cmd, args = {}) {
  try {
    return await tauriInvoke(cmd, args);
  } catch (err) {
    return { ok: false, error: typeof err === 'string' ? err : (err?.message || String(err)) };
  }
}

const api = {
  getData: force => hasTauri ? tauriInvoke('cmd_get_data', { force: Boolean(force) }) : fetch('/api/data' + (force ? '?refresh=1' : ''), { cache: 'no-store' }).then(r => { if (!r.ok) throw new Error('HTTP ' + r.status); return r.json(); }),
  rebuildIndex: () => hasTauri ? safeInvoke('cmd_rebuild_index') : fetch('/api/data?refresh=1', { cache: 'no-store' }).then(r => r.json()),
  getDay: date => hasTauri ? safeInvoke('cmd_get_day', { date }) : fetchJson(`/api/day?date=${encodeURIComponent(date)}`),
  saveNote: (date, note) => hasTauri ? safeInvoke('cmd_save_note', { date, note }) : fetchJson('/api/notes', 'POST', { date, note }),
  analyzeSession: id => hasTauri ? safeInvoke('cmd_session_analysis', { id }) : fetchJson(`/api/session-analysis?id=${encodeURIComponent(id)}`),
  simulateWhatIf: (windowDays, sourceModelFilter, maxContextTokens, targetModel) =>
    hasTauri
      ? safeInvoke('cmd_simulate_what_if', { windowDays, sourceModelFilter, maxContextTokens, targetModel })
      : Promise.resolve({ ok: false, error: '请在桌面端运行 SQLite 省钱沙盘' }),
  finopsRadar: (windowDays = 30) =>
    hasTauri
      ? safeInvoke('cmd_finops_radar', { windowDays })
      : Promise.resolve({ ok: false, error: '请在原生桌面端运行同模型降本雷达' }),
  getConfig: () => hasTauri ? safeInvoke('cmd_get_config') : fetchJson('/api/config'),
  saveConfig: patch => hasTauri ? safeInvoke('cmd_save_config', { patch }) : fetchJson('/api/config', 'POST', patch),
  setAutoStart: enabled => hasTauri ? safeInvoke('cmd_set_autostart', { enabled: Boolean(enabled) }) : fetchJson('/api/autostart', 'POST', { enabled: Boolean(enabled) }),
  addProvider: payload => hasTauri ? safeInvoke('cmd_add_provider', { payload }) : fetchJson('/api/providers', 'POST', payload),
  deleteProvider: id => hasTauri ? safeInvoke('cmd_delete_provider', { id }) : fetchJson(`/api/providers?id=${encodeURIComponent(id)}`, 'DELETE'),
  addModel: payload => hasTauri ? safeInvoke('cmd_add_model', { payload }) : fetchJson('/api/providers/models', 'POST', payload),
  mergeDefaultCatalog: () => hasTauri ? safeInvoke('cmd_merge_default_catalog') : Promise.resolve({ ok: false, error: '需在原生桌面端合并默认模型库' }),
  saveSource: payload => hasTauri ? safeInvoke('cmd_save_source', { payload }) : fetchJson('/api/sources', 'POST', payload),
  deleteSource: id => hasTauri ? safeInvoke('cmd_delete_source', { id }) : fetchJson(`/api/sources?id=${encodeURIComponent(id)}`, 'DELETE'),
  setBalanceKey: (groupId, balanceProvider, baseUrl, apiKey) =>
    hasTauri
      ? safeInvoke('cmd_set_balance_key', { groupId, balanceProvider, baseUrl, apiKey })
      : Promise.resolve({ ok: false, error: '需在原生桌面端使用 Windows DPAPI 加密存储密钥' }),
  refreshBalances: (groupId = null) =>
    hasTauri
      ? safeInvoke('cmd_refresh_balances', { groupId })
      : Promise.resolve({ ok: false, error: '需在原生桌面端联网查询余额' }),
  exportData: (format, dimension, redact) => safeInvoke('cmd_export_data', { format, dimension: dimension || null, redact: Boolean(redact) }),
  exportPricing: () => hasTauri ? safeInvoke('cmd_export_pricing') : Promise.resolve({ ok: false, error: '需在原生桌面端导出费率' }),
  importPricing: jsonText => hasTauri ? safeInvoke('cmd_import_pricing', { jsonText }) : Promise.resolve({ ok: false, error: '需在原生桌面端导入费率' }),
  toggleHud: (visible = null) => safeInvoke('cmd_toggle_hud', { visible }),
  setAppearance: mode => hasTauri ? safeInvoke('cmd_set_appearance', { mode }) : Promise.resolve({ ok: true }),
  pickFolder: () => hasTauri ? safeInvoke('cmd_pick_folder') : Promise.resolve({ ok: false, path: '' }),
  checkUpdate: (updateUrl = '') => hasTauri ? safeInvoke('cmd_check_update', { updateUrl: updateUrl || null }) : Promise.resolve({ ok: false, error: '需在原生桌面端检查更新' }),
  downloadAndApplyUpdate: (updateUrl = '') => hasTauri ? safeInvoke('cmd_download_and_apply_update', { updateUrl: updateUrl || null }) : Promise.resolve({ ok: false, error: '需在原生桌面端执行更新' }),
  rollbackUpdate: () => hasTauri ? safeInvoke('cmd_rollback_update') : Promise.resolve({ ok: false, error: '需在原生桌面端执行回滚' }),
  previewOnlinePricing: (source = 'openrouter', customUrl = '', includeAll = false) =>
    hasTauri ? safeInvoke('cmd_preview_online_pricing', { source, customUrl, includeAll }) : Promise.resolve({ ok: false, error: '需在原生桌面端同步在线费率' }),
  applyOnlinePricing: (items = [], sourceLabel = 'online') =>
    hasTauri ? safeInvoke('cmd_apply_online_pricing', { items, sourceLabel }) : Promise.resolve({ ok: false, error: '需在原生桌面端应用费率' }),
  rollbackOnlinePricing: () =>
    hasTauri ? safeInvoke('cmd_rollback_online_pricing') : Promise.resolve({ ok: false, error: '需在原生桌面端回滚费率' }),
  saveQuotaWindows: (groupId, windows) =>
    hasTauri ? safeInvoke('cmd_save_quota_windows', { groupId, windows }) : Promise.resolve({ ok: false, error: '需在原生桌面端保存滚动配额' }),
  resetBalanceBaseline: groupId =>
    hasTauri ? safeInvoke('cmd_reset_balance_baseline', { groupId }) : Promise.resolve({ ok: false, error: '需在原生桌面端重设基线' }),
  applyBalanceCalibration: (groupId, factor) =>
    hasTauri ? safeInvoke('cmd_apply_balance_calibration', { groupId, factor }) : Promise.resolve({ ok: false, error: '需在原生桌面端应用校准' }),
  sessionXray: id =>
    hasTauri ? safeInvoke('cmd_session_xray', { id }) : Promise.resolve({ ok: false, error: '需在原生桌面端运行会话 X-Ray' }),
  globalXray: (windowDays = 30) =>
    hasTauri ? safeInvoke('cmd_global_xray', { windowDays }) : Promise.resolve({ ok: false, error: '需在原生桌面端运行全局 X-Ray' }),
  searchBlackbox: (query = '', tool = '', project = '', onlyErrors = false, windowDays = 90, limit = 40) =>
    hasTauri ? safeInvoke('cmd_search_blackbox', { query, tool, project, onlyErrors, windowDays, limit }) : Promise.resolve({ ok: false, error: '需在原生桌面端检索黑匣子' }),
  gitRoi: (windowDays = 30, refresh = false) =>
    hasTauri ? safeInvoke('cmd_git_roi', { windowDays, refresh }) : Promise.resolve({ ok: false, error: '需在原生桌面端分析 Git ROI' }),
  linkGitRepo: (project, repoPath) =>
    hasTauri ? safeInvoke('cmd_link_git_repo', { project, repoPath }) : Promise.resolve({ ok: false, error: '需在原生桌面端绑定仓库' }),
  getEcosystemConfigs: () =>
    hasTauri ? safeInvoke('cmd_get_ecosystem_configs') : Promise.resolve({ ok: false, error: '需在原生桌面端生成配置' }),
  installClaudeIntegration: (enableStatusline = true, enableHooks = true) =>
    hasTauri ? safeInvoke('cmd_install_claude_integration', { enableStatusline, enableHooks }) : Promise.resolve({ ok: false, error: '需在原生桌面端写入配置' }),
  generateOptimization: (project = '', windowDays = 30) =>
    hasTauri ? safeInvoke('cmd_generate_optimization', { project, windowDays }) : Promise.resolve({ ok: false, error: '需在原生桌面端生成优化方案' }),
  discoverWslSources: () =>
    hasTauri ? safeInvoke('cmd_discover_wsl_sources') : Promise.resolve({ ok: false, error: '需在原生桌面端探测 WSL2' }),
  addWslSources: sources =>
    hasTauri ? safeInvoke('cmd_add_wsl_sources', { sources }) : Promise.resolve({ ok: false, error: '需在原生桌面端接入 WSL2' }),
  getSyncStatus: () =>
    hasTauri ? safeInvoke('cmd_get_sync_status') : Promise.resolve({ ok: false, error: '需在原生桌面端管理多机同步' }),
  saveSyncConfig: payload =>
    hasTauri ? safeInvoke('cmd_save_sync_config', { payload }) : Promise.resolve({ ok: false, error: '需在原生桌面端保存同步配置' }),
  runSyncNow: () =>
    hasTauri ? safeInvoke('cmd_run_sync_now') : Promise.resolve({ ok: false, error: '需在原生桌面端执行同步' }),
  getDataForDevice: deviceId =>
    hasTauri ? safeInvoke('cmd_get_data_for_device', { deviceId }) : Promise.resolve(null),
  gatewayStatus: () =>
    hasTauri ? safeInvoke('cmd_gateway_status') : Promise.resolve({ running: false, metrics: {}, config: { upstreams: [] }, recentEvents: [] }),
  gatewayStart: () =>
    hasTauri ? safeInvoke('cmd_gateway_start') : Promise.resolve({ ok: false, error: '需在原生桌面端启动本地网关' }),
  gatewayStop: () =>
    hasTauri ? safeInvoke('cmd_gateway_stop') : Promise.resolve({ ok: false, error: '需在原生桌面端停止本地网关' }),
  gatewaySaveConfig: config =>
    hasTauri ? safeInvoke('cmd_gateway_save_config', { config }) : Promise.resolve({ ok: false, error: '需在原生桌面端保存网关配置' }),
  gatewayResetBreaker: () =>
    hasTauri ? safeInvoke('cmd_gateway_reset_breaker') : Promise.resolve({ ok: false }),
  gatewayProbeUpstream: upstream =>
    hasTauri ? safeInvoke('cmd_gateway_probe_upstream', { upstream }) : Promise.resolve({ ok: false, error: '需在原生桌面端测速' }),
  gatewayProbeHeadroom: (baseUrl = 'http://127.0.0.1:8787') =>
    hasTauri ? safeInvoke('cmd_gateway_probe_headroom', { baseUrl }) : Promise.resolve({ ok: false, error: '需在原生桌面端探测 Headroom' }),
  gatewayOffloadStats: () =>
    hasTauri ? safeInvoke('cmd_gateway_offload_stats') : Promise.resolve({ ok: true, dir: 'data/offload', fileCount: 0, totalBytes: 0 }),
  gatewayClearOffloads: () =>
    hasTauri ? safeInvoke('cmd_gateway_clear_offloads') : Promise.resolve({ ok: false, error: '需在原生桌面端清理暂存原件' }),
  listPlugins: () =>
    hasTauri ? safeInvoke('cmd_list_plugins') : Promise.resolve({ ok: true, plugins: [], presets: [], dir: 'adapters' }),
  sniffPlugin: (sampleJsonl, toolName = '') =>
    hasTauri ? safeInvoke('cmd_sniff_plugin', { sampleJsonl, toolName }) : Promise.resolve({ ok: false, error: '需在原生桌面端自动识别' }),
  savePlugin: plugin =>
    hasTauri ? safeInvoke('cmd_save_plugin', { plugin }) : Promise.resolve({ ok: false, error: '需在原生桌面端保存插件' }),
  deletePlugin: id =>
    hasTauri ? safeInvoke('cmd_delete_plugin', { id }) : Promise.resolve({ ok: false, error: '需在原生桌面端删除插件' }),
  testPlugin: (plugin, sampleJsonl) =>
    hasTauri ? safeInvoke('cmd_test_plugin', { plugin, sampleJsonl }) : Promise.resolve({ ok: false, error: '需在原生桌面端测试插件' }),
  getAlertConfig: () =>
    hasTauri ? safeInvoke('cmd_get_alert_config') : Promise.resolve({ ok: false }),
  saveAlertConfig: config =>
    hasTauri ? safeInvoke('cmd_save_alert_config', { config }) : Promise.resolve({ ok: false, error: '需在原生桌面端保存告警配置' }),
  testAlertWebhook: config =>
    hasTauri ? safeInvoke('cmd_test_alert_webhook', { config }) : Promise.resolve({ ok: false, error: '需在原生桌面端发送测试消息' }),
  getWrappedStats: (period = 'month', redact = false) =>
    hasTauri ? safeInvoke('cmd_get_wrapped_stats', { period, redact: Boolean(redact) }) : Promise.resolve({ ok: false }),
  getPlatformInfo: () =>
    hasTauri ? safeInvoke('cmd_get_platform_info') : Promise.resolve({ os: 'web', secretBackend: 'none' }),
};

let state = { data: null, activeView: 'overview', simInitialized: false };


function renderSubtabBar(view) {
  const bar = document.getElementById('subtabBar');
  if (!bar) return;
  const parent = VIEW_PARENT[view] || view;
  const tabs = VIEW_GROUPS[parent];
  if (!tabs || tabs.length <= 1) {
    bar.style.display = 'none';
    bar.innerHTML = '';
    return;
  }
  bar.style.display = 'inline-flex';
  bar.innerHTML = tabs
    .map(t => `<button type="button" class="subtab-btn${t.id === view ? ' active' : ''}" data-subview="${esc(t.id)}">${esc(t.label)}</button>`)
    .join('');
}

document.getElementById('subtabBar')?.addEventListener('click', e => {
  const btn = e.target.closest('button[data-subview]');
  if (btn) switchView(btn.dataset.subview);
});

// Navigation
function switchView(view) {
  if (!VIEW_TITLES[view]) return;
  state.activeView = view;
  const parent = VIEW_PARENT[view] || view;
  document.querySelectorAll('.nav-item[data-view]').forEach(x => x.classList.toggle('active', x.dataset.view === parent));
  renderSubtabBar(view);
  document.querySelectorAll('.view').forEach(x => x.classList.toggle('active', x.id === 'view-' + view));
  document.getElementById('pageTitle').textContent = VIEW_TITLES[view] || view;
  if (view === 'settings') callbacks.loadSettings();
  if (typeof callbacks.onViewSwitch === 'function') callbacks.onViewSwitch(view);
  if (view === 'finops' && !state.simInitialized && state.data) {
    state.simInitialized = true;
    runSimulator();
  }
}

document.getElementById('navMenu').addEventListener('click', e => {
  const btn = e.target.closest('.nav-item[data-view]');
  if (btn) switchView(btn.dataset.view);
});

// Formatters
function fmtTokens(n) {
  n = Number(n) || 0;
  if (n >= 1e9) return (n / 1e9).toFixed(2) + 'B';
  if (n >= 1e6) return (n / 1e6).toFixed(2) + 'M';
  if (n >= 1e3) return (n / 1e3).toFixed(1) + 'K';
  return String(Math.round(n));
}
const fmtTok = fmtTokens;
function fmtNum(n) { return Math.round(Number(n) || 0).toLocaleString('en-US'); }
function fmtCny(n) { return '¥' + (Number(n) || 0).toFixed(2); }
function esc(s) { return String(s ?? '').replace(/[&<>"']/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c])); }

// Tooltip
const tipEl = document.getElementById('tip');
function showTip(e, html) {
  tipEl.innerHTML = html;
  tipEl.style.display = 'block';
  const x = Math.min(window.innerWidth - tipEl.offsetWidth - 12, e.clientX + 12);
  const y = Math.min(window.innerHeight - tipEl.offsetHeight - 12, e.clientY + 12);
  tipEl.style.left = Math.max(8, x) + 'px';
  tipEl.style.top = Math.max(8, y) + 'px';
}
function hideTip() { tipEl.style.display = 'none'; }

// Inspector Drawer
const inspector = document.getElementById('inspector');
const backdrop = document.getElementById('inspectorBackdrop');
function openInspector(title, html) {
  document.getElementById('inspectorTitle').textContent = title;
  document.getElementById('inspectorBody').innerHTML = html;
  inspector.classList.add('open');
  backdrop.classList.add('open');
}
function closeInspector() {
  inspector.classList.remove('open');
  backdrop.classList.remove('open');
}
document.getElementById('inspectorClose').addEventListener('click', closeInspector);
backdrop.addEventListener('click', closeInspector);
document.addEventListener('keydown', e => { if (e.key === 'Escape') closeInspector(); });

async function inspectDay(date) {
  openInspector(`${date} 每日明细`, '<div class="empty">加载中…</div>');
  try {
    const d = await api.getDay(date);
    if (!d.ok) throw new Error(d.error || '加载失败');
    const modelsHtml = (d.models || []).length
      ? d.models.map(m => `<tr><td class="mono">${esc(m.model)}</td><td>${fmtTokens(m.tokens)}</td><td>${fmtCny(m.costCny)}</td><td>${m.requests}</td></tr>`).join('')
      : '<tr><td colspan="4" class="empty">当日无模型记录</td></tr>';
    const html = `
      <div class="kpi-grid" style="grid-template-columns:1fr 1fr;margin:0">
        <div class="card" style="padding:14px"><div class="card-title">当日 Token</div><div class="kpi-val num" style="font-size:22px">${fmtTokens(d.totals.totalTokens)}</div><div class="kpi-sub"><span>请求 ${d.totals.requests}</span></div></div>
        <div class="card" style="padding:14px"><div class="card-title">估算费用</div><div class="kpi-val num" style="font-size:22px">${fmtCny(d.totals.costCny)}</div><div class="kpi-sub"><span>缓存读取 ${fmtTokens(d.totals.cacheRead)}</span></div></div>
      </div>
      <div class="card" style="padding:14px">
        <div class="card-title" style="margin-bottom:8px"><span>当日备注</span></div>
        <div class="note-row">
          <input id="dayNoteInput" type="text" maxlength="200" placeholder="记录今天的工作内容…" value="${esc(d.note || '')}">
          <button class="btn primary" id="saveDayNote">保存</button>
        </div>
      </div>
      <div class="table-card">
        <table>
          <thead><tr><th>模型</th><th>Token</th><th>费用</th><th>请求</th></tr></thead>
          <tbody>${modelsHtml}</tbody>
        </table>
      </div>`;
    openInspector(`${date} 每日明细`, html);
    document.getElementById('saveDayNote')?.addEventListener('click', async () => {
      const val = document.getElementById('dayNoteInput').value.trim();
      const r = await api.saveNote(date, val);
      if (r.ok) {
        document.getElementById('saveDayNote').textContent = '已保存';
        if (!hasTauri) callbacks.loadData(false);
      }
    });
  } catch (err) {
    openInspector(`${date} 每日明细`, `<div class="empty">${esc(err.message)}</div>`);
  }
}

function getSessionMeta(sessionId, fallback = {}) {
  const m = state.data?.sessionMeta?.[sessionId] || {};
  const rawTitle = (m.title || fallback.title || '').trim();
  const project = (m.project || fallback.project || '').trim();
  const tool = (m.tool || fallback.tool || '').trim();
  const lastActive = (m.lastActive || fallback.lastActive || '').trim();
  const shortId = String(sessionId || '').replace(/^session_/, '').slice(0, 10);
  const displayTitle = rawTitle || (project ? `${project} · #${shortId}` : String(sessionId || '').slice(0, 26));
  return { title: rawTitle, displayTitle, project, tool, lastActive, shortId };
}

function renderSessionCellHtml(sessionId, fallback = {}) {
  const info = getSessionMeta(sessionId, fallback);
  const subParts = [];
  if (info.tool) subParts.push(`<span class="tag info" style="font-size:10px;padding:1px 5px">${esc(info.tool)}</span>`);
  if (info.project) subParts.push(`<span style="color:var(--fg-secondary);font-weight:500">${esc(info.project)}</span>`);
  if (info.lastActive) subParts.push(`<span>${esc(info.lastActive)}</span>`);
  if (fallback.extra) subParts.push(`<span>${esc(fallback.extra)}</span>`);
  subParts.push(`<span class="mono" style="opacity:.75">#${esc(info.shortId)}</span>`);
  return `
    <div class="sess-cell-title" title="${esc(info.title || sessionId)}">${esc(info.displayTitle)}</div>
    <div style="display:flex;align-items:center;gap:6px;flex-wrap:wrap;margin-top:3px;font-size:11px;color:var(--fg-tertiary)" title="${esc(sessionId)}">${subParts.join('<span style="opacity:.45">·</span>')}</div>`;
}

async function inspectSession(sessionId) {
  const meta = getSessionMeta(sessionId);
  openInspector(meta.title ? meta.title.slice(0, 28) : `会话归因与 X-Ray · ${meta.shortId}`, '<div class="empty">正在查询 SQLite 账本与上下文瀑布图…</div>');
  try {
    const [d, xr] = await Promise.all([
      api.analyzeSession(sessionId),
      api.sessionXray(sessionId).catch(() => ({ ok: false })),
    ]);
    if (!d.ok) throw new Error(d.error || '暂无账本数据');
    const causesHtml = (d.causes || []).length
      ? d.causes.slice(0, 8).map(c => `<div class="card" style="padding:10px 12px;display:flex;justify-content:space-between;align-items:center"><span>${esc(c.detail)}</span><span class="tag ${c.type === 'burst' ? 'warn' : 'critical'}">${fmtTokens(c.tokens)}</span></div>`).join('')
      : '<div style="font-size:12px;color:var(--fg-tertiary)">未检测到突增或大上下文缓存失效</div>';
    const modelsHtml = (d.models || []).map(m => `<tr><td class="mono">${esc(m.model)}</td><td>${fmtTokens(m.tokens)}</td><td>${fmtCny(m.costCny)}</td><td>${m.requests}</td></tr>`).join('');

    const resolvedProj = meta.project || xr?.project || '';
    const resolvedTool = meta.tool || xr?.tool || '';
    const firstPrompt = (xr?.firstUserPrompt || meta.title || '').trim();
    const previewMsgs = (xr?.messages || []).slice(-10);
    const previewHtml = previewMsgs.length
      ? `<div style="display:flex;flex-direction:column;gap:6px;max-height:200px;overflow:auto;margin-top:8px">${previewMsgs.map(m => {
          const badge = m.role === 'retry'
            ? '<span class="tag warn" style="font-size:10px;padding:1px 5px">RETRY</span>'
            : ((m.hasError || m.role === 'error')
              ? '<span class="tag critical" style="font-size:10px;padding:1px 5px">ERR</span>'
              : (m.role === 'user'
                ? '<span class="tag info" style="font-size:10px;padding:1px 5px">USER</span>'
                : '<span class="tag pass" style="font-size:10px;padding:1px 5px">AI</span>'));
          return `<div style="padding:6px 8px;border-radius:8px;background:var(--surface-subtle);font-size:11.5px;line-height:1.45;word-break:break-word">${badge} <span style="color:var(--fg-secondary)">${esc((m.preview || '').replace(/\s+/g, ' ').slice(0, 180))}</span></div>`;
        }).join('')}</div>`
      : '';
    const summaryCardHtml = `
      <div class="card" style="padding:12px 14px">
        <div style="display:flex;justify-content:space-between;align-items:center;gap:8px;flex-wrap:wrap;margin-bottom:6px">
          <div style="display:flex;align-items:center;gap:6px;flex-wrap:wrap">
            ${resolvedTool ? `<span class="tag info">${esc(resolvedTool)}</span>` : ''}
            ${resolvedProj ? `<b>${esc(resolvedProj)}</b>` : ''}
            ${meta.lastActive ? `<span style="font-size:11px;color:var(--fg-tertiary)">${esc(meta.lastActive)}</span>` : ''}
          </div>
          <span class="mono" style="font-size:10.5px;color:var(--fg-tertiary)" title="${esc(sessionId)}">${esc(sessionId.slice(0, 22))}</span>
        </div>
        ${firstPrompt ? `<div style="font-size:12.5px;line-height:1.5;color:var(--fg-primary)"><span style="color:var(--fg-tertiary);font-size:11px">首条提问：</span>${esc(firstPrompt.slice(0, 220))}</div>` : '<div style="font-size:12px;color:var(--fg-tertiary)">该会话暂无已索引对话正文</div>'}
        ${previewHtml}
      </div>`;

    let xrayHtml = '';
    if (xr?.ok) {
      const xs = xr.summary || {};
      const wf = xr.waterfall || [];
      const maxCtx = Math.max(1, ...wf.map(w => w.contextTokens || 0));
      const reworkHtml = (xr.reworkLoops || []).length
        ? `<div class="card" style="padding:10px 12px;border-color:rgba(255,69,58,.35);background:rgba(255,69,58,.07);font-size:12px">
            <b>🔁 检测到 ${xr.reworkLoops.length} 段连续报错返工循环</b>（共 ${xs.reworkTurns} 轮，约浪费 <b style="color:var(--red)">${fmtCny(xs.reworkCostCny)}</b> / 占比 ${xs.reworkPercent}%）
           </div>`
        : '';
      const subHtml = (xr.subagents || []).length
        ? `<div style="font-size:12px;font-weight:600;color:var(--fg-secondary)">子 Agent 会话 (${xr.subagents.length})</div>
           <div style="display:flex;flex-direction:column;gap:6px">${xr.subagents.map(sa => `
             <div class="card clickable" data-sub-sess="${esc(sa.session)}" style="padding:8px 10px;display:flex;justify-content:space-between;cursor:pointer;font-size:12px">
               <span class="mono">${esc(getSessionMeta(sa.session).displayTitle)}</span>
               <span class="num">${fmtTokens(sa.totalTokens)} · ${fmtCny(sa.costCny)}</span>
             </div>`).join('')}</div>`
        : '';
      const wfRows = wf.slice(-24).map(w => {
        const ctx = w.contextTokens || 0;
        const barW = Math.max(4, Math.round((ctx / maxCtx) * 100));
        const crPct = ctx > 0 ? Math.round(((w.cacheRead || 0) / ctx) * 100) : 0;
        const cwPct = ctx > 0 ? Math.round(((w.cacheWrite || 0) / ctx) * 100) : 0;
        const inPct = Math.max(0, 100 - crPct - cwPct);
        const deltaStr = w.contextDelta > 5000 ? `<span style="color:var(--orange)">+${fmtTokens(w.contextDelta)}</span>` : (w.contextDelta < -5000 ? `<span style="color:var(--green)">${fmtTokens(w.contextDelta)}</span>` : '');
        const tierBadge = w.pricingTier ? `<span class="tag warn" style="font-size:10px;padding:1px 5px">${esc(w.pricingTier)}</span>` : '';
        const culpritsHtml = (w.culprits || []).length
          ? `<div style="display:flex;gap:4px;flex-wrap:wrap;margin-top:4px">${w.culprits.map(c => `<span class="status-chip" style="padding:1px 6px;font-size:10.5px;${c.isError ? 'color:var(--red);border-color:rgba(255,69,58,.35)' : ''}">${c.mcpServer ? esc(c.mcpServer) + ':' : ''}${esc(c.toolName)} +${fmtTokens(c.estTokens)}${c.isError ? ' ⚠' : ''}</span>`).join('')}</div>`
          : '';
        return `
          <div style="padding:7px 0;border-bottom:1px solid var(--border)">
            <div style="display:flex;justify-content:space-between;align-items:center;font-size:11.5px;margin-bottom:4px;gap:6px">
              <span class="num"><b>#${w.turn}</b> · ${fmtTokens(ctx)} ${deltaStr} ${tierBadge} ${w.hasError ? '<span class="tag critical" style="font-size:10px;padding:1px 5px">ERR</span>' : ''}</span>
              <span class="num" style="color:var(--fg-secondary)">缓存 ${w.cacheHitRate}% · ${fmtCny(w.costCny)}</span>
            </div>
            <div style="height:7px;border-radius:99px;background:var(--surface-subtle);overflow:hidden">
              <div style="width:${barW}%;height:100%;display:flex;border-radius:inherit;overflow:hidden">
                <i style="width:${crPct}%;background:var(--green)"></i>
                <i style="width:${inPct}%;background:var(--accent)"></i>
                <i style="width:${cwPct}%;background:var(--purple)"></i>
              </div>
            </div>
            ${culpritsHtml}
          </div>`;
      }).join('');

      const topToolsHtml = (xr.topTools || []).length
        ? `<div class="table-card"><table><thead><tr><th>吞金工具 / MCP</th><th>次数</th><th>注入估算</th><th>报错</th></tr></thead><tbody>${xr.topTools.slice(0, 8).map(t => `<tr><td class="mono">${t.mcpServer ? esc(t.mcpServer) + ':' : ''}${esc(t.toolName)}</td><td>${t.calls}</td><td><b>${fmtTokens(t.estTokens)}</b></td><td>${t.errors}</td></tr>`).join('')}</tbody></table></div>`
        : '';

      xrayHtml = `
        ${reworkHtml}
        ${subHtml}
        <div style="display:flex;justify-content:space-between;align-items:center">
          <span style="font-size:12px;font-weight:600;color:var(--fg-secondary)">上下文膨胀瀑布图（绿=缓存命中 · 蓝=新输入 · 紫=写缓存）</span>
          <span style="font-size:11px;color:var(--fg-tertiary)">峰值 ${fmtTokens(xs.peakContextTokens || 0)}</span>
        </div>
        <div class="card" style="padding:8px 12px;max-height:280px;overflow:auto">${wfRows || '<div class="empty">暂无轮次时间线</div>'}</div>
        ${topToolsHtml}`;
    }

    const headerTitle = (firstPrompt || meta.displayTitle).slice(0, 32);
    openInspector(headerTitle, `
      ${summaryCardHtml}
      <div class="kpi-grid" style="grid-template-columns:1fr 1fr;margin:0">
        <div class="card" style="padding:14px"><div class="card-title">总 Token</div><div class="kpi-val num" style="font-size:22px">${fmtTokens(d.totals.tokens)}</div><div class="kpi-sub"><span>请求 ${d.totals.requests}</span></div></div>
        <div class="card" style="padding:14px"><div class="card-title">会话费用</div><div class="kpi-val num" style="font-size:22px">${fmtCny(d.totals.costCny)}</div><div class="kpi-sub"><span>SQLite v4 账本</span></div></div>
      </div>
      ${xrayHtml}
      <div style="font-size:12px;font-weight:600;color:var(--fg-secondary)">归因诊断</div>
      ${causesHtml}
      <div class="table-card">
        <table><thead><tr><th>模型</th><th>Token</th><th>费用</th><th>请求</th></tr></thead><tbody>${modelsHtml}</tbody></table>
      </div>`);
    document.querySelectorAll('[data-sub-sess]').forEach(el => {
      el.addEventListener('click', () => inspectSession(el.dataset.subSess));
    });
  } catch (err) {
    openInspector(`会话归因`, `<div class="empty">${esc(err.message)}</div>`);
  }
}


export {
  UI_VERSION,
  VIEW_TITLES,
  VIEW_GROUPS,
  VIEW_PARENT,
  tauriInvoke,
  tauriListen,
  hasTauri,
  fetchJson,
  safeInvoke,
  api,
  state,
  switchView,
  fmtTokens,
  fmtTok,
  fmtNum,
  fmtCny,
  esc,
  showTip,
  hideTip,
  openInspector,
  closeInspector,
  inspectDay,
  inspectSession,
  getSessionMeta,
  renderSessionCellHtml,
};
