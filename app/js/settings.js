import {
  api,
  hasTauri,
  callbacks,
  esc,
  openInspector,
  closeInspector,
} from './core.js';

// Local Export intercept in Tauri pure-Rust mode
document.querySelectorAll('.export-link').forEach(link => {
  link.addEventListener('click', async e => {
    if (!hasTauri) return;
    e.preventDefault();
    const fmt = link.dataset.format || 'csv';
    const dim = link.dataset.dimension || '';
    const redact = link.dataset.redact === '1';
    const res = await api.exportData(fmt, dim, redact);
    if (!res?.ok || !res.content) return;
    const blob = new Blob([res.content], { type: res.mime || 'text/plain;charset=utf-8' });
    const url = URL.createObjectURL(blob);
    const a = document.createElement('a');
    a.href = url;
    a.download = res.filename || `token-usage.${fmt}`;
    document.body.appendChild(a);
    a.click();
    a.remove();
    setTimeout(() => URL.revokeObjectURL(url), 1000);
  });
});

let settingsConfig = null;
let configuredKeysMap = {};

async function loadSettings() {
  const msg = document.getElementById('settingsMsg');
  msg.textContent = '';
  try {
    const d = await api.getConfig();
    if (!d.ok) return;
    settingsConfig = d.config;
    configuredKeysMap = d.configuredKeys || {};
    document.getElementById('setAutoStart').checked = Boolean(d.autoStart);
    document.getElementById('setUsdToCny').value = d.config.usdToCny ?? 7.1;
    document.getElementById('setPricingMode').value = d.config.runtime?.pricingHistoryMode || 'preserve-first';
    document.getElementById('setDailyBudget').value = d.config.runtime?.anomalyDetection?.dailyBudgetCny ?? 0;
    document.getElementById('setWarnRatio').value = d.config.runtime?.anomalyDetection?.warnRatio ?? 2.5;
    document.getElementById('setContextWarnTokens').value = d.config.runtime?.anomalyDetection?.contextWarnTokens ?? 250000;
    const updEl = document.getElementById('setUpdateUrl');
    if (updEl) updEl.value = d.config.runtime?.updateUrl || '';
    const rbBtn = document.getElementById('btnRollbackPricing');
    if (rbBtn) rbBtn.style.display = d.pricingBackupAvailable ? 'inline-flex' : 'none';
    const anomCfg = d.config.runtime?.anomalyDetection || {};
    document.getElementById('setProjectBudgetCny').value = anomCfg.projectBudgetCny ?? 0;
    document.getElementById('setSessionTokenLimit').value = anomCfg.sessionTokenLimit ?? 0;

    const container = document.getElementById('settingsPricingContainer');
    const primaryId = d.config.primaryGroupId;
    container.innerHTML = (d.config.groups || []).map(g => {
      const models = Array.isArray(g.pricing?.models) ? g.pricing.models : [];
      const canDelete = g.id !== primaryId;
      const hasKey = Boolean(configuredKeysMap[g.id]);
      const qVal = Number(g.quotaMonthlyTokens || 0);
      const feeVal = Number(g.memberFeeCny || 0);
      return `
      <div class="table-card">
        <table>
          <thead>
            <tr>
              <th>
                <span>${esc(g.label)} (${esc(g.currency || 'USD')})</span>
                ${hasKey ? '<span class="tag pass" style="margin-left:6px">已配余额密钥</span>' : ''}
                <span class="mono" style="margin-left:8px;font-weight:400;color:var(--fg-tertiary)">${esc((g.match || []).slice(0, 3).join(', '))}</span>
              </th>
              <th>Input</th>
              <th>Output</th>
              <th>
                <div style="display:flex;align-items:center;justify-content:flex-end;gap:6px;flex-wrap:wrap">
                  <span>月额度</span>
                  <input type="number" min="0" step="1000000" class="price-cell-input group-quota-input" style="width:94px" data-group="${esc(g.id)}" data-qfield="quotaMonthlyTokens" value="${qVal}" title="月度额度 Tokens（0 表示不限）">
                  <span>月费¥</span>
                  <input type="number" min="0" step="1" class="price-cell-input group-quota-input" style="width:62px" data-group="${esc(g.id)}" data-qfield="memberFeeCny" value="${feeVal}" title="订阅月费 CNY">
                  <button class="btn ghost" style="height:24px;padding:0 8px;font-size:11.5px" data-quota-wins="${esc(g.id)}">滚动窗口${(g.quotaWindows || []).length ? ` (${g.quotaWindows.length})` : ''}</button>
                  <button class="btn ghost" style="height:24px;padding:0 8px;font-size:11.5px" data-bal-key="${esc(g.id)}">余额 API</button>
                  <button class="btn ghost" style="height:24px;padding:0 8px;font-size:11.5px" data-add-model="${esc(g.id)}" data-group-label="${esc(g.label)}">+ 模型</button>
                  ${canDelete ? `<button class="btn ghost danger" style="height:24px;padding:0 8px;font-size:11.5px" data-del-provider="${esc(g.id)}" data-group-label="${esc(g.label)}">移除</button>` : ''}
                </div>
              </th>
            </tr>
          </thead>
          <tbody>
            ${models.length ? models.map(m => {
              const tierTip = (m.tiers || []).length
                ? `<span class="tag info" style="margin-left:6px;font-size:10px;padding:1px 5px" title="长上下文阶梯定价">${m.tiers.map(t => '>' + Math.round((t.minContextTokens || 0) / 1000) + 'K').join(',')}</span>`
                : '';
              const pinned = Boolean(m.pinned);
              return `
              <tr>
                <td class="mono">
                  <button type="button" class="btn ghost" style="height:20px;padding:0 5px;font-size:11px;margin-right:4px;opacity:${pinned ? '1' : '.42'}" data-pin-group="${esc(g.id)}" data-pin-match="${esc(m.match)}" data-pinned="${pinned ? '1' : '0'}" title="${pinned ? '已锁定单价（在线同步跳过），点击解锁' : '点击锁定单价，防止在线同步覆盖'}">${pinned ? '🔒' : '🔓'}</button>${esc(m.match)}${tierTip}
                </td>
                <td><input type="number" step="0.0001" min="0" class="price-cell-input" data-group="${esc(g.id)}" data-match="${esc(m.match)}" data-field="input" value="${m.input ?? 0}"></td>
                <td><input type="number" step="0.0001" min="0" class="price-cell-input" data-group="${esc(g.id)}" data-match="${esc(m.match)}" data-field="output" value="${m.output ?? 0}"></td>
                <td><input type="number" step="0.0001" min="0" class="price-cell-input" data-group="${esc(g.id)}" data-match="${esc(m.match)}" data-field="cacheRead" value="${m.cacheRead ?? 0}"></td>
              </tr>`;
            }).join('') : `<tr><td colspan="4" style="text-align:center;color:var(--fg-tertiary);font-size:12px">使用峰谷或默认费率，可点击右上角「+ 模型」新增细化单价</td></tr>`}
          </tbody>
        </table>
      </div>`;
    }).join('');

    container.querySelectorAll('[data-quota-wins]').forEach(btn => {
      btn.addEventListener('click', () => {
        const grp = (settingsConfig?.groups || []).find(x => x.id === btn.dataset.quotaWins);
        if (grp) openQuotaWindowsDrawer(grp);
      });
    });
    container.querySelectorAll('[data-pin-match]').forEach(btn => {
      btn.addEventListener('click', () => {
        const next = btn.dataset.pinned !== '1';
        btn.dataset.pinned = next ? '1' : '0';
        btn.textContent = next ? '🔒' : '🔓';
        btn.style.opacity = next ? '1' : '.42';
      });
    });
    container.querySelectorAll('[data-bal-key]').forEach(btn => {
      btn.addEventListener('click', () => {
        const grp = (settingsConfig?.groups || []).find(x => x.id === btn.dataset.balKey);
        if (grp) openBalanceKeyDrawer(grp);
      });
    });
    container.querySelectorAll('[data-add-model]').forEach(btn => {
      btn.addEventListener('click', () => openAddModelDrawer(btn.dataset.addModel, btn.dataset.groupLabel));
    });
    container.querySelectorAll('[data-del-provider]').forEach(btn => {
      btn.addEventListener('click', async () => {
        if (!confirm(`确认移除供应商「${btn.dataset.groupLabel}」？已有日志不会被删除。`)) return;
        const r = await api.deleteProvider(btn.dataset.delProvider);
        if (r.ok) { await loadSettings(); if (!hasTauri) callbacks.loadData(false); }
      });
    });

    // Render Sources
    const srcEl = document.getElementById('settingsSourcesContainer');
    const sources = d.config.sources || [];
    srcEl.innerHTML = sources.map(s => `
      <div class="setting-row">
        <div class="setting-label" style="min-width:0">
          <b>${esc(s.tool)} <span class="tag info" style="margin-left:6px">${esc(s.parser)}</span></b>
          <span class="mono" style="display:block;overflow:hidden;text-overflow:ellipsis;white-space:nowrap">${esc(s.root)} (${esc(s.filter)})</span>
        </div>
        <div style="display:flex;align-items:center;gap:10px;flex:none">
          <label class="switch"><input type="checkbox" data-toggle-source="${esc(s.id)}" ${s.enabled !== false ? 'checked' : ''}><i></i></label>
          ${s.optional ? `<button class="btn ghost danger" style="height:26px;padding:0 8px;font-size:11.5px" data-del-source="${esc(s.id)}">移除</button>` : ''}
        </div>
      </div>`).join('') || '<div class="empty">暂无已配置数据源</div>';

    srcEl.querySelectorAll('[data-toggle-source]').forEach(inp => {
      inp.addEventListener('change', async () => {
        await api.saveSource({ id: inp.dataset.toggleSource, toggleOnly: true, enabled: inp.checked });
        if (!hasTauri) callbacks.loadData(false);
      });
    });
    srcEl.querySelectorAll('[data-del-source]').forEach(btn => {
      btn.addEventListener('click', async () => {
        if (!confirm(`确认移除数据源「${btn.dataset.delSource}」？`)) return;
        const r = await api.deleteSource(btn.dataset.delSource);
        if (r.ok) { await loadSettings(); if (!hasTauri) callbacks.loadData(false); }
      });
    });

    // Load E2EE multi-device sync & webhook alert settings
    await loadSyncSettings();
    await loadAlertWebhookSettings();
  } catch (_) {}
}

