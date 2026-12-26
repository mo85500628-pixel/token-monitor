import {
  api,
  state,
  hasTauri,
  callbacks,
  switchView,
  fmtTokens,
  fmtCny,
  esc,
  showTip,
  hideTip,
  inspectDay,
  inspectSession,
  renderSessionCellHtml,
} from './core.js';

// FinOps Same-Model Waste Radar
async function runFinopsRadar() {
  const area = document.getElementById('finopsRadarArea');
  if (!area) return;
  const winDays = Number(document.getElementById('radarWindow')?.value ?? 30);
  const btn = document.getElementById('btnRefreshRadar');
  if (btn) { btn.disabled = true; btn.textContent = '诊断中…'; }
  try {
    const r = await api.finopsRadar(winDays);
    if (!r?.ok) {
      area.innerHTML = `<div class="card"><div class="empty">${esc(r?.error || '暂无账本数据')}</div></div>`;
      return;
    }
    const bucketsHtml = (r.contextBuckets || []).map(b => `
      <tr>
        <td><b>${esc(b.label)}</b></td>
        <td>${b.requests} 次</td>
        <td>${fmtCny(b.costCny)}</td>
        <td>${fmtTokens(b.outputTokens)}</td>
        <td style="font-weight:600;color:${b.outputPerCny > 0 ? 'var(--fg)' : 'var(--fg-tertiary)'}">${b.outputPerCny.toLocaleString()} tok/¥</td>
      </tr>`).join('');

    const leakHtml = (r.leakageSessions || []).length
      ? r.leakageSessions.map(s => `
        <tr class="clickable" data-radar-sess="${esc(s.session)}">
          <td>${renderSessionCellHtml(s.session, { project: s.project, tool: s.tool, extra: s.model })}</td>
          <td>${s.requests} 次</td>
          <td><span class="tag ${s.cacheHitRate < 35 ? 'critical' : 'warn'}">${s.cacheHitRate}%</span></td>
          <td>${fmtCny(s.costCny)}</td>
          <td style="color:var(--orange);font-weight:600">多花 ${fmtCny(s.leakageCny)}</td>
        </tr>`).join('')
      : '<tr><td colspan="5" class="empty">当前周期内未发现显著缓存漏损会话，缓存复用良好 ✓</td></tr>';

    const spinHtml = (r.spinTurns || []).length
      ? r.spinTurns.map(t => `
        <tr class="clickable" data-radar-sess="${esc(t.session)}">
          <td>
            <div style="font-weight:600">${esc(t.project || '未归因项目')}</div>
            <div class="mono" style="font-size:11px;color:var(--fg-tertiary)">${esc(t.day)} · ${esc(t.model)}</div>
          </td>
          <td>${fmtTokens(t.contextTokens)}</td>
          <td>${fmtTokens(t.outputTokens)}</td>
          <td style="color:var(--red);font-weight:600">${fmtCny(t.costCny)}</td>
        </tr>`).join('')
      : '<tr><td colspan="4" class="empty">未检测到高耗低效空转轮次 ✓</td></tr>';

    area.innerHTML = `
      <div class="kpi-grid" style="grid-template-columns:repeat(4,minmax(0,1fr));margin-bottom:14px">
        <div class="card">
          <div class="card-title"><span>同模型可优化空间</span><span class="tag ${r.avoidableCny > 1 ? 'warn' : 'pass'}">不换模型</span></div>
          <div class="kpi-val num" style="color:var(--green)">${fmtCny(r.avoidableCny)}</div>
          <div class="kpi-sub"><span>周期总消费 ${fmtCny(r.totalCostCny)}</span></div>
        </div>
        <div class="card">
          <div class="card-title"><span>缓存漏损多花</span><span class="tag info">基准 75% 命中</span></div>
          <div class="kpi-val num" style="color:var(--orange)">${fmtCny(r.cacheLeakageCny)}</div>
          <div class="kpi-sub"><span>命中率偏低导致的重复输入计费</span></div>
        </div>
        <div class="card">
          <div class="card-title"><span>空转 / 重试异常</span><span class="tag ${r.spinCount > 0 ? 'critical' : 'pass'}">${r.spinCount} 轮</span></div>
          <div class="kpi-val num">${fmtCny(r.spinCostCny)}</div>
          <div class="kpi-sub"><span>≥150K 上下文但输出极少</span></div>
        </div>
        <div class="card">
          ${r.hasPeakPricing ? `
            <div class="card-title"><span>高峰时段溢价</span><span class="tag info">UTC 峰谷差</span></div>
            <div class="kpi-val num">${fmtCny(r.peakPremiumCny)}</div>
            <div class="kpi-sub"><span>仅统计峰谷计费模型（${esc((r.peakModels || []).join(', '))}）</span></div>
          ` : `
            <div class="card-title"><span>计费时段特性</span><span class="tag pass">全天同价</span></div>
            <div class="kpi-val num" style="font-size:18px;padding-top:4px">无高低峰价差</div>
            <div class="kpi-sub"><span>当前模型均为固定单价，无需刻意错峰</span></div>
          `}
        </div>
      </div>

      <div class="card" style="margin-bottom:14px;padding:14px 16px">
        <div class="card-title" style="margin-bottom:8px">
          <span>上下文滚雪球 & 黄金 /compact 止损线</span>
          <span class="tag info">每元有效产出</span>
        </div>
        <div style="font-size:12.5px;color:var(--fg-secondary);margin-bottom:10px">${esc(r.compactAdvice)}</div>
        <div class="table-card" style="margin:0">
          <table>
            <thead><tr><th>上下文区间</th><th>请求数</th><th>累计花费</th><th>有效输出</th><th>每 ¥1 产出</th></tr></thead>
            <tbody>${bucketsHtml}</tbody>
          </table>
        </div>
      </div>

      <div class="two-col-wide">
        <div class="table-card">
          <div style="padding:12px 14px 6px;display:flex;justify-content:space-between;align-items:center">
            <b style="font-size:13px">缓存漏损会话 Top 6</b>
            <span style="font-size:11.5px;color:var(--fg-tertiary)">点击定位哪一轮断档</span>
          </div>
          <table>
            <thead><tr><th>项目 / 会话</th><th>轮次</th><th>命中率</th><th>实花</th><th>多花</th></tr></thead>
            <tbody>${leakHtml}</tbody>
          </table>
        </div>
        <div class="table-card">
          <div style="padding:12px 14px 6px;display:flex;justify-content:space-between;align-items:center">
            <b style="font-size:13px">高耗低效“空转”轮次 Top 6</b>
            <span style="font-size:11.5px;color:var(--fg-tertiary)">疑为重复报错或长上下文空转</span>
          </div>
          <table>
            <thead><tr><th>项目 / 模型</th><th>输入上下文</th><th>有效输出</th><th>单轮花费</th></tr></thead>
            <tbody>${spinHtml}</tbody>
          </table>
        </div>
      </div>`;

    area.querySelectorAll('[data-radar-sess]').forEach(el => {
      el.addEventListener('click', () => inspectSession(el.dataset.radarSess));
    });
  } finally {
    if (btn) { btn.disabled = false; btn.textContent = '刷新诊断'; }
  }
}

document.getElementById('btnRefreshRadar')?.addEventListener('click', runFinopsRadar);
document.getElementById('radarWindow')?.addEventListener('change', runFinopsRadar);

