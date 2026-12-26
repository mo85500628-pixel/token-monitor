import {
  api,
  state,
  esc,
  fmtTokens,
} from './core.js';

let ecoLoaded = false;

async function copyTextBtn(btn, text, origLabel) {
  try {
    await navigator.clipboard.writeText(text || '');
    btn.textContent = '已复制 ✓';
    setTimeout(() => { btn.textContent = origLabel; }, 1600);
  } catch (_) {}
}

export async function loadEcosystemHub() {
  const ecoEl = document.getElementById('ecosystemConfigArea');
  if (!ecoEl) return;
  const r = await api.getEcosystemConfigs();
  if (!r?.ok) {
    ecoEl.innerHTML = `<div class="card"><div class="empty">${esc(r?.error || '仅在原生桌面端可用')}</div></div>`;
    return;
  }
  ecoLoaded = true;
  const statusTag = r.tmExists
    ? '<span class="tag pass">tm.exe 就绪</span>'
    : '<span class="tag warn">请先构建 tm.exe</span>';

  ecoEl.innerHTML = `
    <div class="card" style="padding:14px 16px;margin-bottom:14px;display:flex;justify-content:space-between;align-items:center;gap:12px;flex-wrap:wrap">
      <div>
        <div style="display:flex;align-items:center;gap:8px"><b>伴随 CLI 二进制（tm.exe）</b>${statusTag}</div>
        <div class="mono" style="font-size:11.5px;color:var(--fg-tertiary);margin-top:4px">${esc(r.tmPath)}</div>
      </div>
      <div style="display:flex;gap:8px;flex-wrap:wrap">
        <button class="btn primary" id="btnInstallClaudeAll" title="安全备份并自动合并 statusLine 与 PostToolUse/Stop 护栏到 ~/.claude/settings.json">一键写入 Claude Code (Statusline + Hooks)</button>
      </div>
    </div>
    <div id="ecoInstallMsg" style="font-size:12px;margin-bottom:10px;display:none"></div>

    <div class="two-col" style="margin-bottom:16px">
      <div class="card" style="display:flex;flex-direction:column;gap:8px">
        <div class="card-title">
          <span>内置 MCP Server（6 大只读 FinOps / X-Ray 工具）</span>
          <button class="btn ghost" id="btnCopyMcp" style="height:24px;padding:0 8px;font-size:11.5px">复制 JSON</button>
        </div>
        <div style="font-size:11.5px;color:var(--fg-secondary)">粘贴到 Antigravity / Claude Code / Codex 的 MCP 配置，让 AI 自己查花费、上下文瀑布图、配额 ETA 与历史报错。</div>
        <pre class="mono" style="margin:0;padding:10px;border-radius:10px;background:var(--surface-subtle);overflow:auto;max-height:170px;font-size:11px;user-select:text">${esc(r.mcpConfigJson)}</pre>
      </div>
      <div class="card" style="display:flex;flex-direction:column;gap:8px">
        <div class="card-title">
          <span>Claude Code Statusline & Hooks 护栏</span>
          <button class="btn ghost" id="btnCopyClaude" style="height:24px;padding:0 8px;font-size:11.5px">复制 JSON</button>
        </div>
        <div style="font-size:11.5px;color:var(--fg-secondary)">输入框下方 &lt;20ms 实时显示花费与缓存率；单次工具吐出 &gt;25K Token 或超预算时立即向 Agent 注入收敛提醒。</div>
        <pre class="mono" style="margin:0;padding:10px;border-radius:10px;background:var(--surface-subtle);overflow:auto;max-height:170px;font-size:11px;user-select:text">${esc(r.claudeSettingsJson)}</pre>
      </div>
    </div>

    <div class="card" style="display:flex;flex-direction:column;gap:8px;margin-bottom:18px">
      <div class="card-title">
        <span>PowerShell 终端状态栏接入</span>
        <button class="btn ghost" id="btnCopyPs" style="height:24px;padding:0 8px;font-size:11.5px">复制脚本</button>
      </div>
      <pre class="mono" style="margin:0;padding:10px;border-radius:10px;background:var(--surface-subtle);overflow:auto;font-size:11px;user-select:text">${esc(r.powershellSnippet)}</pre>
    </div>`;

  document.getElementById('btnCopyMcp')?.addEventListener('click', e => copyTextBtn(e.currentTarget, r.mcpConfigJson, '复制 JSON'));
  document.getElementById('btnCopyClaude')?.addEventListener('click', e => copyTextBtn(e.currentTarget, r.claudeSettingsJson, '复制 JSON'));
  document.getElementById('btnCopyPs')?.addEventListener('click', e => copyTextBtn(e.currentTarget, r.powershellSnippet, '复制脚本'));
  document.getElementById('btnInstallClaudeAll')?.addEventListener('click', async e => {
    const btn = e.currentTarget;
    const msg = document.getElementById('ecoInstallMsg');
    btn.disabled = true;
    try {
      const res = await api.installClaudeIntegration(true, true);
      if (msg) {
        msg.style.display = 'block';
        msg.style.color = res?.ok ? 'var(--green)' : 'var(--red)';
        msg.textContent = res?.ok
          ? `✓ 已备份并安全写入 ${res.path}（重启 Claude Code 后生效）`
          : (res?.error || '写入失败');
      }
    } finally {
      btn.disabled = false;
    }
  });
}