async function loadAlertWebhookSettings() {
  if (!hasTauri) return;
  const r = await api.getAlertConfig();
  if (!r?.ok) return;
  const setChk = (id, v) => { const el = document.getElementById(id); if (el) el.checked = Boolean(v); };
  const setVal = (id, v) => { const el = document.getElementById(id); if (el) el.value = v; };
  setChk('alertWhEnabled', r.enabled);
  setVal('alertWhProvider', r.provider || 'feishu');
  setVal('alertWhCooldown', r.cooldownSecs ?? 300);
  setVal('alertWhUrl', r.hasWebhookUrl ? '••••••••' : '');
  setChk('alertWhBudget', r.onBudgetAnomaly !== false);
  setChk('alertWhContext', r.onContextStoploss !== false);
  setChk('alertWhBreaker', r.onGatewayBreaker !== false);
  const hint = document.getElementById('alertWhUrlHint');
  if (hint) {
    hint.textContent = r.hasWebhookUrl ? `已加密保存：${r.webhookUrlPreview || '已配置'}` : '未配置（保存后使用系统密钥加密落盘）';
  }
}

function collectAlertWebhookConfig() {
  return {
    enabled: Boolean(document.getElementById('alertWhEnabled')?.checked),
    provider: document.getElementById('alertWhProvider')?.value || 'feishu',
    webhookUrl: (document.getElementById('alertWhUrl')?.value || '').trim(),
    cooldownSecs: Math.max(0, Number(document.getElementById('alertWhCooldown')?.value) || 0),
    onBudgetAnomaly: Boolean(document.getElementById('alertWhBudget')?.checked),
    onContextStoploss: Boolean(document.getElementById('alertWhContext')?.checked),
    onGatewayBreaker: Boolean(document.getElementById('alertWhBreaker')?.checked),
  };
}

function toggleSyncTransportRows() {
  const t = document.getElementById('syncTransport')?.value || 'folder';
  const fRow = document.getElementById('syncFolderRow');
  const wRow = document.getElementById('syncWebdavRow');
  const gRow = document.getElementById('syncGistRow');
  if (fRow) fRow.style.display = t === 'folder' ? 'flex' : 'none';
  if (wRow) wRow.style.display = t === 'webdav' ? 'flex' : 'none';
  if (gRow) gRow.style.display = t === 'gist' ? 'flex' : 'none';
}

async function loadSyncSettings() {
  const devTxt = document.getElementById('syncDeviceIdText');
  if (!devTxt || !hasTauri) return;
  const r = await api.getSyncStatus();
  if (!r?.ok) return;
  devTxt.textContent = `设备 ID: ${r.deviceId}`;
  const nameEl = document.getElementById('setDeviceName');
  if (nameEl) nameEl.value = r.deviceName || '';
  const st = r.settings || {};
  const trEl = document.getElementById('syncTransport');
  if (trEl) trEl.value = st.transport || 'folder';
  const fEl = document.getElementById('syncFolderPath');
  if (fEl) fEl.value = st.folderPath || '';
  const wuEl = document.getElementById('syncWebdavUrl');
  if (wuEl) wuEl.value = st.webdavUrl || '';
  const wuserEl = document.getElementById('syncWebdavUser');
  if (wuserEl) wuserEl.value = st.webdavUser || '';
  const gidEl = document.getElementById('syncGistId');
  if (gidEl) gidEl.value = st.gistId || '';
  const phEl = document.getElementById('syncPassHint');
  if (phEl) phEl.textContent = r.hasPassphrase ? '🔒 加密口令已通过 Windows DPAPI 安全保存（留空保持不变）' : '多台设备填写同一口令即可自动加解密合并';
  toggleSyncTransportRows();

  const listEl = document.getElementById('syncDevicesList');
  if (listEl) {
    const devs = r.devices || [];
    const lastStr = st.lastSyncAt ? `最近同步：${st.lastSyncAt}` : '尚未执行跨机同步';
    listEl.innerHTML = `<div style="display:flex;justify-content:space-between;align-items:center;margin-bottom:6px"><b>已关联设备 (${devs.length})</b><span>${esc(lastStr)}</span></div>` +
      (devs.length
        ? `<div style="display:flex;gap:8px;flex-wrap:wrap">${devs.map(d => `<span class="status-chip"><b>${esc(d.deviceName || d.deviceId)}</b>${d.isCurrent ? ' (本机)' : ''} · ${d.eventCount} 条</span>`).join('')}</div>`
        : '<span>当前仅有本机数据</span>');
  }
}

