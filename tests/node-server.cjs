const { test } = require('node:test');
const assert = require('node:assert/strict');
const { Readable } = require('node:stream');
const fs = require('node:fs');
const path = require('node:path');

const root = path.resolve(__dirname, '..');

function invoke(app, { method = 'GET', url = '/', headers = {}, body = '' }) {
  return new Promise((resolve, reject) => {
    const req = new Readable({
      read() {
        if (body) this.push(Buffer.from(body, 'utf8'));
        this.push(null);
      },
    });
    req.method = method;
    req.url = url;
    req.headers = headers;

    const chunks = [];
    const res = {
      statusCode: 200,
      headers: {},
      headersSent: false,
      writeHead(code, hdrs = {}) {
        this.statusCode = code;
        this.headers = { ...this.headers, ...hdrs };
        this.headersSent = true;
      },
      end(chunk) {
        if (chunk) chunks.push(Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk));
        const raw = Buffer.concat(chunks);
        resolve({ status: this.statusCode, headers: this.headers, buffer: raw, text: raw.toString('utf8') });
      },
    };
    Promise.resolve(app.handleRequest(req, res)).catch(reject);
  });
}

test('Node.js HTTP 服务全路由契约测试（含 Antigravity、SQLite 账本归因、备注与脱敏导出）', async () => {
  const { createMonitorApp } = await import('../src/server.mjs');
  const temp = fs.mkdtempSync(path.join(root, '.regression-node-server-'));
  const appDir = path.join(temp, 'app');
  const home = path.join(temp, 'home');
  fs.mkdirSync(appDir, { recursive: true });
  fs.mkdirSync(home, { recursive: true });

  fs.mkdirSync(path.join(appDir, 'app'), { recursive: true });
  fs.mkdirSync(path.join(appDir, 'data'), { recursive: true });
  const cfgSrc = fs.existsSync(path.join(root, 'monitor-config.json'))
    ? path.join(root, 'monitor-config.json')
    : path.join(root, 'monitor-config.example.json');
  fs.copyFileSync(cfgSrc, path.join(appDir, 'monitor-config.json'));
  fs.copyFileSync(path.join(root, 'app', 'monitor-ui.html'), path.join(appDir, 'app', 'monitor-ui.html'));
  fs.writeFileSync(path.join(appDir, 'data', 'heatmap-notes.json'), '{}');
  fs.writeFileSync(path.join(appDir, 'data', 'heatmap-config.json'), '{}');

  const cfgPath = path.join(appDir, 'monitor-config.json');
  const cfg = JSON.parse(fs.readFileSync(cfgPath, 'utf8'));
  cfg.runtime.sourceChangeWatchEnabled = false;
  cfg.sources = cfg.sources.filter(s => s.id === 'antigravity');
  fs.writeFileSync(cfgPath, JSON.stringify(cfg));

  const convId = 'conv-node-server-test';
  const logsDir = path.join(home, '.gemini', 'antigravity', 'brain', convId, '.system_generated', 'logs');
  fs.mkdirSync(logsDir, { recursive: true });
  const now = new Date();
  const today = `${now.getFullYear()}-${String(now.getMonth() + 1).padStart(2, '0')}-${String(now.getDate()).padStart(2, '0')}`;
  const t1 = new Date(now.getTime() - 60000).toISOString();
  const t2 = now.toISOString();
  fs.writeFileSync(
    path.join(logsDir, 'transcript.jsonl'),
    JSON.stringify({ step_index: 1, source: 'MODEL', type: 'PLANNER_RESPONSE', created_at: t1, model: 'gemini-4-neon-medium', input_tokens: 10000, cache_read_tokens: 5000, output_tokens: 300, tool_calls: [{ name: 'read_file', args: { Path: 'c:\\Users\\demo\\Desktop\\my-code\\token-monitor\\README.md' } }] }) + '\n' +
    JSON.stringify({ step_index: 2, source: 'MODEL', type: 'PLANNER_RESPONSE', created_at: t2, model: 'gemini-4-neon-medium', input_tokens: 50000, cache_read_tokens: 0, output_tokens: 1200 }) + '\n'
  );

  const prevUserProfile = process.env.USERPROFILE;
  const prevHome = process.env.HOME;
  process.env.USERPROFILE = home;
  process.env.HOME = home;

  const app = createMonitorApp({ appDir, config: cfgPath });
  try {
    app.performScan();

    // 1. HTML UI
    const htmlRes = await invoke(app, { url: '/' });
    assert.equal(htmlRes.status, 200);
    assert.ok(htmlRes.text.includes('Token Monitor'));
    assert.ok(!htmlRes.text.includes('__UI_VERSION_VALUE__'));

    // 2. Origin security check
    const badOrigin = await invoke(app, { url: '/api/health', headers: { origin: 'https://evil.example.com' } });
    assert.equal(badOrigin.status, 403);

    // 3. Health & Prepare
    const health = JSON.parse((await invoke(app, { url: '/api/health' })).text);
    assert.equal(health.ok, true);
    assert.equal(health.ready, true);
    assert.equal(health.engine, 'node-server-v2');

    const prep = JSON.parse((await invoke(app, { url: '/api/prepare' })).text);
    assert.equal(prep.ok, true);
    assert.equal(prep.ready, true);

    // 4. /api/data (including project attribution, monthly quota, insights, router, incremental ledger)
    const data = JSON.parse((await invoke(app, { url: '/api/data' })).text);
    assert.equal(data.totals.totalTokens, 66500);
    assert.equal(data.totals.requests, 2);
    assert.equal(data.ledger.available, true);
    assert.equal(data.ledger.activeEvents, 2);
    assert.ok(data.resourceStats.serviceMemoryMB > 0);
    assert.ok(data.byProject['token-monitor'], 'Antigravity 应自动归因到 token-monitor 项目');
    assert.ok(data.projectInsights.some(p => p.name === 'token-monitor'), 'projectInsights 应包含 token-monitor');
    const agProvider = data.quota.providers.find(p => p.id === 'antigravity');
    assert.ok(agProvider && agProvider.used === 66500, '本月供应商卡片应计入 Antigravity 用量');
    assert.ok(data.router !== null, 'router 字段应返回可用性状态对象');

    // Second scan with no file changes -> ledger syncMode === 'noop'
    app.performScan();
    assert.equal(app.state.cache.ledger.syncMode, 'noop');

    // 5. /api/quality
    const quality = JSON.parse((await invoke(app, { url: '/api/quality' })).text);
    assert.equal(quality.ok, true);
    assert.equal(quality.quality.score, 100);
    assert.equal(quality.providerPlugins.length, 4);

    // 6. /api/day & /api/range
    const dayRes = JSON.parse((await invoke(app, { url: `/api/day?date=${today}` })).text);
    assert.equal(dayRes.ok, true);
    assert.equal(dayRes.totals.totalTokens, 66500);

    const rangeRes = JSON.parse((await invoke(app, { url: '/api/range?dimension=model&value=gemini-4-neon-medium' })).text);
    assert.equal(rangeRes.ok, true);
    assert.equal(rangeRes.totals.totalTokens, 66500);

    // 7. POST /api/notes
    const noteRes = await invoke(app, {
      method: 'POST',
      url: '/api/notes',
      headers: { 'content-type': 'application/json', origin: 'http://127.0.0.1:8640' },
      body: JSON.stringify({ date: today, note: 'Stage 2 verification note' }),
    });
    assert.equal(noteRes.status, 200);
    assert.equal(JSON.parse(noteRes.text).note, 'Stage 2 verification note');

    // 8. /api/session & /api/session-analysis (SQLite burst detection!)
    const sess = JSON.parse((await invoke(app, { url: `/api/session?id=${convId}` })).text);
    assert.equal(sess.total, 2);
    assert.equal(sess.items.length, 2);

    const analysis = JSON.parse((await invoke(app, { url: `/api/session-analysis?id=${convId}` })).text);
    assert.equal(analysis.ok, true);
    assert.equal(analysis.totals.requests, 2);
    assert.ok(analysis.causes.some(c => c.type === 'burst'), '应检测到 3 倍以上单次突增');

    // 9. /api/export.csv & /api/export.json?redact=1
    const csvRes = await invoke(app, { url: '/api/export.csv?dimension=model' });
    assert.equal(csvRes.status, 200);
    assert.ok(csvRes.text.includes('gemini-4-neon-medium'));

    const redactRes = JSON.parse((await invoke(app, { url: '/api/export.json?redact=1' })).text);
    assert.equal(redactRes.bySession[convId], undefined, '脱敏导出不应包含原始 session ID');

    // 10. /api/tray-summary & /api/config GET/POST
    const tray = JSON.parse((await invoke(app, { url: '/api/tray-summary' })).text);
    assert.equal(tray.ok, true);
    assert.equal(tray.todayTokens, 66500);

    const cfgGet = JSON.parse((await invoke(app, { url: '/api/config' })).text);
    assert.equal(cfgGet.ok, true);
    assert.ok(cfgGet.config.usdToCny > 0);

    const cfgPost = await invoke(app, {
      method: 'POST',
      url: '/api/config',
      headers: { 'content-type': 'application/json', origin: 'http://127.0.0.1:8640' },
      body: JSON.stringify({ usdToCny: 7.25, anomalyDetection: { dailyBudgetCny: 50 } }),
    });
    assert.equal(cfgPost.status, 200);
    assert.equal(JSON.parse(cfgPost.text).config.usdToCny, 7.25);

    // 11. Custom provider CRUD + custom generic-jsonl source end-to-end
    const addProv = await invoke(app, {
      method: 'POST',
      url: '/api/providers',
      headers: { 'content-type': 'application/json', origin: 'http://127.0.0.1:8640' },
      body: JSON.stringify({ label: 'OpenRouter', match: 'openrouter/, qwen-', currency: 'USD', quotaKind: 'payg', input: 0.5, output: 1.5, cacheRead: 0.05 }),
    });
    assert.equal(addProv.status, 200);
    const provId = JSON.parse(addProv.text).group.id;

    const addModel = await invoke(app, {
      method: 'POST',
      url: '/api/providers/models',
      headers: { 'content-type': 'application/json', origin: 'http://127.0.0.1:8640' },
      body: JSON.stringify({ groupId: provId, match: 'qwen-3-coder', input: 0.3, output: 1.2, cacheRead: 0.03 }),
    });
    assert.equal(addModel.status, 200);

    const customLogDir = path.join(home, '.custom-ai', 'logs');
    fs.mkdirSync(customLogDir, { recursive: true });
    fs.writeFileSync(
      path.join(customLogDir, 'my-session.jsonl'),
      JSON.stringify({ timestamp: new Date().toISOString(), model: 'openrouter/qwen-3-coder', usage: { prompt_tokens: 10000, completion_tokens: 2000, cached_tokens: 5000 } }) + '\n'
    );
    const addSrc = await invoke(app, {
      method: 'POST',
      url: '/api/sources',
      headers: { 'content-type': 'application/json', origin: 'http://127.0.0.1:8640' },
      body: JSON.stringify({ tool: 'MyCustomAI', root: '{home}\\.custom-ai\\logs', filter: '*.jsonl', parser: 'generic-jsonl' }),
    });
    assert.equal(addSrc.status, 200);
    const srcId = JSON.parse(addSrc.text).source.id;

    const afterCustom = JSON.parse((await invoke(app, { url: '/api/data' })).text);
    assert.ok(afterCustom.byTool['MyCustomAI'], '通用 JSONL 数据源应被自动解析');
    assert.equal(afterCustom.byTool['MyCustomAI'].totalTokens, 17000);
    const orGroup = afterCustom.costByGroup.find(g => g.id === provId);
    assert.ok(orGroup && orGroup.cny > 0, '自定义供应商应按配置单价完成计费');

    const delSrc = await invoke(app, { method: 'DELETE', url: `/api/sources?id=${encodeURIComponent(srcId)}` });
    assert.equal(delSrc.status, 200);
    const delProv = await invoke(app, { method: 'DELETE', url: `/api/providers?id=${encodeURIComponent(provId)}` });
    assert.equal(delProv.status, 200);

    // 12. 404
    const notFound = await invoke(app, { url: '/api/does-not-exist' });
    assert.equal(notFound.status, 404);
  } finally {
    app.close();
    process.env.USERPROFILE = prevUserProfile;
    process.env.HOME = prevHome;
    fs.rmSync(temp, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
  }
});
