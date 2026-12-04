const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const os = require('node:os');
const { spawnSync } = require('node:child_process');
const { performance } = require('node:perf_hooks');
const root = path.resolve(__dirname, '..');

test('Token Monitor 高负载增量统计压力与全量重扫对照', { timeout: 600000 }, () => {
  const temp = fs.mkdtempSync(path.join(root, '.stress-'));
  const home = path.join(temp, 'home'), appdata = path.join(temp, 'appdata');
  fs.mkdirSync(home); fs.mkdirSync(appdata);
  const env = { ...process.env, USERPROFILE: home, HOME: home, APPDATA: appdata };
  const sources = ['MonitorServer.ps1', 'monitor-worker-protocol.ps1', 'monitor-runtime.ps1', 'monitor-common.ps1', 'monitor-sources.ps1', 'pricing-history.ps1', 'heatmap-rollups.ps1', 'backup-management.ps1', 'commit-recovery.ps1', 'monitor-config.json', 'heatmap-config.json', 'heatmap-notes.json', 'router-usage.js', 'token-ledger.js'];
  const copyApp = dest => {
    fs.mkdirSync(dest, { recursive: true });
    for (const name of sources) fs.copyFileSync(path.join(root, name), path.join(dest, name));
    const configPath=path.join(dest,'monitor-config.json'),config=JSON.parse(fs.readFileSync(configPath,'utf8'));config.runtime.pricingHistoryMode='current';fs.writeFileSync(configPath,JSON.stringify(config));
  };
  const ps = (file, args) => {
    const start = performance.now();
    const result = spawnSync('powershell.exe', ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', file, ...args], { env, encoding: 'utf8', timeout: 180000 });
    assert.equal(result.status, 0, `${result.stdout}\n${result.stderr}\n${result.error || ''}`);
    return performance.now() - start;
  };
  const kimiRoot = path.join(home, '.kimi-code', 'sessions');
  fs.mkdirSync(kimiRoot, { recursive: true });
  const files = [];
  const models = ['devasil/gpt-6.1-terra', 'kimi-for-coding/k3.1-pro', 'myapi/cn:deepseek-v4.1-flash', '9router/k3'];
  const baseTime = Date.now() - 15 * 86400000;
  const makeLine = (n, model = models[n % models.length], size = 1000) => JSON.stringify({
    type: 'usage.record', time: baseTime + n * 60000, model,
    usage: { inputOther: size, output: 25 + n % 11, inputCacheRead: model.includes('deepseek') ? 0 : 120, inputCacheCreation: 0 }
  }) + '\n';
  for (let f = 0; f < 64; f++) {
    const dir = path.join(kimiRoot, `stress-${f}`, 'session'); fs.mkdirSync(dir, { recursive: true });
    const file = path.join(dir, 'wire.jsonl');
    fs.writeFileSync(file, Array.from({ length: 100 }, (_, i) => makeLine(f * 100 + i)).join(''));
    files.push(file);
  }
  const claudeDir = path.join(home, '.claude', 'projects', 'stress-claude'); fs.mkdirSync(claudeDir, { recursive: true });
  const claudeFile = path.join(claudeDir, 'session.jsonl');
  const claudeLine = JSON.stringify({ timestamp: new Date(baseTime).toISOString(), message: { model: 'claude-stress-unknown', usage: { input_tokens: 333, output_tokens: 44, cache_read_input_tokens: 22, cache_creation_input_tokens: 3 } } }) + '\n';
  fs.writeFileSync(claudeFile, claudeLine.repeat(80));
  const codexRoot = path.join(home, '.codex', 'sessions'); fs.mkdirSync(codexRoot, { recursive: true });
  const codexFile = path.join(codexRoot, 'codex-stress.jsonl');
  fs.writeFileSync(codexFile, JSON.stringify({ type: 'token_count', payload: { info: { total_token_usage: { input_tokens: 777, output_tokens: 99, cached_input_tokens: 333 } } } }) + '\n');

  try {
    const app = path.join(temp, 'incremental'); copyApp(app);
    let nextPort = 18720;
    const scan = target => {
      const output = path.join(target, 'scan.json');
      const elapsedMs = ps(path.join(target, 'MonitorServer.ps1'), ['-Port', String(nextPort++), '-ScanOutput', output, '-OfflineScan']);
      return { data: JSON.parse(fs.readFileSync(output, 'utf8')).data, elapsedMs, log: fs.readFileSync(path.join(target, 'monitor.log'), 'utf8') };
    };
    const compareToColdFull = incremental => {
      const reference = path.join(temp, `cold-${nextPort}`); copyApp(reference);
      fs.copyFileSync(path.join(app,'monitor-config.json'),path.join(reference,'monitor-config.json'));
      const full = scan(reference).data;
      for (const key of ['totals', 'todayTotals', 'estimatedCostCny', 'cacheSavingsCny', 'byTool', 'byModel', 'byProject', 'byDayAll', 'bySession', 'days', 'heatmap', 'quota']) {
        assert.deepEqual(incremental[key], full[key], `压力数据下 ${key} 与冷全量重扫不一致`);
      }
      assert.deepEqual([...incremental.costByGroup].sort((a,b)=>a.id.localeCompare(b.id)), [...full.costByGroup].sort((a,b)=>a.id.localeCompare(b.id)), '压力数据下 costByGroup 与冷全量重扫不一致');
      return reference;
    };
    const rollupProfile = log => {
      const line = log.trim().split(/\r?\n/).reverse().find(x => x.includes('scan aggregate elapsed='));
      const match = line && line.match(/newFiles=(\d+).*fullMerge=([0-9.]+)ms incrementalMerge=([0-9.]+)ms incrementalMergeFiles=(\d+)/i);
      assert.ok(match, '缺少压力用例汇总合并日志');
      return { newFiles: Number(match[1]), fullMerge: Number(match[2]), incrementalMerge: Number(match[3]), incrementalMergeFiles: Number(match[4]) };
    };
    let result = scan(app); assert.equal(result.data.totals.requests, 64 * 100 + 80 + 1); compareToColdFull(result.data);
    result = scan(app); compareToColdFull(result.data);
    fs.appendFileSync(files[4], Array.from({ length: 20 }, (_, i) => makeLine(90000 + i, models[(i + 1) % models.length], 1700)).join(''));
    result = scan(app); compareToColdFull(result.data);
    const beforeNewFile = result.data.totals;
    const newFile=path.join(kimiRoot,'stress-new','session','wire.jsonl');fs.mkdirSync(path.dirname(newFile),{recursive:true});fs.writeFileSync(newFile, makeLine(110000, models[0], 4321));
    result = scan(app); assert.equal(result.data.totals.requests, beforeNewFile.requests + 1); assert.equal(result.data.totals.input, beforeNewFile.input + 4321);
    let profile = rollupProfile(result.log); assert.equal(profile.newFiles, 1); assert.equal(profile.fullMerge, 0); assert.ok(profile.incrementalMerge >= 0); assert.equal(profile.incrementalMergeFiles, 1); compareToColdFull(result.data);
    const replacement = Array.from({ length: 73 }, (_, i) => makeLine(100000 + i, models[(i + 2) % models.length], 2300)).join('');
    fs.writeFileSync(files[17], replacement); result = scan(app); profile = rollupProfile(result.log); assert.ok(profile.fullMerge > 0, '压力用例改写既存文件必须安全全量合并'); compareToColdFull(result.data);
    fs.unlinkSync(files[31]); fs.unlinkSync(claudeFile); result = scan(app); profile = rollupProfile(result.log); assert.ok(profile.fullMerge > 0, '压力用例删除既存文件必须安全全量合并'); compareToColdFull(result.data);
    const configPath = path.join(app, 'monitor-config.json'), original = fs.readFileSync(configPath), changed = JSON.parse(original.toString('utf8'));
    changed.groups.find(g => g.id === 'gpt').pricing.models.find(m => m.match === 'gpt-6.1-terra').input *= 1.5;
    fs.writeFileSync(configPath, JSON.stringify(changed)); result = scan(app); compareToColdFull(result.data);
    const lines = result.log.trim().split(/\r?\n/), lastAgg = lines.reverse().find(line => line.includes('scan aggregate elapsed='));
    const stats = lastAgg && lastAgg.match(/rebuiltFiles=(\d+) newFiles=(\d+) extendedFiles=(\d+) reusedFiles=(\d+) pricing=([0-9.]+)ms pricingModelsResolved=(\d+) fullMerge=([0-9.]+)ms incrementalMerge=([0-9.]+)ms incrementalMergeFiles=(\d+) globalCacheHit=(True|False)/i);
    assert.ok(stats, '缺少全局汇总缓存压力计时');
    assert.ok(Number(stats[5]) > 0, '价格配置变化后的冷重建应统计逐文件模型费率解析次数');
    assert.ok(Number(stats[1]) > 0 && Number(stats[7]) > 0, '费率配置变化必须完整重建而不是错误地使用增量汇总');
    assert.ok(Number(stats[8]) >= 0 && Number(stats[9]) === 0, '全局重建后不应记录新增文件差量合并');
    console.log(JSON.stringify({ stressRecords: result.data.totals.requests, stateSizeMiB: (fs.statSync(path.join(app, 'monitor-state.json')).size / 1048576).toFixed(2), finalScanMs: Math.round(result.elapsedMs), rebuiltFiles: Number(stats[1]), newFiles: Number(stats[2]), extendedFiles: Number(stats[3]), reusedFiles: Number(stats[4]), pricingMs: Number(stats[5]), pricingModelsResolved: Number(stats[6]), fullMergeMs: Number(stats[7]), incrementalMergeMs:Number(stats[8]), incrementalMergeFiles:Number(stats[9]), globalCacheHit: stats[10].toLowerCase() === 'true' }));
  } finally { fs.rmSync(temp, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 }); }
});