function openBalanceKeyDrawer(group) {
  const hasKey = Boolean(configuredKeysMap[group.id]);
  const guessProv = group.balanceProvider || (
    /deepseek/i.test(group.id) ? 'deepseek' :
    /kimi|moonshot/i.test(group.id) ? 'moonshot' :
    /openrouter/i.test(group.id) ? 'openrouter' :
    /silicon/i.test(group.id) ? 'siliconflow' : 'newapi'
  );
  openInspector(`真实余额同步 · ${group.label}`, `
    <div class="card" style="padding:12px 14px;font-size:12px;color:var(--fg-secondary)">
      🔒 API Key 采用 <b>Windows DPAPI (CryptProtectData)</b> 绑定当前系统账户加密存储于本地 <span class="mono">data/secrets.json</span>，不以明文落盘。
    </div>
    <div class="form-field">
      <label>余额查询接口协议</label>
      <select id="bkProvider">
        <option value="deepseek" ${guessProv === 'deepseek' ? 'selected' : ''}>DeepSeek 官方余额接口</option>
        <option value="openrouter" ${guessProv === 'openrouter' ? 'selected' : ''}>OpenRouter Credits 接口</option>
        <option value="siliconflow" ${guessProv === 'siliconflow' ? 'selected' : ''}>SiliconFlow (硅基流动) 接口</option>
        <option value="moonshot" ${guessProv === 'moonshot' ? 'selected' : ''}>Moonshot (Kimi 开放平台) 接口</option>
        <option value="newapi" ${guessProv === 'newapi' ? 'selected' : ''}>NewAPI / OneAPI 兼容中转站</option>
      </select>
    </div>
    <div class="form-field">
      <label>自定义 Base URL（NewAPI 中转站必填，官方直连留空即可）</label>
      <input id="bkBaseUrl" type="text" placeholder="例如：https://api.your-relay.com" value="${esc(group.balanceBaseUrl || '')}">
    </div>
    <div class="form-field">
      <label>API Key ${hasKey ? '（当前已加密配置，留空保存可清除密钥）' : ''}</label>
      <input id="bkApiKey" type="password" placeholder="sk-..." autocomplete="off">
    </div>
    <div id="bkErr" style="color:var(--red);font-size:12px"></div>
    <button class="btn primary" style="height:36px;justify-content:center" id="bkSubmit">加密保存并立即同步余额</button>
  `);
  document.getElementById('bkSubmit')?.addEventListener('click', async () => {
    const errEl = document.getElementById('bkErr');
    const btn = document.getElementById('bkSubmit');
    errEl.textContent = '';
    btn.disabled = true;
    btn.textContent = '加密并联网查询中…';
    try {
      const d = await api.setBalanceKey(
        group.id,
        document.getElementById('bkProvider').value,
        document.getElementById('bkBaseUrl').value.trim(),
        document.getElementById('bkApiKey').value.trim()
      );
      if (!d.ok) { errEl.textContent = d.error || '保存失败'; return; }
      closeInspector();
      await loadSettings();
    } finally {
      btn.disabled = false;
      btn.textContent = '加密保存并立即同步余额';
    }
  });
}

function openAddProviderDrawer() {
  openInspector('添加自定义供应商', `
    <div class="form-field"><label>供应商名称</label><input id="npLabel" placeholder="例如：OpenRouter / 硅基流动 / 火山方舟"></div>
    <div class="form-field"><label>模型匹配关键词（逗号分隔）</label><input id="npMatch" placeholder="例如：openrouter/, qwen-, doubao-"></div>
    <div class="form-grid-2">
      <div class="form-field"><label>计费币种</label><select id="npCurrency"><option value="USD">USD ($)</option><option value="CNY">CNY (¥)</option></select></div>
      <div class="form-field"><label>计费模式</label><select id="npKind"><option value="payg">按量计费</option><option value="subscription">订阅月额度</option></select></div>
    </div>
    <div class="form-grid-3">
      <div class="form-field"><label>Input / 1M</label><input id="npIn" type="number" step="0.01" value="1.0"></div>
      <div class="form-field"><label>Output / 1M</label><input id="npOut" type="number" step="0.01" value="4.0"></div>
      <div class="form-field"><label>Cache / 1M</label><input id="npCache" type="number" step="0.01" value="0.1"></div>
    </div>
    <div class="form-grid-2">
      <div class="form-field"><label>月度额度（仅订阅填）</label><input id="npQuota" type="number" step="1000000" value="0"></div>
      <div class="form-field"><label>月费 CNY（仅订阅填）</label><input id="npFee" type="number" step="1" value="0"></div>
    </div>
    <div id="npErr" style="color:var(--red);font-size:12px"></div>
    <button class="btn primary" style="height:36px;justify-content:center" id="npSubmit">保存供应商并立即重算</button>
  `);
  document.getElementById('npSubmit')?.addEventListener('click', async () => {
    const errEl = document.getElementById('npErr');
    errEl.textContent = '';
    const d = await api.addProvider({
      label: document.getElementById('npLabel').value,
      match: document.getElementById('npMatch').value,
      currency: document.getElementById('npCurrency').value,
      quotaKind: document.getElementById('npKind').value,
      input: Number(document.getElementById('npIn').value) || 0,
      output: Number(document.getElementById('npOut').value) || 0,
      cacheRead: Number(document.getElementById('npCache').value) || 0,
      quotaMonthlyTokens: Number(document.getElementById('npQuota').value) || 0,
      memberFeeCny: Number(document.getElementById('npFee').value) || 0,
    });
    if (!d.ok) { errEl.textContent = d.error || '添加失败'; return; }
    closeInspector();
    await loadSettings();
    if (!hasTauri) callbacks.loadData(false);
  });
}

