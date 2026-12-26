import {
  api,
  state,
  hasTauri,
  esc,
  fmtTokens,
  fmtCny,
  inspectSession,
  switchView,
  renderSessionCellHtml,
  getSessionMeta,
} from './core.js';

let xrayLoaded = false;
let roiLoaded = false;

function highlightSnippet(text, query) {
  let html = esc(text || '');
  const terms = String(query || '')
    .trim()
    .split(/\s+/)
    .filter(t => t.length >= 1)
    .slice(0, 6);
  for (const t of terms) {
    const safe = t.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
    try {
      html = html.replace(new RegExp(`(${safe})`, 'gi'), '<mark class="fts-mark">$1</mark>');
    } catch (_) {}
  }
  return html;
}

export async function runBlackboxSearch() {
  const qEl = document.getElementById('bbQuery');
  const toolEl = document.getElementById('bbTool');
  const errEl = document.getElementById('bbOnlyErrors');
  const winEl = document.getElementById('bbWindow');
  const metaEl = document.getElementById('bbMeta');
  const resEl = document.getElementById('bbResults');
  if (!resEl) return;

  const query = (qEl?.value || '').trim();
  const tool = toolEl?.value || '';
  const onlyErrors = Boolean(errEl?.checked);
  const windowDays = Number(winEl?.value ?? 90);

  if (metaEl) metaEl.textContent = '检索中…';
  const r = await api.searchBlackbox(query, tool, '', onlyErrors, windowDays, 40);
  if (!r?.ok) {
    if (metaEl) metaEl.textContent = r?.error || '检索失败';
    resEl.innerHTML = `<div class="empty">${esc(r?.error || '暂无索引数据')}</div>`;
    return;
  }
  if (metaEl) {
    metaEl.textContent = `命中 ${r.count} 条 · 耗时 ${r.elapsedMs}ms · 库内索引 ${Number(r.totalIndexed || 0).toLocaleString()} 条消息`;
  }
  const hits = r.hits || [];
  if (!hits.length) {
    resEl.innerHTML = `<div class="empty">${query ? `未在本地黑匣子中找到包含「${esc(query)}」的对话或报错` : '暂无已索引对话记录，请点击右上角「立即扫描」或「重建索引」写入 SQLite FTS5'}</div>`;
    return;
  }
  resEl.innerHTML = hits.map(h => {
    const roleBadge = h.role === 'retry'
      ? '<span class="tag warn">RETRY · 网络/服务商重试</span>'
      : ((h.hasError || h.role === 'error')
        ? '<span class="tag critical">ERROR</span>'
        : (h.role === 'user'
          ? '<span class="tag info">USER</span>'
          : (h.role === 'thinking' ? '<span class="tag warn">THINK</span>' : '<span class="tag pass">ASSISTANT</span>')));
    const sessInfo = getSessionMeta(h.session, { project: h.project, tool: h.tool });
    return `
      <div class="card clickable bb-hit" data-bb-sess="${esc(h.session)}" style="padding:12px 14px;cursor:pointer">
        <div style="display:flex;justify-content:space-between;align-items:center;gap:8px;margin-bottom:6px;flex-wrap:wrap">
          <div style="display:flex;align-items:center;gap:6px;flex-wrap:wrap">
            ${roleBadge}
            <b>${esc(sessInfo.title ? sessInfo.title.slice(0, 34) : (h.project || h.tool || '未关联项目'))}</b>
            ${h.project ? `<span class="tag pass" style="font-size:10.5px">${esc(h.project)}</span>` : ''}
            <span class="tag info" style="font-size:10.5px">${esc(h.tool)}</span>
            ${h.model ? `<span class="mono" style="font-size:11px;color:var(--fg-tertiary)">${esc(h.model)}</span>` : ''}
          </div>
          <span class="mono" style="font-size:11px;color:var(--fg-tertiary)">${esc(h.timeLabel)} · #${esc(sessInfo.shortId)}</span>
        </div>
        <div class="mono" style="font-size:12px;line-height:1.55;color:var(--fg-secondary);white-space:pre-wrap;word-break:break-word">${highlightSnippet(h.snippet, query)}</div>
      </div>`;
  }).join('');
  resEl.querySelectorAll('[data-bb-sess]').forEach(el => {
    el.addEventListener('click', () => inspectSession(el.dataset.bbSess));
  });
}