// FinOps What-If Simulator (optional cross-model / cross-channel comparison)
async function runSimulator() {
  const area = document.getElementById('simResultArea');
  const btn = document.getElementById('btnRunSim');
  const targetModel = document.getElementById('simTargetModel')?.value || '';
  if (!targetModel) {
    area.innerHTML = '<div class="empty">暂无候选定价模型，请先在偏好设置中检查模型单价</div>';
    return;
  }
  const windowDays = Number(document.getElementById('simWindow')?.value ?? 30);
  const maxContextTokens = Number(document.getElementById('simMaxCtx')?.value ?? 32000);
  const sourceModelFilter = (document.getElementById('simSourceFilter')?.value || '').trim();

  if (btn) { btn.disabled = true; btn.textContent = '回放测算中…'; }
  try {
    const res = await api.simulateWhatIf(windowDays, sourceModelFilter, maxContextTokens, targetModel);
    if (!res.ok) {
      area.innerHTML = `<div class="card"><div class="empty">${esc(res.error || '测算失败')}</div></div>`;
      return;
    }
    const targetTier = getModelTier(res.targetModel);
    const sameTierSaved = (res.breakdown || [])
      .filter(b => targetTier.rank >= getModelTier(b.model).rank)
      .reduce((s, b) => s + (b.savedCny || 0), 0);
    const rowsHtml = (res.breakdown || []).length
      ? res.breakdown.map(b => {
          const srcTier = getModelTier(b.model);
          const matchBadge = targetTier.rank >= srcTier.rank
            ? '<span class="tag pass">同级平替 ✓</span>'
            : `<span class="tag warn" title="原模型为${srcTier.label}，目标为${targetTier.label}，仅建议用于简单轮次">降级替代 (${srcTier.label}→${targetTier.label})</span>`;
          return `
          <tr>
            <td class="mono">${esc(b.model)}</td>
            <td>${matchBadge}</td>
            <td>${b.requests} 次</td>
            <td>${fmtCny(b.originalCny)}</td>
            <td>${fmtCny(b.simulatedCny)}</td>
            <td style="color:var(--green);font-weight:600">立省 ${fmtCny(b.savedCny)}</td>
          </tr>`;
        }).join('')
      : '<tr><td colspan="6" class="empty">所选范围内没有比目标模型更贵的匹配请求，当前模型选型已非常经济</td></tr>';

    area.innerHTML = `
      <div class="kpi-grid" style="grid-template-columns:repeat(3,minmax(0,1fr));margin-bottom:16px">
        <div class="card">
          <div class="card-title"><span>范围内原实际总费用</span><span>共 ${res.totalRequests} 次请求</span></div>
          <div class="kpi-val num">${fmtCny(res.originalCostCny)}</div>
          <div class="kpi-sub"><span>可平替请求 <b>${res.matchedRequests} 次</b></span></div>
        </div>
        <div class="card">
          <div class="card-title"><span>平替后模拟总费用</span><span class="mono">${esc(res.targetModel)} · ${targetTier.label}</span></div>
          <div class="kpi-val num">${fmtCny(res.simulatedCostCny)}</div>
          <div class="kpi-sub"><span>归属供应商 <b>${esc(res.targetGroup)}</b></span></div>
        </div>
        <div class="card">
          <div class="card-title"><span>预计可省空间</span><span class="tag pass">降本 ${res.savedPercent}%</span></div>
          <div class="kpi-val num" style="color:var(--green)">${fmtCny(res.savedCny)}</div>
          <div class="kpi-sub"><span>其中同能力无损平替可省 <b>${fmtCny(sameTierSaved)}</b></span></div>
        </div>
      </div>
      <div class="table-card">
        <table>
          <thead><tr><th>原使用模型</th><th>能力匹配</th><th>命中可平替请求</th><th>原消耗费用</th><th>平替后模拟费用</th><th>预计立省</th></tr></thead>
          <tbody>${rowsHtml}</tbody>
        </table>
      </div>`;
  } finally {
    if (btn) { btn.disabled = false; btn.textContent = '算一下能省多少'; }
  }
}

document.getElementById('btnRunSim')?.addEventListener('click', runSimulator);