function openAddModelDrawer(groupId, groupLabel) {
  openInspector(`添加模型 · ${groupLabel}`, `
    <div class="form-field"><label>模型匹配关键词</label><input id="nmMatch" placeholder="例如：claude-sonnet-4 / qwen3-coder"></div>
    <div class="form-grid-3">
      <div class="form-field"><label>Input / 1M</label><input id="nmIn" type="number" step="0.01" value="1.0"></div>
      <div class="form-field"><label>Output / 1M</label><input id="nmOut" type="number" step="0.01" value="5.0"></div>
      <div class="form-field"><label>Cache / 1M</label><input id="nmCache" type="number" step="0.01" value="0.1"></div>
    </div>
    <div id="nmErr" style="color:var(--red);font-size:12px"></div>
    <button class="btn primary" style="height:36px;justify-content:center" id="nmSubmit">添加模型单价</button>
  `);
  document.getElementById('nmSubmit')?.addEventListener('click', async () => {
    const errEl = document.getElementById('nmErr');
    errEl.textContent = '';
    const d = await api.addModel({
      groupId,
      match: document.getElementById('nmMatch').value,
      input: Number(document.getElementById('nmIn').value) || 0,
      output: Number(document.getElementById('nmOut').value) || 0,
      cacheRead: Number(document.getElementById('nmCache').value) || 0,
    });
    if (!d.ok) { errEl.textContent = d.error || '添加失败'; return; }
    closeInspector();
    await loadSettings();
    if (!hasTauri) callbacks.loadData(false);
  });
}

async function openQuickClassifyDrawer(modelName) {
  const cfg = await api.getConfig();
  const groups = cfg?.groups || [];
  if (!groups.length) return;
  const opts = groups.map(g => `<option value="${esc(g.id)}">${esc(g.label)} (${esc(g.currency || 'USD')})</option>`).join('');
  openInspector(`一键归类模型`, `
    <div class="form-field"><label>模型匹配关键词</label><input id="qcMatch" value="${esc(modelName)}"></div>
    <div class="form-field"><label>归属供应商分组</label><select id="qcGroup">${opts}</select></div>
    <div class="form-grid-3">
      <div class="form-field"><label>Input / 1M</label><input id="qcIn" type="number" step="0.01" value="1.0"></div>
      <div class="form-field"><label>Output / 1M</label><input id="qcOut" type="number" step="0.01" value="5.0"></div>
      <div class="form-field"><label>Cache / 1M</label><input id="qcCache" type="number" step="0.01" value="0.1"></div>
    </div>
    <div id="qcErr" style="color:var(--red);font-size:12px"></div>
    <button class="btn primary" style="height:36px;justify-content:center" id="qcSubmit">保存归类并重算</button>
  `);
  document.getElementById('qcSubmit')?.addEventListener('click', async () => {
    const errEl = document.getElementById('qcErr');
    errEl.textContent = '';
    const d = await api.addModel({
      groupId: document.getElementById('qcGroup').value,
      match: document.getElementById('qcMatch').value,
      input: Number(document.getElementById('qcIn').value) || 0,
      output: Number(document.getElementById('qcOut').value) || 0,
      cacheRead: Number(document.getElementById('qcCache').value) || 0,
    });
    if (!d.ok) { errEl.textContent = d.error || '归类失败'; return; }
    closeInspector();
    await loadSettings();
    callbacks.loadData(true);
  });
}

function openAddSourceDrawer() {
  const PRESETS = {
    custom: { tool: '', root: '', filter: '*.jsonl', parser: 'generic-jsonl' },
    opencode: { tool: 'OpenCode', root: '{home}\\.local\\share\\opencode\\storage\\message', filter: '*.json', parser: 'generic-json' },
    geminiCli: { tool: 'Gemini CLI', root: '{home}\\.gemini\\tmp', filter: '*.json', parser: 'generic-json' },
    cline: { tool: 'Cline', root: '{home}\\AppData\\Roaming\\Code\\User\\globalStorage\\saoudrizwan.claude-dev\\tasks', filter: 'ui_messages.json', parser: 'cline-json' },
    rooCode: { tool: 'Roo Code', root: '{home}\\AppData\\Roaming\\Code\\User\\globalStorage\\rooveterinaryinc.roo-cline\\tasks', filter: 'ui_messages.json', parser: 'cline-json' },
    cursor: { tool: 'Cursor', root: '{home}\\AppData\\Roaming\\Cursor\\logs', filter: '*.jsonl', parser: 'generic-jsonl' },
    windsurf: { tool: 'Windsurf', root: '{home}\\.codeium\\windsurf', filter: '*.jsonl', parser: 'generic-jsonl' },
    claude: { tool: 'Claude Code', root: '{home}\\.claude\\projects', filter: '*.jsonl', parser: 'claude-jsonl' },
    codex: { tool: 'Codex', root: '{home}\\.codex\\sessions', filter: '*.jsonl', parser: 'codex-jsonl' },
  };
  openInspector('接入新本地数据源', `
    <div class="form-field">
      <label>快捷工具预设（可选）</label>
      <select id="nsPreset">
        <option value="custom">自定义工具 / 中转日志</option>
        <option value="opencode">OpenCode</option>
        <option value="geminiCli">Gemini CLI</option>
        <option value="cline">Cline (VS Code 扩展)</option>
        <option value="rooCode">Roo Code (VS Code 扩展)</option>
        <option value="cursor">Cursor（通用 JSONL）</option>
        <option value="windsurf">Windsurf</option>
        <option value="claude">Claude Code</option>
        <option value="codex">OpenAI Codex CLI</option>
      </select>
    </div>
    <div class="form-field"><label>工具名称</label><input id="nsTool" placeholder="例如：Cursor / Cline / 自建代理"></div>
    <div class="form-field">
      <label>日志根目录路径（支持 {home}）</label>
      <div style="display:flex;gap:8px">
        <input id="nsRoot" style="flex:1" placeholder="例如：{home}\\.my-ai-tool\\logs">
        ${hasTauri ? '<button class="btn" id="nsBrowse" type="button" style="height:36px;flex:none">浏览目录…</button>' : ''}
      </div>
    </div>
    <div class="form-grid-2">
      <div class="form-field"><label>文件匹配</label><input id="nsFilter" value="*.jsonl"></div>
      <div class="form-field"><label>日志解析格式</label>
        <select id="nsParser">
          <option value="generic-jsonl">通用 JSONL（自动识别 usage）</option>
          <option value="claude-jsonl">Claude Code JSONL</option>
          <option value="codex-jsonl">Codex JSONL</option>
          <option value="antigravity-jsonl">Antigravity transcript</option>
          <option value="kimi-code">Kimi Code wire.jsonl</option>
        </select>
      </div>
    </div>
    <div id="nsErr" style="color:var(--red);font-size:12px"></div>
    <button class="btn primary" style="height:36px;justify-content:center" id="nsSubmit">接入并立即扫描</button>
  `);
  document.getElementById('nsPreset')?.addEventListener('change', e => {
    const p = PRESETS[e.target.value];
    if (!p) return;
    if (p.tool) document.getElementById('nsTool').value = p.tool;
    if (p.root) document.getElementById('nsRoot').value = p.root;
    document.getElementById('nsFilter').value = p.filter;
    document.getElementById('nsParser').value = p.parser;
  });
  document.getElementById('nsBrowse')?.addEventListener('click', async e => {
    const btn = e.currentTarget;
    btn.disabled = true;
    btn.textContent = '选择中…';
    try {
      const r = await api.pickFolder();
      if (r?.ok && r.path) document.getElementById('nsRoot').value = r.path;
    } finally {
      btn.disabled = false;
      btn.textContent = '浏览目录…';
    }
  });
  document.getElementById('nsSubmit')?.addEventListener('click', async () => {
    const errEl = document.getElementById('nsErr');
    errEl.textContent = '';
    const d = await api.saveSource({
      tool: document.getElementById('nsTool').value,
      root: document.getElementById('nsRoot').value,
      filter: document.getElementById('nsFilter').value,
      parser: document.getElementById('nsParser').value,
    });
    if (!d.ok) { errEl.textContent = d.error || '接入失败'; return; }
    closeInspector();
    await loadSettings();
    if (!hasTauri) callbacks.loadData(false);
  });
}