export async function loadGlobalXray() {
  const area = document.getElementById('xrayGlobalArea');
  if (!area) return;
  const winDays = Number(document.getElementById('xrayWindow')?.value ?? 30);
  const btn = document.getElementById('btnRefreshXray');
  if (btn) { btn.disabled = true; btn.textContent = '透视中…'; }
  try {
    const r = await api.globalXray(winDays);
    if (!r?.ok) {
      area.innerHTML = `<div class="card"><div class="empty">${esc(r?.error || '暂无 X-Ray 数据')}</div></div>`;
      return;
    }
    xrayLoaded = true;
    const s = r.summary || {};
    const tools = r.topTools || [];
    const mcps = r.topMcpServers || [];
    const paths = r.topBloatedPaths || [];
    const reworks = r.reworkSessions || [];

    const maxToolTok = Math.max(1, ...tools.map(t => t.estTokens || 0));
    const toolsHtml = tools.length
      ? tools.slice(0, 12).map(t => {
          const pct = Math.max(4, Math.round(((t.estTokens || 0) / maxToolTok) * 100));
          const mcpTag = t.mcpServer ? `<span class="tag info" style="font-size:10px;margin-left:6px">MCP:${esc(t.mcpServer)}</span>` : '';
          return `
            <tr>
              <td><span class="mono"><b>${esc(t.toolName)}</b></span>${mcpTag}</td>
              <td>${t.calls} 次</td>
              <td>
                <div class="pill-bar"><span><b>${fmtTokens(t.estTokens)}</b></span><div class="track" style="width:72px"><i style="width:${pct}%"></i></div></div>
              </td>
              <td>${fmtTokens(t.avgTokens)}</td>
              <td><span class="tag ${t.errorRate >= 25 ? 'critical' : (t.errorRate > 0 ? 'warn' : 'pass')}">${t.errors} (${t.errorRate}%)</span></td>
            </tr>`;
        }).join('')
      : '<tr><td colspan="5" class="empty">当前周期内尚未捕获工具调用记录（新建/扫描 Claude Code、Antigravity、Codex、Kimi 日志后自动生成）</td></tr>';

    const mcpHtml = mcps.length
      ? mcps.map(m => `
          <tr>
            <td class="mono"><b>${esc(m.mcpServer)}</b></td>
            <td>${m.calls} 次</td>
            <td><b>${fmtTokens(m.estTokens)}</b></td>
            <td><span class="tag ${m.errorRate >= 20 ? 'critical' : (m.errorRate > 0 ? 'warn' : 'pass')}">${m.errorRate}%</span></td>
          </tr>`).join('')
      : '<tr><td colspan="4" class="empty">当前周期内未检测到 MCP Server 工具调用</td></tr>';

    const pathHtml = paths.length
      ? paths.slice(0, 10).map(p => `
          <tr>
            <td class="mono" style="max-width:clamp(180px, 32vw, 460px);overflow:hidden;text-overflow:ellipsis;white-space:nowrap" title="${esc(p.targetPath)}">${esc(p.targetPath)}</td>
            <td>${esc(p.project || '-')}</td>
            <td>${p.calls} 次</td>
            <td><b>${fmtTokens(p.estTokens)}</b></td>
          </tr>`).join('')
      : '<tr><td colspan="4" class="empty">暂无高体积文件/命令目标</td></tr>';

    const reworkHtml = reworks.length
      ? reworks.map(rw => `
          <tr class="clickable" data-xray-sess="${esc(rw.session)}">
            <td>${renderSessionCellHtml(rw.session, { project: rw.project })}</td>
            <td><span class="tag critical">${rw.toolErrors} / ${rw.toolCalls} (${rw.errorRate}%)</span></td>
            <td>${fmtTokens(rw.injectedTokens)}</td>
            <td style="color:var(--orange);font-weight:600">约 ${fmtCny(rw.estWastedCny)}</td>
          </tr>`).join('')
      : '<tr><td colspan="4" class="empty">未发现明显连续报错返工会话 ✓</td></tr>';

    area.innerHTML = `
      <div class="kpi-grid" style="margin-bottom:14px">
        <div class="card">
          <div class="card-title"><span>工具调用总数</span><span class="tag info">X-Ray</span></div>
          <div class="kpi-val num">${Number(s.totalToolCalls || 0).toLocaleString()}</div>
          <div class="kpi-sub"><span>报错 <b>${s.totalToolErrors || 0}</b></span><span>错误率 <b>${s.overallErrorRate || 0}%</b></span></div>
        </div>
        <div class="card">
          <div class="card-title"><span>工具注入估算体积</span><span>上下文来源</span></div>
          <div class="kpi-val num">${fmtTokens(s.totalInjectedTokens || 0)}</div>
          <div class="kpi-sub"><span>由读文件/命令/MCP 吐入</span></div>
        </div>
        <div class="card">
          <div class="card-title"><span>返工 / 报错估算浪费</span><span class="tag ${(s.reworkSessionCount || 0) > 0 ? 'warn' : 'pass'}">${s.reworkSessionCount || 0} 会话</span></div>
          <div class="kpi-val num" style="color:var(--orange)">${fmtCny(s.estReworkWastedCny || 0)}</div>
          <div class="kpi-sub"><span>周期总花 ${fmtCny(s.totalWindowCostCny || 0)}</span></div>
        </div>
        <div class="card">
          <div class="card-title"><span>FTS5 黑匣子索引</span><span class="tag pass">本机 SQLite</span></div>
          <div class="kpi-val num">${Number(s.indexedMessages || 0).toLocaleString()}</div>
          <div class="kpi-sub"><span>Ctrl+K 秒搜中英文与报错</span></div>
        </div>
      </div>

      <div class="section-head" style="margin-top:6px">
        <h2>吞金工具 / MCP 排行榜</h2>
        <span>按注入上下文估算 Token 降序，快速定位撑爆上下文的元凶</span>
      </div>
      <div class="table-card" style="margin-bottom:16px">
        <table>
          <thead><tr><th>工具名称 / MCP</th><th>调用次数</th><th>注入估算 Token</th><th>单次均值</th><th>报错率</th></tr></thead>
          <tbody>${toolsHtml}</tbody>
        </table>
      </div>

      <div class="two-col-wide" style="margin-bottom:16px">
        <div class="table-card">
          <div style="padding:12px 14px 6px;display:flex;justify-content:space-between"><b>MCP Server 体积榜</b><span style="font-size:11.5px;color:var(--fg-tertiary)">胖输出 MCP 优先瘦身</span></div>
          <table><thead><tr><th>MCP Server</th><th>调用</th><th>注入 Token</th><th>报错率</th></tr></thead><tbody>${mcpHtml}</tbody></table>
        </div>
        <div class="table-card">
          <div style="padding:12px 14px 6px;display:flex;justify-content:space-between"><b>高频大体积文件 / 命令</b><span style="font-size:11.5px;color:var(--fg-tertiary)">可用于 .claudeignore</span></div>
          <table><thead><tr><th>路径 / 命令</th><th>项目</th><th>次数</th><th>注入 Token</th></tr></thead><tbody>${pathHtml}</tbody></table>
        </div>
      </div>

      <div class="section-head">
        <h2>报错返工高耗会话</h2>
        <span>点击查看逐轮上下文瀑布图与报错工具明细</span>
      </div>
      <div class="table-card">
        <table>
          <thead><tr><th>项目 / 会话</th><th>报错次数 / 占比</th><th>工具注入量</th><th>估算返工浪费</th></tr></thead>
          <tbody>${reworkHtml}</tbody>
        </table>
      </div>`;

    area.querySelectorAll('[data-xray-sess]').forEach(el => {
      el.addEventListener('click', () => inspectSession(el.dataset.xraySess));
    });
  } finally {
    if (btn) { btn.disabled = false; btn.textContent = '刷新 X-Ray'; }
  }
}