export async function loadProjectOptimization() {
  const optEl = document.getElementById('optimizerArea');
  if (!optEl) return;
  const projSel = document.getElementById('optProjectSelect');
  if (projSel && state.data?.projectInsights && projSel.options.length <= 1) {
    const cur = projSel.value;
    projSel.innerHTML = '<option value="">全部项目（全局）</option>' +
      state.data.projectInsights
        .filter(p => p.name && p.name !== '(未关联项目)')
        .slice(0, 20)
        .map(p => `<option value="${esc(p.name)}">${esc(p.name)}</option>`)
        .join('');
    projSel.value = cur;
  }
  const proj = projSel?.value || '';
  const r = await api.generateOptimization(proj, 30);
  if (!r?.ok) {
    optEl.innerHTML = `<div class="card"><div class="empty">${esc(r?.error || '暂无优化建议')}</div></div>`;
    return;
  }

  const diet = r.mcpDiet || [];
  const dietHtml = diet.length
    ? diet.map(d => `
        <div class="card" style="padding:10px 12px;display:flex;justify-content:space-between;align-items:center;gap:10px">
          <div>
            <b class="mono">${esc(d.mcpServer)}</b>
            <div style="font-size:12px;color:var(--fg-secondary);margin-top:3px">${esc(d.advice)}</div>
          </div>
          <span class="tag ${d.errorRate >= 15 ? 'critical' : 'warn'}">均值 ${fmtTokens(d.avgTokens)} · 错${d.errorRate}%</span>
        </div>`).join('')
    : '<div class="empty" style="padding:14px">当前未发现高胖或高频报错 MCP Server ✓</div>';

  optEl.innerHTML = `
    <div class="two-col">
      <div class="card" style="display:flex;flex-direction:column;gap:8px">
        <div class="card-title">
          <span>定制 .claudeignore（基于 X-Ray 真实吞金文件）</span>
          <button class="btn ghost" id="btnCopyIgnore" style="height:24px;padding:0 8px;font-size:11.5px">复制 .claudeignore</button>
        </div>
        <pre class="mono" style="margin:0;padding:10px;border-radius:10px;background:var(--surface-subtle);overflow:auto;max-height:210px;font-size:11.5px;user-select:text">${esc(r.claudeignore)}</pre>
      </div>
      <div style="display:flex;flex-direction:column;gap:12px">
        <div class="card" style="display:flex;flex-direction:column;gap:8px">
          <div class="card-title">
            <span>一键 /compact 黄金摘要指令</span>
            <button class="btn primary" id="btnCopyCompact" style="height:24px;padding:0 10px;font-size:11.5px">复制指令</button>
          </div>
          <div class="mono" style="padding:10px;border-radius:10px;background:var(--surface-subtle);font-size:11.5px;line-height:1.55;user-select:text">${esc(r.compactPrompt)}</div>
        </div>
        <div class="card" style="display:flex;flex-direction:column;gap:8px">
          <div class="card-title"><span>MCP 瘦身清单</span></div>
          ${dietHtml}
        </div>
      </div>
    </div>`;

  document.getElementById('btnCopyIgnore')?.addEventListener('click', e => copyTextBtn(e.currentTarget, r.claudeignore, '复制 .claudeignore'));
  document.getElementById('btnCopyCompact')?.addEventListener('click', e => copyTextBtn(e.currentTarget, r.compactPrompt, '复制指令'));
}

export function initEcosystemUi() {
  document.getElementById('optProjectSelect')?.addEventListener('change', loadProjectOptimization);
  document.getElementById('btnRefreshOpt')?.addEventListener('click', loadProjectOptimization);
}

export function onViewActivatedEcosystem(view) {
  if (view === 'ecosystem') {
    if (!ecoLoaded) loadEcosystemHub();
    loadProjectOptimization();
  }
}
