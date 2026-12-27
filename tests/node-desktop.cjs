const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const path = require('node:path');
const { performance } = require('node:perf_hooks');

const root = path.resolve(__dirname, '..');

test('Tauri WebView2 Origin/CORS 握手 + 真实 TCP 300 并发压测', { timeout: 60000 }, async () => {
  const { createMonitorApp } = await import('../src/server.mjs');
  const temp = fs.mkdtempSync(path.join(root, '.stress-desktop-tcp-'));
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

  const logsDir = path.join(home, '.gemini', 'antigravity', 'brain', 'desktop-tcp-conv', '.system_generated', 'logs');
  fs.mkdirSync(logsDir, { recursive: true });
  fs.writeFileSync(
    path.join(logsDir, 'transcript.jsonl'),
    JSON.stringify({ step_index: 1, source: 'MODEL', type: 'PLANNER_RESPONSE', created_at: new Date().toISOString(), model: 'gemini-4-neon-medium', input_tokens: 15000, cache_read_tokens: 20000, output_tokens: 400 }) + '\n'
  );

  const prevUserProfile = process.env.USERPROFILE;
  const prevHome = process.env.HOME;
  process.env.USERPROFILE = home;
  process.env.HOME = home;

  const app = createMonitorApp({ appDir, config: cfgPath });
  app.performScan();

  const server = http.createServer((req, res) => {
    Promise.resolve(app.handleRequest(req, res)).catch(err => {
      if (!res.headersSent) {
        res.writeHead(500, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify({ ok: false, error: err.message }));
      }
    });
  });

  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  const port = server.address().port;
  const baseUrl = `http://127.0.0.1:${port}`;

  const agent = new http.Agent({ keepAlive: true, maxSockets: 64 });
  const httpReq = (ep, { method = 'GET', headers = {} } = {}) => new Promise((resolve, reject) => {
    const req = http.request({ host: '127.0.0.1', port, path: ep, method, headers, agent }, res => {
      const chunks = [];
      res.on('data', c => chunks.push(c));
      res.on('end', () => resolve({ status: res.statusCode, headers: res.headers, text: Buffer.concat(chunks).toString('utf8') }));
    });
    req.on('error', reject);
    req.end();
  });

  try {
    // 1. Tauri Windows WebView2 origin (http://tauri.localhost)
    const tauriHealth = await httpReq('/api/health', { headers: { Origin: 'http://tauri.localhost' } });
    assert.equal(tauriHealth.status, 200);
    assert.equal(tauriHealth.headers['access-control-allow-origin'], 'http://tauri.localhost');
    const healthJson = JSON.parse(tauriHealth.text);
    assert.equal(healthJson.ok, true);
    assert.equal(healthJson.service, 'token-monitor');

    // 2. Preflight OPTIONS from Tauri WebView2
    const preflight = await httpReq('/api/health', { method: 'OPTIONS', headers: { Origin: 'http://tauri.localhost' } });
    assert.equal(preflight.status, 204);
    assert.equal(preflight.headers['access-control-allow-origin'], 'http://tauri.localhost');

    // 3. Evil external origin still blocked with 403
    const evil = await httpReq('/api/health', { headers: { Origin: 'https://evil.example.com' } });
    assert.equal(evil.status, 403);

    // 4. Real TCP 300 concurrent requests across endpoints (64 keep-alive sockets)
    const endpoints = ['/', '/api/health', '/api/data', '/api/quality', '/api/history', '/api/export.csv?dimension=model'];
    const latencies = [];
    const t0 = performance.now();
    await Promise.all(Array.from({ length: 300 }, async (_, i) => {
      const ep = endpoints[i % endpoints.length];
      const s = performance.now();
      const res = await httpReq(ep);
      latencies.push(performance.now() - s);
      assert.equal(res.status, 200, `${ep} 返回非 200: ${res.status}`);
    }));
    const totalMs = Math.round(performance.now() - t0);
    latencies.sort((a, b) => a - b);
    const p95Ms = Math.round(latencies[Math.floor(latencies.length * 0.95)] * 10) / 10;
    const maxMs = Math.round(latencies[latencies.length - 1] * 10) / 10;
    console.log(JSON.stringify({ tcpConcurrentRequests: 300, totalMs, p95Ms, maxMs }));
  } finally {
    agent.destroy();
    app.close();
    server.closeAllConnections();
    await new Promise(resolve => server.close(resolve));
    process.env.USERPROFILE = prevUserProfile;
    process.env.HOME = prevHome;
    fs.rmSync(temp, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
  }
});