// Renderers
function render(d) {
  state.data = d;
  const dot = document.getElementById('healthDot');
  const ctxAlerts = d.finops?.contextAlerts || [];
  dot.className = 'brand-badge' + (d.scanError ? ' err' : ((d.anomaly?.isAnomaly || ctxAlerts.length > 0) ? ' warn' : ''));
  document.getElementById('syncText').textContent = `${d.diagnostics?.records ?? 0} 条 · ${d.scanDurationMs ?? 0}ms`;
  const tieredCnt = d.diagnostics?.tieredTurnCount || 0;
  document.getElementById('memText').textContent = (d.diagnostics?.engine === 'rust-native-v4' || d.diagnostics?.engine === 'rust-native-v3')
    ? (tieredCnt > 0 ? `Rust v4 · 阶梯${tieredCnt}` : 'Rust v4 原生')
    : (d.resourceStats?.serviceMemoryMB ? `${d.resourceStats.serviceMemoryMB} MB` : '');
  document.getElementById('navModelCount').textContent = Object.keys(d.byModel || {}).length;
  document.getElementById('navAnomalyCount').textContent = (d.anomalySessions || []).length;
  document.getElementById('navFinopsCount').textContent = ctxAlerts.length;

  // Multi-device filter selector in top toolbar
  const devSel = document.getElementById('deviceFilterSelect');
  if (devSel) {
    const devs = d.syncDevices || [];
    if (devs.length > 1) {
      devSel.style.display = 'inline-block';
      const cur = d.activeDeviceFilter || devSel.value || 'all';
      devSel.innerHTML = '<option value="all">全部设备 (' + devs.length + ')</option>' +
        devs.map(x => `<option value="${esc(x.deviceId)}">${esc(x.deviceName || x.deviceId)}${x.isCurrent ? ' (本机)' : ''}</option>`).join('');
      devSel.value = cur;
    } else {
      devSel.style.display = 'none';
    }
  }

  let budgetWarnMsg = '';
  try {
    const pLimit = Number(d.budgetRules?.projectBudgetCny || 0);
    const sLimit = Number(d.budgetRules?.sessionTokenLimit || 0);
    const overProj = pLimit > 0 ? (d.projectInsights || []).find(p => (p.costCny || 0) >= pLimit) : null;
    const maxSess = d.maxSessionTokens ?? Math.max(0, ...Object.values(d.bySession || {}).map(s => s.totalTokens || 0));
    if (overProj) budgetWarnMsg = `项目「${overProj.name}」已超预算 (${fmtCny(overProj.costCny)})`;
    else if (sLimit > 0 && maxSess >= sLimit) budgetWarnMsg = `会话消耗已达 ${fmtTokens(maxSess)} 预警线`;
  } catch (_) {}

  const chip = document.getElementById('anomalyChip');
  if (d.ledger && d.ledger.ok === false) {
    chip.style.display = 'inline-flex';
    chip.className = 'status-chip warn';
    chip.textContent = `账本写入异常：${d.ledger.error || '请检查磁盘或权限'}`;
  } else if (d.anomaly?.isAnomaly) {
    chip.style.display = 'inline-flex';
    chip.className = 'status-chip ' + (d.anomaly.severity === 'critical' ? 'critical' : 'warn');
    chip.textContent = (d.anomaly.reasons || ['今日用量异常'])[0];
  } else if (budgetWarnMsg) {
    chip.style.display = 'inline-flex';
    chip.className = 'status-chip warn';
    chip.textContent = budgetWarnMsg;
  } else if (ctxAlerts.length > 0) {
    chip.style.display = 'inline-flex';
    chip.className = 'status-chip warn';
    chip.textContent = `上下文膨胀预警 (${ctxAlerts.length}) · 建议 /compact`;
  } else {
    chip.style.display = 'none';
  }

  // 1. Overview KPIs
  const todayCost = d.anomaly?.todayCostCny ?? 0;
  document.getElementById('kpiGrid').innerHTML = `
    <div class="card">
      <div class="card-title"><span>今日 Token</span><span class="num">${esc(d.today)}</span></div>
      <div class="kpi-val num">${fmtTokens(d.todayTotals?.totalTokens)}</div>
      <div class="kpi-sub"><span>请求 <b>${d.todayTotals?.requests ?? 0}</b></span><span>估算 <b>${fmtCny(todayCost)}</b></span></div>
    </div>
    <div class="card">
      <div class="card-title"><span>累计总 Token</span><span>${d.diagnostics?.sourceFiles ?? 0} 个日志</span></div>
      <div class="kpi-val num">${fmtTokens(d.totals?.totalTokens)}</div>
      <div class="kpi-sub"><span>输入 <b>${fmtTokens(d.totals?.input)}</b></span><span>输出 <b>${fmtTokens(d.totals?.output)}</b></span></div>
    </div>
    <div class="card">
      <div class="card-title"><span>累计估算费用</span><span>${d.pricing?.mode === 'preserve-first' ? '历史冻结' : '现价'}</span></div>
      <div class="kpi-val num">${fmtCny(d.estimatedCostCny)}</div>
      <div class="kpi-sub"><span>本月 <b>${fmtCny(d.quota?.valueCny)}</b></span><span>汇率 <b>${d.usdToCny}</b></span></div>
    </div>
    <div class="card">
      <div class="card-title"><span>缓存命中率</span><span style="color:var(--green)">省 ${fmtCny(d.cacheSavingsCny)}</span></div>
      <div class="kpi-val num">${d.totals?.cacheHitRate ?? 0}%</div>
      <div class="kpi-sub"><span>命中 <b>${fmtTokens(d.totals?.cacheRead)}</b></span><span>写入 <b>${fmtTokens(d.totals?.cacheWrite)}</b></span></div>
    </div>`;

  // Source Health Self-Check Banner on Overview
  const healthEl = document.getElementById('sourceHealthBanner');
  if (healthEl) {
    const srcs = d.diagnostics?.sources || [];
    if (srcs.length > 0) {
      const okCount = srcs.filter(s => s.status === 'ok' && (s.files > 0 || s.records > 0)).length;
      const pills = srcs.map(s => {
        const active = s.status === 'ok' && (s.files > 0 || s.records > 0);
        const dotColor = active ? 'var(--green)' : (s.status === 'disabled' ? 'var(--fg-tertiary)' : 'var(--fg-secondary)');
        const title = active ? `${s.files} 个文件 · ${s.records} 条记录` : (s.status === 'disabled' ? '已停用' : '未检测到本地日志目录');
        const sub = active ? `${s.files}文件` : (s.status === 'disabled' ? '停用' : '未检测到');
        return `<span class="status-chip" title="${esc(title)}" style="gap:6px;padding:4px 10px"><i style="width:6px;height:6px;border-radius:50%;background:${dotColor};display:inline-block"></i><b>${esc(s.tool)}</b><span style="opacity:.75">${sub}</span></span>`;
      }).join('');
      healthEl.innerHTML = `<div class="card" style="padding:12px 16px;display:flex;align-items:center;justify-content:space-between;gap:12px;flex-wrap:wrap">
        <div style="display:flex;align-items:center;gap:8px;flex-wrap:wrap">
          <span style="font-size:12px;font-weight:600;color:var(--fg-secondary);margin-right:4px">数据源自检 (${okCount}/${srcs.length} 已接入)</span>
          ${pills}
        </div>
        <button class="btn ghost" style="height:26px;padding:0 10px;font-size:12px;flex:none" id="btnGoSources">管理数据源</button>
      </div>`;
      document.getElementById('btnGoSources')?.addEventListener('click', () => {
        switchView('settings');
        setTimeout(() => document.getElementById('settingsSourcesContainer')?.scrollIntoView({ behavior: 'smooth', block: 'center' }), 80);
      });
    } else {
      healthEl.innerHTML = '';
    }
  }

  // 30-day Trend + P90 reference line
  const days = d.days || [];
  const maxDay = Math.max(1, ...days.map(x => x.total || 0));
  const activeVals = days.map(x => x.total || 0).filter(v => v > 0).sort((a, b) => a - b);
  const p90Val = activeVals.length ? activeVals[Math.min(activeVals.length - 1, Math.floor(activeVals.length * 0.9))] : 0;
  const p90El = document.getElementById('trendP90');
  if (p90Val > 0 && p90Val < maxDay * 0.96) {
    const pctFromTop = Math.max(8, Math.min(92, Math.round((1 - p90Val / maxDay) * 100)));
    p90El.style.display = 'block';
    p90El.style.top = `calc(12px + ${pctFromTop}% * 0.92)`;
    document.getElementById('trendP90Label').textContent = `P90 ${fmtTokens(p90Val)}`;
  } else {
    p90El.style.display = 'none';
  }
  const barsEl = document.getElementById('trendBars');
  barsEl.innerHTML = days.map(item => {
    const pct = item.total > 0 ? Math.max(4, Math.round((item.total / maxDay) * 100)) : 2;
    const cls = item.total === 0 ? 'bar-fill zero' : (item.day === d.today ? 'bar-fill today' : 'bar-fill');
    return `<div class="bar-col" data-day="${esc(item.day)}" data-total="${item.total}"><div class="${cls}" style="height:${pct}%"></div></div>`;
  }).join('');
  barsEl.querySelectorAll('.bar-col').forEach(el => {
    el.addEventListener('mousemove', e => showTip(e, `<b>${el.dataset.day}</b><br>${fmtTokens(el.dataset.total)} Tokens`));
    el.addEventListener('mouseleave', hideTip);
    el.addEventListener('click', () => inspectDay(el.dataset.day));
  });
  if (days.length) {
    document.getElementById('trendAxis').innerHTML = `<span>${days[0].day}</span><span>${days[Math.floor(days.length / 2)].day}</span><span>${days[days.length - 1].day}</span>`;
  }

  // Monthly Providers with Apple color accents + Dual-Track Real Balances
  const PROVIDER_COLORS = {
    kimi: '#5e5ce6',
    antigravity: '#32ade6',
    gpt: '#30d158',
    deepseek: '#bf5af2',
    anthropic: '#ff9f0a',
    zhipu: '#64d2ff',
  };
  document.getElementById('quotaMonthHint').textContent = `${d.quota?.month || ''} · 合计 ${fmtTokens(d.quota?.totalUsed)} / ${fmtCny(d.quota?.valueCny)}`;

  // Multi-dimensional Rolling Quota & Payback Banner
  const qeBanner = document.getElementById('quotaEngineBanner');
  if (qeBanner) {
    const qe = d.quotaEngine || {};
    const qAlerts = qe.alerts || [];
    const recs = qe.recommendedChannels || [];
    const paybacks = qe.payback || [];
    const parts = [];
    if (qAlerts.length > 0) {
      const a0 = qAlerts[0];
      const recTxt = recs.length ? ` · 建议切换：${recs.slice(0, 2).map(r => `${r.label}(余${r.freePercent}%)`).join(' / ')}` : '';
      const relTxt = a0.nextReleaseAt ? ` · ${a0.nextReleaseAt} 释放 ${a0.nextReleasePercent}%` : '';
      parts.push(`<div class="card" style="padding:10px 14px;border-color:rgba(255,159,10,.35);background:rgba(255,159,10,.08);display:flex;justify-content:space-between;align-items:center;gap:10px;flex-wrap:wrap">
        <span style="font-size:12.5px"><b>⏱ 配额燃尽预警：</b>${esc(a0.label)} ${esc(a0.windowLabel)}已用 <b>${a0.usedPercent}%</b>（${esc(a0.etaText)}${esc(relTxt)}）${esc(recTxt)}</span>
        <span class="tag ${a0.status === 'exceeded' || a0.status === 'critical' ? 'critical' : 'warn'}">${esc(a0.status)}</span>
      </div>`);
    }
    if (paybacks.length > 0) {
      const chips = paybacks.map(pb => {
        const net = pb.netSavingsCny >= 0 ? `净省 ${fmtCny(pb.netSavingsCny)}` : `距回本差 ${fmtCny(-pb.netSavingsCny)}`;
        return `<span class="status-chip num" style="gap:6px"><b>${esc(pb.label)}</b><span>等效 ${fmtCny(pb.equivalentValueCny)} / 月费 ${fmtCny(pb.memberFeeCny)}</span><b style="color:${pb.brokenEven ? 'var(--green)' : 'var(--orange)'}">${pb.paybackRatio}x (${net})</b></span>`;
      }).join('');
      parts.push(`<div style="display:flex;gap:8px;flex-wrap:wrap;margin-top:${qAlerts.length ? '8px' : '0'}">${chips}</div>`);
    }
    qeBanner.innerHTML = parts.join('');
  }

  const allProviders = (d.quota?.providers || []).slice().sort((a, b) => (b.costCny || 0) - (a.costCny || 0) || (b.used || 0) - (a.used || 0));
  const activeProviders = allProviders.filter(p => (p.used || 0) > 0 || (p.costCny || 0) > 0 || (p.quotaWindows && p.quotaWindows.length > 0) || p.balance?.configured);
  const providers = (showAllProviders || activeProviders.length === 0) ? allProviders : activeProviders;
  const hiddenCount = Math.max(0, allProviders.length - activeProviders.length);
  document.getElementById('providerGrid').innerHTML = providers.map(p => {
    const dotColor = PROVIDER_COLORS[p.id] || '#8e8e93';
    const hasQuota = p.quota > 0;
    const pct = hasQuota ? Math.min(100, p.usedPercent || 0) : (p.used > 0 ? 100 : 0);
    const barCls = p.overWarn ? 'warn' : '';
    const subLeft = hasQuota ? `已用 ${p.usedPercent ?? 0}% (${fmtTokens(p.used)} / ${fmtTokens(p.quota)})` : `本月 ${fmtTokens(p.used)} Tokens`;
    const subRight = p.payback ? `回本 ${p.payback}x` : `${p.requests} 次请求`;
    const calFactorBadge = (p.calibrationFactor && Math.abs(p.calibrationFactor - 1) > 0.005)
      ? ` <span class="tag info" style="font-size:10px;padding:1px 5px">校准 ×${Number(p.calibrationFactor).toFixed(2)}</span>`
      : '';

    let balHtml = '';
    if (p.balance?.available) {
      const rawExtra = p.balance.currency === 'USD' ? ` ($${Number(p.balance.balance || 0).toFixed(2)})` : '';
      let calHtml = '';
      const cal = p.balanceCalibration;
      if (cal && (cal.actualSpentCny > 0.01 || cal.estimatedSpentCny > 0.01)) {
        const sign = cal.diffCny >= 0 ? '+' : '';
        const applyBtn = (cal.actualSpentCny >= 0.5 && Math.abs(cal.deviationPct) >= 5)
          ? `<button class="btn ghost" style="height:20px;padding:0 6px;font-size:11px;color:var(--accent)" data-apply-cal="${esc(p.id)}" data-cal-factor="${cal.suggestedFactor}" title="将单价校准系数设为 ×${cal.suggestedFactor}">校准 ×${cal.suggestedFactor}</button>`
          : '';
        calHtml = `<div style="display:flex;justify-content:space-between;align-items:center;gap:4px;font-size:11px;color:${cal.needsAttention ? 'var(--orange)' : 'var(--fg-secondary)'};margin-bottom:6px;flex-wrap:wrap">
          <span>余额对账：实扣 ${fmtCny(cal.actualSpentCny)} vs 估算 ${fmtCny(cal.estimatedSpentCny)} (${sign}${cal.deviationPct}%)</span>
          <span style="display:flex;gap:4px">${applyBtn}<button class="btn ghost" style="height:20px;padding:0 6px;font-size:11px" data-reset-cal="${esc(p.id)}">重设基线</button></span>
        </div>`;
      }
      balHtml = `<div class="bal-strip num"><span>真实账户余额</span><b>${fmtCny(p.balance.balanceCny)}${rawExtra}</b></div>${calHtml}`;
    } else if (p.balance?.configured && p.balance?.error) {
      balHtml = `<div class="bal-strip err" title="${esc(p.balance.error)}"><span>余额同步异常</span><span>${esc(p.balance.error.slice(0, 22))}</span></div>`;
    }

    const rollWins = (p.quotaWindows || []).filter(w => w.kind !== 'calendar_month');
    const rollHtml = rollWins.map(w => {
      const wPct = Math.min(100, w.usedPercent || 0);
      const wCls = (w.status === 'exceeded' || w.status === 'critical') ? 'danger' : (w.status === 'warn' ? 'warn' : '');
      const relStr = w.nextReleaseAt ? ` · ${w.nextReleaseAt} 释放${w.nextReleasePercent}%` : '';
      return `<div style="margin:6px 0">
        <div class="provider-meta num" style="margin-bottom:3px;font-size:11px">
          <span><b>${esc(w.label)}</b> · ${w.usedPercent}%</span>
          <span style="color:${wCls ? 'var(--orange)' : 'var(--fg-tertiary)'}">${esc(w.etaText)}${esc(relStr)}</span>
        </div>
        <div class="track"><i class="${wCls}" style="width:${wPct}%"></i></div>
      </div>`;
    }).join('');

    return `
      <div class="provider-card">
        <div class="provider-top">
          <div><div class="provider-name"><i class="p-dot" style="background:${dotColor}"></i>${esc(p.label)}${calFactorBadge}</div><div class="provider-plan">${esc(p.plan || p.kind)}</div></div>
          <div class="provider-cost num">${fmtCny(p.costCny)}<small>${p.currency === 'USD' ? '$' + Number(p.cost || 0).toFixed(2) : '本地估算 CNY'}</small></div>
        </div>
        ${balHtml}
        ${rollHtml}
        <div class="track"><i class="${barCls}" style="width:${pct}%"></i></div>
        <div class="provider-meta num"><span>${subLeft}</span><span>${subRight}</span></div>
      </div>`;
  }).join('') + (hiddenCount > 0 ? `<div style="grid-column:1 / -1;display:flex;justify-content:center;padding-top:4px"><button class="btn ghost" id="btnToggleAllProviders" style="font-size:12px">${showAllProviders ? '收起未使用的供应商' : `展开其余 ${hiddenCount} 个本月暂未使用的供应商`}</button></div>` : '');
  document.getElementById('btnToggleAllProviders')?.addEventListener('click', () => {
    showAllProviders = !showAllProviders;
    if (state.data) render(state.data);
  });
  document.querySelectorAll('[data-reset-cal]').forEach(btn => {
    btn.addEventListener('click', async () => {
      await api.resetBalanceBaseline(btn.dataset.resetCal);
      if (!hasTauri) callbacks.loadData(false);
    });
  });
  document.querySelectorAll('[data-apply-cal]').forEach(btn => {
    btn.addEventListener('click', async () => {
      const f = Number(btn.dataset.calFactor) || 1;
      await api.applyBalanceCalibration(btn.dataset.applyCal, f);
      if (!hasTauri) callbacks.loadData(false);
    });
  });

  // 2. Activity Heatmap
  const allHDays = d.heatmap?.days || [];
  const sliceOffset = hmRangeDays < allHDays.length ? Math.floor((allHDays.length - hmRangeDays) / 7) * 7 : 0;
  const hDays = allHDays.slice(sliceOffset);
  const hmVal = day => hmMetric === 'cost' ? (day.costCny || 0) : (day.tokens || 0);
  const nonZero = hDays.map(hmVal).filter(v => v > 0).sort((a, b) => a - b);
  const q1 = nonZero[Math.floor(nonZero.length * 0.25)] || 0.01;
  const q2 = nonZero[Math.floor(nonZero.length * 0.55)] || 0.02;
  const q3 = nonZero[Math.floor(nonZero.length * 0.82)] || 0.03;
  const hmGrid = document.getElementById('hmGrid');
  hmGrid.innerHTML = hDays.map(day => {
    const v = hmVal(day);
    let lvl = '';
    if (v > 0) lvl = v >= q3 ? 'l4' : v >= q2 ? 'l3' : v >= q1 ? 'l2' : 'l1';
    const noteCls = day.note ? ' has-note' : '';
    return `<div class="hm-cell ${lvl}${noteCls}" data-day="${esc(day.day)}" data-tokens="${day.tokens}" data-cost="${day.costCny}" data-note="${esc(day.note || '')}"></div>`;
  }).join('');
  hmGrid.querySelectorAll('.hm-cell').forEach(el => {
    el.addEventListener('mousemove', e => showTip(e, `<b>${el.dataset.day}</b><br>${fmtTokens(el.dataset.tokens)} · ${fmtCny(el.dataset.cost)}${el.dataset.note ? '<br>📝 ' + esc(el.dataset.note) : ''}`));
    el.addEventListener('mouseleave', hideTip);
    el.addEventListener('click', () => inspectDay(el.dataset.day));
  });
  document.getElementById('hmSummary').textContent = `近 ${hDays.length} 天活跃 ${nonZero.length} 天`;

  // Activity KPIs + Streak + Peak Hour + Best Day
  let maxStreak = 0, curStreak = 0, runStreak = 0;
  for (const x of allHDays) {
    if ((x.tokens || 0) > 0) { runStreak++; if (runStreak > maxStreak) maxStreak = runStreak; }
    else runStreak = 0;
  }
  for (let i = allHDays.length - 1; i >= 0; i--) {
    if ((allHDays[i].tokens || 0) > 0) curStreak++;
    else if (i < allHDays.length - 1) break;
  }
  const activeAll = allHDays.filter(x => (x.tokens || 0) > 0);
  const avgActiveTok = activeAll.length ? activeAll.reduce((s, x) => s + (x.tokens || 0), 0) / activeAll.length : 0;
  const peakDayObj = activeAll.slice().sort((a, b) => (b.tokens || 0) - (a.tokens || 0))[0];
  const matrix = d.heatmap?.hours || [];
  const hourTotals = new Array(24).fill(0);
  matrix.forEach(row => row.forEach((v, h) => { hourTotals[h] += v || 0; }));
  const peakHour = hourTotals.indexOf(Math.max(0, ...hourTotals));
  const actKpiEl = document.getElementById('activityKpiGrid');
  if (actKpiEl) {
    actKpiEl.innerHTML = `
      <div class="card">
        <div class="card-title"><span>最长连续活跃</span><span>当前 ${curStreak} 天</span></div>
        <div class="kpi-val num">${maxStreak} <span style="font-size:15px;font-weight:500;color:var(--fg-secondary)">天</span></div>
        <div class="kpi-sub"><span>累计活跃 <b>${activeAll.length}</b> 天</span></div>
      </div>
      <div class="card">
        <div class="card-title"><span>活跃日均消耗</span><span>近 ${allHDays.length} 天</span></div>
        <div class="kpi-val num">${fmtTokens(avgActiveTok)}</div>
        <div class="kpi-sub"><span>平均每日开发用量</span></div>
      </div>
      <div class="card">
        <div class="card-title"><span>最常编码高峰时段</span><span>近 28 天统计</span></div>
        <div class="kpi-val num">${String(peakHour).padStart(2, '0')}:00</div>
        <div class="kpi-sub"><span>该时段累计 <b>${fmtTokens(hourTotals[peakHour])}</b></span></div>
      </div>
      <div class="card" id="actPeakDayCard" style="cursor:${peakDayObj ? 'pointer' : 'default'}">
        <div class="card-title"><span>最高单日纪录</span><span>${peakDayObj ? esc(peakDayObj.day) : '-'}</span></div>
        <div class="kpi-val num">${peakDayObj ? fmtTokens(peakDayObj.tokens) : '-'}</div>
        <div class="kpi-sub"><span>${peakDayObj ? `估算 <b>${fmtCny(peakDayObj.costCny)}</b> · 点击查详情` : '暂无记录'}</span></div>
      </div>`;
    if (peakDayObj) {
      document.getElementById('actPeakDayCard')?.addEventListener('click', () => inspectDay(peakDayObj.day));
    }
  }

  // Today Hours (interactive tooltip + click)
  const hours = d.todayHours || new Array(24).fill(0);
  const maxH = Math.max(1, ...hours);
  document.getElementById('todayHoursTotal').textContent = fmtTokens(hours.reduce((a, b) => a + b, 0));
  const hoursEl = document.getElementById('todayHoursBars');
  hoursEl.innerHTML = hours.map((v, idx) => {
    const pct = v > 0 ? Math.max(5, Math.round((v / maxH) * 100)) : 3;
    return `<div class="bar-col" data-h="${idx}" data-v="${v}" style="cursor:pointer"><div class="${v > 0 ? 'bar-fill' : 'bar-fill zero'}" style="height:${pct}%"></div></div>`;
  }).join('');
  hoursEl.querySelectorAll('.bar-col').forEach(el => {
    el.addEventListener('mousemove', e => showTip(e, `<b>今日 ${String(el.dataset.h).padStart(2, '0')}:00 ~ ${String(el.dataset.h).padStart(2, '0')}:59</b><br>${fmtTokens(el.dataset.v)} Tokens`));
    el.addEventListener('mouseleave', hideTip);
    el.addEventListener('click', () => { if (d.today) inspectDay(d.today); });
  });

  // Week x Hour Matrix (interactive tooltip)
  const flatM = matrix.flat().filter(v => v > 0).sort((a, b) => a - b);
  const mq1 = flatM[Math.floor(flatM.length * 0.3)] || 1;
  const mq2 = flatM[Math.floor(flatM.length * 0.65)] || 2;
  const mq3 = flatM[Math.floor(flatM.length * 0.88)] || 3;
  const wkNames = ['周一', '周二', '周三', '周四', '周五', '周六', '周日'];
  const matrixEl = document.getElementById('weekMatrix');
  matrixEl.innerHTML = matrix.map((row, wd) =>
    `<span class="matrix-lbl">${wkNames[wd]}</span>` +
    row.map((v, h) => {
      const bg = v <= 0 ? 'var(--heat-0)' : v >= mq3 ? 'var(--heat-4)' : v >= mq2 ? 'var(--heat-3)' : v >= mq1 ? 'var(--heat-2)' : 'var(--heat-1)';
      return `<div class="matrix-cell" style="background:${bg}" data-wd="${wkNames[wd]}" data-h="${h}" data-v="${v}"></div>`;
    }).join('')
  ).join('');
  matrixEl.querySelectorAll('.matrix-cell').forEach(el => {
    el.addEventListener('mousemove', e => showTip(e, `<b>${el.dataset.wd} ${String(el.dataset.h).padStart(2, '0')}:00</b><br>近 28 天累计 ${fmtTokens(el.dataset.v)}`));
    el.addEventListener('mouseleave', hideTip);
  });

  // Recent Active Days & Notes
  const recentActive = activeAll.slice(-10).reverse();
  const recentEl = document.getElementById('recentActiveDaysTable');
  if (recentEl) {
    recentEl.innerHTML = recentActive.map(x => `
      <tr data-act-day="${esc(x.day)}" style="cursor:pointer">
        <td class="mono"><b>${esc(x.day)}</b></td>
        <td><b>${fmtTokens(x.tokens)}</b></td>
        <td>${fmtCny(x.costCny)}</td>
        <td style="color:${x.note ? 'var(--fg)' : 'var(--fg-tertiary)'}">${x.note ? esc(x.note) : '点击添加当日备注…'}</td>
        <td><button class="btn ghost" style="height:24px;padding:0 8px;font-size:12px">查看明细</button></td>
      </tr>`).join('') || '<tr><td colspan="5" class="empty">暂无活跃日期</td></tr>';
    recentEl.querySelectorAll('[data-act-day]').forEach(tr => {
      tr.addEventListener('click', () => inspectDay(tr.dataset.actDay));
    });
  }

  // 3. Models (with live search filter + unpriced quick-classify), Projects, Tools
  const unpricedList = (d.costByGroup || [])
    .flatMap(g => (g.unpricedModels || []).map(m => ({ model: m, groupLabel: g.label })))
    .filter(x => x.model && x.model !== '(unknown)');
  const unpricedEl = document.getElementById('unpricedBanner');
  if (unpricedEl) {
    if (unpricedList.length > 0) {
      unpricedEl.style.display = 'block';
      unpricedEl.innerHTML = `<div class="card" style="padding:12px 16px;border-color:rgba(255,159,10,.35);background:rgba(255,159,10,.07)">
        <div style="display:flex;align-items:center;justify-content:space-between;gap:12px;flex-wrap:wrap">
          <span style="font-size:12.5px;font-weight:600;color:var(--orange)">发现 ${unpricedList.length} 个未归类 / 未定价模型</span>
          <div style="display:flex;gap:8px;flex-wrap:wrap">
            ${unpricedList.map(u => `<button class="btn" style="height:26px;padding:0 10px;font-size:12px" data-quick-classify="${esc(u.model)}">${esc(u.model)} · 一键归类</button>`).join('')}
          </div>
        </div>
      </div>`;
      unpricedEl.querySelectorAll('[data-quick-classify]').forEach(btn => {
        btn.addEventListener('click', () => callbacks.openQuickClassifyDrawer(btn.dataset.quickClassify));
      });
    } else {
      unpricedEl.style.display = 'none';
      unpricedEl.innerHTML = '';
    }
  }
  const allModels = Object.entries(d.byModel || {}).sort((a, b) => (b[1].totalTokens || 0) - (a[1].totalTokens || 0));
  const filterVal = (document.getElementById('modelFilter')?.value || '').trim().toLowerCase();
  const models = filterVal ? allModels.filter(([name]) => name.toLowerCase().includes(filterVal)) : allModels;
  document.getElementById('modelHint').textContent = filterVal ? `匹配 ${models.length} / ${allModels.length} 个模型` : `共 ${allModels.length} 个模型`;
  const renderModelRow = ([name, m], indent = false) => `
    <tr${indent ? ' style="background:rgba(255,255,255,.018)"' : ''}>
      <td class="mono" style="${indent ? 'padding-left:28px;color:var(--fg-secondary)' : ''}">${esc(name)}</td>
      <td><b>${fmtTokens(m.totalTokens)}</b></td>
      <td>${fmtTokens(m.input)}</td>
      <td>${fmtTokens(m.output)}</td>
      <td>${fmtTokens(m.cacheRead)}</td>
      <td><div class="pill-bar"><span>${m.cacheTracked ? m.cacheHitRate + '%' : '-'}</span><div class="track"><i style="width:${m.cacheTracked ? Math.min(100, m.cacheHitRate) : 0}%"></i></div></div></td>
      <td>${m.requests}</td>
    </tr>`;
  const modelTbody = document.getElementById('modelTable');
  if (modelGroupMode && !filterVal && models.length > 0) {
    const famMap = new Map();
    for (const entry of models) {
      const fam = classifyModelFamily(entry[0]);
      if (!famMap.has(fam)) famMap.set(fam, { fam, items: [], totalTokens: 0, input: 0, output: 0, cacheRead: 0, requests: 0, trackedDen: 0, trackedHit: 0, anyTracked: false });
      const g = famMap.get(fam);
      const m = entry[1];
      g.items.push(entry);
      g.totalTokens += m.totalTokens || 0;
      g.input += m.input || 0;
      g.output += m.output || 0;
      g.cacheRead += m.cacheRead || 0;
      g.requests += m.requests || 0;
      if (m.cacheTracked) {
        g.anyTracked = true;
        g.trackedHit += m.cacheRead || 0;
        g.trackedDen += (m.input || 0) + (m.cacheRead || 0);
      }
    }
    const groups = [...famMap.values()].sort((a, b) => b.totalTokens - a.totalTokens);
    modelTbody.innerHTML = groups.map(g => {
      const open = expandedModelFamilies.has(g.fam);
      const hitRate = g.anyTracked && g.trackedDen > 0 ? Math.round((g.trackedHit / g.trackedDen) * 1000) / 10 : 0;
      const headRow = `
        <tr data-model-fam="${esc(g.fam)}" style="cursor:pointer">
          <td><span style="display:inline-block;width:14px;color:var(--fg-secondary)">${open ? '▾' : '▸'}</span><b>${esc(g.fam)}</b> <span class="tag info" style="margin-left:6px;font-size:11px">${g.items.length} 个模型</span></td>
          <td><b>${fmtTokens(g.totalTokens)}</b></td>
          <td>${fmtTokens(g.input)}</td>
          <td>${fmtTokens(g.output)}</td>
          <td>${fmtTokens(g.cacheRead)}</td>
          <td><div class="pill-bar"><span>${g.anyTracked ? hitRate + '%' : '-'}</span><div class="track"><i style="width:${g.anyTracked ? Math.min(100, hitRate) : 0}%"></i></div></div></td>
          <td>${g.requests}</td>
        </tr>`;
      return headRow + (open ? g.items.map(it => renderModelRow(it, true)).join('') : '');
    }).join('');
    modelTbody.querySelectorAll('[data-model-fam]').forEach(tr => {
      tr.addEventListener('click', () => {
        const f = tr.dataset.modelFam;
        if (expandedModelFamilies.has(f)) expandedModelFamilies.delete(f);
        else expandedModelFamilies.add(f);
        if (state.data) render(state.data);
      });
    });
  } else {
    modelTbody.innerHTML = models.map(it => renderModelRow(it, false)).join('') || '<tr><td colspan="7" class="empty">暂无匹配模型</td></tr>';
  }

  const projects = d.projectInsights || [];
  const projBudgetLimit = Number(d.budgetRules?.projectBudgetCny || 0);
  document.getElementById('projectTable').innerHTML = projects.slice(0, 12).map(p => {
    const over = projBudgetLimit > 0 && (p.costCny || 0) >= projBudgetLimit;
    return `
    <tr${over ? ' style="background:rgba(255,69,58,.08)"' : ''}>
      <td><b>${esc(p.name)}</b>${over ? ' <span class="tag critical" style="font-size:10px;padding:1px 6px">超预算</span>' : ''}</td>
      <td>${fmtTokens(p.tokens)}</td>
      <td>${fmtCny(p.costCny)}</td>
      <td>${p.sessions}</td>
      <td class="mono">${esc(p.lastDay || '-')}</td>
    </tr>`;
  }).join('') || '<tr><td colspan="5" class="empty">暂无项目数据</td></tr>';

  const tools = Object.entries(d.byTool || {}).sort((a, b) => (b[1].totalTokens || 0) - (a[1].totalTokens || 0));
  document.getElementById('toolTable').innerHTML = tools.map(([name, t]) => `
    <tr>
      <td><b>${esc(name)}</b></td>
      <td>${fmtTokens(t.totalTokens)}</td>
      <td>${t.cacheTracked ? t.cacheHitRate + '%' : '-'}</td>
      <td>${t.requests}</td>
    </tr>`).join('') || '<tr><td colspan="4" class="empty">暂无工具数据</td></tr>';

  // 4. FinOps Cost-Saving Coach (Simple Summary + Alerts)
  const simpleEl = document.getElementById('finopsSimpleSummary');
  if (simpleEl) {
    const savedByCache = fmtCny(d.cacheSavingsCny || 0);
    const hitRate = d.totals?.cacheHitRate ?? 0;
    const tipText = ctxAlerts.length > 0
      ? `发现 <b>${ctxAlerts.length}</b> 个对话太长了，建议在终端输入 <code>/compact</code> 压缩历史，避免每次重复烧输入 Token。`
      : `当前所有活跃对话都很精简（累计缓存命中率 <b>${hitRate}%</b>），已自动帮你省下 <b>${savedByCache}</b>！`;
    simpleEl.innerHTML = `
      <div>
        <div class="card-title"><span>💡 省钱总览与缓存收益</span><span class="tag pass">命中率 ${hitRate}%</span></div>
        <div class="num" style="font-size:28px;font-weight:700;color:var(--green);margin:10px 0 6px">已省下 ${savedByCache}</div>
        <div style="font-size:12.5px;color:var(--fg-secondary);line-height:1.6">${tipText}</div>
      </div>
      <div class="track"><i style="width:${Math.min(100, hitRate)}%"></i></div>`;
  }
  const lt = d.finops?.lastTurn;
  const ltBox = document.getElementById('finopsLastTurn');
  if (ltBox) {
    if (lt) {
      ltBox.innerHTML = `
        <div class="card-title"><span>刚才那一次对话花了多少 · ${esc(lt.tool)}</span><span class="tag info">缓存省了 ${lt.cacheHitRate}%</span></div>
        <div class="kpi-val num" style="font-size:26px;margin-top:8px">+${fmtTokens(lt.tokens)} <span style="font-size:16px;color:var(--fg-secondary);font-weight:500">(${fmtCny(lt.costCny)})</span></div>
        <div class="kpi-sub">
          <span class="mono">${esc(lt.model)}</span>
          <span>上下文 <b>${fmtTokens(lt.contextTokens)}</b> · 输出 <b>${fmtTokens(lt.output)}</b></span>
        </div>`;
    } else {
      ltBox.innerHTML = `<div class="card-title"><span>刚才那一次对话花了多少</span></div><div class="empty" style="padding:18px 0">暂无请求记录</div>`;
    }
  }
  const alertsEl = document.getElementById('finopsAlerts');
  if (alertsEl) {
    if (ctxAlerts.length > 0) {
      alertsEl.innerHTML = ctxAlerts.map(a => `
        <div class="finops-alert ${a.severity === 'critical' ? 'critical' : ''}" data-session="${esc(a.session)}">
          <div style="display:flex;justify-content:space-between;align-items:center;gap:8px">
            <b>⚠️ ${esc(a.title.slice(0, 32))}</b>
            <span class="tag ${a.severity === 'critical' ? 'critical' : 'warn'}">${fmtTokens(a.contextTokens)} · ${fmtCny(a.turnCostCny)}/轮</span>
          </div>
          <div style="font-size:12px;color:var(--fg-secondary)">${esc(a.advice)}</div>
        </div>`).join('');
      alertsEl.querySelectorAll('[data-session]').forEach(el => {
        el.addEventListener('click', () => inspectSession(el.dataset.session));
      });
    } else {
      alertsEl.innerHTML = `
        <div class="finops-healthy">
          <div>
            <b>✓ 今日活跃会话上下文全部处于健康区间</b>
            <div style="font-size:12px;opacity:.85;margin-top:3px">未检测到高成本缓存失效或超长上下文膨胀，无需执行 /compact 止损</div>
          </div>
          <span class="tag pass">运行健康</span>
        </div>`;
    }
  }

  const simGroupSel = document.getElementById('simTargetGroup');
  const simSel = document.getElementById('simTargetModel');
  const cands = d.finops?.candidateModels || [];
  if (simGroupSel && simSel && cands.length > 0) {
    const groups = [...new Set(cands.map(c => c.group || '其他'))];
    const prevModel = simSel.value;
    const prevGroup = simGroupSel.value;
    const preferred = cands.find(c => /flash|mini|haiku|deepseek|k2/i.test(c.model)) || cands[0];
    const chosenGroup = (prevGroup && groups.includes(prevGroup))
      ? prevGroup
      : (preferred?.group || groups[0]);
    simGroupSel.innerHTML = groups.map(g => `<option value="${esc(g)}">${esc(g)}</option>`).join('');
    simGroupSel.value = chosenGroup;
    const groupModels = cands.filter(c => (c.group || '其他') === chosenGroup);
    simSel.innerHTML = groupModels.map(c => `<option value="${esc(c.model)}">${esc(c.model)} [${getModelTier(c.model).label}] (~¥${c.blendedCnyPerM}/1M)</option>`).join('');
    if (prevModel && groupModels.some(c => c.model === prevModel)) {
      simSel.value = prevModel;
    } else if (preferred && groupModels.some(c => c.model === preferred.model)) {
      simSel.value = preferred.model;
    } else if (groupModels[0]) {
      simSel.value = groupModels[0].model;
    }
  }

  const effRows = d.finops?.efficiencyDiagnostics || [];
  const effEl = document.getElementById('finopsEfficiencyTable');
  if (effEl) {
    effEl.innerHTML = effRows.map(e => `
      <tr>
        <td><span class="tag info" style="margin-right:6px">${e.kind === 'tool' ? '工具' : '项目'}</span><b>${esc(e.name)}</b></td>
        <td>${fmtTokens(e.totalTokens)}</td>
        <td><span class="tag ${e.status}">${e.cacheTracked ? e.cacheHitRate + '%' : '未追踪'}</span></td>
        <td>${e.requests}</td>
        <td style="text-align:right;color:var(--fg-secondary)">${esc(e.advice)}</td>
      </tr>`).join('') || '<tr><td colspan="5" class="empty">暂无诊断数据</td></tr>';
  }

  if (!state.simInitialized) {
    state.simInitialized = true;
    runFinopsRadar();
  }

  // 5. Anomalies & Sessions
  const anomalies = d.anomalySessions || [];
  document.getElementById('anomalyTable').innerHTML = anomalies.map(a => `
    <tr class="clickable" data-session="${esc(a.session)}">
      <td>${renderSessionCellHtml(a.session, { title: a.title, project: a.project, tool: a.tool, lastActive: a.lastActive })}</td>
      <td><span class="tag ${a.severity === 'critical' ? 'critical' : 'warn'}">${a.severity}</span></td>
      <td><b>${fmtTokens(a.maxTokens)}</b></td>
      <td>${a.ratio}x</td>
      <td style="text-align:right;color:var(--fg-secondary)">${esc((a.reasons || []).join('；'))}</td>
    </tr>`).join('') || '<tr><td colspan="5" class="empty">当前无异常会话，运行状态健康</td></tr>';

  const sessions = Object.entries(d.bySession || {});
  document.getElementById('sessionTable').innerHTML = sessions.map(([id, s]) => `
    <tr class="clickable" data-session="${esc(id)}">
      <td>${renderSessionCellHtml(id)}</td>
      <td><b>${fmtTokens(s.totalTokens)}</b></td>
      <td>${s.cacheTracked ? s.cacheHitRate + '%' : '-'}</td>
      <td>${s.requests}</td>
    </tr>`).join('') || '<tr><td colspan="4" class="empty">暂无会话数据</td></tr>';

  document.querySelectorAll('tr[data-session]').forEach(tr => {
    tr.addEventListener('click', () => inspectSession(tr.dataset.session));
  });

  // 6. Quality & Router
  const q = d.quality || {};
  document.getElementById('qualityScore').textContent = (q.score ?? '-') + ' / 100';
  document.getElementById('qualityBadge').innerHTML = `<span class="tag ${q.status === 'good' ? 'pass' : (q.status === 'warning' ? 'warn' : 'critical')}">${esc(q.status || '-')}</span>`;
  document.getElementById('qualityChecks').innerHTML = (q.checks || []).map(c => `
    <div style="display:flex;justify-content:space-between;align-items:center;padding:8px 10px;border-radius:10px;background:var(--surface-subtle)">
      <span>${esc(c.label)}</span>
      <span class="tag ${c.status}">${esc(c.value)}</span>
    </div>`).join('') + (q.issueFiles?.length ? `<button class="btn ghost" id="btnViewIssueFiles" style="height:28px;font-size:12px;justify-content:center;margin-top:4px">查看异常文件明细 (${q.issueFiles.length})</button>` : '');
  document.getElementById('btnViewIssueFiles')?.addEventListener('click', () => {
    const list = (q.issueFiles || []).map(f => `<div class="mono" style="padding:8px 10px;border-radius:8px;background:var(--surface-subtle);font-size:11.5px;word-break:break-all">${esc(f)}</div>`).join('');
    openInspector(`异常文件明细 (${q.issueFiles.length})`, `<div style="display:flex;flex-direction:column;gap:8px">${list}</div>`);
  });

  const r = d.router;
  document.getElementById('routerBadge').innerHTML = r?.available ? '<span class="tag pass">已连接</span>' : '<span class="tag info">未安装</span>';
  if (r?.available) {
    const provs = (r.byProvider || []).slice(0, 6).map(x => `
      <div style="display:flex;justify-content:space-between;padding:7px 0;border-bottom:1px solid var(--border);font-size:12.5px">
        <span>${esc(x.name)}</span>
        <span class="num">${fmtTokens(x.tokens)} · $${Number(x.cost || 0).toFixed(2)}</span>
      </div>`).join('');
    document.getElementById('routerBody').innerHTML = `
      <div class="kpi-val num" style="font-size:24px;margin:4px 0 10px">${fmtTokens((r.totals?.promptTokens || 0) + (r.totals?.completionTokens || 0))}</div>
      <div style="font-size:12px;color:var(--fg-tertiary);margin-bottom:10px">请求 ${r.totals?.requests || 0} · 缓存 ${fmtTokens(r.totals?.cachedTokens)} · $${Number(r.totals?.cost || 0).toFixed(2)}</div>
      ${provs}`;
  } else {
    document.getElementById('routerBody').innerHTML = '<div class="empty">未检测到本地 9router 数据库</div>';
  }
  if (typeof renderReportCard === 'function') renderReportCard(d);
}

