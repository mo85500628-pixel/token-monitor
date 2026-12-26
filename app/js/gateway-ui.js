import { api, esc, fmtNum, fmtCny } from './core.js';

let gwConfigCache = null;
let gwPollTimer = null;
let pluginTemplateCache = null;
let pluginPresetsCache = [];

function setGwMsg(text, isErr = false) {
  const el = document.getElementById('gwStatusMsg');
  if (!el) return;
  el.textContent = text;
  el.style.color = isErr ? 'var(--red)' : 'var(--green)';
}

function copyText(text, label) {
  navigator.clipboard?.writeText(text).then(() => {
    setGwMsg(`已复制 ${label}`);
  }).catch(() => {
    setGwMsg(`复制失败，请手动复制：${text}`, true);
  });
}

function renderUpstreamsEditor(upstreams) {
  const tbody = document.getElementById('gwUpstreamsBody');
  if (!tbody) return;
  if (!upstreams || !upstreams.length) {
    tbody.innerHTML = '<tr><td colspan="8" style="text-align:center;color:var(--fg-tertiary);padding:16px">暂未配置上游渠道，点击「+ 添加上游」接入 OpenAI / Anthropic / Gemini / 9router</td></tr>';
    return;
  }
  tbody.innerHTML = upstreams.map((u, idx) => `
    <tr data-up-idx="${idx}">
      <td><input type="checkbox" class="gw-up-enabled" ${u.enabled !== false ? 'checked' : ''}></td>
      <td><input type="text" class="setting-input gw-up-name" style="width:100px" value="${esc(u.name || '')}" placeholder="渠道名"></td>
      <td>
        <select class="setting-select gw-up-proto" style="width:96px">
          <option value="openai" ${u.protocol === 'openai' ? 'selected' : ''}>OpenAI</option>
          <option value="anthropic" ${u.protocol === 'anthropic' ? 'selected' : ''}>Anthropic</option>
          <option value="gemini" ${u.protocol === 'gemini' ? 'selected' : ''}>Gemini</option>
        </select>
      </td>
      <td><input type="text" class="setting-input gw-up-match" style="width:120px" value="${esc(u.modelMatch || '')}" placeholder="留空通配，如 claude"></td>
      <td><input type="text" class="setting-input gw-up-url" style="width:190px" value="${esc(u.baseUrl || '')}" placeholder="https://api.openai.com/v1"></td>
      <td><input type="password" class="setting-input gw-up-key" style="width:118px" value="${u.hasApiKey ? '••••••••' : ''}" placeholder="留空透传客户端Key" autocomplete="off"></td>
      <td><input type="number" class="setting-input gw-up-prio" style="width:56px" value="${Number(u.priority ?? (idx + 1) * 10)}"></td>
      <td>
        <div style="display:flex;align-items:center;gap:6px;white-space:nowrap">
          <button class="btn ghost gw-up-probe" style="height:26px;padding:0 8px;font-size:11.5px">测速</button>
          <button class="btn ghost gw-up-del" style="height:26px;padding:0 8px;font-size:11.5px;color:var(--red)">删除</button>
        </div>
        <div class="gw-up-probe-res mono" style="font-size:10.5px;color:var(--fg-tertiary);margin-top:2px"></div>
      </td>
    </tr>
  `).join('');
}

function collectSingleUpstreamFromRow(tr, idx) {
  const prev = gwConfigCache || { upstreams: [] };
  const old = prev.upstreams?.[Number(tr.dataset.upIdx)] || {};
  return {
    id: old.id || `up-${Date.now()}-${idx}`,
    enabled: tr.querySelector('.gw-up-enabled')?.checked ?? true,
    name: (tr.querySelector('.gw-up-name')?.value || '').trim() || `上游 ${idx + 1}`,
    protocol: tr.querySelector('.gw-up-proto')?.value || 'openai',
    baseUrl: (tr.querySelector('.gw-up-url')?.value || '').trim(),
    apiKey: (tr.querySelector('.gw-up-key')?.value || '').trim(),
    apiKeyEnc: '',
    modelMatch: (tr.querySelector('.gw-up-match')?.value || '').trim(),
    priority: Number(tr.querySelector('.gw-up-prio')?.value || 10),
  };
}

function fmtBytes(b) {
  b = Number(b) || 0;
  if (b >= 1024 * 1024) return (b / (1024 * 1024)).toFixed(2) + ' MB';
  if (b >= 1024) return (b / 1024).toFixed(1) + ' KB';
  return b + ' B';
}

function setShieldMsg(text, isErr = false) {
  const el = document.getElementById('shieldStatusMsg');
  if (!el) return;
  el.textContent = text;
  el.style.color = isErr ? 'var(--red)' : 'var(--green)';
}