document.getElementById('btnExportPricing')?.addEventListener('click', async () => {
  const msg = document.getElementById('settingsMsg');
  const res = await api.exportPricing();
  if (!res?.ok || !res.content) {
    if (msg) { msg.style.color = 'var(--red)'; msg.textContent = res?.error || '导出失败'; }
    return;
  }
  const blob = new Blob([res.content], { type: res.mime || 'application/json;charset=utf-8' });
  const url = URL.createObjectURL(blob);
  const a = document.createElement('a');
  a.href = url;
  a.download = res.filename || 'token-monitor-pricing.json';
  document.body.appendChild(a);
  a.click();
  a.remove();
  setTimeout(() => URL.revokeObjectURL(url), 1000);
  if (msg) { msg.style.color = 'var(--green)'; msg.textContent = '已导出纯净费率配置'; }
});
document.getElementById('btnImportPricing')?.addEventListener('click', () => {
  document.getElementById('pricingFileInput')?.click();
});
document.getElementById('pricingFileInput')?.addEventListener('change', async e => {
  const file = e.target.files?.[0];
  e.target.value = '';
  if (!file) return;
  const msg = document.getElementById('settingsMsg');
  try {
    const text = await file.text();
    const r = await api.importPricing(text);
    if (r?.ok) {
      if (msg) { msg.style.color = 'var(--green)'; msg.textContent = `导入成功：更新 ${r.updated ?? 0} 个分组、新增 ${r.added ?? 0} 个分组`; }
      await loadSettings();
      callbacks.loadData(false);
    } else if (msg) {
      msg.style.color = 'var(--red)';
      msg.textContent = r?.error || '导入失败';
    }
  } catch (err) {
    if (msg) { msg.style.color = 'var(--red)'; msg.textContent = '读取文件失败'; }
  }
});
document.getElementById('btnAddProvider')?.addEventListener('click', openAddProviderDrawer);
document.getElementById('btnMergeCatalog')?.addEventListener('click', async () => {
  const msg = document.getElementById('settingsMsg');
  if (msg) msg.textContent = '合并中…';
  const r = await api.mergeDefaultCatalog();
  if (r?.ok) {
    if (msg) msg.textContent = `已合并：新增 ${r.addedGroups ?? 0} 个分组、${r.addedModels ?? 0} 个模型、${r.addedSources ?? 0} 个数据源`;
    await loadSettings();
    callbacks.loadData(false);
  } else if (msg) {
    msg.textContent = r?.error || '合并失败';
  }
});
document.getElementById('btnAddSource')?.addEventListener('click', openAddSourceDrawer);

document.getElementById('btnDiscoverWsl')?.addEventListener('click', async () => {
  openInspector('自动探测 WSL2 数据源', '<div class="empty">正在扫描本机 WSL2 发行版日志目录…</div>');
  const r = await api.discoverWslSources();
  if (!r?.ok) {
    openInspector('自动探测 WSL2 数据源', `<div class="empty">${esc(r?.error || '探测失败')}</div>`);
    return;
  }
  const distros = r.distros || [];
  const items = r.discovered || [];
  const listHtml = items.length
    ? items.map((s, idx) => `
      <label class="card" style="padding:10px 12px;display:flex;align-items:flex-start;gap:10px;cursor:pointer">
        <input type="checkbox" class="wsl-chk" data-idx="${idx}" ${s.alreadyConfigured ? 'disabled' : 'checked'}>
        <div style="min-width:0;flex:1">
          <div><b>${esc(s.tool)}</b> <span class="tag info" style="font-size:10.5px">${esc(s.parser)}</span> ${s.alreadyConfigured ? '<span class="tag pass" style="font-size:10.5px">已接入</span>' : ''}</div>
          <div class="mono" style="font-size:11px;color:var(--fg-tertiary);word-break:break-all;margin-top:3px">${esc(s.root)}</div>
        </div>
      </label>`).join('')
    : `<div class="empty">${distros.length ? `检测到发行版（${esc(distros.join(', '))}），但暂未发现 Claude Code / Codex / Kimi Code / OpenCode 日志目录` : '未检测到已安装的 WSL2 发行版'}</div>`;
  openInspector(`WSL2 数据源探测 (${distros.length} 个发行版)`, `
    <div style="font-size:12px;color:var(--fg-secondary)">自动扫描 <span class="mono">\\\\wsl.localhost\\&lt;distro&gt;\\home\\&lt;user&gt;</span> 下的主流 AI 编程工具日志目录。</div>
    <div style="display:flex;flex-direction:column;gap:8px">${listHtml}</div>
    ${items.some(x => !x.alreadyConfigured) ? '<button class="btn primary" id="wslAddSubmit" style="height:36px;justify-content:center">一键接入选中 WSL2 数据源</button>' : ''}
  `);
  document.getElementById('wslAddSubmit')?.addEventListener('click', async e => {
    const selected = [];
    document.querySelectorAll('.wsl-chk:checked').forEach(ch => {
      const it = items[Number(ch.dataset.idx)];
      if (it) selected.push(it);
    });
    if (!selected.length) return;
    e.currentTarget.disabled = true;
    e.currentTarget.textContent = '接入并扫描中…';
    const res = await api.addWslSources(selected);
    if (res?.ok) {
      closeInspector();
      await loadSettings();
    }
  });
});