let reportPeriodDays = 7;
function buildPeriodReport(d, daysCount) {
  const winKey = daysCount <= 7 ? '7d' : '30d';
  const wr = d?.periodReports?.[winKey];
  const title = daysCount <= 7 ? '近 7 天 AI 编程周报' : '近 30 天 AI 编程月报';
  if (wr) {
    const topModels = (wr.topModels || []).map(x => [x.model, { totalTokens: x.totalTokens }]);
    const topProj = wr.topProjects || [];
    const md = [
      `## ${title}（${wr.range || '-'}）`,
      `- **总消耗**：${fmtTokens(wr.totalTokens)} Tokens（${wr.requests || 0} 次请求）`,
      `- **估算花费**：${fmtCny(wr.costCny)}（日均 ${fmtCny(wr.avgCostCny)}，周期内缓存省 ${fmtCny(wr.cacheSavingsCny)}）`,
      wr.peakDay ? `- **峰值单日**：${wr.peakDay.day}（${fmtCny(wr.peakDay.costCny || 0)} · ${fmtTokens(wr.peakDay.total || 0)}）` : '',
      topModels.length ? `- **Top 模型**：${topModels.map(([n, m]) => `\`${n}\` (${fmtTokens(m.totalTokens)})`).join('、')}` : '',
      topProj.length ? `- **Top 项目**：${topProj.map(p => `${p.name} (${fmtCny(p.costCny)})`).join('、')}` : '',
    ].filter(Boolean).join('\n');
    return {
      title,
      range: wr.range || '-',
      totalTok: wr.totalTokens || 0,
      totalReq: wr.requests || 0,
      totalCost: wr.costCny || 0,
      avgCost: wr.avgCostCny || 0,
      peakDay: wr.peakDay || null,
      topModels,
      topProj,
      md,
    };
  }
  const days = (d?.days || []).slice(-daysCount);
  const totalTok = days.reduce((s, x) => s + (x.total || 0), 0);
  const totalReq = days.reduce((s, x) => s + (x.requests || 0), 0);
  const totalCost = days.reduce((s, x) => s + (x.costCny || 0), 0);
  const avgCost = days.length ? totalCost / days.length : 0;
  const peakDay = days.slice().sort((a, b) => (b.costCny || 0) - (a.costCny || 0))[0];
  const topModels = Object.entries(d?.byModel || {})
    .sort((a, b) => (b[1].totalTokens || 0) - (a[1].totalTokens || 0))
    .slice(0, 3);
  const topProj = (d?.projectInsights || []).slice(0, 3);
  const range = days.length ? `${days[0].day} ~ ${days[days.length - 1].day}` : '-';
  const md = [
    `## ${title}（${range}）`,
    `- **总消耗**：${fmtTokens(totalTok)} Tokens（${totalReq} 次请求）`,
    `- **估算花费**：${fmtCny(totalCost)}（日均 ${fmtCny(avgCost)}，缓存累计省 ${fmtCny(d?.cacheSavingsCny || 0)}）`,
    peakDay ? `- **峰值单日**：${peakDay.day}（${fmtCny(peakDay.costCny || 0)} · ${fmtTokens(peakDay.total || 0)}）` : '',
    topModels.length ? `- **Top 模型**：${topModels.map(([n, m]) => `\`${n}\` (${fmtTokens(m.totalTokens)})`).join('、')}` : '',
    topProj.length ? `- **Top 项目**：${topProj.map(p => `${p.name} (${fmtCny(p.costCny)})`).join('、')}` : '',
  ].filter(Boolean).join('\n');
  return { title, range, totalTok, totalReq, totalCost, avgCost, peakDay, topModels, topProj, md };
}

function renderReportCard(d) {
  const el = document.getElementById('reportCard');
  if (!el || !d) return;
  const rep = buildPeriodReport(d, reportPeriodDays);
  el.innerHTML = `
    <div style="display:flex;justify-content:space-between;align-items:center;margin-bottom:10px;flex-wrap:wrap;gap:8px">
      <b>${esc(rep.title)}</b>
      <span class="num" style="font-size:12px;color:var(--fg-secondary)">${esc(rep.range)}</span>
    </div>
    <div style="display:grid;grid-template-columns:repeat(auto-fit,minmax(160px,1fr));gap:10px;margin-bottom:10px">
      <div style="padding:10px;border-radius:10px;background:var(--surface-subtle)"><div style="font-size:11px;color:var(--fg-secondary)">周期总 Token</div><div class="num" style="font-size:18px;font-weight:600;margin-top:4px">${fmtTokens(rep.totalTok)}</div></div>
      <div style="padding:10px;border-radius:10px;background:var(--surface-subtle)"><div style="font-size:11px;color:var(--fg-secondary)">周期估算花费</div><div class="num" style="font-size:18px;font-weight:600;margin-top:4px">${fmtCny(rep.totalCost)}</div></div>
      <div style="padding:10px;border-radius:10px;background:var(--surface-subtle)"><div style="font-size:11px;color:var(--fg-secondary)">日均花费</div><div class="num" style="font-size:18px;font-weight:600;margin-top:4px">${fmtCny(rep.avgCost)}</div></div>
      <div style="padding:10px;border-radius:10px;background:var(--surface-subtle)"><div style="font-size:11px;color:var(--fg-secondary)">峰值单日</div><div class="num" style="font-size:14px;font-weight:600;margin-top:6px">${rep.peakDay ? `${esc(rep.peakDay.day)} · ${fmtCny(rep.peakDay.costCny)}` : '-'}</div></div>
    </div>
    <div style="font-size:12px;color:var(--fg-secondary);line-height:1.7">
      <div><b>Top 3 模型：</b>${rep.topModels.map(([n, m]) => `${esc(n)} (${fmtTokens(m.totalTokens)})`).join(' · ') || '-'}</div>
      <div><b>Top 3 项目：</b>${rep.topProj.map(p => `${esc(p.name)} (${fmtCny(p.costCny)})`).join(' · ') || '-'}</div>
    </div>`;
}

document.getElementById('btnReport7')?.addEventListener('click', () => {
  reportPeriodDays = 7;
  document.getElementById('btnReport7')?.classList.add('active-pill');
  document.getElementById('btnReport30')?.classList.remove('active-pill');
  if (state.data) renderReportCard(state.data);
});
document.getElementById('btnReport30')?.addEventListener('click', () => {
  reportPeriodDays = 30;
  document.getElementById('btnReport30')?.classList.add('active-pill');
  document.getElementById('btnReport7')?.classList.remove('active-pill');
  if (state.data) renderReportCard(state.data);
});
document.getElementById('btnCopyReport')?.addEventListener('click', async e => {
  if (!state.data) return;
  const rep = buildPeriodReport(state.data, reportPeriodDays);
  try {
    await navigator.clipboard.writeText(rep.md);
    const btn = e.currentTarget;
    btn.textContent = '已复制 Markdown ✓';
    setTimeout(() => { btn.textContent = '复制 Markdown 报告'; }, 1800);
  } catch (_) {}
});


function getModelTier(name) {
  const s = String(name || '').toLowerCase();
  if (/flash-lite|flash|mini|nano|turbo|lite|haiku|luna|scout|-air\b|mistral-small|grok-code/.test(s) && !/o3-mini|o4-mini|o1-mini/.test(s)) {
    return { key: 'light', rank: 1, label: '轻量档' };
  }
  if (/opus|gpt-6\.1|gpt-5(?!-)|o3-pro|\bo3\b|\bo1\b|k3\.1-pro|kimi-k3|qwen3-max|qwen3-coder|gemini-4-(?:carbon|hydrogen|neon)|gemini-2\.5-pro|grok-4|grok-3(?!-)|mistral-large|minimax-m2|doubao-seed-code|reasoner|\bpro\b/.test(s)) {
    return { key: 'flagship', rank: 3, label: '旗舰档' };
  }
  return { key: 'balanced', rank: 2, label: '均衡档' };
}

document.getElementById('simTargetGroup')?.addEventListener('change', e => {
  const gName = e.target.value;
  const cands = state.data?.finops?.candidateModels || [];
  const simSel = document.getElementById('simTargetModel');
  if (!simSel) return;
  const groupModels = cands.filter(c => (c.group || '其他') === gName);
  simSel.innerHTML = groupModels.map(c => `<option value="${esc(c.model)}">${esc(c.model)} [${getModelTier(c.model).label}] (~¥${c.blendedCnyPerM}/1M)</option>`).join('');
  if (groupModels[0]) simSel.value = groupModels[0].model;
});

document.querySelectorAll('[data-sim-preset]').forEach(btn => {
  btn.addEventListener('click', () => {
    document.querySelectorAll('[data-sim-preset]').forEach(b => b.classList.remove('active'));
    btn.classList.add('active');
    const mode = btn.dataset.simPreset;
    const ctxEl = document.getElementById('simMaxCtx');
    const winEl = document.getElementById('simWindow');
    const srcEl = document.getElementById('simSourceFilter');
    const grpEl = document.getElementById('simTargetGroup');
    const selEl = document.getElementById('simTargetModel');
    if (srcEl) srcEl.value = '';
    if (winEl) winEl.value = '30';
    if (ctxEl) ctxEl.value = mode === 'light' ? '16000' : (mode === 'coding' ? '32000' : '0');
    const wantTier = mode === 'light' ? 'light' : (mode === 'coding' ? 'balanced' : 'flagship');
    const cands = (state.data?.finops?.candidateModels || []).slice().sort((a, b) => (a.blendedCnyPerM || 0) - (b.blendedCnyPerM || 0));
    if (selEl && cands.length > 0) {
      const tierCands = cands.filter(c => getModelTier(c.model).key === wantTier && (c.blendedCnyPerM || 0) > 0);
      const preferred = tierCands[0] || cands.find(c => (c.blendedCnyPerM || 0) > 0) || cands[0];
      if (grpEl) {
        const gName = preferred.group || '其他';
        grpEl.value = gName;
        const groupModels = (state.data?.finops?.candidateModels || []).filter(c => (c.group || '其他') === gName);
        selEl.innerHTML = groupModels.map(c => `<option value="${esc(c.model)}">${esc(c.model)} [${getModelTier(c.model).label}] (~¥${c.blendedCnyPerM}/1M)</option>`).join('');
      }
      selEl.value = preferred.model;
    }
    runSimulator();
  });
});

let hmRangeDays = 182;
let hmMetric = 'tokens';
document.getElementById('btnHm90')?.addEventListener('click', () => {
  hmRangeDays = 90;
  document.getElementById('btnHm90')?.classList.add('active-pill');
  document.getElementById('btnHm182')?.classList.remove('active-pill');
  if (state.data) render(state.data);
});
document.getElementById('btnHm182')?.addEventListener('click', () => {
  hmRangeDays = 182;
  document.getElementById('btnHm182')?.classList.add('active-pill');
  document.getElementById('btnHm90')?.classList.remove('active-pill');
  if (state.data) render(state.data);
});
document.getElementById('btnHmTok')?.addEventListener('click', () => {
  hmMetric = 'tokens';
  document.getElementById('btnHmTok')?.classList.add('active-pill');
  document.getElementById('btnHmCost')?.classList.remove('active-pill');
  if (state.data) render(state.data);
});
document.getElementById('btnHmCost')?.addEventListener('click', () => {
  hmMetric = 'cost';
  document.getElementById('btnHmCost')?.classList.add('active-pill');
  document.getElementById('btnHmTok')?.classList.remove('active-pill');
  if (state.data) render(state.data);
});

let showAllProviders = false;
let modelGroupMode = true;
const expandedModelFamilies = new Set();
function classifyModelFamily(name) {
  const s = String(name || '').toLowerCase();
  if (s.includes('deepseek')) return 'DeepSeek';
  if (s.includes('kimi') || s.includes('moonshot') || s.includes('/k3') || s.includes('/k2')) return 'Kimi';
  if (s.includes('claude')) return 'Anthropic (Claude)';
  if (s.includes('glm') || s.includes('chatglm')) return '智谱 GLM';
  if (s.includes('gemini') || s.includes('antigravity')) return 'Gemini';
  if (s.includes('gpt-') || s.includes('openai/') || s.includes('codex') || /\bo[134]-/.test(s)) return 'GPT (OpenAI)';
  if (s.includes('qwen') || s.includes('qwq')) return '通义千问 (Qwen)';
  if (s.includes('minimax') || s.includes('abab')) return 'MiniMax';
  if (s.includes('doubao') || s.includes('seed-')) return '豆包 (Doubao)';
  if (s.includes('grok')) return 'xAI (Grok)';
  if (s.includes('mistral') || s.includes('codestral') || s.includes('devstral')) return 'Mistral';
  if (s.includes('llama')) return 'Meta Llama';
  return '其他 / 未分类';
}
document.getElementById('btnModelViewMode')?.addEventListener('click', e => {
  modelGroupMode = !modelGroupMode;
  e.currentTarget.classList.toggle('active-pill', modelGroupMode);
  e.currentTarget.textContent = modelGroupMode ? '按厂商分组' : '平铺全部';
  if (state.data) render(state.data);
});

document.getElementById('btnReload').addEventListener('click', () => callbacks.loadData(false));
document.getElementById('btnScan').addEventListener('click', () => callbacks.loadData(true));
document.getElementById('deviceFilterSelect')?.addEventListener('change', async e => {
  const val = e.target.value || 'all';
  if (val === 'all') {
    callbacks.loadData(false);
  } else {
    const filtered = await api.getDataForDevice(val);
    if (filtered) render(filtered);
  }
});
document.getElementById('btnRebuildIndex')?.addEventListener('click', async e => {
  const btn = e.currentTarget;
  btn.disabled = true;
  btn.textContent = '重建中…';
  try {
    const d = await api.rebuildIndex();
    if (d && !d.error) render(d);
  } finally {
    btn.disabled = false;
    btn.textContent = '重建索引';
  }
});
document.getElementById('modelFilter')?.addEventListener('input', () => { if (state.data) render(state.data); });

document.getElementById('btnRefreshBalances')?.addEventListener('click', async e => {
  const btn = e.currentTarget;
  btn.disabled = true;
  btn.textContent = '同步余额中…';
  try {
    await api.refreshBalances(null);
  } finally {
    btn.disabled = false;
    btn.textContent = '刷新真实余额';
  }
});


export {
  render,
  runSimulator,
  getModelTier,
  classifyModelFamily,
  buildPeriodReport,
  renderReportCard,
};