function updateAuxRoutingBadge() {
  const badge = document.getElementById('shAuxActiveBadge');
  if (!badge) return;
  const enabled = Boolean(document.getElementById('shAuxEnabled')?.checked);
  const target = (document.getElementById('shAuxTargetModel')?.value || '').trim();
  if (!enabled) {
    badge.textContent = '已关闭';
    badge.className = 'badge';
  } else if (!target) {
    badge.textContent = '未填目标模型 · 未生效';
    badge.className = 'badge orange';
  } else {
    badge.textContent = `已生效 → ${target}`;
    badge.className = 'badge green';
  }
}

function collectGatewayConfigFromDom() {
  const rows = Array.from(document.querySelectorAll('#gwUpstreamsBody tr[data-up-idx]'));
  const upstreams = rows.length
    ? rows.map((tr, idx) => collectSingleUpstreamFromRow(tr, idx))
    : ((gwConfigCache?.upstreams || []).map(u => ({
        id: u.id,
        enabled: u.enabled !== false,
        name: u.name,
        protocol: u.protocol,
        baseUrl: u.baseUrl,
        apiKey: '',
        apiKeyEnc: '',
        modelMatch: u.modelMatch || '',
        priority: Number(u.priority ?? 10),
      })));

  return {
    autoStart: Boolean(document.getElementById('gwAutoStart')?.checked),
    host: (document.getElementById('gwHost')?.value || '127.0.0.1').trim(),
    port: Number(document.getElementById('gwPort')?.value || 8641),
    requireLocalAuth: Boolean(document.getElementById('gwRequireLocalAuth')?.checked),
    localAuthToken: (document.getElementById('gwLocalAuthToken')?.value || '').trim(),
    localAuthTokenEnc: '',
    upstreams,
    circuitBreaker: {
      enabled: Boolean(document.getElementById('gwCbEnabled')?.checked),
      maxSessionCostCny: Number(document.getElementById('gwCbSessionCap')?.value || 0),
      maxDailyCostCny: Number(document.getElementById('gwCbDailyCap')?.value || 0),
      maxRepeatRequests: Number(document.getElementById('gwCbRepeat')?.value || 0),
      maxContextTokens: Number(document.getElementById('gwCbMaxCtx')?.value || 0),
    },
    autoRouting: {
      enabled: Boolean(document.getElementById('gwRouteEnabled')?.checked),
      shortPromptMaxChars: Number(document.getElementById('gwRouteMaxChars')?.value || 400),
      shortPromptTargetModel: (document.getElementById('gwRouteTargetModel')?.value || '').trim(),
      failoverOn4295xx: Boolean(document.getElementById('gwRouteFailover')?.checked),
      budgetDowngradeEnabled: Boolean(document.getElementById('gwBudgetRouteEnabled')?.checked),
      budgetDowngradeThresholdPct: Number(document.getElementById('gwBudgetRoutePct')?.value || 80),
      budgetDowngradeSourceMatch: (document.getElementById('gwBudgetRouteMatch')?.value || '').trim(),
      budgetDowngradeTargetModel: (document.getElementById('gwBudgetRouteTarget')?.value || '').trim(),
    },
    shield: {
      cacheGuard: {
        enabled: Boolean(document.getElementById('shCacheEnabled')?.checked ?? true),
        stabilizeTools: Boolean(document.getElementById('shCacheTools')?.checked ?? true),
        injectAnthropicCacheControl: Boolean(document.getElementById('shCacheAnthropic')?.checked ?? true),
        detectPrefixDrift: Boolean(document.getElementById('shCacheDrift')?.checked ?? true),
      },
      offload: {
        mode: document.getElementById('shOffloadMode')?.value || 'balanced',
        minBytes: Number(document.getElementById('shOffloadMinBytes')?.value || 3072),
        saveOriginalFile: Boolean(document.getElementById('shOffloadSaveFile')?.checked ?? true),
        retentionHours: Number(document.getElementById('shOffloadTtl')?.value || 24),
        skipSourceCode: Boolean(document.getElementById('shOffloadSkipCode')?.checked ?? true),
        largeCodeMinBytes: Math.max(0, Number(document.getElementById('shOffloadLargeCodeBytes')?.value ?? 24576)),
        redactSecrets: Boolean(document.getElementById('shOffloadRedactSecrets')?.checked ?? true),
        maxStorageMb: Math.max(0, Number(document.getElementById('shOffloadMaxMb')?.value ?? 200)),
      },
      auxRouting: {
        enabled: Boolean(document.getElementById('shAuxEnabled')?.checked),
        targetModel: (document.getElementById('shAuxTargetModel')?.value || '').trim(),
        maxPromptChars: Number(document.getElementById('shAuxMaxChars')?.value || 2400),
        lockFlagshipWhenToolsPresent: Boolean(document.getElementById('shAuxLockTools')?.checked ?? true),
        intentKeywords: (document.getElementById('shAuxKeywords')?.value || '').trim(),
      },
      headroom: {
        enabled: Boolean(document.getElementById('shHeadroomEnabled')?.checked),
        baseUrl: (document.getElementById('shHeadroomUrl')?.value || 'http://127.0.0.1:8787').trim(),
        failOpen: Boolean(document.getElementById('shHeadroomFailOpen')?.checked ?? true),
      },
    },
  };
}

