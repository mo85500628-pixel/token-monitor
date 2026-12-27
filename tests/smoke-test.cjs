const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const { pathToFileURL } = require('node:url');
const { execFileSync } = require('node:child_process');

const root = path.resolve(__dirname, '..');
const jsDir = path.join(root, 'app', 'js');

function listJsFiles() {
  return fs.readdirSync(jsDir).filter(f => f.endsWith('.js')).sort();
}

function collectModuleExports(src) {
  const exps = new Set();
  for (const m of src.matchAll(/export\s+(?:async\s+)?function\s+([A-Za-z0-9_$]+)/g)) exps.add(m[1]);
  for (const m of src.matchAll(/export\s+(?:const|let|var|class)\s+([A-Za-z0-9_$]+)/g)) exps.add(m[1]);
  for (const m of src.matchAll(/export\s*\{([^}]+)\}/g)) {
    for (const part of m[1].split(',')) {
      const p = part.trim();
      if (!p) continue;
      const asMatch = p.split(/\s+as\s+/);
      exps.add((asMatch[1] || asMatch[0]).trim());
    }
  }
  return exps;
}

test('1. ES Module 语法与跨文件导出符号静态链接审计', () => {
  const files = listJsFiles();
  assert.ok(files.length >= 8, `Expected >= 8 JS modules, got ${files.length}`);

  const exportsMap = {};
  for (const f of files) {
    const full = path.join(jsDir, f);
    execFileSync(process.execPath, ['--check', full], { stdio: 'pipe' });
    exportsMap[f] = collectModuleExports(fs.readFileSync(full, 'utf8'));
  }

  const missing = [];
  for (const f of files) {
    const src = fs.readFileSync(path.join(jsDir, f), 'utf8');
    for (const m of src.matchAll(/import\s*\{([^}]+)\}\s*from\s*['"]\.\/([^'"]+)['"]/g)) {
      const target = m[2];
      const targetExps = exportsMap[target];
      assert.ok(targetExps, `${f} imports missing module ./${target}`);
      const names = m[1]
        .split(',')
        .map(s => s.trim().split(/\s+as\s+/)[0].trim())
        .filter(Boolean);
      for (const n of names) {
        if (!targetExps.has(n)) {
          missing.push(`${f} -> ./${target} missing export '${n}'`);
        }
      }
    }
  }
  assert.deepEqual(missing, [], `Broken ES module imports detected:\n${missing.join('\n')}`);
});