document.getElementById('syncTransport')?.addEventListener('change', toggleSyncTransportRows);
document.getElementById('btnPickSyncFolder')?.addEventListener('click', async () => {
  const r = await api.pickFolder();
  if (r?.ok && r.path) {
    const el = document.getElementById('syncFolderPath');
    if (el) el.value = r.path;
  }
});
document.getElementById('btnSaveSync')?.addEventListener('click', async () => {
  const msg = document.getElementById('syncStatusMsg');
  const r = await api.saveSyncConfig({
    enabled: true,
    transport: document.getElementById('syncTransport')?.value || 'folder',
    folderPath: document.getElementById('syncFolderPath')?.value || '',
    webdavUrl: document.getElementById('syncWebdavUrl')?.value || '',
    webdavUser: document.getElementById('syncWebdavUser')?.value || '',
    webdavPassword: document.getElementById('syncWebdavPass')?.value || '',
    gistId: document.getElementById('syncGistId')?.value || '',
    githubToken: document.getElementById('syncGithubPat')?.value || '',
    passphrase: document.getElementById('syncPassphrase')?.value || '',
  });
  if (msg) {
    msg.style.color = r?.ok ? 'var(--green)' : 'var(--red)';
    msg.textContent = r?.ok ? '同步配置已加密保存 ✓' : (r?.error || '保存失败');
  }
  if (r?.ok) {
    ['syncPassphrase', 'syncWebdavPass', 'syncGithubPat'].forEach(id => {
      const el = document.getElementById(id);
      if (el) el.value = '';
    });
    await loadSyncSettings();
  }
});
document.getElementById('btnRunSyncNow')?.addEventListener('click', async e => {
  const btn = e.currentTarget;
  const msg = document.getElementById('syncStatusMsg');
  btn.disabled = true;
  btn.textContent = '加密同步中…';
  try {
    const r = await api.runSyncNow();
    if (msg) {
      msg.style.color = r?.ok ? 'var(--green)' : 'var(--red)';
      msg.textContent = r?.ok
        ? `同步完成：上传 ${r.exportedEvents} 条，合并 ${r.peersPulled} 台设备共 ${r.eventsMerged} 条`
        : (r?.error || '同步失败');
    }
    if (r?.ok) await loadSyncSettings();
  } finally {
    btn.disabled = false;
    btn.textContent = '立即双向加密同步';
  }
});

document.getElementById('setAutoStart')?.addEventListener('change', async e => {
  const enabled = e.target.checked;
  const msg = document.getElementById('settingsMsg');
  const d = await api.setAutoStart(enabled);
  msg.style.color = d.ok ? 'var(--green)' : 'var(--red)';
  msg.textContent = d.ok ? (enabled ? '已开启开机自启' : '已关闭开机自启') : (d.error || '设置失败');
});

document.getElementById('btnSaveSettings')?.addEventListener('click', async () => {
  const msg = document.getElementById('settingsMsg');
  const btn = document.getElementById('btnSaveSettings');
  btn.disabled = true;
  try {
    document.querySelectorAll('.price-cell-input[data-match]').forEach(inp => {
      const gid = inp.dataset.group;
      const match = inp.dataset.match;
      const field = inp.dataset.field;
      if (!groupMap.has(gid)) groupMap.set(gid, new Map());
      const mMap = groupMap.get(gid);
      if (!mMap.has(match)) mMap.set(match, { match });
      mMap.get(match)[field] = Number(inp.value) || 0;
    });
    document.querySelectorAll('[data-pin-match]').forEach(btn => {
      const gid = btn.dataset.pinGroup;
      const match = btn.dataset.pinMatch;
      if (!groupMap.has(gid)) groupMap.set(gid, new Map());
      const mMap = groupMap.get(gid);
      if (!mMap.has(match)) mMap.set(match, { match });
      mMap.get(match).pinned = btn.dataset.pinned === '1';
    });
    document.querySelectorAll('.group-quota-input').forEach(inp => {
      const gid = inp.dataset.group;
      const qfield = inp.dataset.qfield;
      if (!quotaMap.has(gid)) quotaMap.set(gid, {});
      quotaMap.get(gid)[qfield] = Number(inp.value) || 0;
    });
    const allGroupIds = new Set([...groupMap.keys(), ...quotaMap.keys()]);
    const groups = [...allGroupIds].map(id => ({
      id,
      ...(quotaMap.get(id) || {}),
      models: groupMap.has(id) ? [...groupMap.get(id).values()] : [],
    }));
    const payload = {
      usdToCny: Number(document.getElementById('setUsdToCny').value) || 7.1,
      pricingHistoryMode: document.getElementById('setPricingMode').value,
      updateUrl: (document.getElementById('setUpdateUrl')?.value || '').trim(),
      deviceName: (document.getElementById('setDeviceName')?.value || '').trim(),
      anomalyDetection: {
        dailyBudgetCny: Number(document.getElementById('setDailyBudget').value) || 0,
        warnRatio: Number(document.getElementById('setWarnRatio').value) || 2.5,
        contextWarnTokens: Number(document.getElementById('setContextWarnTokens').value) || 250000,
        projectBudgetCny: Math.max(0, Number(document.getElementById('setProjectBudgetCny')?.value) || 0),
        sessionTokenLimit: Math.max(0, Number(document.getElementById('setSessionTokenLimit')?.value) || 0),
      },
      groups,
    };
    const d = await api.saveConfig(payload);
    if (!d.ok) throw new Error(d.error || '保存失败');
    msg.style.color = 'var(--green)';
    msg.textContent = '已保存并重新计算 ✓';
    if (!hasTauri) callbacks.loadData(false);
  } catch (err) {
    msg.style.color = 'var(--red)';
    msg.textContent = err.message;
  } finally {
    btn.disabled = false;
  }
});

document.getElementById('btnCheckUpdate')?.addEventListener('click', async e => {
  const btn = e.currentTarget;
  const row = document.getElementById('updateStatusRow');
  const txt = document.getElementById('updateStatusText');
  const applyBtn = document.getElementById('btnApplyUpdate');
  const url = (document.getElementById('setUpdateUrl')?.value || '').trim();
  btn.disabled = true;
  if (row) row.style.display = 'flex';
  if (txt) { txt.style.color = 'var(--fg-secondary)'; txt.textContent = '正在检查更新…'; }
  try {
    const r = await api.checkUpdate(url);
    if (!r?.ok) {
      if (txt) { txt.style.color = 'var(--red)'; txt.textContent = r?.error || '检查更新失败'; }
      if (applyBtn) applyBtn.style.display = 'none';
    } else if (r.hasUpdate) {
      if (txt) { txt.style.color = 'var(--green)'; txt.textContent = `发现新版本 v${r.latestVersion}（当前 v${r.currentVersion}）${r.notes ? ' · ' + r.notes : ''}`; }
      if (applyBtn) applyBtn.style.display = 'inline-flex';
    } else {
      if (txt) { txt.style.color = 'var(--fg-secondary)'; txt.textContent = `当前 v${r.currentVersion} 已是最新版本`; }
      if (applyBtn) applyBtn.style.display = 'none';
    }
  } finally {
    btn.disabled = false;
  }
});

document.getElementById('btnApplyUpdate')?.addEventListener('click', async e => {
  const btn = e.currentTarget;
  const row = document.getElementById('updateStatusRow');
  const txt = document.getElementById('updateStatusText');
  const url = (document.getElementById('setUpdateUrl')?.value || '').trim();
  btn.disabled = true;
  if (row) row.style.display = 'flex';
  if (txt) { txt.style.color = 'var(--fg-secondary)'; txt.textContent = '正在下载更新并校验 SHA-256（支持断点续传）…'; }
  try {
    const r = await api.downloadAndApplyUpdate(url);
    if (r?.ok) {
      if (txt) { txt.style.color = 'var(--green)'; txt.textContent = r.message || '更新已就绪，重启后生效'; }
      btn.style.display = 'none';
    } else {
      if (txt) { txt.style.color = 'var(--red)'; txt.textContent = r?.error || '更新失败'; }
    }
  } finally {
    btn.disabled = false;
  }
});