function renderGatewayStatus(st, hydrateForm = false) {
  if (!st) return;
  const running = Boolean(st.running);
  const badge = document.getElementById('gwStateBadge');
  if (badge) {
    badge.textContent = running ? `运行中 · ${st.address}` : `已停止 · ${st.address || '127.0.0.1:8641'}`;
    badge.className = running ? 'badge green' : 'badge';
  }
  const btnToggle = document.getElementById('btnGwToggle');
  if (btnToggle) {
    btnToggle.textContent = running ? '停止网关' : '启动本地网关';
    btnToggle.className = running ? 'btn' : 'btn primary';
  }
  const navPill = document.getElementById('navGwStatus');
  if (navPill) {
    navPill.textContent = running ? 'ON' : 'OFF';
    navPill.style.color = running ? 'var(--green)' : '';
  }

  const m = st.metrics || {};
  const kpiEl = document.getElementById('gwKpiGrid');
  if (kpiEl) {
    kpiEl.innerHTML = `
      <div class="kpi"><div class="kpi-label">网关总请求 / 熔断拦截</div><div class="kpi-val num">${fmtNum(m.totalRequests || 0)} <span style="font-size:14px;color:var(--red)">/ ${m.blockedRequests || 0}</span></div><div class="kpi-sub">累计估算 ${fmtCny(m.totalCostCny || 0)}</div></div>
      <div class="kpi"><div class="kpi-label">中位首字延迟 (TTFT)</div><div class="kpi-val num">${m.medianTtftMs || 0} ms</div><div class="kpi-sub">流式首帧到达实时采样</div></div>
      <div class="kpi"><div class="kpi-label">平均吐字速度 (TPS)</div><div class="kpi-val num">${m.avgTps || 0} <span style="font-size:13px">tok/s</span></div><div class="kpi-sub">429/5xx 异常 ${m.error4295xxCount || 0} 次</div></div>
      <div class="kpi"><div class="kpi-label">智能路由 / 辅助分流 / 故障转移</div><div class="kpi-val num">${m.autoRoutedCount || 0} / ${m.auxRoutedCount || 0} / ${m.failoverCount || 0}</div><div class="kpi-sub">累计综合已省 <b style="color:var(--green)">${fmtCny(m.totalCombinedSavingsCny ?? m.estimatedSavingsCny ?? 0)}</b> · 漂移 ${m.cacheDriftCount || 0}</div></div>
    `;
  }

  const shKpi = document.getElementById('shieldKpiGrid');
  if (shKpi) {
    const rereadPct = Number(m.offloadReReadRatePct ?? 0);
    const rereadColor = rereadPct > 5 ? 'var(--orange)' : 'var(--green)';
    shKpi.innerHTML = `
      <div class="kpi"><div class="kpi-label">综合节省金额（缓存折算）</div><div class="kpi-val num" style="color:var(--green)">${fmtCny(m.totalCombinedSavingsCny ?? m.estimatedSavingsCny ?? 0)}</div><div class="kpi-sub">路由 ${fmtCny(m.estimatedSavingsCny || 0)} · 首次非缓存 ${fmtCny(m.offloadFreshSavingsCny || 0)} · 后续缓存价 ${fmtCny(m.offloadReplaySavingsCny || 0)}</div><div class="kpi-sub" style="font-size:10.5px;color:var(--fg-tertiary);margin-top:2px">口径说明：节省 Tokens 按中英加权字符数估算</div></div>
      <div class="kpi"><div class="kpi-label">缓存保活 / 漂移定位</div><div class="kpi-val num">${m.toolsStabilizedCount || 0} / ${m.anthropicBreakpointsCount || 0} <span style="font-size:14px;color:${(m.cacheDriftCount || 0) > 0 ? 'var(--orange)' : 'var(--fg-tertiary)'}">/ ${m.cacheDriftCount || 0}</span></div><div class="kpi-sub">已检tools ${m.toolsCheckedCount || 0} · 漂移 sys:${m.driftSystemCount || 0} tools:${m.driftToolsCount || 0} hist:${m.driftHistoryCount || 0}</div></div>
      <div class="kpi"><div class="kpi-label">原件落盘 / 回放 / 回读率</div><div class="kpi-val num">${m.offloadCount || 0} / ${m.offloadReplayedCount || 0} <span style="font-size:14px;color:${rereadColor}">· ${rereadPct}%</span></div><div class="kpi-sub">估算防膨胀 ${fmtNum(m.offloadTokensSaved || 0)} Tokens（首次 ${fmtNum(m.offloadFreshTokensSaved || 0)} + 回放 ${fmtNum(m.offloadReplayTokensSaved || 0)}）· 回读 ${m.offloadReReadCount || 0} 次</div><div class="kpi-sub" style="font-size:10.5px;color:var(--fg-tertiary);margin-top:2px">口径说明：回读率排除 ls/glob/rm 与 .summary.txt，仅计真实读取具体 offload-*.txt</div></div>
      <div class="kpi"><div class="kpi-label">辅助意图分流 / 预算降级</div><div class="kpi-val num">${m.auxRoutedCount || 0} / ${m.budgetDowngradedCount || 0}</div><div class="kpi-sub">带工具与技术追问自动锁死旗舰模型</div></div>
    `;
  }

  const ep = st.endpoints || {};
  const epEl = document.getElementById('gwEndpointsBox');
  if (epEl) {
    epEl.innerHTML = [
      ['OpenAI Base URL', ep.openai || 'http://127.0.0.1:8641/v1'],
      ['Anthropic Base URL', ep.anthropic || 'http://127.0.0.1:8641'],
      ['Gemini Base URL', ep.gemini || 'http://127.0.0.1:8641/v1beta'],
    ].map(([label, url]) => `
      <div style="display:flex;align-items:center;justify-content:space-between;gap:10px;padding:6px 0;border-bottom:1px solid var(--border)">
        <div><b style="font-size:12.5px">${label}</b> <span class="mono" style="margin-left:8px;color:var(--fg-secondary);font-size:12px">${esc(url)}</span></div>
        <button class="btn ghost gw-copy-ep" data-copy="${esc(url)}" data-label="${esc(label)}" style="height:24px;padding:0 10px;font-size:11.5px">复制</button>
      </div>
    `).join('');
  }

  if (hydrateForm && st.config) {
    gwConfigCache = st.config;
    const c = st.config;
    const setVal = (id, v) => { const el = document.getElementById(id); if (el) el.value = v; };
    const setChk = (id, v) => { const el = document.getElementById(id); if (el) el.checked = Boolean(v); };
    setChk('gwAutoStart', c.autoStart);
    setVal('gwHost', c.host || '127.0.0.1');
    setVal('gwPort', c.port || 8641);
    setChk('gwRequireLocalAuth', c.requireLocalAuth);
    const tokInput = document.getElementById('gwLocalAuthToken');
    if (tokInput) tokInput.value = '';
    const maskHint = document.getElementById('gwLocalAuthMaskHint');
    if (maskHint) {
      maskHint.textContent = c.hasLocalAuthToken
        ? `已配置：${c.localAuthTokenMasked || '••••••••'}（留空保持不变）`
        : '未设置令牌';
    }
    const cb = c.circuitBreaker || {};
    setChk('gwCbEnabled', cb.enabled !== false);
    setVal('gwCbSessionCap', cb.maxSessionCostCny ?? 50);
    setVal('gwCbDailyCap', cb.maxDailyCostCny ?? 200);
    setVal('gwCbRepeat', cb.maxRepeatRequests ?? 5);
    setVal('gwCbMaxCtx', cb.maxContextTokens ?? 0);
    const ar = c.autoRouting || {};
    setChk('gwRouteEnabled', ar.enabled);
    setVal('gwRouteMaxChars', ar.shortPromptMaxChars ?? 400);
    setVal('gwRouteTargetModel', ar.shortPromptTargetModel || '');
    setChk('gwRouteFailover', ar.failoverOn4295xx !== false);
    setChk('gwBudgetRouteEnabled', ar.budgetDowngradeEnabled);
    setVal('gwBudgetRoutePct', ar.budgetDowngradeThresholdPct ?? 80);
    setVal('gwBudgetRouteMatch', ar.budgetDowngradeSourceMatch || '');
    setVal('gwBudgetRouteTarget', ar.budgetDowngradeTargetModel || '');
    const sh = c.shield || {};
    const cg = sh.cacheGuard || {};
    setChk('shCacheEnabled', cg.enabled !== false);
    setChk('shCacheTools', cg.stabilizeTools !== false);
    setChk('shCacheAnthropic', cg.injectAnthropicCacheControl !== false);
    setChk('shCacheDrift', cg.detectPrefixDrift !== false);
    const ol = sh.offload || {};
    setVal('shOffloadMode', ol.mode || 'balanced');
    setVal('shOffloadMinBytes', ol.minBytes ?? 3072);
    setChk('shOffloadSaveFile', ol.saveOriginalFile !== false);
    const ttlEl = document.getElementById('shOffloadTtl');
    if (ttlEl) {
      const ttlVal = String(ol.retentionHours ?? 24);
      const hasOpt = Array.from(ttlEl.options || []).some(o => o.value === ttlVal);
      ttlEl.value = hasOpt ? ttlVal : '24';
    }
    setChk('shOffloadSkipCode', ol.skipSourceCode !== false);
    setVal('shOffloadLargeCodeBytes', ol.largeCodeMinBytes ?? 24576);
    setChk('shOffloadRedactSecrets', ol.redactSecrets !== false);
    setVal('shOffloadMaxMb', ol.maxStorageMb ?? 200);
    const ax = sh.auxRouting || {};
    setChk('shAuxEnabled', ax.enabled);
    setChk('shAuxLockTools', ax.lockFlagshipWhenToolsPresent !== false);
    setVal('shAuxMaxChars', ax.maxPromptChars ?? 2400);
    setVal('shAuxTargetModel', ax.targetModel || '');
    setVal('shAuxKeywords', ax.intentKeywords || 'commit message,git commit,translate,翻译,润色,总结,summarize,解释一下,explain,format,格式化,起个标题,title');
    const hr = sh.headroom || {};
    setChk('shHeadroomEnabled', hr.enabled);
    setVal('shHeadroomUrl', hr.baseUrl || 'http://127.0.0.1:8787');
    setChk('shHeadroomFailOpen', hr.failOpen !== false);
    updateAuxRoutingBadge();
    renderUpstreamsEditor(c.upstreams || []);
  }

  const lbBody = document.getElementById('gwLeaderboardBody');
  if (lbBody) {
    const rows = st.leaderboard || [];
    if (!rows.length) {
      lbBody.innerHTML = '<tr><td colspan="8" style="text-align:center;color:var(--fg-tertiary);padding:16px">暂无性能采样数据。通过本地网关转发请求后将自动生成各渠道 TTFT、TPS 与稳定率榜单。</td></tr>';
    } else {
      lbBody.innerHTML = rows.map(r => {
        const errColor = (r.error4295xxRate || 0) > 5 ? 'var(--red)' : 'var(--fg-secondary)';
        return `<tr>
          <td><b>${esc(r.upstream)}</b></td>
          <td class="mono">${esc(r.model)}</td>
          <td class="num">${fmtNum(r.requests || 0)}</td>
          <td class="num" style="color:${(r.successRate || 0) >= 95 ? 'var(--green)' : 'var(--orange)'}">${r.successRate ?? 0}%</td>
          <td class="num" style="color:${errColor}">${r.error4295xxRate ?? 0}%</td>
          <td class="num">${r.medianTtftMs || 0}ms / ${r.p95TtftMs || 0}ms</td>
          <td class="num">${r.avgTps || 0} t/s</td>
          <td class="num">${fmtNum(r.totalTokens || 0)} / ${fmtCny(r.totalCostCny || 0)}</td>
        </tr>`;
      }).join('');
    }
  }

  const evBody = document.getElementById('gwEventsBody');
  if (evBody) {
    const events = st.recentEvents || [];
    if (!events.length) {
      evBody.innerHTML = '<tr><td colspan="8" style="text-align:center;color:var(--fg-tertiary);padding:20px">暂无网关流量。将 Cursor / Windsurf / Cherry Studio / Python 脚本的 Base URL 指向本地网关即可实时观测与控费。</td></tr>';
    } else {
      evBody.innerHTML = events.map(ev => {
        const dt = new Date(ev.timestampMs);
        const ts = `${String(dt.getHours()).padStart(2, '0')}:${String(dt.getMinutes()).padStart(2, '0')}:${String(dt.getSeconds()).padStart(2, '0')}`;
        const routeLabel = ev.routeReason === 'budget_downgrade'
          ? '预算降级'
          : (ev.routeReason === 'aux_intent' ? '辅助分流' : '短指令降级');
        const saveTag = ev.savedCostCny > 0 ? ` <span style="color:var(--green);font-size:10.5px">省 ${fmtCny(ev.savedCostCny)}</span>` : '';
        const offloadTag = ev.tokensSavedOffload > 0 ? ` <span class="badge green" style="font-size:10px">落盘省 ${fmtNum(ev.tokensSavedOffload)}</span>` : '';
        const driftTag = ev.cacheDriftDetected ? ` <span class="badge orange" style="font-size:10px" title="${esc(ev.cacheDriftReason || '')}">漂移: ${esc(ev.cacheDriftReason || 'unknown')}</span>` : '';
        const rereadTag = ev.offloadRereadCount > 0 ? ` <span class="badge orange" style="font-size:10px">回读 ${ev.offloadRereadCount}</span>` : '';
        const detailHtml = Array.isArray(ev.offloadDetails) && ev.offloadDetails.length
          ? `<details style="margin-top:3px;font-size:10.5px;color:var(--fg-tertiary)"><summary style="cursor:pointer">护盾明细 (${ev.offloadDetails.length})</summary><div class="mono" style="padding:3px 6px;background:rgba(0,0,0,.18);border-radius:4px;margin-top:2px">${ev.offloadDetails.map(d => esc(d)).join('<br>')}</div></details>`
          : '';
        const modelHtml = (ev.routedFrom
          ? `<span class="mono">${esc(ev.model)}</span> <span class="badge" style="font-size:10px">${routeLabel} ← ${esc(ev.routedFrom)}</span>${saveTag}${offloadTag}${rereadTag}${driftTag}`
          : `<span class="mono">${esc(ev.model)}</span>${offloadTag}${rereadTag}${driftTag}`) + detailHtml;
        const statusCls = ev.blocked ? 'red' : (ev.status >= 400 ? 'orange' : 'green');
        const note = ev.blocked
          ? `<span style="color:var(--red)">${esc(ev.blockReason)}</span>`
          : (ev.failoverUsed ? '<span class="badge orange">已故障转移</span>' : esc(ev.upstream));
        return `<tr>
          <td class="mono">${ts}</td>
          <td>${esc(ev.protocol)}</td>
          <td>${modelHtml}</td>
          <td>${note}</td>
          <td><span class="badge ${statusCls}">${ev.status}</span></td>
          <td class="num">${ev.ttftMs}ms / ${ev.tps}t/s</td>
          <td class="num">${fmtNum((ev.inputTokens || 0) + (ev.outputTokens || 0) + (ev.cacheReadTokens || 0))}</td>
          <td class="num">${fmtCny(ev.costCny || 0)}</td>
        </tr>`;
      }).join('');
    }
  }
}