test('2. HTML / CSS / DOM ID 完整性与内联脚本语法契约', () => {
  const mainHtml = fs.readFileSync(path.join(root, 'app', 'monitor-ui.html'), 'utf8');
  const coreSrc = fs.readFileSync(path.join(jsDir, 'core.js'), 'utf8');

  // Verify every nav data-view and every VIEW_TITLES entry has a #view-<id> container
  const titleBlockMatch = coreSrc.match(/const\s+VIEW_TITLES\s*=\s*\{([\s\S]*?)\};/);
  assert.ok(titleBlockMatch, 'VIEW_TITLES not found in core.js');
  const viewTitles = new Set([...titleBlockMatch[1].matchAll(/^\s*(?:'([a-z0-9_-]+)'|([a-z0-9_-]+))\s*:/gm)].map(m => m[1] || m[2]));
  const navViews = [...mainHtml.matchAll(/class=["']nav-item[^"']*["'][^>]*data-view=["']([^"']+)["']/g)].map(m => m[1]);
  assert.equal(navViews.length, 7, `Expected 7 consolidated sidebar nav items, got ${navViews.length}: ${navViews.join(',')}`);
  for (const v of navViews) {
    assert.ok(mainHtml.includes(`id="view-${v}"`), `Missing section #view-${v} in monitor-ui.html`);
    assert.ok(viewTitles.has(v), `Missing VIEW_TITLES.${v} in core.js`);
  }
  assert.ok(viewTitles.size >= 13, `Expected >= 13 VIEW_TITLES (including gateway-shield), got ${viewTitles.size}`);
  for (const v of viewTitles) {
    assert.ok(mainHtml.includes(`id="view-${v}"`), `Missing section #view-${v} in monitor-ui.html`);
  }

  // Verify all getElementById() references resolve to HTML or dynamic JS templates
  const knownIds = new Set([...mainHtml.matchAll(/\bid=["']([^"']+)["']/g)].map(m => m[1]));
  for (const f of listJsFiles()) {
    const src = fs.readFileSync(path.join(jsDir, f), 'utf8');
    for (const m of src.matchAll(/\bid=["']([^"'$]+)["']/g)) knownIds.add(m[1]);
  }
  const missingIds = [];
  for (const f of listJsFiles()) {
    const src = fs.readFileSync(path.join(jsDir, f), 'utf8');
    for (const m of src.matchAll(/getElementById\(\s*['"]([^'"]+)['"]\s*\)/g)) {
      if (!knownIds.has(m[1])) missingIds.push(`${f}: #${m[1]}`);
    }
  }
  assert.deepEqual(missingIds, [], `Missing DOM IDs:\n${missingIds.join('\n')}`);

  // Verify inline <script> blocks in monitor-ui.html, popover.html, hud.html
  for (const rel of ['app/monitor-ui.html', 'app/popover.html', 'app/hud.html']) {
    const html = fs.readFileSync(path.join(root, rel), 'utf8');
    for (const m of html.matchAll(/<script(?:\s+[^>]*)?>([\s\S]*?)<\/script>/gi)) {
      const tag = m[0].slice(0, m[0].indexOf('>') + 1);
      if (/src=/i.test(tag) || /type=["']module["']/i.test(tag)) continue;
      const body = m[1].trim();
      if (!body) continue;
      new vm.Script(body, { filename: rel });
    }
  }
});

test('3. 前端 <-> Rust Tauri IPC 命令注册与参数契约', () => {
  const srcDir = path.join(root, 'src-tauri', 'src');
  const mainRs = fs.readFileSync(path.join(srcDir, 'main.rs'), 'utf8');
  const handlerMatch = mainRs.match(/tauri::generate_handler!\[([\s\S]*?)\]/);
  assert.ok(handlerMatch, 'generate_handler! not found in main.rs');
  const registered = new Set(
    handlerMatch[1]
      .split(',')
      .map(s => s.trim())
      .filter(Boolean)
      .map(s => s.split('::').pop())
      .filter(s => s.startsWith('cmd_'))
  );

  const cmdDir = path.join(srcDir, 'app_commands');
  const rustSources = [mainRs];
  if (fs.existsSync(cmdDir)) {
    for (const f of fs.readdirSync(cmdDir).filter(f => f.endsWith('.rs')).sort()) {
      rustSources.push(fs.readFileSync(path.join(cmdDir, f), 'utf8'));
    }
  }

  const snakeToCamel = s => s.replace(/_([a-z0-9])/g, (_, c) => c.toUpperCase());
  const rustCmds = {};
  const cmdRegex = /#\[tauri::command\]\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+(cmd_[a-zA-Z0-9_]+)\s*\(([\s\S]*?)\)\s*(?:->|\{)/g;
  for (const srcTxt of rustSources) {
    for (const m of srcTxt.matchAll(cmdRegex)) {
      const name = m[1];
      const params = [];
      for (const line of m[2].split(',')) {
        const t = line.trim();
        if (!t) continue;
        const colonIdx = t.indexOf(':');
        if (colonIdx === -1) continue;
        const pName = t.slice(0, colonIdx).trim().replace(/^mut\s+/, '');
        const pType = t.slice(colonIdx + 1).trim();
        if (pType.includes('AppHandle') || pType.includes('State<') || pType.includes('Window') || pType.includes('WebviewWindow')) continue;
        params.push({ rust: pName, js: snakeToCamel(pName), optional: pType.startsWith('Option<') });
      }
      rustCmds[name] = params;
    }
  }

  assert.ok(registered.size >= 65, `Expected >= 65 IPC commands, got ${registered.size}`);
  const frontFiles = [
    'app/monitor-ui.html',
    'app/popover.html',
    'app/hud.html',
    ...listJsFiles().map(f => `app/js/${f}`),
  ];
  const issues = [];
  for (const rel of frontFiles) {
    const txt = fs.readFileSync(path.join(root, rel), 'utf8');
    for (const m of txt.matchAll(/(?:safeInvoke|tauriInvoke|invoke)\(\s*['"](cmd_[a-zA-Z0-9_]+)['"](?:\s*,\s*\{([^}]*)\})?\s*\)/g)) {
      const cmd = m[1];
      if (!registered.has(cmd)) issues.push(`${rel}: unregistered IPC command '${cmd}'`);
      if (!rustCmds[cmd]) {
        issues.push(`${rel}: missing Rust handler '${cmd}'`);
        continue;
      }
      const passed = new Set();
      if (m[2] && m[2].trim()) {
        for (const part of m[2].split(',')) {
          const k = part.split(':')[0].trim();
          if (k) passed.add(k);
        }
      }
      for (const p of rustCmds[cmd]) {
        if (!p.optional && !passed.has(p.js)) {
          issues.push(`${rel} -> ${cmd}: missing required param '${p.js}' (rust '${p.rust}')`);
        }
      }
    }
  }
  assert.deepEqual(issues, [], `IPC contract violations:\n${issues.join('\n')}`);
});

test('4. 前端全模块真实动态加载与全部 12 个视图渲染运行测试', async () => {
  const snapPath = path.join(root, 'data', 'snapshot.json');
  const realSnap = fs.existsSync(snapPath)
    ? JSON.parse(fs.readFileSync(snapPath, 'utf8'))
    : {
        generatedAt: '2026-12-23',
        today: '2026-12-23',
        totals: { totalTokens: 1000, requests: 2, input: 600, output: 400, cacheRead: 0, cacheWrite: 0 },
        todayTotals: { totalTokens: 1000, requests: 2 },
        byModel: {},
        byProject: {},
        byTool: {},
        bySession: {},
        byDayAll: {},
        days: [],
        sessionMeta: {},
        quality: { score: 100, status: 'good', checks: [] },
        quota: { valueCny: 0, providers: [] },
        anomaly: { isAnomaly: false, reasons: [], todayCostCny: 0 },
      };

  function makeClassList() {
    const s = new Set();
    return {
      add: (...cs) => cs.forEach(c => s.add(c)),
      remove: (...cs) => cs.forEach(c => s.delete(c)),
      toggle: (c, force) => {
        if (force === undefined) {
          if (s.has(c)) { s.delete(c); return false; }
          s.add(c); return true;
        }
        if (force) s.add(c); else s.delete(c);
        return Boolean(force);
      },
      contains: c => s.has(c),
    };
  }

  function makeCtx2d() {
    const grad = { addColorStop() {} };
    return new Proxy({}, {
      get(_t, prop) {
        if (prop === 'createLinearGradient' || prop === 'createRadialGradient') return () => grad;
        if (prop === 'measureText') return txt => ({ width: String(txt ?? '').length * 8 });
        return () => {};
      },
      set() { return true; },
    });
  }

  function makeElement(tag = 'div', id = '') {
    const listeners = new Map();
    const el = {
      tagName: tag.toUpperCase(),
      id,
      value: '',
      checked: false,
      disabled: false,
      textContent: '',
      innerHTML: '',
      width: 960,
      height: 1240,
      options: [],
      dataset: {},
      style: { setProperty() {}, getPropertyValue() { return ''; } },
      className: '',
      classList: makeClassList(),
      children: [],
      offsetWidth: 100,
      offsetHeight: 30,
      addEventListener(type, fn) {
        if (!listeners.has(type)) listeners.set(type, []);
        listeners.get(type).push(fn);
      },
      removeEventListener() {},
      dispatchEvent() { return true; },
      click() {
        for (const fn of listeners.get('click') || []) fn({ target: el, preventDefault() {}, stopPropagation() {} });
      },
      appendChild(c) { el.children.push(c); return c; },
      remove() {},
      focus() {},
      blur() {},
      setAttribute() {},
      getAttribute() { return ''; },
      closest() { return null; },
      querySelector() { return makeElement('div'); },
      querySelectorAll() { return []; },
      getContext() { return makeCtx2d(); },
      toDataURL() { return 'data:image/png;base64,iVBORw0KGgo='; },
      toBlob(cb) { cb({ type: 'image/png', size: 128 }); },
      getBoundingClientRect() { return { left: 0, top: 0, width: 100, height: 30, right: 100, bottom: 30 }; },
    };
    return el;
  }

  const els = new Map();
  const getEl = id => {
    if (!els.has(id)) els.set(id, makeElement(id === 'wrappedCanvas' ? 'canvas' : 'div', id));
    return els.get(id);
  };
  // Seed defaults expected by wrapped-ui / gateway-ui / xray-ui
  getEl('wrappedTheme').value = 'midnight';
  getEl('wrappedLayout').value = 'portrait';
  getEl('wrappedPeriod').value = 'month';
  getEl('wrappedScale').value = '3';
  getEl('wrappedFunFact').checked = true;
  getEl('wrappedSignature').value = '@test-user';
  getEl('radarWindow').value = '30';
  getEl('xrayWindow').value = '30';
  getEl('roiWindow').value = '30';

  const uncaught = [];
  const winMock = {
    innerWidth: 1280,
    innerHeight: 860,
    hidden: false,
    __TM_WIN_BOUND__: false,
    addEventListener() {},
    removeEventListener() {},
    matchMedia: () => ({ matches: true, addEventListener() {} }),
    requestAnimationFrame: cb => setTimeout(() => cb(0), 0),
    __TAURI__: {
      core: {
        invoke: async cmd => {
          if (cmd === 'cmd_get_data') return realSnap;
          if (cmd === 'cmd_get_config') return { ok: true, version: '5.3.0', appearance: 'dark', hudVisible: false, config: { sources: [], groups: [], runtime: {} }, configuredKeys: {} };
          if (cmd === 'cmd_gateway_status') return { running: false, address: '127.0.0.1:8641', metrics: { budgetDowngradedCount: 0, auxRoutedCount: 0, offloadCount: 0, offloadTokensSaved: 0, offloadSavingsCny: 0, cacheStabilizedCount: 0, cacheDriftCount: 0, estimatedSavingsCny: 0, totalCombinedSavingsCny: 0 }, endpoints: {}, config: { host: '127.0.0.1', port: 8641, upstreams: [], circuitBreaker: {}, autoRouting: {}, shield: { cacheGuard: {}, offload: {}, auxRouting: {}, headroom: {} } }, leaderboard: [], recentEvents: [] };
          if (cmd === 'cmd_gateway_probe_upstream') return { ok: true, reachable: true, latencyMs: 12, modelCount: 2 };
          if (cmd === 'cmd_gateway_probe_headroom') return { ok: false, reachable: false, latencyMs: 5, error: 'not running' };
          if (cmd === 'cmd_gateway_offload_stats') return { ok: true, dir: 'data/offload', fileCount: 0, totalBytes: 0 };
          if (cmd === 'cmd_gateway_clear_offloads') return { ok: true, deletedFiles: 0, freedBytes: 0 };
          if (cmd === 'cmd_list_plugins') return { ok: true, dir: 'adapters', plugins: [], presets: [{ id: 'aider-jsonl', name: 'Aider 日志适配器', tool: 'Aider', fields: {} }], template: { id: 'demo', tool: 'Demo', fields: {} } };
          if (cmd === 'cmd_sniff_plugin') return { ok: true, sampledLines: 1, adapter: { id: 'demo-auto', tool: 'Demo', fields: {} }, detectedFields: {}, preview: { matchedRecords: 1 } };
          if (cmd === 'cmd_get_alert_config') return { ok: true, enabled: false, provider: 'feishu', hasWebhookUrl: false, webhookUrlPreview: '', cooldownSecs: 300, onBudgetAnomaly: true, onContextStoploss: true, onGatewayBreaker: true, recentDeliveries: [] };
          if (cmd === 'cmd_save_alert_config') return { ok: true };
          if (cmd === 'cmd_test_alert_webhook') return { ok: true, status: 200, latencyMs: 15 };
          if (cmd === 'cmd_get_wrapped_stats') return {
            period: 'month',
            periodLabel: '近 30 天月战报',
            range: { start: '2026-11-23', end: '2026-12-23' },
            titleBadge: '十亿 Token 架构师',
            timePersona: '星夜极客指挥官',
            totals: { tokens: 1210000000, input: 150000000, output: 60000000, cacheRead: 1000000000, requests: 5294, cacheHitRate: 78.2, costCny: 2151.9, cacheSavingsCny: 4629.1 },
            activity: { activeDays: 24, longestStreak: 8, peakDay: '2026-12-02', peakHour: 22, hourly: new Array(24).fill(10), dailySeries: Array.from({ length: 30 }, (_, i) => ({ day: `2026-12-${String((i % 28) + 1).padStart(2, '0')}`, tokens: (i + 1) * 1000 })) },
            highlights: { avgDailyTokens: 50416666, bookCount: 1613.3, coffeeCount: 154, costPerKloc: 10.44 },
            git: { commits: 46, linesAdded: 206173, linesDeleted: 13033 },
            topModels: [{ model: 'openai/gpt-5.4', tokens: 341590000, share: 28.2 }, { model: 'gemini-4-neon', tokens: 180000000, share: 14.9 }],
            topProjects: [{ project: 'token-monitor', tokens: 200000000, share: 16.5 }],
            topTools: [{ tool: 'Kimi Code', tokens: 800000000, share: 66.1 }, { tool: 'Antigravity', tokens: 410000000, share: 33.9 }],
          };
          if (cmd === 'cmd_global_xray') return { ok: true, summary: {}, topTools: [], topMcpServers: [], topBloatedPaths: [] };
          if (cmd === 'cmd_finops_radar') return { ok: true, contextBuckets: [], leakageSessions: [], sameModelOpps: [] };
          if (cmd === 'cmd_git_roi') return { ok: true, summary: {}, projects: [] };
          if (cmd === 'cmd_get_ecosystem_configs') return { ok: true, configs: {} };
          if (cmd === 'cmd_get_sync_status') return { ok: true, devices: [], config: {} };
          return { ok: true };
        },
      },
      event: { listen: async () => () => {} },
      window: {
        getCurrentWindow: () => ({
          startDragging: async () => {},
          toggleMaximize: async () => {},
          minimize: async () => {},
          hide: async () => {},
          close: async () => {},
        }),
      },
    },
  };
  winMock.window = winMock;

  const docMock = {
    hidden: false,
    body: makeElement('body'),
    documentElement: makeElement('html'),
    getElementById: id => getEl(id),
    createElement: tag => makeElement(tag),
    querySelector: () => null,
    querySelectorAll: () => [],
    addEventListener() {},
  };

  globalThis.window = winMock;
  globalThis.document = docMock;
  globalThis.localStorage = { _m: new Map(), getItem(k) { return this._m.get(k) ?? null; }, setItem(k, v) { this._m.set(k, String(v)); }, removeItem(k) { this._m.delete(k); } };
  Object.defineProperty(globalThis, 'navigator', { value: { clipboard: { writeText: async () => {} } }, configurable: true });
  globalThis.fetch = async () => ({ ok: true, json: async () => realSnap });
  globalThis.confirm = () => false;
  globalThis.alert = () => {};

  const onUnhandled = err => uncaught.push(err);
  process.on('unhandledRejection', onUnhandled);
  try {
    const core = await import(pathToFileURL(path.join(jsDir, 'core.js')).href);
    await import(pathToFileURL(path.join(jsDir, 'main.js')).href);
    await new Promise(r => setTimeout(r, 80));

    // Verify formatters exported properly
    assert.equal(core.fmtNum(12345), '12,345');
    assert.equal(core.fmtTok(1500), '1.5K');

    // Switch through all 12 views sequentially
    const views = Object.keys(core.VIEW_TITLES);
    assert.ok(views.length >= 12);
    for (const v of views) {
      core.switchView(v);
      await new Promise(r => setTimeout(r, 20));
    }
    // Verify 3x HiDPI Wrapped canvas across all layouts & themes
    assert.ok(getEl('wrappedCanvas').width >= 2700, `Expected 3x portrait canvas width >= 2700, got ${getEl('wrappedCanvas').width}`);
    for (const ly of ['landscape', 'square', 'portrait']) {
      getEl('wrappedLayout').value = ly;
      for (const th of ['midnight', 'appleLight', 'cyberGold', 'emeraldTerm']) {
        getEl('wrappedTheme').value = th;
        core.switchView('wrapped');
        await new Promise(r => setTimeout(r, 10));
      }
    }
    assert.deepEqual(uncaught, [], `Unhandled promise rejections during view rendering: ${uncaught.map(String).join('; ')}`);
  } finally {
    process.removeListener('unhandledRejection', onUnhandled);
  }
});

test('5. tm.exe CLI 全核心子命令端到端验证', () => {
  const tmPath = path.join(root, 'tm.exe');
  assert.ok(fs.existsSync(tmPath), 'tm.exe missing');
  const cfgPath = path.join(root, 'monitor-config.json');
  const dataDir = path.join(root, 'data');
  const snapPath = path.join(dataDir, 'snapshot.json');
  const createdCfg = !fs.existsSync(cfgPath);
  const createdDataDir = !fs.existsSync(dataDir);
  const createdSnap = !fs.existsSync(snapPath);
  const checks = [
    ['--version', '--json'],
    ['status', '--json'],
    ['quota', '--json'],
    ['gateway', 'status'],
    ['gateway', 'probe'],
    ['gateway', 'shield'],
    ['plugins', '--json'],
    ['plugins', '--presets', '--json'],
    ['wrapped', '--period', 'month', '--redact'],
    ['xray', '--json'],
  ];
  try {
    if (createdCfg) {
      fs.copyFileSync(path.join(root, 'monitor-config.example.json'), cfgPath);
    }
    if (createdSnap) {
      execFileSync(tmPath, ['scan', '--json'], { encoding: 'utf8', timeout: 30000 });
    }
    for (const args of checks) {
      const out = execFileSync(tmPath, args, { encoding: 'utf8', timeout: 15000 });
      const parsed = JSON.parse(out);
      assert.ok(parsed && typeof parsed === 'object', `tm ${args.join(' ')} returned invalid JSON`);
    }
  } finally {
    if (createdCfg && fs.existsSync(cfgPath)) fs.rmSync(cfgPath, { force: true });
    if (createdDataDir && fs.existsSync(dataDir)) {
      fs.rmSync(dataDir, { recursive: true, force: true });
    }
  }
});

test('6. 单二进制产物、CSP 与密钥安全基线', () => {
  const exePath = path.join(root, 'TokenMonitor.exe');
  assert.ok(fs.existsSync(exePath), 'TokenMonitor.exe missing');
  assert.ok(fs.statSync(exePath).size > 1_000_000, 'TokenMonitor.exe unexpectedly small');

  const exCfgRaw = fs.readFileSync(path.join(root, 'monitor-config.example.json'), 'utf8');
  JSON.parse(exCfgRaw);
  assert.ok(!/sk-[A-Za-z0-9]{20,}/.test(exCfgRaw), 'monitor-config.example.json contains API key pattern');

  const secretsPath = path.join(root, 'data', 'secrets.json');
  if (fs.existsSync(secretsPath)) {
    const sec = JSON.parse(fs.readFileSync(secretsPath, 'utf8'));
    for (const [k, v] of Object.entries(sec.keys || {})) {
      assert.ok(
        typeof v === 'string' && (v.startsWith('dpapi:') || v.startsWith('agcm:') || v.startsWith('hex:')),
        `Plaintext key detected for ${k}`
      );
    }
  }

  const tauriConf = JSON.parse(fs.readFileSync(path.join(root, 'src-tauri', 'tauri.conf.json'), 'utf8'));
  const csp = tauriConf?.app?.security?.csp;
  assert.ok(typeof csp === 'string' && csp.includes("default-src 'self'"), 'Tauri CSP missing or invalid');
});
