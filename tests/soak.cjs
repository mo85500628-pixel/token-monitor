const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { spawn, spawnSync } = require('node:child_process');
const net = require('node:net');
const root = path.resolve(__dirname, '..');
const requestedMinutes = Number(process.env.TM_SOAK_MINUTES || 3);
const soakMinutes = Number.isFinite(requestedMinutes) ? Math.max(1, Math.min(1440, requestedMinutes)) : 3;
const soakMs = soakMinutes * 60 * 1000;

test('本地日志持续变更期间扫描服务稳定运行', { timeout: soakMs + 120000 }, async () => {
  const temp = fs.mkdtempSync(path.join(root, '.soak-'));
  const app = path.join(temp, 'app'), home = path.join(temp, 'home'), appdata = path.join(temp, 'appdata');
  for (const dir of [app, home, appdata]) fs.mkdirSync(dir);
  const files = ['MonitorServer.ps1', 'monitor-worker-protocol.ps1', 'monitor-runtime.ps1', 'monitor-common.ps1', 'monitor-sources.ps1', 'pricing-history.ps1', 'backup-management.ps1', 'heatmap-rollups.ps1', 'commit-recovery.ps1', 'monitor-config.json', 'monitor-ui.html', 'heatmap-config.json', 'heatmap-notes.json', 'router-usage.js', 'token-ledger.js'];
  for (const name of files) fs.copyFileSync(path.join(root, name), path.join(app, name));
  const configPath = path.join(app, 'monitor-config.json');
  const config = JSON.parse(fs.readFileSync(configPath, 'utf8'));
  config.runtime.sourceChangeWatchEnabled = true;
  config.runtime.sourceInventoryReconcileSeconds = 30;
  config.runtime.staleDataWarningSeconds = 60;
  config.sources = [{ id: 'kimi-code', tool: 'Kimi Code', root: '{home}\\.kimi-code\\sessions', filter: 'wire.jsonl', parser: 'kimi-code', enabled: true, useProjectIndex: false }];
  fs.writeFileSync(configPath, JSON.stringify(config));

  const logPath = path.join(home, '.kimi-code', 'sessions', 'soak-project', 'session', 'wire.jsonl');
  fs.mkdirSync(path.dirname(logPath), { recursive: true });
  const records = [];
  const makeLine = index => JSON.stringify({ type: 'usage.record', time: Date.now() + index, model: 'devasil/gpt-6.1-terra', usage: { inputOther: 1000 + index, output: 1, inputCacheRead: 0, inputCacheCreation: 0 } }) + '\n';
  records.push(makeLine(0));
  fs.writeFileSync(logPath, records.join(''));
  const env = { ...process.env, USERPROFILE: home, HOME: home, APPDATA: appdata };
  const reservePort = () => new Promise((resolve, reject) => {
    const server = net.createServer();
    server.once('error', reject);
    server.listen(0, '127.0.0.1', () => {
      const port = server.address().port;
      server.close(error => error ? reject(error) : resolve(port));
    });
  });
  const port = await reservePort(), url = `http://127.0.0.1:${port}/api/data`;
  const child = spawn('powershell.exe', ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', path.join(app, 'MonitorServer.ps1'), '-Port', String(port), '-NoBrowser'], { env, stdio: 'ignore' });
  const wait = ms => new Promise(resolve => setTimeout(resolve, ms));
  const fetchData = async () => {
    const response = await fetch(url, { signal: AbortSignal.timeout(5000) });
    return { response, data: await response.json() };
  };
  const waitFor = async (predicate, timeoutMs = 30000) => {
    const deadline = Date.now() + timeoutMs;
    let last = null;
    while (Date.now() < deadline) {
      try {
        const result = await fetchData();
        last = result.data;
        if (result.response.ok && predicate(last)) return last;
      } catch { }
      await wait(400);
    }
    assert.fail(`扫描状态未达到预期：${JSON.stringify(last)}`);
  };
  const appLiteral = app.replaceAll("'", "''");
  const workerFilter = `Get-CimInstance Win32_Process|Where-Object{$_.ProcessId-ne$probePid-and$_.Name-eq'powershell.exe'-and$_.CommandLine-and$_.CommandLine.IndexOf($app,[StringComparison]::OrdinalIgnoreCase)-ge0-and$_.CommandLine-match'(?i)-PersistentWorker\\b'}`;
  const workerQuery = `$probePid=$PID;$app='${appLiteral}';@(${workerFilter}).Count`;
  const stopWorkersQuery = `$probePid=$PID;$app='${appLiteral}';${workerFilter}|ForEach-Object{Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue}`;
  const workerCount = () => {
    const result = spawnSync('powershell.exe', ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-Command', workerQuery], { encoding: 'utf8', timeout: 10000 });
    assert.equal(result.status, 0, result.stderr);
    return Number(result.stdout.trim()) || 0;
  };
  try {
    let data = await waitFor(d => !d.scanPending && !d.scanError && d.totals.requests === records.length);
    assert.equal(data.diagnostics.sourceWatchEnabled, true);
    assert.equal(data.diagnostics.staleDataWarningSeconds, 60);
    const endAt = Date.now() + soakMs;
    const minimumCycles = Math.max(5, Math.floor(soakMinutes * 60 / 20));
    let cycles = 0, rewrites = 0, deleteRecreates = 0;
    while (Date.now() < endAt) {
      const previousFinish = data.scanFinishedAt;
      const previousEvents = Number(data.diagnostics.sourceWatchEvents) || 0;
      records.push(makeLine(cycles + 1));
      fs.appendFileSync(logPath, records.at(-1));
      data = await waitFor(d => !d.scanPending && !d.scanError && d.totals.requests === records.length && d.scanFinishedAt !== previousFinish && Number(d.diagnostics.sourceWatchEvents) > previousEvents);
      assert.equal(data.diagnostics.sourceWatchEnabled, true);
      assert.equal(data.diagnostics.staleDataWarningSeconds, 60);
      assert.equal(Number(data.resourceStats.serviceMemoryMB) > 0, true);
      assert.equal(Number(data.resourceStats.workerMemoryMB) > 0, true);
      assert.ok(Number(data.resourceStats.workerMemoryMB) < config.runtime.workerMemoryLimitMB);

      if (cycles % 6 === 5) {
        const beforeRewrite = data.scanFinishedAt, eventsBeforeRewrite = Number(data.diagnostics.sourceWatchEvents) || 0;
        fs.writeFileSync(logPath, records.join(''));
        data = await waitFor(d => !d.scanPending && !d.scanError && d.totals.requests === records.length && d.scanFinishedAt !== beforeRewrite && Number(d.diagnostics.sourceWatchEvents) > eventsBeforeRewrite);
        rewrites++;
      }
      if (cycles % 9 === 8) {
        const beforeDelete = data.scanFinishedAt, eventsBeforeDelete = Number(data.diagnostics.sourceWatchEvents) || 0;
        fs.unlinkSync(logPath);
        data = await waitFor(d => !d.scanPending && !d.scanError && d.totals.requests === 0 && d.scanFinishedAt !== beforeDelete && Number(d.diagnostics.sourceWatchEvents) > eventsBeforeDelete);
        const beforeRecreate = data.scanFinishedAt, eventsBeforeRecreate = Number(data.diagnostics.sourceWatchEvents) || 0;
        fs.writeFileSync(logPath, records.join(''));
        data = await waitFor(d => !d.scanPending && !d.scanError && d.totals.requests === records.length && d.scanFinishedAt !== beforeRecreate && Number(d.diagnostics.sourceWatchEvents) > eventsBeforeRecreate);
        deleteRecreates++;
      }
      cycles++;
      await wait(Math.min(5000, Math.max(0, endAt - Date.now())));
    }
    assert.ok(cycles >= minimumCycles, `Soak 周期数不足：${cycles}/${minimumCycles}`);
    assert.ok(rewrites > 0, 'soak 期间没有验证文件改写');
    assert.ok(deleteRecreates > 0, 'soak 期间没有验证文件删除/重建');
    assert.equal(data.scanError, false);
    const health = await fetch(`http://127.0.0.1:${port}/api/health`, { signal: AbortSignal.timeout(5000) }).then(r => r.json());
    assert.equal(health.ready, true);
    console.log(JSON.stringify({ soakMinutes, cycles, rewrites, deleteRecreates, requests: data.totals.requests, workerMemoryMB: data.resourceStats.workerMemoryMB }));
  } finally {
    if (child.exitCode === null) {
      child.kill();
      await Promise.race([new Promise(resolve => child.once('exit', resolve)), wait(5000)]);
    }
    for (let i = 0; i < 20 && workerCount() > 0; i++) await wait(500);
    if (workerCount() > 0) {
      spawnSync('powershell.exe', ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-Command', stopWorkersQuery], { encoding: 'utf8', timeout: 10000 });
    }
    assert.equal(workerCount(), 0, 'soak 结束后仍有扫描 worker');
    fs.rmSync(temp, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
  }
});