async function refreshOffloadStats() {
  const hint = document.getElementById('shOffloadDirHint');
  if (!hint) return;
  const r = await api.gatewayOffloadStats();
  if (r?.ok) {
    hint.textContent = `${r.dir || 'data/offload'} · ${r.fileCount || 0} 个文件 · ${fmtBytes(r.totalBytes || 0)}`;
  }
}

async function refreshGateway(hydrateForm = false) {
  const st = await api.gatewayStatus();
  renderGatewayStatus(st, hydrateForm);
  if (hydrateForm) refreshOffloadStats();
}

// -------- Declarative Adapter Plugins Manager (in Settings) --------
async function loadPluginsPanel() {
  const wrap = document.getElementById('settingsPluginsList');
  if (!wrap) return;
  const res = await api.listPlugins();
  if (!res?.ok) return;
  pluginTemplateCache = res.template || null;
  pluginPresetsCache = Array.isArray(res.presets) ? res.presets : [];
  const presetSel = document.getElementById('pluginPresetSelect');
  if (presetSel) {
    presetSel.innerHTML = '<option value="">选择内置工具预设…</option>' +
      pluginPresetsCache.map(p => `<option value="${esc(p.id)}">${esc(p.name)}</option>`).join('');
  }
  const dirEl = document.getElementById('pluginsDirHint');
  if (dirEl) dirEl.textContent = `插件目录：${res.dir || 'adapters/'}`;
  const list = res.plugins || [];
  if (!list.length) {
    wrap.innerHTML = '<div style="padding:12px 0;color:var(--fg-tertiary);font-size:12.5px">尚未安装声明式插件。点击「加载示例模板」即可编写 JSON 规则，零代码接入任意 AI 工具日志。</div>';
    return;
  }
  wrap.innerHTML = list.map(p => `
    <div class="setting-row" style="padding:10px 0">
      <div class="setting-label">
        <b>${esc(p.name)} <span class="badge">${esc(p.tool)}</span> ${p.enabled ? '<span class="badge green">已启用</span>' : '<span class="badge">已禁用</span>'}</b>
        <span class="mono">${esc(p.root)} (${esc(p.fileExtension || '.jsonl')})</span>
      </div>
      <div style="display:flex;gap:6px">
        <button class="btn ghost plugin-edit-btn" data-pid="${esc(p.id)}" style="height:28px;font-size:12px">编辑</button>
        <button class="btn ghost plugin-del-btn" data-pid="${esc(p.id)}" style="height:28px;font-size:12px;color:var(--red)">删除</button>
      </div>
    </div>
  `).join('');
  wrap.querySelectorAll('.plugin-edit-btn').forEach(btn => {
    btn.addEventListener('click', () => {
      const target = list.find(x => x.id === btn.dataset.pid);
      if (target) {
        const ed = document.getElementById('pluginJsonEditor');
        if (ed) ed.value = JSON.stringify(target, null, 2);
      }
    });
  });
  wrap.querySelectorAll('.plugin-del-btn').forEach(btn => {
    btn.addEventListener('click', async () => {
      if (!confirm(`确定删除插件 ${btn.dataset.pid}？`)) return;
      await api.deletePlugin(btn.dataset.pid);
      await loadPluginsPanel();
    });
  });
}

