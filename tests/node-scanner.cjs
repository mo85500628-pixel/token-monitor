const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { spawnSync } = require('node:child_process');

const root = path.resolve(__dirname, '..');

test('Node.js 扫描引擎多来源解析、峰谷计费、半行保护与缓存复用', { timeout: 60000 }, () => {
  const temp = fs.mkdtempSync(path.join(root, '.regression-node-scanner-'));
  const app = path.join(temp, 'app');
  const home = path.join(temp, 'home');
  const appdata = path.join(temp, 'appdata');
  for (const dir of [app, home, appdata]) fs.mkdirSync(dir, { recursive: true });

  const env = { ...process.env, USERPROFILE: home, HOME: home, APPDATA: appdata };
  fs.mkdirSync(path.join(app, 'data'), { recursive: true });
  const cfgSrc = fs.existsSync(path.join(root, 'monitor-config.json'))
    ? path.join(root, 'monitor-config.json')
    : path.join(root, 'monitor-config.example.json');
  fs.copyFileSync(cfgSrc, path.join(app, 'monitor-config.json'));
  fs.writeFileSync(path.join(app, 'data', 'heatmap-notes.json'), '{}');
  fs.writeFileSync(path.join(app, 'data', 'heatmap-config.json'), '{}');

  const configPath = path.join(app, 'monitor-config.json');
  const cfg = JSON.parse(fs.readFileSync(configPath, 'utf8'));
  cfg.runtime.pricingHistoryMode = 'current';
  fs.writeFileSync(configPath, JSON.stringify(cfg));

  // 1. Kimi Code (direct + DeepSeek peak/offpeak + partial trailing line + nested agents/)
  const kimiDir = path.join(home, '.kimi-code', 'sessions', 'work', 'sess-kimi-1');
  const kimiAgentDir = path.join(home, '.kimi-code', 'sessions', 'work', 'sess-kimi-nested', 'agents', 'main');
  fs.mkdirSync(kimiDir, { recursive: true });
  fs.mkdirSync(kimiAgentDir, { recursive: true });

  const nowMs = Date.now();
  const peakTs = Date.UTC(2026, 11, 9, 2, 0, 0);
  const offpeakTs = Date.UTC(2026, 11, 9, 15, 0, 0);
  const kimiRow = (time, model, inputOther, output, cacheRead, cacheWrite) =>
    JSON.stringify({ type: 'usage.record', time, model, usage: { inputOther, output, inputCacheRead: cacheRead, inputCacheCreation: cacheWrite } }) + '\n';
  const partialLine = JSON.stringify({ type: 'usage.record', time: nowMs, model: 'kimi-for-coding/k3', usage: { inputOther: 999999, output: 1, inputCacheRead: 0, inputCacheCreation: 0 } }).slice(0, -5);
  fs.writeFileSync(
    path.join(kimiDir, 'wire.jsonl'),
    kimiRow(nowMs, 'kimi-for-coding/k3', 50000, 3000, 120000, 0) +
    kimiRow(peakTs, 'deepseek-reasoner', 20000, 4000, 5000, 1000) +
    kimiRow(offpeakTs, 'deepseek-reasoner', 20000, 4000, 5000, 1000) +
    partialLine
  );
  fs.writeFileSync(path.join(kimiAgentDir, 'wire.jsonl'), kimiRow(nowMs, 'devasil/gpt-6.1-terra', 10000, 1500, 20000, 500));

  // 2. Claude Code
  const claudeDir = path.join(home, '.claude', 'projects', 'demo-proj');
  fs.mkdirSync(claudeDir, { recursive: true });
  fs.writeFileSync(
    path.join(claudeDir, 'claude-sess-1.jsonl'),
    JSON.stringify({
      timestamp: new Date(nowMs).toISOString(),
      message: { model: 'claude-haiku-5.5', usage: { input_tokens: 8000, output_tokens: 900, cache_read_input_tokens: 15000, cache_creation_input_tokens: 2000 } },
    }) + '\n'
  );

  // 3. Codex
  const codexDir = path.join(home, '.codex', 'sessions', '2026', '12', '11');
  fs.mkdirSync(codexDir, { recursive: true });
  const row = v => JSON.stringify(v) + '\n';
  fs.writeFileSync(
    path.join(codexDir, 'codex-sess-1.jsonl'),
    row({ type: 'turn_context', payload: { model: 'token:glm-5.3-flash' } }) +
    row({ type: 'event_msg', payload: { type: 'token_count', info: { total_token_usage: { input_tokens: 3000, output_tokens: 400, cached_input_tokens: 500 } } } }) +
    row({ type: 'turn_context', payload: { model: 'gpt-6.1-terra' } }) +
    row({ type: 'event_msg', payload: { type: 'token_count', info: { total_token_usage: { input_tokens: 6000, output_tokens: 800, cached_input_tokens: 1500 } } } })
  );

  // 4. Antigravity (+ transcript_full.jsonl ignored)
  const agConv = 'aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee';
  const agLogs = path.join(home, '.gemini', 'antigravity', 'brain', agConv, '.system_generated', 'logs');
  fs.mkdirSync(agLogs, { recursive: true });
  const agContent =
    row({ step_index: 0, source: 'USER_EXPLICIT', type: 'USER_INPUT', created_at: new Date(nowMs).toISOString(), content: 'hi' }) +
    row({ step_index: 1, source: 'MODEL', type: 'PLANNER_RESPONSE', created_at: new Date(nowMs).toISOString(), model: 'gemini-4-neon-medium', input_tokens: 18000, cache_read_tokens: 30000, output_tokens: 600 }) +
    row({ step_index: 2, source: 'MODEL', type: 'PLANNER_RESPONSE', created_at: new Date(nowMs).toISOString(), model: 'gemini-3-flash', input_tokens: 5000, cache_read_tokens: 0, output_tokens: 300 });
  fs.writeFileSync(path.join(agLogs, 'transcript.jsonl'), agContent);
  fs.writeFileSync(path.join(agLogs, 'transcript_full.jsonl'), agContent);

  try {
    const nodeOut = path.join(app, 'node-result.json');
    const nodeState = path.join(app, 'node-state.json');
    const coldRun = spawnSync(process.execPath, [
      path.join(root, 'src', 'scanner.mjs'),
      '--app-dir', app, '--config', configPath, '--state', nodeState, '--output', nodeOut, '--offline',
    ], { env, encoding: 'utf8', timeout: 30000 });
    assert.equal(coldRun.status, 0, `${coldRun.stdout}\n${coldRun.stderr}`);
    const data = JSON.parse(fs.readFileSync(nodeOut, 'utf8')).data;

    assert.equal(data.totals.requests, 9);
    assert.equal(Object.keys(data.byTool).length, 4);
    assert.ok(data.byTool['Antigravity']);
    assert.equal(data.byTool['Antigravity'].totalTokens, 53900);
    assert.equal(data.quality.score, 100);
    assert.ok(data.costByGroup.every(g => g.unpricedModels.length === 0));

    const warmRun = spawnSync(process.execPath, [
      path.join(root, 'src', 'scanner.mjs'),
      '--app-dir', app, '--config', configPath, '--state', nodeState, '--output', nodeOut, '--offline',
    ], { env, encoding: 'utf8', timeout: 30000 });
    assert.equal(warmRun.status, 0, `${warmRun.stdout}\n${warmRun.stderr}`);
    const warmData = JSON.parse(fs.readFileSync(nodeOut, 'utf8')).data;
    assert.equal(warmData.diagnostics.rebuiltFiles, 0);
    assert.equal(warmData.diagnostics.reusedFiles, 5);
    assert.deepEqual(warmData.totals, data.totals);
  } finally {
    fs.rmSync(temp, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
  }
});