export async function loadGitRoi(refresh = false) {
  const area = document.getElementById('gitRoiArea');
  if (!area) return;
  const winDays = Number(document.getElementById('roiWindow')?.value ?? 30);
  const btn = document.getElementById('btnRefreshRoi');
  if (btn) { btn.disabled = true; btn.textContent = refresh ? '扫描 Git 中…' : '加载中…'; }
  try {
    const r = await api.gitRoi(winDays, refresh);
    if (!r?.ok) {
      area.innerHTML = `<div class="card"><div class="empty">${esc(r?.error || '暂无 Git ROI 数据')}</div></div>`;
      return;
    }
    roiLoaded = true;
    const s = r.summary || {};
    const projects = r.projects || [];
    const models = r.models || [];

    const projRows = projects.length
      ? projects.map(p => {
          const linkTag = p.gitLinked
            ? `<span class="tag pass" title="${esc(p.repoPath)}">Git 已关联</span>`
            : `<button class="btn ghost" style="height:22px;padding:0 8px;font-size:11px" data-link-repo="${esc(p.project)}">绑定仓库…</button>`;
          return `
            <tr>
              <td>
                <div style="display:flex;align-items:center;gap:6px"><b>${esc(p.project)}</b>${linkTag}</div>
                ${p.repoPath ? `<div class="mono" style="font-size:10.5px;color:var(--fg-tertiary)">${esc(p.repoPath)}</div>` : ''}
              </td>
              <td><b>${fmtCny(p.costCny)}</b></td>
              <td>${p.commits} 次</td>
              <td>+${Number(p.linesAdded || 0).toLocaleString()} / -${Number(p.linesDeleted || 0).toLocaleString()}</td>
              <td><b>${p.costPerCommit != null ? fmtCny(p.costPerCommit) : '-'}</b></td>
              <td>${p.costPer100Loc != null ? fmtCny(p.costPer100Loc) : '-'}</td>
              <td><span class="tag ${p.firstPassRate >= 85 ? 'pass' : (p.firstPassRate >= 70 ? 'warn' : 'critical')}">${p.firstPassRate}%</span></td>
            </tr>`;
        }).join('')
      : '<tr><td colspan="7" class="empty">暂无项目费用数据</td></tr>';

    const modelRows = models.length
      ? models.slice(0, 15).map(m => `
          <tr>
            <td class="mono"><b>${esc(m.model)}</b></td>
            <td>${fmtCny(m.costCny)}</td>
            <td>${m.attributedCommits} 次</td>
            <td><b>${m.costPerCommit != null ? fmtCny(m.costPerCommit) : '-'}</b></td>
            <td>${m.costPer100Loc != null ? fmtCny(m.costPer100Loc) : '-'}</td>
            <td><span class="tag ${m.firstPassRate >= 85 ? 'pass' : (m.firstPassRate >= 70 ? 'warn' : 'critical')}">${m.firstPassRate}% (返工 ${m.reworkRate}%)</span></td>
          </tr>`).join('')
      : '<tr><td colspan="6" class="empty">暂无模型产出对比数据</td></tr>';

    area.innerHTML = `
      <div class="kpi-grid" style="margin-bottom:14px">
        <div class="card">
          <div class="card-title"><span>已关联 Git 仓库</span><span class="tag info">自动 + 手动</span></div>
          <div class="kpi-val num">${s.linkedProjects || 0} <span style="font-size:14px;color:var(--fg-secondary)">/ ${s.totalProjects || 0}</span></div>
          <div class="kpi-sub"><span>自动从日志工作区路径推导</span></div>
        </div>
        <div class="card">
          <div class="card-title"><span>周期有效 Commit</span><span>非合并提交</span></div>
          <div class="kpi-val num">${s.totalCommits || 0}</div>
          <div class="kpi-sub"><span>代码变更 <b>${Number(s.totalLocChanged || 0).toLocaleString()}</b> 行</span></div>
        </div>
        <div class="card">
          <div class="card-title"><span>平均每 Commit 成本</span><span class="tag pass">真实 ROI</span></div>
          <div class="kpi-val num">${s.avgCostPerCommit != null ? fmtCny(s.avgCostPerCommit) : '-'}</div>
          <div class="kpi-sub"><span>仅统计已关联 Git 仓库项目</span></div>
        </div>
        <div class="card">
          <div class="card-title"><span>平均每百行变更成本</span><span>¥ / 100 LOC</span></div>
          <div class="kpi-val num">${s.avgCostPer100Loc != null ? fmtCny(s.avgCostPer100Loc) : '-'}</div>
          <div class="kpi-sub"><span>衡量 AI 编程代码产出效率</span></div>
        </div>
      </div>

      <div class="section-head" style="margin-top:4px">
        <h2>项目投入产出（Cost-per-Outcome）</h2>
        <span>若某项目未自动识别仓库，可点击「绑定仓库…」选择本地 Git 目录</span>
      </div>
      <div class="table-card" style="margin-bottom:16px">
        <table>
          <thead><tr><th>项目 / Git 仓库</th><th>AI 花费</th><th>Commit</th><th>代码增删</th><th>¥ / Commit</th><th>¥ / 100行</th><th>一次通过率</th></tr></thead>
          <tbody>${projRows}</tbody>
        </table>
      </div>

      <div class="section-head">
        <h2>模型真实性价比对比</h2>
        <span>综合单次 Commit 成本与返工报错率，避免“单价便宜但反复改错更贵”的陷阱</span>
      </div>
      <div class="table-card">
        <table>
          <thead><tr><th>模型</th><th>周期花费</th><th>归因 Commit</th><th>¥ / Commit</th><th>¥ / 100行</th><th>一次通过率</th></tr></thead>
          <tbody>${modelRows}</tbody>
        </table>
      </div>`;

    area.querySelectorAll('[data-link-repo]').forEach(btnEl => {
      btnEl.addEventListener('click', async () => {
        const proj = btnEl.dataset.linkRepo;
        if (!hasTauri) return;
        const picked = await api.pickFolder();
        if (!picked?.ok || !picked.path) return;
        const rLink = await api.linkGitRepo(proj, picked.path);
        if (rLink?.ok) {
          await loadGitRoi(true);
        } else {
          alert(rLink?.error || '绑定仓库失败');
        }
      });
    });
  } finally {
    if (btn) { btn.disabled = false; btn.textContent = '扫描本地 Git 并刷新'; }
  }
}