export function initGatewayAndPluginsUi() {
  document.getElementById('btnGwToggle')?.addEventListener('click', async () => {
    const st = await api.gatewayStatus();
    if (st?.running) {
      const r = await api.gatewayStop();
      renderGatewayStatus(r.status || (await api.gatewayStatus()), false);
      setGwMsg('本地网关已停止');
    } else {
      const r = await api.gatewayStart();
      if (r?.ok) {
        renderGatewayStatus(r.status, false);
        setGwMsg(`本地网关已启动：http://${r.address}`);
      } else {
        setGwMsg(r?.error || '启动失败', true);
      }
    }
  });

  document.getElementById('btnGwGenToken')?.addEventListener('click', () => {
    const bytes = new Uint8Array(24);
    crypto.getRandomValues(bytes);
    const hex = Array.from(bytes, b => b.toString(16).padStart(2, '0')).join('');
    const token = `tm_${hex}`;
    const tokEl = document.getElementById('gwLocalAuthToken');
    if (tokEl) tokEl.value = token;
    const chk = document.getElementById('gwRequireLocalAuth');
    if (chk) chk.checked = true;
    setGwMsg('已生成随机本地鉴权令牌，请复制保存并点击「保存配置」生效');
  });

  document.getElementById('btnGwCopyToken')?.addEventListener('click', () => {
    const tokEl = document.getElementById('gwLocalAuthToken');
    const val = (tokEl?.value || '').trim();
    if (!val) {
      setGwMsg('已保存的令牌已加密落盘不会明文回显，请先输入或点击「生成」新令牌后再复制', true);
      return;
    }
    copyText(val, '本地鉴权令牌');
  });

  document.getElementById('btnGwSave')?.addEventListener('click', async () => {
    const cfg = collectGatewayConfigFromDom();
    const r = await api.gatewaySaveConfig(cfg);
    if (r?.ok) {
      gwConfigCache = r.config;
      renderGatewayStatus(r.status, true);
      setGwMsg('网关配置已保存（API Key 已加密落盘）');
    } else {
      setGwMsg(r?.error || '保存失败', true);
    }
  });

  document.getElementById('btnShieldSave')?.addEventListener('click', async () => {
    const cfg = collectGatewayConfigFromDom();
    const r = await api.gatewaySaveConfig(cfg);
    if (r?.ok) {
      gwConfigCache = r.config;
      renderGatewayStatus(r.status, true);
      if (cfg.shield.auxRouting.enabled && !cfg.shield.auxRouting.targetModel) {
        setShieldMsg('已保存，但第 3 层未填目标模型当前不会生效', true);
      } else {
        setShieldMsg('三层省钱引擎策略已保存并实时生效 ✓');
      }
    } else {
      setShieldMsg(r?.error || '保存失败', true);
    }
  });

  document.getElementById('shAuxEnabled')?.addEventListener('change', updateAuxRoutingBadge);
  document.getElementById('shAuxTargetModel')?.addEventListener('input', updateAuxRoutingBadge);
  document.getElementById('shOffloadMode')?.addEventListener('change', e => {
    const mode = e.currentTarget.value;
    const minEl = document.getElementById('shOffloadMinBytes');
    if (!minEl) return;
    if (mode === 'conservative') minEl.value = '8192';
    else if (mode === 'balanced') minEl.value = '3072';
    else if (mode === 'aggressive') minEl.value = '1536';
  });

  document.getElementById('btnClearOffloads')?.addEventListener('click', async () => {
    const r = await api.gatewayClearOffloads();
    if (r?.ok) {
      setShieldMsg(`已清理 ${r.deletedFiles || 0} 个暂存原件，释放 ${fmtBytes(r.freedBytes || 0)}`);
      await refreshOffloadStats();
    } else {
      setShieldMsg(r?.error || '清理失败', true);
    }
  });

  document.getElementById('btnProbeHeadroom')?.addEventListener('click', async e => {
    const btn = e.currentTarget;
    const box = document.getElementById('shHeadroomStatsBox');
    const url = (document.getElementById('shHeadroomUrl')?.value || 'http://127.0.0.1:8787').trim();
    btn.disabled = true;
    btn.textContent = '探测中…';
    if (box) box.textContent = '正在探测 ' + url + '/stats …';
    try {
      const r = await api.gatewayProbeHeadroom(url);
      if (box) box.textContent = JSON.stringify(r, null, 2);
      if (r?.ok) {
        setShieldMsg(`Headroom 在线 (${r.latencyMs || 0}ms)`);
      } else {
        setShieldMsg(r?.error || '未检测到本地 Headroom 服务', true);
      }
    } finally {
      btn.disabled = false;
      btn.textContent = '探测 /stats';
    }
  });

  document.getElementById('btnGwResetBreaker')?.addEventListener('click', async () => {
    const r = await api.gatewayResetBreaker();
    if (r?.ok) {
      renderGatewayStatus(r.status, false);
      setGwMsg('已重置会话熔断计数器');
    }
  });

  document.getElementById('btnGwAddUpstream')?.addEventListener('click', () => {
    const cfg = collectGatewayConfigFromDom();
    cfg.upstreams.push({
      id: `up-${Date.now()}`,
      name: `渠道 ${cfg.upstreams.length + 1}`,
      protocol: 'openai',
      baseUrl: 'https://api.openai.com/v1',
      apiKey: '',
      hasApiKey: false,
      priority: (cfg.upstreams.length + 1) * 10,
      enabled: true,
    });
    gwConfigCache = cfg;
    renderUpstreamsEditor(cfg.upstreams);
  });

  document.getElementById('gwUpstreamsBody')?.addEventListener('click', async e => {
    const probeBtn = e.target.closest('.gw-up-probe');
    if (probeBtn) {
      const tr = probeBtn.closest('tr[data-up-idx]');
      if (!tr) return;
      const idx = Number(tr.dataset.upIdx);
      const resEl = tr.querySelector('.gw-up-probe-res');
      const upstream = collectSingleUpstreamFromRow(tr, idx);
      probeBtn.disabled = true;
      probeBtn.textContent = '测速中…';
      if (resEl) { resEl.textContent = ''; resEl.style.color = 'var(--fg-tertiary)'; }
      try {
        const r = await api.gatewayProbeUpstream(upstream);
        if (resEl) {
          if (r?.ok) {
            const extra = r.modelCount ? ` · ${r.modelCount} 模型` : (r.note ? ` · ${r.note}` : '');
            resEl.textContent = `✓ ${r.latencyMs || 0}ms${extra}`;
            resEl.style.color = 'var(--green)';
          } else {
            resEl.textContent = `✕ ${r?.error || '不可达'}`;
            resEl.style.color = 'var(--red)';
          }
        }
      } finally {
        probeBtn.disabled = false;
        probeBtn.textContent = '测速';
      }
      return;
    }
    const delBtn = e.target.closest('.gw-up-del');
    if (!delBtn) return;
    const tr = delBtn.closest('tr[data-up-idx]');
    if (!tr) return;
    const idx = Number(tr.dataset.upIdx);
    const cfg = collectGatewayConfigFromDom();
    cfg.upstreams.splice(idx, 1);
    gwConfigCache = cfg;
    renderUpstreamsEditor(cfg.upstreams);
  });

  document.getElementById('gwEndpointsBox')?.addEventListener('click', e => {
    const btn = e.target.closest('.gw-copy-ep');
    if (btn) copyText(btn.dataset.copy, btn.dataset.label);
  });

  // Declarative plugin buttons
  document.getElementById('pluginPresetSelect')?.addEventListener('change', e => {
    const id = e.target.value;
    const found = pluginPresetsCache.find(p => p.id === id);
    const ed = document.getElementById('pluginJsonEditor');
    const msg = document.getElementById('pluginStatusMsg');
    if (found && ed) {
      ed.value = JSON.stringify(found, null, 2);
      if (msg) { msg.textContent = `已载入预设：${found.name}（请核对 root 路径后保存）`; msg.style.color = 'var(--green)'; }
    }
  });

  document.getElementById('btnPluginLoadTemplate')?.addEventListener('click', () => {
    const ed = document.getElementById('pluginJsonEditor');
    if (ed && pluginTemplateCache) {
      ed.value = JSON.stringify(pluginTemplateCache, null, 2);
    }
  });

  document.getElementById('btnPluginSniff')?.addEventListener('click', async () => {
    const sample = document.getElementById('pluginSampleInput')?.value || '';
    const ed = document.getElementById('pluginJsonEditor');
    const out = document.getElementById('pluginTestOutput');
    const msg = document.getElementById('pluginStatusMsg');
    const r = await api.sniffPlugin(sample, '');
    if (r?.ok && r.adapter) {
      if (ed) ed.value = JSON.stringify(r.adapter, null, 2);
      if (out) { out.textContent = JSON.stringify({ detectedFields: r.detectedFields, preview: r.preview }, null, 2); out.style.display = 'block'; }
      if (msg) { msg.textContent = `已从 ${r.sampledLines || 0} 行样本自动识别字段，请核对 root 目录后保存`; msg.style.color = 'var(--green)'; }
    } else {
      if (msg) { msg.textContent = r?.error || '识别失败'; msg.style.color = 'var(--red)'; }
    }
  });

  document.getElementById('btnPluginTest')?.addEventListener('click', async () => {
    const ed = document.getElementById('pluginJsonEditor');
    const sample = document.getElementById('pluginSampleInput')?.value || '';
    const out = document.getElementById('pluginTestOutput');
    if (!ed || !out) return;
    try {
      const plugin = JSON.parse(ed.value);
      const r = await api.testPlugin(plugin, sample);
      out.textContent = JSON.stringify(r, null, 2);
      out.style.display = 'block';
    } catch (err) {
      out.textContent = 'JSON 语法错误：' + err.message;
      out.style.display = 'block';
    }
  });

  document.getElementById('btnPluginSave')?.addEventListener('click', async () => {
    const ed = document.getElementById('pluginJsonEditor');
    const msg = document.getElementById('pluginStatusMsg');
    if (!ed) return;
    try {
      const plugin = JSON.parse(ed.value);
      const r = await api.savePlugin(plugin);
      if (r?.ok) {
        if (msg) { msg.textContent = `已保存插件 ${r.plugin.id} 并触发扫描`; msg.style.color = 'var(--green)'; }
        await loadPluginsPanel();
      } else if (msg) {
        msg.textContent = r?.error || '保存失败';
        msg.style.color = 'var(--red)';
      }
    } catch (err) {
      if (msg) { msg.textContent = 'JSON 语法错误：' + err.message; msg.style.color = 'var(--red)'; }
    }
  });

  // Initial lightweight badge sync
  refreshGateway(false);
}

export function onViewActivatedGateway(view) {
  if (gwPollTimer) {
    clearInterval(gwPollTimer);
    gwPollTimer = null;
  }
  if (view === 'gateway' || view === 'gateway-shield') {
    refreshGateway(true);
    gwPollTimer = setInterval(() => {
      if (!document.hidden) refreshGateway(false);
    }, 3000);
  } else if (view === 'settings') {
    loadPluginsPanel();
  }
}
