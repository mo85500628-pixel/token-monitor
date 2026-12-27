const { test } = require('node:test');
const assert = require('node:assert/strict');
const { Readable } = require('node:stream');
const fs = require('node:fs');
const http = require('node:http');
const path = require('node:path');
const { spawn } = require('node:child_process');
const { performance } = require('node:perf_hooks');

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
        resolve({ status: this.statusCode, headers: this.headers, text: raw.toString('utf8') });
      },
    };
    Promise.resolve(app.handleRequest(req, res)).catch(reject);
  });
}

test('Node.js 高负载增量压测（68 文件 / 6,681 条记录 + 300 并发请求 + 全量对照）', { timeout: 120000 }, async () => {
  const { createMonitorApp } = await import('../src/server.mjs');
  const { runScan } = await import('../src/scanner.mjs');

  const temp = fs.mkdtempSync(path.join(root, '.stress-node-'));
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
  cfg.runtime.pricingHistoryMode = 'current';
  cfg.runtime.sourceChangeWatchEnabled = false;
  fs.writeFileSync(cfgPath, JSON.stringify(cfg));

  // Generate 64 Kimi files x 100 lines = 6400 records
  const kimiRoot = path.join(home, '.kimi-code', 'sessions');
  const kimiFiles = [];
  const models = ['devasil/gpt-6.1-terra', 'kimi-for-coding/k3.1-pro', 'myapi/cn:deepseek-v4.1-flash', '9router/k3'];
  const baseTime = Date.now() - 10 * 86400000;
  const makeKimiLine = (n, model = models[n % models.length], size = 1000) => JSON.stringify({
    type: 'usage.record',
    time: baseTime + n * 60000,
    model,
    usage: { inputOther: size, output: 25 + (n % 11), inputCacheRead: model.includes('deepseek') ? 0 : 120, inputCacheCreation: 0 },
  }) + '\n';

  for (let f = 0; f < 64; f++) {
    const dir = path.join(kimiRoot, `stress-${f}`, 'session');
    fs.mkdirSync(dir, { recursive: true });
    const file = path.join(dir, 'wire.jsonl');
    fs.writeFileSync(file, Array.from({ length: 100 }, (_, i) => makeKimiLine(f * 100 + i)).join(''));
    kimiFiles.push(file);
  }

  // Claude: 80 records
  const claudeDir = path.join(home, '.claude', 'projects', 'stress-claude');
  fs.mkdirSync(claudeDir, { recursive: true });
  const claudeFile = path.join(claudeDir, 'session.jsonl');
  fs.writeFileSync(
    claudeFile,
    (JSON.stringify({ timestamp: new Date(baseTime).toISOString(), message: { model: 'claude-haiku-5.5', usage: { input_tokens: 333, output_tokens: 44, cache_read_input_tokens: 22, cache_creation_input_tokens: 3 } } }) + '\n').repeat(80)
  );

  // Codex: 1 record
  const codexRoot = path.join(home, '.codex', 'sessions');
  fs.mkdirSync(codexRoot, { recursive: true });
  fs.writeFileSync(
    path.join(codexRoot, 'codex-stress.jsonl'),
    JSON.stringify({ type: 'turn_context', payload: { model: 'gpt-6.1-terra' } }) + '\n' +
    JSON.stringify({ type: 'event_msg', payload: { type: 'token_count', info: { total_token_usage: { input_tokens: 777, output_tokens: 99, cached_input_tokens: 333 } } } }) + '\n'
  );

  // Antigravity: 200 records
  const agConv = 'stress-antigravity-conv';
  const agLogs = path.join(home, '.gemini', 'antigravity', 'brain', agConv, '.system_generated', 'logs');
  fs.mkdirSync(agLogs, { recursive: true });
  const agLines = Array.from({ length: 200 }, (_, i) => JSON.stringify({
    step_index: i + 1,
    source: 'MODEL',
    type: 'PLANNER_RESPONSE',
    created_at: new Date(Date.now() - (200 - i) * 1000).toISOString(),
    model: i % 3 === 0 ? 'gemini-3-flash' : 'gemini-4-neon-medium',
    input_tokens: 2000 + i * 10,
    cache_read_tokens: 5000,
    output_tokens: 150,
  }) + '\n').join('');
  fs.writeFileSync(path.join(agLogs, 'transcript.jsonl'), agLines);

  const prevUserProfile = process.env.USERPROFILE;
  const prevHome = process.env.HOME;
  process.env.USERPROFILE = home;
  process.env.HOME = home;

  const app = createMonitorApp({ appDir, config: cfgPath });
  const verifyAgainstCold = label => {
    const cold = runScan({ appDir, config: cfgPath, offline: true, includeAllToolsInQuota: true }).data;
    const live = app.state.cache;
    for (const key of ['totals', 'todayTotals', 'estimatedCostCny', 'cacheSavingsCny', 'costByGroup', 'byTool', 'byModel', 'byProject', 'byDayAll', 'bySession', 'days', 'heatmap', 'quota', 'projectInsights', 'anomalySessions']) {
      assert.deepEqual(live[key], cold[key], `[${label}] 增量扫描与冷全量扫描的 ${key} 不一致`);
    }
  };

  try {
    // 1. Cold scan
    const tCold0 = performance.now();
    app.performScan();
    const coldMs = Math.round(performance.now() - tCold0);
    assert.equal(app.state.cache.totals.requests, 6400 + 80 + 1 + 200);
    verifyAgainstCold('cold');

    // 2. Warm scan (all cached)
    const tWarm0 = performance.now();
    app.performScan();
    const warmMs = Math.round(performance.now() - tWarm0);
    assert.equal(app.state.cache.diagnostics.rebuiltFiles, 0);
    assert.equal(app.state.cache.diagnostics.reusedFiles, 67);
    verifyAgainstCold('warm');

    // 3. Append 50 records
    fs.appendFileSync(kimiFiles[4], Array.from({ length: 50 }, (_, i) => makeKimiLine(90000 + i, models[(i + 1) % models.length], 1700)).join(''));
    app.performScan();
    assert.equal(app.state.cache.totals.requests, 6681 + 50);
    verifyAgainstCold('append');

    // 4. Add new file
    const newFile = path.join(kimiRoot, 'stress-new', 'session', 'wire.jsonl');
    fs.mkdirSync(path.dirname(newFile), { recursive: true });
    fs.writeFileSync(newFile, makeKimiLine(110000, models[0], 4321));
    app.performScan();
    assert.equal(app.state.cache.totals.requests, 6681 + 51);
    verifyAgainstCold('new-file');

    // 5. Rewrite existing file
    fs.writeFileSync(kimiFiles[17], Array.from({ length: 73 }, (_, i) => makeKimiLine(100000 + i, models[(i + 2) % models.length], 2300)).join(''));
    app.performScan();
    verifyAgainstCold('rewrite');

    // 6. Delete 2 files
    fs.unlinkSync(kimiFiles[31]);
    fs.unlinkSync(claudeFile);
    app.performScan();
    verifyAgainstCold('delete');

    // 7. Hot-reload pricing config (1.5x GPT)
    const updatedCfg = JSON.parse(fs.readFileSync(cfgPath, 'utf8'));
    updatedCfg.groups.find(g => g.id === 'gpt').pricing.models.find(m => m.match === 'gpt-6.1-terra').input *= 1.5;
    fs.writeFileSync(cfgPath, JSON.stringify(updatedCfg));
    app.performScan();
    verifyAgainstCold('reprice');

    // 8. 300 concurrent API requests stress
    const today = app.state.cache.today;
    const requests = [];
    const routes = [
      { url: '/' },
      { url: '/api/health' },
      { url: '/api/data' },
      { url: '/api/quality' },
      { url: `/api/day?date=${today}` },
      { url: '/api/range?dimension=model&value=gemini-4-neon-medium' },
      { url: `/api/session?id=${agConv}&limit=50` },
      { url: `/api/session-analysis?id=${agConv}` },
      { url: '/api/export.csv?dimension=model' },
      { url: '/api/export.json?redact=1' },
    ];
    const latencies = [];
    const tHttp0 = performance.now();
    for (let i = 0; i < 300; i++) {
      const route = routes[i % routes.length];
      requests.push((async () => {
        const s = performance.now();
        const r = await invoke(app, route);
        latencies.push(performance.now() - s);
        assert.equal(r.status, 200, `路由 ${route.url} 返回非 200: ${r.status}`);
      })());
    }
    await Promise.all(requests);
    const totalHttpMs = Math.round(performance.now() - tHttp0);
    latencies.sort((a, b) => a - b);
    const p95Ms = Math.round(latencies[Math.floor(latencies.length * 0.95)] * 10) / 10;
    const maxMs = Math.round(latencies[latencies.length - 1] * 10) / 10;
    const rssMB = Math.round((process.memoryUsage().rss / (1024 * 1024)) * 10) / 10;
    assert.ok(rssMB < 300, `RSS 内存过高: ${rssMB} MB`);

    console.log(JSON.stringify({
      records: app.state.cache.totals.requests,
      coldScanMs: coldMs,
      warmScanMs: warmMs,
      concurrentRequests: 300,
      totalHttpMs,
      p95Ms,
      maxMs,
      rssMB,
    }));
  } finally {
    app.close();
    process.env.USERPROFILE = prevUserProfile;
    process.env.HOME = prevHome;
    fs.rmSync(temp, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
  }
});

test('端口冲突保护：已有实例占口时不得篡改 history.json / snapshot.json', { timeout: 30000 }, async () => {
  const temp = fs.mkdtempSync(path.join(root, '.stress-port-lock-'));
  const appDir = path.join(temp, 'app');
  fs.mkdirSync(appDir, { recursive: true });
  fs.mkdirSync(path.join(appDir, 'data'), { recursive: true });
  const cfgSrc = fs.existsSync(path.join(root, 'monitor-config.json'))
    ? path.join(root, 'monitor-config.json')
    : path.join(root, 'monitor-config.example.json');
  fs.copyFileSync(cfgSrc, path.join(appDir, 'monitor-config.json'));
  const sentinelHistory = JSON.stringify({ '2026-01-01': { tokens: 12345, requests: 1, costCny: 0.1 } });
  const sentinelSnapshot = JSON.stringify({ sentinel: true });
  fs.writeFileSync(path.join(appDir, 'data', 'history.json'), sentinelHistory);
  fs.writeFileSync(path.join(appDir, 'data', 'snapshot.json'), sentinelSnapshot);

  // Start a mock healthy token-monitor server on an ephemeral port
  const mockServer = http.createServer((req, res) => {
    res.writeHead(200, { 'Content-Type': 'application/json' });
    res.end(JSON.stringify({ ok: true, service: 'token-monitor' }));
  });
  await new Promise(resolve => mockServer.listen(0, '127.0.0.1', resolve));
  const port = mockServer.address().port;

  try {
    const run = await new Promise((resolve, reject) => {
      const child = spawn(process.execPath, [
        path.join(root, 'src', 'server.mjs'),
        '--app-dir', appDir,
        '--port', String(port),
        '--no-browser',
      ], { stdio: ['ignore', 'pipe', 'pipe'] });
      let stderr = '';
      child.stderr.on('data', d => { stderr += d.toString('utf8'); });
      child.on('error', reject);
      child.on('close', code => resolve({ status: code, stderr }));
    });
    assert.equal(run.status, 0, `检测到已有实例应平滑退出: ${run.stderr}`);
    assert.ok(run.stderr.includes(`端口 ${port} 已有实例运行中`), run.stderr);
    assert.equal(fs.readFileSync(path.join(appDir, 'data', 'history.json'), 'utf8'), sentinelHistory, '端口冲突时不得修改 history.json');
    assert.equal(fs.readFileSync(path.join(appDir, 'data', 'snapshot.json'), 'utf8'), sentinelSnapshot, '端口冲突时不得修改 snapshot.json');
  } finally {
    await new Promise(resolve => mockServer.close(resolve));
    fs.rmSync(temp, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
  }
});