export function initPhase2Ui() {
  document.getElementById('btnSearchBlackbox')?.addEventListener('click', runBlackboxSearch);
  document.getElementById('bbQuery')?.addEventListener('keydown', e => {
    if (e.key === 'Enter') runBlackboxSearch();
  });
  document.getElementById('bbOnlyErrors')?.addEventListener('change', runBlackboxSearch);
  document.getElementById('bbTool')?.addEventListener('change', runBlackboxSearch);
  document.getElementById('bbWindow')?.addEventListener('change', runBlackboxSearch);

  document.getElementById('btnRefreshXray')?.addEventListener('click', loadGlobalXray);
  document.getElementById('xrayWindow')?.addEventListener('change', loadGlobalXray);

  document.getElementById('btnRefreshRoi')?.addEventListener('click', () => loadGitRoi(true));
  document.getElementById('roiWindow')?.addEventListener('change', () => loadGitRoi(false));

  document.getElementById('btnQuickSearch')?.addEventListener('click', () => {
    switchView('xray');
    setTimeout(() => document.getElementById('bbQuery')?.focus(), 60);
  });

  // Global Ctrl+K / Cmd+K shortcut -> jump straight into Blackbox FTS5 Search
  document.addEventListener('keydown', e => {
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'k') {
      e.preventDefault();
      switchView('xray');
      setTimeout(() => {
        const el = document.getElementById('bbQuery');
        if (el) { el.focus(); el.select(); }
      }, 60);
    }
  });
}

export function onViewActivatedPhase2(view) {
  if (view === 'xray') {
    if (!xrayLoaded) loadGlobalXray();
    runBlackboxSearch();
  } else if (view === 'roi') {
    loadGitRoi(!roiLoaded);
  }
}