document.getElementById('btnRollbackUpdate')?.addEventListener('click', async e => {
  const btn = e.currentTarget;
  const row = document.getElementById('updateStatusRow');
  const txt = document.getElementById('updateStatusText');
  btn.disabled = true;
  if (row) row.style.display = 'flex';
  try {
    const r = await api.rollbackUpdate();
    if (txt) {
      txt.style.color = r?.ok ? 'var(--green)' : 'var(--red)';
      txt.textContent = r?.ok ? (r.message || '已回滚至上一版本') : (r?.error || '回滚失败');
    }
  } finally {
    btn.disabled = false;
  }
});


function openQuotaWindowsDrawer(group) {
  let list = Array.isArray(group.quotaWindows) ? JSON.parse(JSON.stringify(group.quotaWindows)) : [];
  const renderDrawer = () => {
    const rowsHtml = list.length
      ? list.map((w, idx) => `
        <div class="card" style="padding:10px 12px;display:flex;flex-direction:column;gap:8px">
          <div style="display:flex;justify-content:space-between;align-items:center;gap:8px">
            <input type="text" class="qw-inp" data-idx="${idx}" data-f="label" value="${esc(w.label || '')}" placeholder="窗口名称（如 5h 滚动）" style="flex:1">
            <button class="btn ghost danger" style="height:24px;padding:0 8px;font-size:11.5px" data-qw-del="${idx}">删除</button>
          </div>
          <div class="form-grid-3">
            <div class="form-field"><label>类型</label>
              <select class="qw-inp" data-idx="${idx}" data-f="kind">
                <option value="rolling_hours" ${w.kind === 'rolling_hours' ? 'selected' : ''}>滚动小时</option>
                <option value="rolling_days" ${w.kind === 'rolling_days' ? 'selected' : ''}>滚动天数</option>
                <option value="calendar_month" ${w.kind === 'calendar_month' ? 'selected' : ''}>自然月</option>
              </select>
            </div>
            <div class="form-field"><label>时长 (h/天)</label><input type="number" min="1" class="qw-inp" data-idx="${idx}" data-f="windowValue" value="${w.windowValue ?? 5}"></div>
            <div class="form-field"><label>计量口径</label>
              <select class="qw-inp" data-idx="${idx}" data-f="metric">
                <option value="tokens" ${w.metric === 'tokens' ? 'selected' : ''}>Tokens</option>
                <option value="requests" ${w.metric === 'requests' ? 'selected' : ''}>请求数</option>
                <option value="cost_cny" ${w.metric === 'cost_cny' ? 'selected' : ''}>CNY ¥</option>
                <option value="cost_usd" ${w.metric === 'cost_usd' ? 'selected' : ''}>USD $</option>
              </select>
            </div>
          </div>
          <div class="form-grid-2">
            <div class="form-field"><label>上限额度</label><input type="number" min="1" step="any" class="qw-inp" data-idx="${idx}" data-f="limit" value="${w.limit ?? 50000000}"></div>
            <div class="form-field"><label>预警比例 (0.1~0.99)</label><input type="number" min="0.1" max="0.99" step="0.05" class="qw-inp" data-idx="${idx}" data-f="warnFraction" value="${w.warnFraction ?? 0.8}"></div>
          </div>
        </div>`).join('')
      : '<div class="empty">暂未配置滚动配额窗口，可点击下方预设一键添加</div>';
    openInspector(`多维滚动配额 · ${group.label}`, `
      <div style="font-size:12px;color:var(--fg-secondary)">配置 5 小时滚动限额、7 天周限额等窗口后，系统将实时计算燃尽率 ETA 与滑出释放时间。</div>
      <div style="display:flex;gap:6px;flex-wrap:wrap">
        <button class="btn ghost" id="qwPreset5h" type="button">+ 5h 滚动窗口 (50M Tok)</button>
        <button class="btn ghost" id="qwPreset7d" type="button">+ 7天周限额 (300M Tok)</button>
        <button class="btn ghost" id="qwPresetReq" type="button">+ 5h 请求窗 (500 次)</button>
      </div>
      <div id="qwList" style="display:flex;flex-direction:column;gap:10px">${rowsHtml}</div>
      <div id="qwErr" style="color:var(--red);font-size:12px"></div>
      <button class="btn primary" id="qwSave" style="height:36px;justify-content:center">保存滚动窗口配置</button>
    `);
    document.querySelectorAll('.qw-inp').forEach(el => {
      el.addEventListener('change', () => {
        const idx = Number(el.dataset.idx);
        const f = el.dataset.f;
        if (!list[idx]) return;
        list[idx][f] = (f === 'windowValue' || f === 'limit' || f === 'warnFraction') ? (Number(el.value) || 0) : el.value;
      });
    });
    document.querySelectorAll('[data-qw-del]').forEach(btn => {
      btn.addEventListener('click', () => {
        list.splice(Number(btn.dataset.qwDel), 1);
        renderDrawer();
      });
    });
    document.getElementById('qwPreset5h')?.addEventListener('click', () => {
      list.push({ id: `w5h-${Date.now()}`, label: '5h 滚动窗口', kind: 'rolling_hours', windowValue: 5, metric: 'tokens', limit: 50000000, warnFraction: 0.75 });
      renderDrawer();
    });
    document.getElementById('qwPreset7d')?.addEventListener('click', () => {
      list.push({ id: `w7d-${Date.now()}`, label: '7天周限额', kind: 'rolling_days', windowValue: 7, metric: 'tokens', limit: 300000000, warnFraction: 0.8 });
      renderDrawer();
    });
    document.getElementById('qwPresetReq')?.addEventListener('click', () => {
      list.push({ id: `wreq-${Date.now()}`, label: '5h 快速请求', kind: 'rolling_hours', windowValue: 5, metric: 'requests', limit: 500, warnFraction: 0.8 });
      renderDrawer();
    });
    document.getElementById('qwSave')?.addEventListener('click', async () => {
      const r = await api.saveQuotaWindows(group.id, list);
      if (!r?.ok) {
        const err = document.getElementById('qwErr');
        if (err) err.textContent = r?.error || '保存失败';
        return;
      }
      closeInspector();
      await loadSettings();
    });
  };
  renderDrawer();
}

function openOnlinePricingSyncDrawer() {
  let latestPreview = null;
  openInspector('在线同步最新模型费率', `
    <div class="form-field">
      <label>在线费率源</label>
      <select id="psSource">
        <option value="openrouter">OpenRouter 官方模型目录（全球全量）</option>
        <option value="litellm">LiteLLM 官方价目表（含 >128K / >200K 阶梯价）</option>
        <option value="custom">自定义 JSON URL</option>
      </select>
    </div>
    <div class="form-field" id="psCustomWrap" style="display:none">
      <label>自定义费率 JSON 地址</label>
      <input id="psCustomUrl" type="text" placeholder="https://example.com/pricing.json">
    </div>
    <label style="display:flex;align-items:center;gap:8px;font-size:12px;color:var(--fg-secondary);cursor:pointer">
      <input type="checkbox" id="psIncludeAll"> 拉取源内全部模型（默认仅同步已有模型与热门编程模型）
    </label>
    <button class="btn primary" id="psFetch" style="height:34px;justify-content:center">拉取并生成变更 Diff 预览</button>
    <div id="psArea" style="display:flex;flex-direction:column;gap:8px"></div>
  `);
  document.getElementById('psSource')?.addEventListener('change', e => {
    const w = document.getElementById('psCustomWrap');
    if (w) w.style.display = e.target.value === 'custom' ? 'flex' : 'none';
  });
  document.getElementById('psFetch')?.addEventListener('click', async e => {
    const btn = e.currentTarget;
    const area = document.getElementById('psArea');
    btn.disabled = true;
    btn.textContent = '联网拉取解析中…';
    area.innerHTML = '<div class="empty">正在拉取远程费率表并比对本地单价…</div>';
    try {
      const src = document.getElementById('psSource').value;
      const customUrl = document.getElementById('psCustomUrl')?.value?.trim() || '';
      const includeAll = Boolean(document.getElementById('psIncludeAll')?.checked);
      const res = await api.previewOnlinePricing(src, customUrl, includeAll);
      if (!res?.ok) {
        area.innerHTML = `<div class="card" style="padding:12px;color:var(--red)">${esc(res?.error || '拉取失败')}</div>`;
        return;
      }
      latestPreview = res;
      const items = res.items || [];
      const rows = items.slice(0, 80).map((it, idx) => {
        const badge = it.action === 'add' ? '<span class="tag pass">新增</span>'
          : (it.action === 'skip_pinned' ? '<span class="tag info">🔒 锁定跳过</span>' : '<span class="tag warn">调价</span>');
        const oldStr = it.oldInput != null ? `${it.oldInput}/${it.oldOutput}` : '-';
        const newStr = `${it.newInput}/${it.newOutput}`;
        const tierBadge = (it.newTiers || []).length ? ' <span class="tag info" style="font-size:10px">阶梯</span>' : '';
        return `<tr>
          <td><input type="checkbox" class="ps-chk" data-idx="${idx}" ${it.action !== 'skip_pinned' ? 'checked' : 'disabled'}></td>
          <td class="mono">${esc(it.matchKey)}${tierBadge}<div style="font-size:10.5px;color:var(--fg-tertiary)">${esc(it.groupLabel)}</div></td>
          <td>${badge}</td>
          <td class="num" style="font-size:11.5px">${oldStr} → <b>${newStr}</b></td>
        </tr>`;
      }).join('');
      area.innerHTML = `
        <div class="card" style="padding:10px 12px;font-size:12px">
          解析到 <b>${res.fetchedCount}</b> 个模型：新增 <b>${res.addedCount}</b>、调价 <b>${res.updatedCount}</b>、已锁定跳过 <b>${res.skippedPinnedCount}</b>
        </div>
        ${items.length ? `
          <div class="table-card" style="max-height:300px;overflow:auto">
            <table><thead><tr><th></th><th>模型</th><th>变更</th><th>In/Out</th></tr></thead><tbody>${rows}</tbody></table>
          </div>
          <button class="btn primary" id="psApply" style="height:36px;justify-content:center">应用选中费率（自动备份可回滚）</button>
        ` : '<div class="empty">当前本地费率与远程一致，无需更新 ✓</div>'}`;
      document.getElementById('psApply')?.addEventListener('click', async ev => {
        const abtn = ev.currentTarget;
        const selected = [];
        document.querySelectorAll('.ps-chk:checked').forEach(ch => {
          const it = latestPreview.items[Number(ch.dataset.idx)];
          if (it) selected.push(it);
        });
        if (!selected.length) return;
        abtn.disabled = true;
        abtn.textContent = '写入并重算中…';
        const r = await api.applyOnlinePricing(selected, latestPreview.source || 'online');
        if (r?.ok) {
          closeInspector();
          await loadSettings();
          const msg = document.getElementById('settingsMsg');
          if (msg) { msg.style.color = 'var(--green)'; msg.textContent = `在线同步完成：新增 ${r.added}、更新 ${r.updated}、锁定保护 ${r.skippedPinned}`; }
        } else {
          abtn.disabled = false;
          abtn.textContent = r?.error || '应用失败';
        }
      });
    } finally {
      btn.disabled = false;
      btn.textContent = '拉取并生成变更 Diff 预览';
    }
  });
}

document.getElementById('btnOnlineSyncPricing')?.addEventListener('click', openOnlinePricingSyncDrawer);
document.getElementById('btnRollbackPricing')?.addEventListener('click', async () => {
  if (!confirm('确认回滚至上一次在线同步前的费率快照？')) return;
  const r = await api.rollbackOnlinePricing();
  const msg = document.getElementById('settingsMsg');
  if (r?.ok) {
    if (msg) { msg.style.color = 'var(--green)'; msg.textContent = `已回滚至 ${r.restoredFrom || '上一份备份'}`; }
    await loadSettings();
  } else if (msg) {
    msg.style.color = 'var(--red)';
    msg.textContent = r?.error || '回滚失败';
  }
});

document.getElementById('btnSaveAlertWh')?.addEventListener('click', async e => {
  const btn = e.currentTarget;
  const msg = document.getElementById('alertWhMsg');
  btn.disabled = true;
  try {
    const r = await api.saveAlertConfig(collectAlertWebhookConfig());
    if (r?.ok) {
      if (msg) { msg.style.color = 'var(--green)'; msg.textContent = '告警配置已加密保存 ✓'; }
      await loadAlertWebhookSettings();
    } else if (msg) {
      msg.style.color = 'var(--red)';
      msg.textContent = r?.error || '保存失败';
    }
  } finally {
    btn.disabled = false;
  }
});

document.getElementById('btnTestAlertWh')?.addEventListener('click', async e => {
  const btn = e.currentTarget;
  const msg = document.getElementById('alertWhMsg');
  btn.disabled = true;
  if (msg) { msg.style.color = 'var(--fg-secondary)'; msg.textContent = '正在发送测试消息…'; }
  try {
    const r = await api.testAlertWebhook(collectAlertWebhookConfig());
    if (r?.ok) {
      if (msg) { msg.style.color = 'var(--green)'; msg.textContent = `发送成功 (HTTP ${r.status} · ${r.latencyMs || 0}ms)`; }
    } else if (msg) {
      msg.style.color = 'var(--red)';
      msg.textContent = r?.error || '发送失败';
    }
  } finally {
    btn.disabled = false;
  }
});

export {
  loadSettings,
  openBalanceKeyDrawer,
  openAddProviderDrawer,
  openAddModelDrawer,
  openQuickClassifyDrawer,
  openAddSourceDrawer,
};
