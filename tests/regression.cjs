const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const os = require('node:os');
const { spawnSync } = require('node:child_process');
const root = path.resolve(__dirname, '..');

test('隔离扫描、增量改写及安全重建预览', { timeout: 240000 }, () => {
  const temp = fs.mkdtempSync(path.join(root, '.regression-'));
  const app = path.join(temp, 'app'), home = path.join(temp, 'home'), appdata = path.join(temp, 'appdata');
  fs.mkdirSync(app); fs.mkdirSync(home); fs.mkdirSync(appdata);
  const env = { ...process.env, USERPROFILE: home, HOME: home, APPDATA: appdata };
  const ps = (file, args = []) => {
    const r = spawnSync('powershell.exe', ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', file, ...args], { env, encoding: 'utf8', timeout: 60000 });
    assert.equal(r.status, 0, `${r.stdout}\n${r.stderr}\n${r.error || ''}`);
  };
  try {
    for (const name of ['MonitorServer.ps1', 'monitor-worker-protocol.ps1', 'monitor-runtime.ps1', 'monitor-common.ps1','monitor-sources.ps1','pricing-history.ps1','backup-management.ps1', 'heatmap-rollups.ps1', 'monitor-config.json', 'heatmap-config.json', 'heatmap-notes.json', 'router-usage.js','token-ledger.js', 'Rebuild-Preview.ps1']) {
      if (fs.existsSync(path.join(root, name))) fs.copyFileSync(path.join(root, name), path.join(app, name));
    }
    const testConfigPath=path.join(app,'monitor-config.json'),mirrorStore=path.join(temp,'backup-mirror'),testConfig=JSON.parse(fs.readFileSync(testConfigPath,'utf8'));testConfig.runtime.pricingHistoryMode='current';testConfig.runtime.backupRetention=3;testConfig.runtime.backupMirrorPath=mirrorStore;testConfig.runtime.rebuildPreviewRetention=1;testConfig.sources=testConfig.sources.filter(s=>s.id==='kimi-code');fs.writeFileSync(testConfigPath,JSON.stringify(testConfig));
    const dir = path.join(home, '.kimi-code', 'sessions', 'fixture', 'session'); fs.mkdirSync(dir, { recursive: true });
    const log = path.join(dir, 'wire.jsonl');
    const line = n => JSON.stringify({ type: 'usage.record', time: Date.now(), model: 'devasil/gpt-6.1-terra', usage: { inputOther: n, output: 1, inputCacheRead: 0, inputCacheCreation: 0 } }) + '\n';
    const output = path.join(app, 'result.json');
    const scan = () => { ps(path.join(app, 'MonitorServer.ps1'), ['-Port', '18688', '-ScanOutput', output, '-OfflineScan']); return JSON.parse(fs.readFileSync(output, 'utf8')).data; };
    const scanProfile = () => { const lines=fs.readFileSync(path.join(app,'monitor.log'),'utf8').trim().split(/\r?\n/);const line=lines.reverse().find(x=>x.includes('scan heatmap aggregation elapsed='));const m=line&&line.match(/costHits=(\d+) costMisses=(\d+) savingHits=(\d+) savingMisses=(\d+)/);assert.ok(m,'缺少费用缓存剖析日志');return {costHits:Number(m[1]),costMisses:Number(m[2]),savingHits:Number(m[3]),savingMisses:Number(m[4])}; };
    const rollupProfile = () => { const lines=fs.readFileSync(path.join(app,'monitor.log'),'utf8').trim().split(/\r?\n/);const line=lines.reverse().find(x=>x.includes('scan aggregate elapsed='));const m=line&&line.match(/rebuiltFiles=(\d+) newFiles=(\d+) extendedFiles=(\d+) reusedFiles=(\d+) pricing=([0-9.]+)ms pricingModelsResolved=(\d+) fullMerge=([0-9.]+)ms incrementalMerge=([0-9.]+)ms incrementalMergeFiles=(\d+) globalCacheHit=(True|False)/i);assert.ok(m,'缺少热力图汇总缓存日志');return {rebuilt:Number(m[1]),newFiles:Number(m[2]),extended:Number(m[3]),reused:Number(m[4]),pricing:Number(m[5]),pricingModelsResolved:Number(m[6]),fullMerge:Number(m[7]),incrementalMerge:Number(m[8]),incrementalMergeFiles:Number(m[9]),globalCacheHit:m[10].toLowerCase()==='true'}; };
    let rows = Array.from({length: 100}, () => line(1000)); fs.writeFileSync(log, rows.join(''));
    const firstData=scan(); assert.equal(firstData.totals.input, 100000);
    assert.equal(firstData.providerPlugins.length, 3, 'provider plugin 注册表未进入扫描结果');
    assert.equal(firstData.ledger.enabled, true, '事件账本未启用'); assert.equal(firstData.ledger.available, true);
    assert.equal(firstData.anomaly.enabled, true); assert.equal(firstData.anomaly.config.windowDays, 14);
    assert.ok(firstData.quality && firstData.quality.score >= 0 && firstData.quality.score <= 100, '数据质量评分缺失或越界');
    assert.ok(Array.isArray(firstData.quality.checks) && firstData.quality.checks.length >= 4, '数据质量检查项缺失');
    assert.equal(rollupProfile().rebuilt,1); assert.equal(rollupProfile().globalCacheHit,false);
    const initialProfile=scanProfile(); assert.ok(initialProfile.costMisses>0&&initialProfile.costMisses<=100);
    const persistedStatePath=path.join(app,'monitor-state.json'),persistedState=JSON.parse(fs.readFileSync(persistedStatePath,'utf8'));
    const persistedRecord=Object.values(persistedState.files)[0].recs[0],priceFieldNames=['costPricingFingerprint','firstCostPricingFingerprint','cacheSavingPricingFingerprint','firstCacheSavingPricingFingerprint'];
    assert.equal(persistedState.schemaVersion,2);assert.ok(Array.isArray(persistedState.pricingFingerprintTable)&&persistedState.pricingFingerprintTable.length>0);assert.ok(Array.isArray(persistedRecord.priceRefs)&&persistedRecord.priceRefs.some(x=>x>=0));assert.equal(persistedRecord.costPricingFingerprint,undefined);
    assert.ok(persistedRecord.costValue!==undefined&&persistedRecord.cacheSavingsCny!==undefined&&persistedRecord.firstCostCnyValue!==undefined);
    const expandedState=JSON.parse(JSON.stringify(persistedState));for(const f of Object.values(expandedState.files))for(const r of f.recs||[]){for(let i=0;i<priceFieldNames.length;i++){const ref=(r.priceRefs||[])[i];if(Number.isInteger(ref)&&ref>=0)r[priceFieldNames[i]]=expandedState.pricingFingerprintTable[ref]}delete r.priceRefs}delete expandedState.schemaVersion;delete expandedState.pricingFingerprintTable;assert.ok(fs.statSync(persistedStatePath).size<Buffer.byteLength(JSON.stringify(expandedState),'utf8')*0.85,'引用表应显著小于重复指纹文本');
    assert.equal(persistedState.costCache,undefined,'计价缓存应随记录保存，不额外复制索引');
    const secondData=scan(); assert.equal(secondData.totals.input,100000);
    assert.equal(rollupProfile().rebuilt,0); assert.equal(rollupProfile().reused,1); assert.equal(rollupProfile().globalCacheHit,true); assert.equal(rollupProfile().fullMerge,0);
    assert.deepEqual(secondData.heatmap,firstData.heatmap,'复用热力图汇总必须保持统计一致');
    const referenceApp=path.join(temp,'full-rebuild'),referenceOutput=path.join(referenceApp,'full.json'); fs.mkdirSync(referenceApp);
    for(const name of ['MonitorServer.ps1', 'monitor-worker-protocol.ps1', 'monitor-runtime.ps1', 'monitor-common.ps1','monitor-sources.ps1','pricing-history.ps1','backup-management.ps1','heatmap-rollups.ps1','monitor-config.json','heatmap-config.json','heatmap-notes.json','router-usage.js','token-ledger.js']) fs.copyFileSync(path.join(app,name),path.join(referenceApp,name));
    ps(path.join(referenceApp,'MonitorServer.ps1'),['-Port','18687','-ScanOutput',referenceOutput,'-OfflineScan']);
    const full=JSON.parse(fs.readFileSync(referenceOutput,'utf8')).data;
    for(const key of ['totals','todayTotals','estimatedCostCny','cacheSavingsCny','costByGroup','byTool','byModel','byProject','byDayAll','bySession','days','heatmap','quota','quality','providerPlugins']) assert.deepEqual(secondData[key],full[key],`增量缓存与全量重扫的 ${key} 不一致`);
    const cachedProfile=scanProfile(); assert.equal(cachedProfile.costMisses,0); assert.equal(cachedProfile.savingMisses,0);
    const legacyState=JSON.parse(fs.readFileSync(persistedStatePath,'utf8')),legacyTable=legacyState.pricingFingerprintTable||[];for(const file of Object.values(legacyState.files))for(const record of file.recs||[]){for(let i=0;i<priceFieldNames.length;i++){const ref=(record.priceRefs||[])[i];if(Number.isInteger(ref)&&ref>=0)record[priceFieldNames[i]]=legacyTable[ref]}delete record.priceRefs}delete legacyState.schemaVersion;delete legacyState.pricingFingerprintTable;fs.writeFileSync(persistedStatePath,JSON.stringify(legacyState));const legacyRead=scan();assert.deepEqual(legacyRead.heatmap,secondData.heatmap,'旧式完整指纹状态应读取为相同的估价/热图');const upgradedState=JSON.parse(fs.readFileSync(persistedStatePath,'utf8'));assert.equal(upgradedState.schemaVersion,2);assert.ok(upgradedState.pricingFingerprintTable.length>0);
    const configPath=path.join(app,'monitor-config.json'),originalConfig=fs.readFileSync(path.join(app,'monitor-config.json'),'utf8'),config=JSON.parse(originalConfig);
    config.groups.find(g=>g.id==='gpt').pricing.models.find(m=>m.match==='gpt-6.1-terra').input*=2;
    fs.writeFileSync(configPath,JSON.stringify(config));
    const repriced=scan(); assert.equal(rollupProfile().rebuilt,1); assert.equal(scanProfile().costMisses,initialProfile.costMisses); assert.equal(scanProfile().savingMisses,initialProfile.costMisses);
    assert.ok(repriced.costByGroup.find(g=>g.id==='gpt').cny>firstData.costByGroup.find(g=>g.id==='gpt').cny);
    fs.writeFileSync(configPath,originalConfig); const restoredPrice=scan();
    assert.equal(scanProfile().costMisses,initialProfile.costMisses);
    assert.equal(restoredPrice.costByGroup.find(g=>g.id==='gpt').cny,firstData.costByGroup.find(g=>g.id==='gpt').cny);
    assert.deepEqual(restoredPrice.heatmap,secondData.heatmap,'价格配置回退并完整重建后，热力图应与缓存汇总一致');
    const estimateStatePath=path.join(app,'monitor-state.json'),estimateState=JSON.parse(fs.readFileSync(estimateStatePath,'utf8')),estimateEntry=Object.values(estimateState.files)[0],expectedRetainedFirstCost=estimateEntry.recs[1].firstCostCnyValue;
    const preserveFileConfig=JSON.parse(originalConfig);preserveFileConfig.runtime.pricingHistoryMode='preserve-first';fs.writeFileSync(configPath,JSON.stringify(preserveFileConfig));scan();
    rows[0] = line(9000); rows.push(line(1000)); fs.writeFileSync(log, rows.join(''));
    const changedData=scan();assert.equal(changedData.totals.input,109000);const rewrittenRecords=Object.values(JSON.parse(fs.readFileSync(estimateStatePath,'utf8')).files).flatMap(f=>f.recs);assert.ok(rewrittenRecords.some(r=>r.firstCostCnyValue===expectedRetainedFirstCost),'未改写记录应保留首次估价缓存');
    assert.equal(rollupProfile().rebuilt,1);
    assert.ok(scanProfile().costMisses>0&&scanProfile().costMisses<=101,'日志改写后应安全重建该文件的记录缓存');
    rows[50] = line(5000); rows.push(line(1000)); fs.writeFileSync(log, rows.join(''));
    assert.equal(scan().totals.input, 114000);
    fs.appendFileSync(log, line(1000)); assert.equal(scan().totals.input, 115000);
    assert.equal(rollupProfile().extended,1,'纯追加只应将新记录并入已有汇总'); assert.equal(rollupProfile().globalCacheHit,true); assert.equal(rollupProfile().fullMerge,0);
    const newLogDir=path.join(home,'.kimi-code','sessions','new-source','session');fs.mkdirSync(newLogDir,{recursive:true});fs.writeFileSync(path.join(newLogDir,'wire.jsonl'),line(500));
    assert.equal(scan().totals.input,115500);assert.equal(rollupProfile().newFiles,1);assert.equal(rollupProfile().incrementalMergeFiles,1,'仅新增文件时应对新汇总做差量合并');assert.equal(rollupProfile().fullMerge,0,'仅新增文件不得回退到全量合并');
    assert.equal(scanProfile().costMisses,1,'纯追加只应计算新增记录的费用');
    fs.unlinkSync(path.join(newLogDir,'wire.jsonl'));assert.equal(scan().totals.input,115000,'删除源文件后应从当前汇总移除其贡献');assert.ok(rollupProfile().fullMerge>0,'删除源文件应安全回退到全量合并');
    const partial = line(1000); fs.appendFileSync(log, partial.slice(0, -3)); assert.equal(scan().totals.input, 115000);
    fs.appendFileSync(log, partial.slice(-3)); assert.equal(scan().totals.input, 116000);
    fs.writeFileSync(log, line(2000)); assert.equal(scan().totals.input, 2000);
    const protectedFiles = ['monitor-state.json', 'snapshot.json', 'history.json'].filter(n => fs.existsSync(path.join(app, n)));
    const before = Object.fromEntries(protectedFiles.map(n => [n, fs.readFileSync(path.join(app, n))]));
    const previewRoot = path.join(app, 'rebuild-previews');
    const oldRun = path.join(previewRoot, '20200101-000000-deadbeef'), unrelatedRun = path.join(previewRoot, 'manual-notes');
    fs.mkdirSync(oldRun, { recursive: true }); fs.writeFileSync(path.join(oldRun, 'preview.json'), JSON.stringify({ afterTokens: 0 })); fs.writeFileSync(path.join(oldRun, 'preview.html'), 'old report');
    fs.utimesSync(oldRun, new Date('2020-01-01T00:00:00Z'), new Date('2020-01-01T00:00:00Z'));
    fs.mkdirSync(unrelatedRun); fs.writeFileSync(path.join(unrelatedRun, 'keep.txt'), 'keep');
    ps(path.join(app, 'Rebuild-Preview.ps1'), ['-NoOpen']);
    for (const n of protectedFiles) assert.deepEqual(fs.readFileSync(path.join(app, n)), before[n], `${n} 被修改`);
    assert.equal(fs.existsSync(oldRun), false, '核查报告轮转应清理超出保留数的旧自动报告');
    assert.equal(fs.existsSync(path.join(unrelatedRun, 'keep.txt')), true, '轮转不得删除非报告目录');
    const runs = fs.readdirSync(previewRoot).filter(name => /^\d{8}-\d{6}-[a-f0-9]{8}$/.test(name)); assert.equal(runs.length, 1);
    const run = path.join(previewRoot, runs[0]);
    const report = JSON.parse(fs.readFileSync(path.join(run, 'preview.json'), 'utf8'));
    assert.equal(report.afterTokens, 2001); assert.equal(report.status, 'consistent'); assert.equal(report.comparison.mismatchCount, 0); assert.ok(fs.existsSync(path.join(run, 'preview.html')));
    const previewHtml = fs.readFileSync(path.join(run, 'preview.html'), 'utf8'), previewScript = previewHtml.match(/<script>([\s\S]*?)<\/script>/);
    assert.ok(previewScript, '核查报告 HTML 缺少交互脚本'); new (require('node:vm').Script)(previewScript[1]);
    for (const n of protectedFiles) assert.deepEqual(fs.readFileSync(path.join(run, 'backup', n)), before[n]);
    const tamperedSnapshot = JSON.parse(fs.readFileSync(path.join(app, 'snapshot.json'), 'utf8'));
    tamperedSnapshot.totals.totalTokens++;
    const modelKey = Object.keys(tamperedSnapshot.byModel)[0], dayKey = Object.keys(tamperedSnapshot.byDayAll)[0];
    assert.ok(modelKey && dayKey, 'mismatch fixture must include model and day rows');
    tamperedSnapshot.byModel[modelKey].totalTokens++;
    tamperedSnapshot.byDayAll[dayKey].totalTokens++;
    fs.writeFileSync(path.join(app, 'snapshot.json'), JSON.stringify(tamperedSnapshot));
    const tamperedSnapshotBytes = fs.readFileSync(path.join(app, 'snapshot.json')), priorRuns = new Set(fs.readdirSync(previewRoot));
    ps(path.join(app, 'Rebuild-Preview.ps1'), ['-NoOpen']);
    assert.deepEqual(fs.readFileSync(path.join(app, 'snapshot.json')), tamperedSnapshotBytes, '一致性核查不得替换正式快照');
    const mismatchRunName = fs.readdirSync(previewRoot).find(name => !priorRuns.has(name)); assert.ok(mismatchRunName, '差异核查报告未生成');
    const mismatchReport = JSON.parse(fs.readFileSync(path.join(previewRoot, mismatchRunName, 'preview.json'), 'utf8'));
    assert.equal(mismatchReport.status, 'mismatch'); assert.ok(mismatchReport.comparison.mismatchCount > 0);
    assert.ok(mismatchReport.comparison.dimensions.byModel.mismatchCount > 0, '按模型差异未检出');
    assert.ok(mismatchReport.comparison.dimensions.byDayAll.mismatchCount > 0, '按天差异未检出');
    const secondDir = path.join(home, '.kimi-code', 'sessions', 'fixture2', 'session'); fs.mkdirSync(secondDir, { recursive: true });
    const second = path.join(secondDir, 'wire.jsonl');
    const custom = (model, input, cache = 0) => JSON.stringify({ type: 'usage.record', time: Date.now(), model, usage: { inputOther: input, output: 1, inputCacheRead: cache, inputCacheCreation: 0 } }) + '\n';
    fs.writeFileSync(second, custom('myapi/new-model', 5000) + custom('myapi/cn:deepseek-v4.1-flash', 3000));
    let mixed = scan();
    const unknown = mixed.costByGroup.find(g => g.id === 'unknown');
    assert.ok(unknown && unknown.unpricedModels.includes('myapi/new-model'));
    assert.ok(mixed.costByGroup.find(g => g.id === 'deepseek'));
    const firstVersion=JSON.parse(fs.readFileSync(path.join(app,'monitor-state.json'),'utf8')).priceHistory.versions[0];assert.ok(firstVersion.fingerprint&&firstVersion.effectiveFrom&&firstVersion.groups.length>0);
    const firstEstimate=mixed.estimatedCostCny;
    const preserveConfig=JSON.parse(fs.readFileSync(configPath,'utf8'));preserveConfig.runtime.pricingHistoryMode='preserve-first';preserveConfig.groups.find(g=>g.id==='gpt').pricing.models.find(m=>m.match==='gpt-6.1-terra').input*=3;fs.writeFileSync(configPath,JSON.stringify(preserveConfig));
    const preserved=scan();assert.equal(preserved.estimatedCostCny,firstEstimate,'preserve-first 模式应保留已有记录的首次估价');assert.equal(preserved.estimatedCostFirstCny,firstEstimate);assert.ok(preserved.estimatedCostCurrentCny>firstEstimate);assert.equal(preserved.pricing.mode,'preserve-first');assert.ok(preserved.pricing.history.versionCount>=2);
    const currentConfig=JSON.parse(fs.readFileSync(configPath,'utf8'));currentConfig.runtime.pricingHistoryMode='current';fs.writeFileSync(configPath,JSON.stringify(currentConfig));const current=scan();assert.ok(current.estimatedCostCny>preserved.estimatedCostCny,'current 模式应按当前费率重算历史');assert.equal(current.estimatedCostCurrentCny,current.estimatedCostCny);assert.equal(current.estimatedCostFirstCny,firstEstimate);
    assert.equal(mixed.byModel['myapi/new-model'].cacheTracked, false);
    assert.equal(mixed.byModel['myapi/cn:deepseek-v4.1-flash'].cacheTracked, false);
    const day = Object.keys(mixed.byDayAll)[0];
    const history = () => JSON.parse(fs.readFileSync(path.join(app, 'history.json'), 'utf8'))[day];
    assert.equal(history().tokens, 10504);
    assert.equal(mixed.heatmap.days.find(x=>x.day===day).tokens,10003);
    assert.ok(history().firstEstimateCostCny>0);assert.ok(history().pricingVersions.length>0);assert.equal(history().currentCostCny,history().costCny);
    fs.unlinkSync(second); mixed = scan();
    assert.equal(mixed.totals.totalTokens, 2001, JSON.stringify({totals:mixed.totals,diagnostics:mixed.diagnostics.sources,models:mixed.byModel}));
    assert.equal(mixed.heatmap.days.find(x=>x.day===day).tokens,2001);
    assert.equal(history().tokens, 10504); assert.equal(history().requests, 4);
    fs.appendFileSync(log, line(1000)); scan(); assert.equal(history().tokens, 11505);
    fs.writeFileSync(second, custom('myapi/new-model', 5000) + custom('myapi/cn:deepseek-v4.1-flash', 3000));
    scan(); assert.equal(history().tokens, 11505);
    const historyPath = path.join(app, 'history.json'), snapshotPath = path.join(app, 'snapshot.json');
    const goodHistory = fs.readFileSync(historyPath), goodSnapshot = fs.readFileSync(snapshotPath);
    for (const invalid of ['{broken', '{"2026-01-01":{"tokens":1}}']) {
      fs.writeFileSync(historyPath, invalid);
      const result = spawnSync('powershell.exe', ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', path.join(app, 'MonitorServer.ps1'), '-Port', '18688', '-ScanOutput', output, '-OfflineScan'], { env, encoding: 'utf8', timeout: 60000 });
      assert.notEqual(result.status, 0, '损坏历史文件应使扫描失败');
      assert.equal(fs.readFileSync(historyPath, 'utf8'), invalid);
      assert.deepEqual(fs.readFileSync(snapshotPath), goodSnapshot);
    }
    fs.writeFileSync(historyPath, goodHistory);
  } finally { fs.rmSync(temp, { recursive: true, force: true }); }
});


test('隔离服务启动、慢扫描合并、失败恢复和并发请求', { timeout: 240000 }, async () => {
  const temp = fs.mkdtempSync(path.join(root, '.regression-server-'));
  const app = path.join(temp, 'app'), home = path.join(temp, 'home'), appdata = path.join(temp, 'appdata');
  fs.mkdirSync(app); fs.mkdirSync(home); fs.mkdirSync(appdata);
  for (const name of ['MonitorServer.ps1', 'monitor-worker-protocol.ps1', 'monitor-runtime.ps1', 'monitor-common.ps1','monitor-sources.ps1','pricing-history.ps1','backup-management.ps1', 'heatmap-rollups.ps1', 'commit-recovery.ps1', 'monitor-config.json', 'monitor-ui.html', 'loading.html', 'heatmap-config.json', 'heatmap-notes.json', 'router-usage.js','token-ledger.js']) {
    if (fs.existsSync(path.join(root, name))) fs.copyFileSync(path.join(root, name), path.join(app, name));
  }
  const testConfigPath=path.join(app,'monitor-config.json'),mirrorStore=path.join(temp,'backup-mirror'),testConfig=JSON.parse(fs.readFileSync(testConfigPath,'utf8'));testConfig.runtime.pricingHistoryMode='current';testConfig.runtime.backupRetention=3;testConfig.runtime.backupMirrorPath=mirrorStore;testConfig.runtime.sourceChangeWatchEnabled=true;testConfig.runtime.sourceInventoryReconcileSeconds=30;testConfig.runtime.staleDataWarningSeconds=120;testConfig.runtime.rebuildPreviewRetention=1;fs.writeFileSync(testConfigPath,JSON.stringify(testConfig));
  const transferDir=path.join(home,'.kimi-code','sessions','transfer','session'),transferPath=path.join(transferDir,'wire.jsonl'),transferCount=3000,transferLine=n=>JSON.stringify({type:'usage.record',time:Date.now()+n,model:'devasil/gpt-6.1-terra',usage:{inputOther:1000,output:1,inputCacheRead:0,inputCacheCreation:0}})+'\n';fs.mkdirSync(transferDir,{recursive:true});fs.writeFileSync(transferPath,Array.from({length:transferCount},(_,i)=>transferLine(i)).join(''));
  const scriptPath = path.join(app, 'MonitorServer.ps1');
  const originalScript = fs.readFileSync(scriptPath, 'utf8');
  const marker = "$requestId = [string]$request.id";
  assert.ok(originalScript.includes(marker));
  const bundleMove = 'Move-Item -LiteralPath $bundleTmp -Destination $ScanOutput -Force -ErrorAction Stop';
  assert.ok(originalScript.includes(bundleMove));
  fs.writeFileSync(scriptPath, Buffer.concat([Buffer.from([0xef,0xbb,0xbf]), Buffer.from(originalScript.replace(/^\ufeff/, '').replace(marker, marker + "\n        if (Test-Path -LiteralPath (Join-Path $PSScriptRoot 'fail-worker')) { exit 1 }\n        if (Test-Path -LiteralPath (Join-Path $PSScriptRoot 'slow-worker')) { Start-Sleep -Seconds 4 }").replace(bundleMove, "if (Test-Path -LiteralPath (Join-Path $PSScriptRoot 'bad-bundle')) { [IO.File]::WriteAllText($bundleTmp, '{bad') }\n            " + bundleMove), 'utf8')]));
  const { spawn } = require('node:child_process');
  const port = 18689;
  if (await fetch('http://127.0.0.1:' + port + '/').then(() => true, () => false)) throw new Error('端口 ' + port + ' 已被其它进程占用，测试结果不可信');
  const child = spawn('powershell.exe', ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', path.join(app, 'MonitorServer.ps1'), '-Port', String(port), '-NoBrowser', '-OfflineScan'], { env: { ...process.env, USERPROFILE: home, HOME: home, APPDATA: appdata }, stdio: 'ignore' });
  const url = `http://127.0.0.1:${port}`;
  const wait = ms => new Promise(resolve => setTimeout(resolve, ms));
  try {
    let data;
    for (let i = 0; i < 80; i++) {
      await wait(500);
      try { const r = await fetch(url + '/api/data', { signal: AbortSignal.timeout(3000) }); if (r.ok) { data = await r.json(); if (!data.scanPending && !data.scanError) break; } } catch {}
    }
    assert.ok(data && !data.scanPending && !data.scanError, `首次扫描未完成：${JSON.stringify({data,log:fs.existsSync(path.join(app,'monitor.log'))?fs.readFileSync(path.join(app,'monitor.log'),'utf8').slice(-6000):'未生成 monitor.log'})}`);
    const loadingResponse = await fetch(url + '/loading.html');
    assert.equal(loadingResponse.status, 200, '预加载页必须通过本地 HTTP 同源提供');
    assert.match(loadingResponse.headers.get('content-type') || '', /text\/html/i);
    assert.match(await loadingResponse.text(), /api\/prepare/);
    const opaqueOrigin = await fetch(url + '/api/prepare?refresh=0', { headers: { Origin: 'null' } });
    assert.equal(opaqueOrigin.status, 403, '不能为修复 file origin 绕过 localhost 的 Origin 保护');
    assert.ok(data.pricing, '响应缺少 pricing，字段：' + Object.keys(data).join(',') + '，scanFinishedAt=' + data.scanFinishedAt);assert.equal(data.pricing.mode,'current');assert.ok(data.pricing.history.versionCount>=1);assert.equal(data.diagnostics.staleDataWarningSeconds,120,'stale warning threshold must come from runtime config');assert.ok(Array.isArray(data.budget));assert.ok(data.recommendations&&Array.isArray(data.recommendations.cheapestOptions));
    assert.deepEqual(data.backupPolicy,{retention:3,mirrorEnabled:true});
    assert.ok(data.resourceStats.serviceMemoryMB > 0);
    assert.ok(data.resourceStats.workerMemoryMB > 0, '扫描完成后常驻扫描进程应保持在内存中');
    assert.ok(data.resourceStats.lastWorkerPeakMB > 0);
    assert.ok(data.resourceStats.lastWorkerCpuSeconds >= 0);
    for (const key of ['workerBootstrapMs','stateLoadMs','workerScanMs','bundleWriteMs','bundleReadMs','bundleBytes','recordsTransferred','commitMs']) assert.ok(data.scanTimings && data.scanTimings[key] >= 0, `缺少分阶段计时 ${key}`);
    assert.ok(data.scanTimings.workerBootstrapMs > 0, '首次扫描应记录常驻进程启动耗时');
    assert.equal(data.scanTimings.recordTransferMode,'full');assert.equal(data.scanTimings.recordsTransferred,transferCount);const fullBundleBytes=data.scanTimings.bundleBytes;assert.ok(fullBundleBytes>transferCount*100,'首次基线应包含完整记录数据');assert.equal(data.diagnostics.sourceWatchEnabled,true);assert.ok(data.diagnostics.sources.find(s=>s.id==='kimi-code').inventoryMode.startsWith('full'));
    const backupRoot=path.join(app,'backups'),backupDirs=fs.readdirSync(backupRoot).filter(n=>n.startsWith('backup-'));
    assert.equal(backupDirs.length,1,'首次成功扫描应创建本地备份');
    const manifest=JSON.parse(fs.readFileSync(path.join(backupRoot,backupDirs[0],'manifest.json'),'utf8'));
    for(const [name,hash] of Object.entries(manifest.files)){if(hash!=='absent')assert.equal(require('node:crypto').createHash('sha256').update(fs.readFileSync(path.join(backupRoot,backupDirs[0],name))).digest('hex').toUpperCase(),hash.toUpperCase())}
    const mirrorDirs=fs.readdirSync(mirrorStore).filter(n=>n.startsWith('backup-'));assert.equal(mirrorDirs.length,1,'应把首份备份同步到配置的本机镜像目录');
    assert.deepEqual(fs.readFileSync(path.join(mirrorStore,mirrorDirs[0],'manifest.json')),fs.readFileSync(path.join(backupRoot,backupDirs[0],'manifest.json')),'镜像备份清单应与主备份一致');
    assert.ok(!/api_key|access_token/i.test(JSON.stringify(manifest)),'备份清单不能包含凭据');
    const inventoryResponse=await fetch(url+'/api/backups'),inventory=await inventoryResponse.json();
    assert.equal(inventoryResponse.status,200);assert.equal(inventory.backups.length,1);assert.equal(inventory.backups[0].valid,true);
    const redactedResponse=await fetch(url+'/api/export.json?redact=1'),redacted=await redactedResponse.json();
    assert.equal(redactedResponse.status,200);assert.equal(redacted.privacyExport.redacted,true);assert.equal(redacted.byProject,undefined);assert.equal(redacted.bySession,undefined);assert.equal(redacted.sessionMeta,undefined);assert.equal(redacted.notes,undefined);assert.equal(redacted.heatmap.projectRows,undefined);
    const modelCsv=await (await fetch(url+'/api/export.csv?dimension=model')).text();assert.match(modelCsv,/^model,input,output,cacheRead,cacheWrite,totalTokens,requests/m);
    const trend=await (await fetch(url+'/api/observations?days=7')).json();assert.equal(trend.ok,true);assert.ok(trend.trend.samples>=0);
    const qualityResponse=await fetch(url+'/api/quality'),quality=await qualityResponse.json();assert.equal(qualityResponse.status,200);assert.equal(quality.ok,true);assert.ok(quality.quality&&quality.quality.score>=0&&quality.quality.score<=100);assert.equal(quality.providerPlugins.length,3);
    const ledgerAnalysisResponse=await fetch(url+'/api/session-analysis?id=transfer'),ledgerAnalysis=await ledgerAnalysisResponse.json();assert.equal(ledgerAnalysisResponse.status,200);assert.equal(ledgerAnalysis.ok,true);assert.equal(ledgerAnalysis.totals.requests,transferCount);
    const crossOriginData=await fetch(url+'/api/data',{headers:{Origin:'https://evil.example'}});assert.equal(crossOriginData.status,403,'跨站读取 API 必须拒绝');
    const previewResponse=await fetch(url+'/api/backups/preview?id='+encodeURIComponent(inventory.backups[0].id)),preview=await previewResponse.json();
    assert.equal(previewResponse.status,200);assert.equal(preview.restorable,true);
    const denied=await fetch(url+'/api/backups/restore',{method:'POST',headers:{'Content-Type':'application/json','Origin':'https://evil.example'},body:JSON.stringify({backupId:inventory.backups[0].id,confirm:true})});
    assert.equal(denied.status,403,'跨站恢复必须拒绝');
    const observations=fs.readFileSync(path.join(app,'runtime-observations.jsonl'),'utf8').trim().split(/\r?\n/).map(JSON.parse);
    assert.ok(observations.length>=1&&observations.at(-1).scanDurationMs>=0);
    assert.ok(!/api_key|access_token|wire\.jsonl/i.test(fs.readFileSync(path.join(app,'runtime-observations.jsonl'),'utf8')),'运行观察不得记录密钥或日志内容');
    const results = await Promise.all(Array.from({ length: 20 }, () => fetch(url + '/api/data', { signal: AbortSignal.timeout(15000) })));
    assert.ok(results.every(r => r.ok));
    const refresh = await (await fetch(url + '/api/data?refresh=1')).json();
    assert.equal(refresh.scanPending, true);
    for (let i = 0; i < 80; i++) { await wait(500); data = await (await fetch(url + '/api/data')).json(); if (!data.scanPending) break; }
    assert.equal(data.scanPending, false); assert.equal(data.scanError, false);
    assert.equal(data.scanTimings.workerBootstrapMs,0,'热扫描不应重复启动 PowerShell 子进程');
    assert.equal(data.scanTimings.stateLoadMs,0,'热扫描不应重新反序列化磁盘状态');
    assert.ok(['cached','full-periodic'].includes(data.diagnostics.sources.find(s=>s.id==='kimi-code').inventoryMode), '无变化扫描应使用缓存或因兜底周期到期执行完整核对');
    assert.equal(data.scanTimings.recordTransferMode,'delta');assert.equal(data.scanTimings.recordsTransferred,0,'无变化扫描不应重复交接记录');assert.ok(data.scanTimings.bundleBytes<fullBundleBytes*0.5,'无变化扫描交接包应明显变小');assert.ok(data.diagnostics.sourceWatchEvents>=0);
    const refreshAndWait=async()=>{let next=await(await fetch(url+'/api/data?refresh=1')).json();for(let i=0;i<80;i++){if(!next.scanPending&&!next.scanQueued)return next;await wait(500);next=await(await fetch(url+'/api/data')).json()}return next};
    const beforeWatcherScan=data.scanFinishedAt;fs.appendFileSync(transferPath,transferLine(transferCount+1));await wait(150);
    for(let i=0;i<40;i++){await wait(500);data=await(await fetch(url+'/api/data')).json();if(!data.scanPending&&data.diagnostics.records===transferCount+1&&data.scanFinishedAt!==beforeWatcherScan)break}
    assert.equal(data.scanError,false);assert.equal(data.diagnostics.records,transferCount+1,JSON.stringify({diagnostics:data.diagnostics,scanTimings:data.scanTimings}));assert.notEqual(data.scanFinishedAt,beforeWatcherScan,'日志变更事件未触发扫描');assert.equal(data.diagnostics.sources.find(s=>s.id==='kimi-code').inventoryMode,'full-event');assert.equal(data.scanTimings.recordTransferMode,'delta');assert.equal(data.scanTimings.recordsTransferred,1,JSON.stringify({diagnostics:data.diagnostics,scanTimings:data.scanTimings,log:fs.existsSync(path.join(app,'monitor.log'))?fs.readFileSync(path.join(app,'monitor.log'),'utf8').slice(-5000):''}));
    const archivedAfterWatch=await(await fetch(url+'/api/archived')).json();assert.equal(archivedAfterWatch.ok,true);assert.equal(archivedAfterWatch.modelRows.reduce((s,r)=>s+r.total,0),data.totals.totalTokens,'/api/archived must reflect the latest scan');
    fs.writeFileSync(transferPath,transferLine(transferCount+2));data=await refreshAndWait();assert.equal(data.scanError,false);assert.equal(data.scanTimings.recordTransferMode,'full','改写文件应回退完整记录基线');assert.equal(data.scanTimings.recordsTransferred,1);
    fs.unlinkSync(transferPath);data=await refreshAndWait();assert.equal(data.scanError,false);assert.equal(data.scanTimings.recordTransferMode,'full','删除文件应重建完整记录基线');assert.equal(data.scanTimings.recordsTransferred,0);
    const afterDeleteScan=data.scanFinishedAt;let periodicData=null;const periodicDeadline=Date.now()+65000;while(Date.now()<periodicDeadline&&!periodicData){const latest=await(await fetch(url+'/api/data')).json();const source=latest.diagnostics.sources.find(s=>s.id==='kimi-code');if(!latest.scanPending&&latest.scanFinishedAt!==afterDeleteScan&&source.inventoryMode==='full-periodic')periodicData=latest;else await wait(500)}assert.ok(periodicData,'定期完整核对没有触发 full-periodic 扫描');data=periodicData;
    fs.writeFileSync(path.join(app, 'slow-worker'), '');
    data = await (await fetch(url + '/api/data?refresh=1')).json();
    assert.equal(data.scanPending, true); const firstStart = data.scanStartedAt;
    const queued = await (await fetch(url + '/api/data?refresh=1')).json();
    assert.equal(queued.scanQueued, true);
    let sawSecond = false;
    for (let i = 0; i < 90; i++) { await wait(500); data = await (await fetch(url + '/api/data')).json(); if (data.scanPending && data.scanStartedAt !== firstStart) sawSecond = true; if (!data.scanPending && !data.scanQueued) break; }
    assert.equal(data.scanPending, false); assert.equal(data.scanQueued, false); assert.equal(data.scanError, false);
    assert.equal(sawSecond, true, '排队刷新未执行');
    fs.unlinkSync(path.join(app, 'slow-worker'));
    const snapshotPath = path.join(app, 'snapshot.json');
    const stableSnapshot = fs.readFileSync(snapshotPath);
    const stableHistory = fs.readFileSync(path.join(app, 'history.json'));
    const statePath = path.join(app, 'monitor-state.json');
    const stableState = fs.existsSync(statePath) ? fs.readFileSync(statePath) : null;
    const fixtureDir = path.join(home, '.kimi-code', 'sessions', 'failure', 'session'); fs.mkdirSync(fixtureDir, {recursive: true});
    fs.writeFileSync(path.join(fixtureDir, 'wire.jsonl'), JSON.stringify({type:'usage.record',time:Date.now(),model:'devasil/gpt-6.1-terra',usage:{inputOther:1234,output:1,inputCacheRead:0,inputCacheCreation:0}})+'\n');
    fs.writeFileSync(path.join(app, 'bad-bundle'), '');
    await fetch(url + '/api/data?refresh=1');
    for (let i = 0; i < 40; i++) { await wait(500); data = await (await fetch(url + '/api/data')).json(); if (data.scanError && !data.scanPending) break; }
    assert.equal(data.scanError, true); assert.deepEqual(fs.readFileSync(snapshotPath), stableSnapshot, '无效交接结果不能覆盖快照');
    assert.deepEqual(fs.readFileSync(path.join(app, 'history.json')), stableHistory, '无效交接结果不能覆盖历史');
    if (stableState) assert.deepEqual(fs.readFileSync(statePath), stableState, '无效交接结果不能覆盖扫描状态');
    else assert.equal(fs.existsSync(statePath), false);
    fs.unlinkSync(path.join(app, 'bad-bundle'));
    await fetch(url + '/api/data?refresh=1');
    for (let i = 0; i < 40; i++) { await wait(500); data = await (await fetch(url + '/api/data')).json(); if (!data.scanError && !data.scanPending) break; }
    assert.equal(data.scanError, false);
    const configPath = path.join(app, 'monitor-config.json'), goodConfig = fs.readFileSync(configPath), beforeInvalid = fs.readFileSync(snapshotPath);
    fs.writeFileSync(configPath, '{bad');
    await fetch(url + '/api/data?refresh=1');
    for (let i = 0; i < 40; i++) { await wait(500); data = await (await fetch(url + '/api/data')).json(); if (data.scanError && !data.scanPending) break; }
    assert.equal(data.scanError, true); assert.equal(data.scanErrorCode, 'config'); assert.deepEqual(fs.readFileSync(snapshotPath), beforeInvalid, '配置损坏不能覆盖快照');
    const prepare = await (await fetch(url + '/api/prepare')).json(); assert.equal(prepare.scanErrorCode, 'config');
    fs.writeFileSync(configPath, goodConfig);
    await fetch(url + '/api/data?refresh=1');
    for (let i = 0; i < 40; i++) { await wait(500); data = await (await fetch(url + '/api/data')).json(); if (!data.scanError && !data.scanPending) break; }
    assert.equal(data.scanError, false); assert.equal(data.scanErrorCode, '');
    const histPath = path.join(app, 'history.json'), goodHist = fs.readFileSync(histPath);
    fs.writeFileSync(histPath, '{bad'); await fetch(url + '/api/data?refresh=1');
    for (let i = 0; i < 40; i++) { await wait(500); data = await (await fetch(url + '/api/data')).json(); if (data.scanError && !data.scanPending) break; }
    assert.equal(data.scanErrorCode, 'history'); assert.equal(fs.readFileSync(histPath, 'utf8'), '{bad');
    fs.writeFileSync(histPath, goodHist); await fetch(url + '/api/data?refresh=1');
    for (let i = 0; i < 40; i++) { await wait(500); data = await (await fetch(url + '/api/data')).json(); if (!data.scanError && !data.scanPending) break; }
    assert.equal(data.scanError, false); assert.equal(data.scanErrorCode, '');
    const configObj=JSON.parse(goodConfig.toString('utf8'));
    const configFingerprint=require('node:crypto').createHash('sha256').update(goodConfig).digest('hex').toUpperCase();
    for(let i=0;i<8;i++){const d=path.join(backupRoot,`backup-test-${i}`);fs.mkdirSync(d);fs.writeFileSync(path.join(d,'manifest.json'),JSON.stringify({schema:1,createdAt:'2026-01-01T00:00:00Z',configFingerprint,files:{}}))}
    const normalPrice=data.costByGroup.find(g=>g.id==='gpt').cny;
    configObj.groups.find(g=>g.id==='gpt').pricing.models.find(m=>m.match==='gpt-6.1-terra').input*=2;
    fs.writeFileSync(configPath,JSON.stringify(configObj)); await fetch(url + '/api/data?refresh=1');
    for(let i=0;i<40;i++){await wait(500);data=await(await fetch(url+'/api/data')).json();if(!data.scanPending&&!data.scanError)break}
    assert.ok(data.costByGroup.find(g=>g.id==='gpt').cny>normalPrice,'常驻扫描进程必须检测价格配置变化并重新计价');
    assert.equal(fs.readdirSync(backupRoot).filter(n=>n.startsWith('backup-')).length,3,'备份轮转应遵守可配置保留份数');
    assert.ok(fs.readdirSync(mirrorStore).filter(n=>n.startsWith('backup-')).length>=1&&fs.readdirSync(mirrorStore).filter(n=>n.startsWith('backup-')).length<=3,'本机镜像应遵守可配置保留上限');
    fs.writeFileSync(configPath,goodConfig); await fetch(url + '/api/data?refresh=1');
    for(let i=0;i<40;i++){await wait(500);data=await(await fetch(url+'/api/data')).json();if(!data.scanPending&&!data.scanError)break}
    assert.equal(data.costByGroup.find(g=>g.id==='gpt').cny,normalPrice,'恢复费率后必须恢复原费用');
    fs.writeFileSync(path.join(app, 'fail-worker'), '');
    await fetch(url + '/api/data?refresh=1');
    for (let i = 0; i < 40; i++) { await wait(500); data = await (await fetch(url + '/api/data')).json(); if (data.scanError && !data.scanPending) break; }
    assert.equal(data.scanError, true); assert.ok(data.scanRetryAt); assert.ok(data.totals);
    fs.unlinkSync(path.join(app, 'fail-worker'));
    let recovered = false;
    for (let i = 0; i < 75; i++) { await wait(1000); data = await (await fetch(url + '/api/data')).json(); if (!data.scanError && !data.scanPending) { recovered = true; break; } }
    assert.equal(recovered, true, '故障后未按退避时间自动恢复');
    const recycleConfig=JSON.parse(goodConfig.toString('utf8')); recycleConfig.runtime.workerMemoryLimitMB=1;
    fs.writeFileSync(configPath,JSON.stringify(recycleConfig)); await fetch(url+'/api/data?refresh=1');
    for(let i=0;i<40;i++){await wait(500);data=await(await fetch(url+'/api/data')).json();if(!data.scanPending&&!data.scanError)break}
    assert.equal(data.scanError,false); assert.equal(data.resourceStats.workerMemoryMB,null,'超过配置阈值后应在已提交扫描后回收工作进程');
    fs.writeFileSync(configPath,goodConfig);
    await fetch(url+'/api/data?refresh=1');
    for(let i=0;i<40;i++){await wait(500);const poll=await fetch(url+'/api/data');data=await poll.json();if(poll.ok&&!data.scanPending&&!data.scanError&&Number(data.resourceStats?.workerMemoryMB)>0)break}
    assert.equal(data.scanError,false,JSON.stringify(data)); assert.ok(data.resourceStats&&Number(data.resourceStats.workerMemoryMB)>0,'回收后应可从已提交状态重启扫描器');
    const availableBackups=(await(await fetch(url+'/api/backups')).json()).backups.filter(b=>b.valid);
    assert.ok(availableBackups.length>0,'必须至少有一份通过校验的可恢复备份');
    const selectedBackup=availableBackups[0];
    const restoreResponse=await fetch(url+'/api/backups/restore',{method:'POST',headers:{'Content-Type':'application/json','Origin':url},body:JSON.stringify({backupId:selectedBackup.id,confirm:true})});
    const restoreResult=await restoreResponse.json();assert.equal(restoreResponse.status,200,JSON.stringify(restoreResult));assert.equal(restoreResult.ok,true);assert.ok(restoreResult.safetyBackup);
    let restoreFinished=false;
    for(let i=0;i<60;i++){await wait(500);data=await(await fetch(url+'/api/data')).json();if(!data.scanPending&&!data.scanError){restoreFinished=true;break}}
    assert.equal(restoreFinished,true,'事务恢复后应能重新扫描并就绪');
  } finally {
    child.kill();
    await new Promise(resolve => { if (child.exitCode !== null) resolve(); else { child.once('exit', resolve); setTimeout(resolve, 3000); } });
    const escapedApp=app.replaceAll("'","''"),workerQuery=`$probePid=$PID;$app='${escapedApp}';@(Get-CimInstance Win32_Process|Where-Object{$_.ProcessId-ne$probePid-and$_.Name-eq'powershell.exe'-and$_.CommandLine-and$_.CommandLine.IndexOf($app,[StringComparison]::OrdinalIgnoreCase)-ge0-and$_.CommandLine-match'(?i)-PersistentWorker\\b'}).Count`;
    const workerCount=()=>{const result=spawnSync('powershell.exe',['-NoProfile','-Command',workerQuery],{encoding:'utf8',timeout:10000});assert.equal(result.status,0,result.stderr);return Number(result.stdout.trim())||0};
    for(let i=0;i<30&&workerCount()>0;i++)await wait(500);
    assert.equal(workerCount(),0,'服务退出后仍有常驻扫描 worker');
    fs.rmSync(temp, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
  }
});


test('中断交接恢复、缺失备份保护和重复恢复', { timeout: 30000 }, () => {
  const temp = fs.mkdtempSync(path.join(root, '.regression-recovery-'));
  try {
    const id = 'a'.repeat(32), dir = path.join(temp, 'scan-transactions', id);
    fs.mkdirSync(dir, {recursive:true});
    const names = ['monitor-state.json', 'history.json', 'snapshot.json'];
    for (const name of names) { fs.writeFileSync(path.join(dir, name), `old-${name}`); fs.writeFileSync(path.join(temp, name), `new-${name}`); }
    fs.writeFileSync(path.join(temp, 'scan-commit.json'), JSON.stringify({id}));
    const script = path.join(temp, 'recover.ps1');
    fs.writeFileSync(script, `\ufeff$ErrorActionPreference = 'Stop'\n$OutDir = $PSScriptRoot\nfunction Write-ScanLog([string]$msg) {}\n. '${path.join(root, 'commit-recovery.ps1').replaceAll("'", "''")}'\nRestore-PendingCommit\nRestore-PendingCommit\n`, 'utf8');
    const run = () => spawnSync('powershell.exe', ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', script], {encoding:'utf8', timeout:15000});
    fs.unlinkSync(path.join(dir, 'snapshot.json'));
    assert.notEqual(run().status, 0);
    assert.equal(fs.readFileSync(path.join(temp, names[0]), 'utf8'), `new-${names[0]}`);
    assert.ok(fs.existsSync(path.join(temp, 'scan-commit.json')));
    fs.writeFileSync(path.join(dir, 'snapshot.json'), 'old-snapshot.json');
    const r = run(); assert.equal(r.status, 0, `${r.stdout}\n${r.stderr}`);
    for (const name of names) assert.equal(fs.readFileSync(path.join(temp, name), 'utf8'), `old-${name}`);
    assert.equal(fs.existsSync(path.join(temp, 'scan-commit.json')), false);
  } finally { fs.rmSync(temp, {recursive:true, force:true}); }
});


test('实际终止交接进程、损坏校验与恢复', {timeout: 90000}, async () => {
  const temp = fs.mkdtempSync(path.join(root, '.regression-kill-'));
  const {spawn} = require('node:child_process');
  const wait = ms => new Promise(r => setTimeout(r, ms));
  const names = ['monitor-state.json','history.json','snapshot.json'];
  const moduleText = fs.readFileSync(path.join(root, 'commit-recovery.ps1'), 'utf8');
  const markers = [
    'Move-Item -LiteralPath $markerTmp -Destination $script:commitMarker -Force -ErrorAction Stop',
    'Move-Item -LiteralPath $stagedHistory -Destination $HistoryFile -Force -ErrorAction Stop',
    'Move-Item -LiteralPath $nextSnapshot -Destination $SnapshotFile -Force -ErrorAction Stop'
  ];
  try {
    for (let phase=0; phase<markers.length; phase++) {
      const dir = path.join(temp, String(phase)); fs.mkdirSync(dir);
      for (const n of names) fs.writeFileSync(path.join(dir,n), `old-${n}`);
      fs.writeFileSync(path.join(dir,'next-state'), 'new-state'); fs.writeFileSync(path.join(dir,'next-history'), 'new-history');
      const hook = "\n        [IO.File]::WriteAllText((Join-Path $OutDir 'paused'), 'yes'); Start-Sleep -Seconds 120";
      assert.ok(moduleText.includes(markers[phase]));
      fs.writeFileSync(path.join(dir,'commit-recovery.ps1'), moduleText.replace(markers[phase], markers[phase]+hook), 'utf8');
      const runner = path.join(dir, 'run.ps1');
      fs.writeFileSync(runner, "\ufeff$ErrorActionPreference='Stop'\n$OutDir=$PSScriptRoot\n$stateFile=Join-Path $OutDir 'monitor-state.json'\n$HistoryFile=Join-Path $OutDir 'history.json'\n$SnapshotFile=Join-Path $OutDir 'snapshot.json'\nfunction Write-ScanLog([string]$msg) {}\n. (Join-Path $OutDir 'commit-recovery.ps1')\nCommit-ScanFiles (Join-Path $OutDir 'next-state') (Join-Path $OutDir 'next-history') @{ok=$true}\n", 'utf8');
      const proc=spawn('powershell.exe',['-NoProfile','-ExecutionPolicy','Bypass','-File',runner],{stdio:'ignore'});
      try {
        for (let i=0;i<100 && !fs.existsSync(path.join(dir,'paused'));i++) await wait(100);
        assert.ok(fs.existsSync(path.join(dir,'paused')),`阶段 ${phase} 未到达`);
      } finally { proc.kill(); await new Promise(resolve => { if(proc.exitCode!==null) resolve(); else {proc.once('exit',resolve);setTimeout(resolve,3000);} }); }
      const marker=JSON.parse(fs.readFileSync(path.join(dir,'scan-commit.json'),'utf8'));
      assert.equal(marker.version,2);
      const recovery = path.join(dir,'recover.ps1');
      fs.writeFileSync(recovery,"\ufeff$ErrorActionPreference='Stop'\n$OutDir=$PSScriptRoot\nfunction Write-ScanLog([string]$msg) {}\n. (Join-Path $OutDir 'commit-recovery.ps1')\nRestore-PendingCommit\n",'utf8');
      const run=()=>spawnSync('powershell.exe',['-NoProfile','-ExecutionPolicy','Bypass','-File',recovery],{encoding:'utf8',timeout:15000});
      const backup=path.join(dir,'scan-transactions',marker.id,'history.json'), good=fs.readFileSync(backup);
      fs.writeFileSync(backup,'corrupt');
      const before=names.map(n=>fs.readFileSync(path.join(dir,n)));
      assert.notEqual(run().status,0,'备份损坏应拒绝恢复');
      names.forEach((n,i)=>assert.deepEqual(fs.readFileSync(path.join(dir,n)),before[i]));
      fs.writeFileSync(backup,good); const result=run(); assert.equal(result.status,0,result.stderr);
      names.forEach(n=>assert.equal(fs.readFileSync(path.join(dir,n),'utf8'),`old-${n}`));
      assert.equal(fs.existsSync(path.join(dir,'scan-commit.json')),false);
    }
  } finally { fs.rmSync(temp,{recursive:true,force:true,maxRetries:5,retryDelay:200}); }
});


test('持续访问的自动扫描与空闲后唤醒', {timeout: 250000}, async () => {
  const temp=fs.mkdtempSync(path.join(root,'.regression-idle-')), app=path.join(temp,'app'), home=path.join(temp,'home'), appdata=path.join(temp,'appdata');
  for(const d of [app,home,appdata]) fs.mkdirSync(d);
  for(const n of ['MonitorServer.ps1', 'monitor-worker-protocol.ps1', 'monitor-runtime.ps1', 'monitor-common.ps1','monitor-sources.ps1','pricing-history.ps1','backup-management.ps1','heatmap-rollups.ps1','commit-recovery.ps1','monitor-config.json','monitor-ui.html','heatmap-config.json','router-usage.js','token-ledger.js']) if(fs.existsSync(path.join(root,n)))fs.copyFileSync(path.join(root,n),path.join(app,n));
  const child=require('node:child_process').spawn('powershell.exe',['-NoProfile','-ExecutionPolicy','Bypass','-File',path.join(app,'MonitorServer.ps1'),'-Port','18690','-NoBrowser','-OfflineScan'],{env:{...process.env,USERPROFILE:home,HOME:home,APPDATA:appdata},stdio:'ignore'});
  const wait=ms=>new Promise(r=>setTimeout(r,ms)), url='http://127.0.0.1:18690/api/data';
  try {
    let first;
    for(let i=0;i<50;i++){await wait(500);try{const r=await fetch(url,{signal:AbortSignal.timeout(3000)}),d=await r.json();if(r.ok&&!d.scanPending&&d.scanFinishedAt){first=d;break}}catch{}}
    assert.ok(first,`首次扫描未完成：${fs.existsSync(path.join(app,'monitor.log'))?fs.readFileSync(path.join(app,'monitor.log'),'utf8').slice(-6000):'未生成 monitor.log'}`); let second;
    for(let i=0;i<60;i++){await wait(1000);const d=await(await fetch(url,{signal:AbortSignal.timeout(3000)})).json();if(!d.scanPending&&d.scanFinishedAt!==first.scanFinishedAt){second=d;break}}
    assert.ok(second,'持续访问时没有自动完成下一次扫描'); assert.equal(second.scanError,false);
    const interval=(new Date(second.scanFinishedAt)-new Date(first.scanFinishedAt))/1000;
    assert.ok(interval>=20&&interval<65,`自动扫描完成间隔异常 ${interval} 秒`);
    await wait(115000);
    const log=path.join(app,'monitor.log'); const starts=()=>fs.readFileSync(log,'utf8').split('\n').filter(l=>l.includes('scan start')).length;
    const count=starts(); await wait(12000); assert.equal(starts(),count,'空闲超过阈值仍持续扫描');
    let wake=await(await fetch(url)).json(); assert.equal(wake.scanPending,true,'重新访问没有启动扫描');
    for(let i=0;i<50&&wake.scanPending;i++){await wait(500);wake=await(await fetch(url)).json()}
    assert.equal(wake.scanPending,false); assert.equal(wake.scanError,false); assert.notEqual(wake.scanFinishedAt,second.scanFinishedAt);
  } finally { child.kill(); await new Promise(r=>{if(child.exitCode!==null)r();else{child.once('exit',r);setTimeout(r,3000)}});fs.rmSync(temp,{recursive:true,force:true,maxRetries:5,retryDelay:200}); }
});


test('多文件多来源统计缓存与全量重扫一致', {timeout:180000}, () => {
  const temp=fs.mkdtempSync(path.join(root,'.regression-mixed-'));
  const home=path.join(temp,'home'),app=path.join(temp,'app'),appdata=path.join(temp,'appdata');
  for(const d of [home,app,appdata])fs.mkdirSync(d);
  const env={...process.env,USERPROFILE:home,HOME:home,APPDATA:appdata};
  const testConfigPath=path.join(app,'monitor-config.json');
  const ps=(file,args=[])=>{const r=spawnSync('powershell.exe',['-NoProfile','-ExecutionPolicy','Bypass','-File',file,...args],{env,encoding:'utf8',timeout:60000});assert.equal(r.status,0,`${r.stdout}\n${r.stderr}`)};
  const names=['MonitorServer.ps1', 'monitor-worker-protocol.ps1', 'monitor-runtime.ps1', 'monitor-common.ps1','monitor-sources.ps1','pricing-history.ps1','backup-management.ps1','heatmap-rollups.ps1','monitor-config.json','heatmap-config.json','heatmap-notes.json','router-usage.js','token-ledger.js'];
  const copyApp=dest=>{fs.mkdirSync(dest,{recursive:true});for(const n of names)fs.copyFileSync(path.join(root,n),path.join(dest,n));const p=path.join(dest,'monitor-config.json'),c=JSON.parse(fs.readFileSync(p,'utf8'));c.runtime.pricingHistoryMode='current';fs.writeFileSync(p,JSON.stringify(c))};
  const stamp=Date.parse('2026-11-06T04:00:00Z');
  const kimiLine=(i,n=100)=>JSON.stringify({type:'usage.record',time:stamp+i*60000,model:i%3?'devasil/gpt-6.1-terra':'kimi-for-coding/k3.1-pro',usage:{inputOther:n,output:10,inputCacheRead:20,inputCacheCreation:0}})+'\n';
  const kimiDir=path.join(home,'.kimi-code','sessions');fs.mkdirSync(kimiDir,{recursive:true});
  const kimiFiles=[];
  for(let f=0;f<24;f++){const d=path.join(kimiDir,`fixture-${f}`,'session');fs.mkdirSync(d,{recursive:true});const p=path.join(d,'wire.jsonl');fs.writeFileSync(p,Array.from({length:35},(_,i)=>kimiLine(f*35+i)).join(''));kimiFiles.push(p)}
  const emptyDir=path.join(kimiDir,'empty','session');fs.mkdirSync(emptyDir,{recursive:true});const emptyPath=path.join(emptyDir,'wire.jsonl');fs.writeFileSync(emptyPath,'');
  const claudeDir=path.join(home,'.claude','projects','claude-project');fs.mkdirSync(claudeDir,{recursive:true});const claudePath=path.join(claudeDir,'claude-session.jsonl');
  const claudeLine=JSON.stringify({timestamp:'2026-11-06T04:30:00Z',message:{model:'claude-test',usage:{input_tokens:222,output_tokens:33,cache_read_input_tokens:44,cache_creation_input_tokens:5}}})+'\n';fs.writeFileSync(claudePath,claudeLine+claudeLine+'{"message":{"usage":}\n');
  const codexDir=path.join(home,'.codex','sessions');fs.mkdirSync(codexDir,{recursive:true});const codexPath=path.join(codexDir,'codex-session.jsonl');fs.writeFileSync(codexPath,JSON.stringify({type:'token_count',payload:{info:{total_token_usage:{input_tokens:333,output_tokens:55,cached_input_tokens:66}}}})+'\n');
  try {
    copyApp(app);const initialConfig=JSON.parse(fs.readFileSync(testConfigPath,'utf8'));initialConfig.runtime.pricingHistoryMode='current';fs.writeFileSync(testConfigPath,JSON.stringify(initialConfig));const out=path.join(app,'scan.json');
    const scan=()=>{ps(path.join(app,'MonitorServer.ps1'),['-Port','18701','-ScanOutput',out,'-OfflineScan']);return JSON.parse(fs.readFileSync(out,'utf8')).data};
    const rollupProfile=()=>{const lines=fs.readFileSync(path.join(app,'monitor.log'),'utf8').trim().split(/\r?\n/),line=lines.reverse().find(x=>x.includes('scan aggregate elapsed=')),m=line&&line.match(/newFiles=(\d+).*fullMerge=([0-9.]+)ms incrementalMerge=([0-9.]+)ms incrementalMergeFiles=(\d+)/i);assert.ok(m,'缺少多来源汇总合并日志');return {newFiles:Number(m[1]),fullMerge:Number(m[2]),incrementalMerge:Number(m[3]),incrementalMergeFiles:Number(m[4])}};
    const compareFull=(incremental,comparePrice=true)=>{const fullApp=path.join(temp,'full-'+Date.now());copyApp(fullApp);fs.copyFileSync(path.join(app,'monitor-config.json'),path.join(fullApp,'monitor-config.json'));const fullOut=path.join(fullApp,'scan.json');ps(path.join(fullApp,'MonitorServer.ps1'),['-Port','18702','-ScanOutput',fullOut,'-OfflineScan']);const full=JSON.parse(fs.readFileSync(fullOut,'utf8')).data;const keys=comparePrice?['totals','todayTotals','estimatedCostCny','cacheSavingsCny','costByGroup','byTool','byModel','byProject','byDayAll','bySession','days','heatmap','quota']:['totals','todayTotals','byTool','byModel','byProject','byDayAll','bySession','days'];for(const k of keys)assert.deepEqual(incremental[k],full[k],`多文件全量对照: ${k}`)};
    let data=scan();assert.equal(data.totals.requests,24*35+2+1);compareFull(data);
    const initialMixedEstimate=data.estimatedCostCny;
    assert.equal(data.pricing.mode,'current');assert.ok(data.pricing.history.versionCount>=1);
    const priceBefore=JSON.parse(fs.readFileSync(path.join(app,'monitor-state.json'),'utf8')).priceHistory.versions.length;
    const preserveCfg=JSON.parse(fs.readFileSync(path.join(app,'monitor-config.json'),'utf8'));preserveCfg.runtime.pricingHistoryMode='preserve-first';preserveCfg.groups.find(g=>g.id==='gpt').pricing.models.find(m=>m.match==='gpt-6.1-terra').input*=2;fs.writeFileSync(path.join(app,'monitor-config.json'),JSON.stringify(preserveCfg));
    const preserved=scan();assert.equal(preserved.pricing.mode,'preserve-first');assert.ok(preserved.pricing.history.versionCount>priceBefore);compareFull(preserved,false);
    assert.equal(preserved.estimatedCostCny,data.estimatedCostCny,'preserve-first 模式应保留已经存在的首次估价');
    const currentCfg=JSON.parse(fs.readFileSync(path.join(app,'monitor-config.json'),'utf8'));currentCfg.runtime.pricingHistoryMode='current';fs.writeFileSync(path.join(app,'monitor-config.json'),JSON.stringify(currentCfg));data=scan();assert.ok(data.estimatedCostCny>preserved.estimatedCostCny,'切回 current 后应按当前价格重算');assert.equal(data.estimatedCostCurrentCny,data.estimatedCostCny);assert.equal(data.estimatedCostFirstCny,initialMixedEstimate);compareFull(data);
    const sourceDiagnostics=Object.fromEntries(data.diagnostics.sources.map(s=>[s.id,s]));
    assert.equal(sourceDiagnostics['kimi-code'].files,25);assert.equal(sourceDiagnostics['kimi-code'].records,24*35);assert.equal(sourceDiagnostics['kimi-code'].invalidRecordsKnown,true);
    assert.equal(sourceDiagnostics['claude-code'].records,2);assert.equal(sourceDiagnostics['claude-code'].invalidRecords,1,'格式异常记录应显示在来源诊断中');assert.equal(sourceDiagnostics['claude-code'].invalidRecordsKnown,true);
    assert.equal(sourceDiagnostics.codex.status,'ok');assert.equal(sourceDiagnostics.codex.records,1);assert.equal(sourceDiagnostics.codex.invalidRecordsKnown,true);
    assert.deepEqual(Object.keys(data.byTool).sort(),['Claude Code','Codex','Kimi Code']);
    assert.ok(data.costByGroup.find(g=>g.id==='unknown').unpricedModels.includes('(unknown)'),'Codex 日志缺少模型标记时应进入未分类组，不得沿用写死的模型名');
    assert.ok(data.costByGroup.find(g=>g.id==='unknown').unpricedModels.includes('claude-test'),'未知 Claude 模型应进入安全回退组');
    const preserveFirstConfig=JSON.parse(fs.readFileSync(path.join(app,'monitor-config.json'),'utf8'));preserveFirstConfig.runtime.pricingHistoryMode='preserve-first';fs.writeFileSync(path.join(app,'monitor-config.json'),JSON.stringify(preserveFirstConfig));
    const preserveFirstStatePath=path.join(app,'monitor-state.json'),preserveFirstState=JSON.parse(fs.readFileSync(preserveFirstStatePath,'utf8'));preserveFirstState.overallRollupFingerprint='legacy-rollup';for(const file of Object.values(preserveFirstState.files)){file.heatmapRollup=null;file.heatmapRollupFingerprint='';file.heatmapRollupCount=0}fs.writeFileSync(preserveFirstStatePath,JSON.stringify(preserveFirstState));
    const preservedUnpriced=scan();assert.equal(preservedUnpriced.pricing.mode,'preserve-first');assert.equal(preservedUnpriced.totals.requests,24*35+2+1);assert.ok(preservedUnpriced.costByGroup.find(g=>g.id==='unknown').unpricedModels.includes('(unknown)'));assert.ok(preservedUnpriced.costByGroup.find(g=>g.id==='unknown').unpricedModels.includes('claude-test'));compareFull(preservedUnpriced,false);
    const restoreCurrentConfig=JSON.parse(fs.readFileSync(path.join(app,'monitor-config.json'),'utf8'));restoreCurrentConfig.runtime.pricingHistoryMode='current';fs.writeFileSync(path.join(app,'monitor-config.json'),JSON.stringify(restoreCurrentConfig));data=scan();compareFull(data);
    const validSourceConfig=fs.readFileSync(path.join(app,'monitor-config.json'),'utf8'),unsafeSourceConfig=JSON.parse(validSourceConfig);unsafeSourceConfig.sources[0].parser="Invoke-Expression; Set-Content -LiteralPath 'parser-command-ran' 'bad'";fs.writeFileSync(path.join(app,'monitor-config.json'),JSON.stringify(unsafeSourceConfig));
    const rejectedParser=spawnSync('powershell.exe',['-NoProfile','-ExecutionPolicy','Bypass','-File',path.join(app,'MonitorServer.ps1'),'-Port','18701','-ScanOutput',out,'-OfflineScan'],{env,encoding:'utf8',timeout:60000});assert.notEqual(rejectedParser.status,0,'未登记解析器必须被白名单拒绝');assert.equal(fs.existsSync(path.join(app,'parser-command-ran')),false,'来源配置不能执行任意 PowerShell');fs.writeFileSync(path.join(app,'monitor-config.json'),validSourceConfig);data=scan();assert.equal(data.diagnostics.sources.find(s=>s.id==='codex').status,'ok');
    const serverPath=path.join(app,'MonitorServer.ps1'),originalServer=fs.readFileSync(serverPath,'utf8');
    const parserMarker='                    $parser = [string]$adapter.parser';assert.ok(originalServer.includes(parserMarker));
    fs.writeFileSync(serverPath,originalServer.replace(parserMarker,parserMarker+"\n                    if ($adapter.id -eq 'kimi-code' -and (Test-Path -LiteralPath (Join-Path $PSScriptRoot 'fail-source'))) { throw 'injected parser failure' }"),'utf8');
    fs.writeFileSync(path.join(app,'fail-source'),'');data=scan();
    const kimiPartial=data.diagnostics.sources.find(s=>s.id==='kimi-code');
    assert.equal(kimiPartial.status,'partial');assert.equal(kimiPartial.failedFiles,25);assert.equal(kimiPartial.cachedFiles,25);
    assert.equal(data.totals.requests,24*35+2+1,'某来源解析失败时应沿用旧记录，不得让总量归零');
    fs.unlinkSync(path.join(app,'fail-source'));fs.writeFileSync(serverPath,originalServer,'utf8');
    data=scan();compareFull(data);
    const statePath=path.join(app,'monitor-state.json'),serializedState=fs.readFileSync(statePath,'utf8');const legacyState=serializedState.replace(/,"invalidRecordsKnown":(?:true|false)/g,'').replace(/,"invalidRecords":-?\d+/g,'');assert.notEqual(legacyState,serializedState,'迁移夹具必须命中新格式计数字段');fs.writeFileSync(statePath,legacyState);data=scan();const migratedKimi=data.diagnostics.sources.find(s=>s.id==='kimi-code');assert.equal(migratedKimi.invalidRecords,null,JSON.stringify(migratedKimi));assert.equal(migratedKimi.invalidRecordsKnown,false,JSON.stringify(migratedKimi));compareFull(data);
    fs.appendFileSync(kimiFiles[4],kimiLine(9999,777)+'\n');data=scan();compareFull(data);
    const beforeNewFile=data.totals,newKimiDir=path.join(kimiDir,'new-fixture','session'),newKimiFile=path.join(kimiDir,'new-fixture','session','wire.jsonl');fs.mkdirSync(newKimiDir,{recursive:true});fs.writeFileSync(newKimiFile,kimiLine(19999,321)+'\n');data=scan();assert.equal(data.totals.requests,beforeNewFile.requests+1);assert.equal(data.totals.input,beforeNewFile.input+321);let profile=rollupProfile();assert.equal(profile.newFiles,1);assert.equal(profile.fullMerge,0);assert.ok(profile.incrementalMerge>=0);assert.equal(profile.incrementalMergeFiles,1);compareFull(data);
    const changed=Array.from({length:18},(_,i)=>kimiLine(20000+i,250)).join('');fs.writeFileSync(kimiFiles[9],changed);data=scan();profile=rollupProfile();assert.ok(profile.fullMerge>0,'改写既存文件必须安全全量合并');compareFull(data);
    fs.unlinkSync(claudePath);data=scan();profile=rollupProfile();assert.ok(profile.fullMerge>0,'删除既存文件必须安全全量合并');compareFull(data);
    fs.unlinkSync(kimiFiles[2]);data=scan();profile=rollupProfile();assert.ok(profile.fullMerge>0,'删除任一来源文件都必须安全全量合并');compareFull(data);
    fs.rmSync(codexDir,{recursive:true,force:true});data=scan();compareFull(data);
    const codexMissing=data.diagnostics.sources.find(s=>s.id==='codex');assert.equal(codexMissing.status,'missing');assert.equal(codexMissing.rootPresent,false);
    fs.appendFileSync(kimiFiles[3],kimiLine(5000));data=scan();compareFull(data);
  } finally {if(!process.env.TM_KEEP_MIXED)fs.rmSync(temp,{recursive:true,force:true,maxRetries:5,retryDelay:200});else console.error(`KEPT_MIXED_FIXTURE=${temp}`)}
});


test('本地 Kimi 月额度估算保留直连与 9router 用量', { timeout: 30000 }, () => {
  const temp = fs.mkdtempSync(path.join(root, '.regression-local-kimi-quota-'));
  try {
    const script = path.join(temp, 'local-kimi-quota.ps1');
    const config = path.join(root, 'monitor-config.json').replaceAll("'", "''");
    const common = path.join(root, 'monitor-common.ps1').replaceAll("'", "''");
    const rollups = path.join(root, 'heatmap-rollups.ps1').replaceAll("'", "''");
    const body = [
      "$ErrorActionPreference='Stop'",
      ". '" + common + "'",
      ". '" + rollups + "'",
      ". '" + config + "'",
      "$cfg=Load-MonitorConfig '" + config + "'",
      "$script:scanCostCache=@{};$script:scanCostCacheHits=0;$script:scanCostCacheMisses=0;$script:scanSavingCacheHits=0;$script:scanSavingCacheMisses=0;$script:costCachePricingFingerprint='fixture'",
      "$rows=@(",
      " [pscustomobject]@{tool='Kimi Code';model='kimi-for-coding/k3';day='2026-11-06';hour='10';session='direct';project='p';input=100L;output=10L;cacheRead=20L;cacheWrite=0L},",
      " [pscustomobject]@{tool='Kimi Code';model='9router/k3';day='2026-11-06';hour='11';session='routed';project='p';input=200L;output=20L;cacheRead=30L;cacheWrite=0L},",
      " [pscustomobject]@{tool='Kimi Code';model='myapi/cn:deepseek-v4.1-flash';day='2026-11-06';hour='12';session='deepseek';project='p';input=700L;output=70L;cacheRead=0L;cacheWrite=0L},",
      " [pscustomobject]@{tool='Kimi Code';model='devasil/gpt-6.1-terra';day='2026-11-06';hour='13';session='gpt';project='p';input=800L;output=80L;cacheRead=0L;cacheWrite=0L}",
      ")",
      "$r=New-HeatmapFileRollup -records $rows -cfg $cfg",
      "$entry=$r.monthGroups['2026-11']['kimi']",
      "if(-not $entry){throw 'Kimi local month rollup missing'}",
      "if($entry.input -ne 300 -or $entry.output -ne 30 -or $entry.cacheRead -ne 50 -or $entry.requests -ne 2){throw 'Kimi monthly rollup incorrect'}",
      "$persisted=ConvertTo-RollupData (($r|ConvertTo-Json -Depth 12 -Compress)|ConvertFrom-Json)",
      "$entry2=$persisted.monthGroups['2026-11']['kimi']",
      "if($entry2.input -ne 300 -or $entry2.output -ne 30 -or $entry2.cacheRead -ne 50 -or $entry2.requests -ne 2){throw 'persisted Kimi monthly rollup changed'}",
      "Write-Output 'local Kimi month estimate includes direct and 9router usage'"
    ].join('\n');
    fs.writeFileSync(script, '\uFEFF' + body, 'utf8');
    const result = spawnSync('powershell.exe', ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', script], { encoding: 'utf8', timeout: 20000 });
    assert.equal(result.status, 0, result.stdout + '\n' + result.stderr);
    assert.match(result.stdout, /includes direct and 9router usage/);
  } finally { fs.rmSync(temp, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 }); }
});


test('备份路由唯一且恢复中断后完整回滚', {timeout:30000}, () => {
  const server = fs.readFileSync(path.join(root,'MonitorServer.ps1'),'utf8');
  for (const route of ['/api/backups','/api/backups/preview','/api/backups/restore']) {
    const escaped = route.replace(/[.*+?^${}()|[\\]\\]/g,'\\$&');
    assert.equal((server.match(new RegExp(`\\$path -eq '${escaped}'`,'g')) || []).length,1,`${route} 应只有一份处理逻辑`);
  }
  const temp=fs.mkdtempSync(path.join(root,'.regression-restore-rollback-'));
  try {
    const names=['monitor-state.json','history.json','snapshot.json','monitor-config.json','heatmap-config.json','heatmap-notes.json'];
    const backupDir=path.join(temp,'backups','backup-20261106-123456-abcdef12');fs.mkdirSync(backupDir,{recursive:true});
    const original={};const entries={};const crypto=require('node:crypto');
    for(const name of names){
      original[name]=Buffer.from(`current:${name}`);fs.writeFileSync(path.join(temp,name),original[name]);
      if(name==='heatmap-notes.json'){entries[name]='absent';continue}
      const restored=Buffer.from(`restored:${name}`);fs.writeFileSync(path.join(backupDir,name),restored);
      entries[name]=crypto.createHash('sha256').update(restored).digest('hex').toUpperCase();
    }
    const injection="                    if (Test-Path -LiteralPath $target) { Remove-Item -LiteralPath $target -Force -ErrorAction Stop }\n                } else {";
    const recovery=fs.readFileSync(path.join(root,'commit-recovery.ps1'),'utf8');
    assert.ok(recovery.includes(injection),'无法定位可控的恢复故障注入点');
    fs.writeFileSync(path.join(temp,'commit-recovery.ps1'),recovery.replace(injection,"                    if (Test-Path -LiteralPath $target) { Remove-Item -LiteralPath $target -Force -ErrorAction Stop }\n                    if ($name -eq 'heatmap-notes.json') { throw 'injected restore failure' }\n                } else {"),'utf8');
    fs.writeFileSync(path.join(backupDir,'manifest.json'),JSON.stringify({schema:1,files:entries}));
    const quote=value=>String(value).replaceAll("'","''");
    const script="\ufeff$ErrorActionPreference='Stop'\n$OutDir=$PSScriptRoot\n$stateFile=Join-Path $OutDir 'monitor-state.json'\n$HistoryFile=Join-Path $OutDir 'history.json'\n$SnapshotFile=Join-Path $OutDir 'snapshot.json'\nfunction Write-ScanLog([string]$msg) {}\n. (Join-Path $OutDir 'commit-recovery.ps1')\n$manifest=Get-Content -LiteralPath '"+quote(path.join(backupDir,'manifest.json'))+"' -Raw|ConvertFrom-Json\ntry { Commit-BackupRestore '"+quote(backupDir)+"' $manifest; throw 'restore unexpectedly succeeded' } catch { if ($_.Exception.Message -ne 'injected restore failure') { throw } }\nif (Test-Path -LiteralPath (Join-Path $OutDir 'scan-commit.json')) { throw 'rollback left a commit marker' }\n";
    const runner=path.join(temp,'run.ps1');fs.writeFileSync(runner,script,'utf8');
    const result=spawnSync('powershell.exe',['-NoProfile','-ExecutionPolicy','Bypass','-File',runner],{encoding:'utf8',timeout:20000});
    assert.equal(result.status,0,`${result.stdout}\n${result.stderr}`);
    for(const name of names)assert.deepEqual(fs.readFileSync(path.join(temp,name)),original[name],`${name} 发生部分恢复后未回滚`);
    assert.deepEqual(fs.readdirSync(path.join(temp,'scan-transactions')),[],'成功回滚后应清理事务目录');
  } finally {fs.rmSync(temp,{recursive:true,force:true,maxRetries:5,retryDelay:200});}
});


test('部署快照保留只清理校验完整的旧快照', { timeout: 60000 }, () => {
  const temp = fs.mkdtempSync(path.join(root, '.regression-deploy-backups-'));
  const app = path.join(temp, 'app');
  const crypto = require('node:crypto');
  fs.mkdirSync(app);
  const script = path.join(root, 'Prune-DeploymentBackups.ps1');
  const ps = args => {
    const result = spawnSync('powershell.exe', ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', script, '-Root', app, ...args], { encoding: 'utf8', timeout: 30000 });
    assert.equal(result.status, 0, `${result.stdout}\n${result.stderr}\n${result.error || ''}`);
  };
  const required = ['MonitorServer.ps1', 'monitor-worker-protocol.ps1', 'monitor-runtime.ps1', 'monitor-common.ps1', 'monitor-config.json', 'monitor-state.json', 'history.json', 'snapshot.json'];
  const makeSnapshot = (name, timestamp, { corrupt = false, incomplete = false, traversal = false } = {}) => {
    const dir = path.join(app, name);
    fs.mkdirSync(dir);
    const manifest = [];
    for (const file of required) {
      if (incomplete && file === 'snapshot.json') continue;
      const content = Buffer.from(`${name}:${file}`);
      fs.writeFileSync(path.join(dir, file), content);
      manifest.push({ path: file, bytes: content.length, sha256: crypto.createHash('sha256').update(content).digest('hex') });
    }
    if (traversal) {
      const outside = Buffer.from('must remain untouched');
      manifest.push({ path: '..\\outside.txt', bytes: outside.length, sha256: crypto.createHash('sha256').update(outside).digest('hex') });
    }
    fs.writeFileSync(path.join(dir, 'manifest.json'), JSON.stringify(manifest));
    if (corrupt) fs.appendFileSync(path.join(dir, 'monitor-state.json'), 'tampered');
    fs.utimesSync(dir, timestamp, timestamp);
    return dir;
  };
  try {
    fs.writeFileSync(path.join(app, 'monitor-config.json'), JSON.stringify({ runtime: { deploymentBackupRetention: 2 } }));
    fs.writeFileSync(path.join(app, 'monitor-state.json'), 'current state');
    const appBackup = path.join(app, 'backups', 'backup-sentinel');
    fs.mkdirSync(appBackup, { recursive: true });
    fs.writeFileSync(path.join(appBackup, 'marker'), 'keep');
    fs.writeFileSync(path.join(app, 'outside.txt'), 'must remain untouched');

    const base = Date.now() / 1000 - 100000;
    const old1 = makeSnapshot('.deploy-backup-20261101-000000-00000001', base + 1);
    const old2 = makeSnapshot('.deploy-backup-20261102-000000-00000002', base + 2);
    const keep1 = makeSnapshot('.deploy-backup-20261103-000000-00000003', base + 3);
    const keep2 = makeSnapshot('.deploy-backup-20261104-000000-00000004', base + 4);
    const corrupt = makeSnapshot('.deploy-backup-20261105-000000-00000005', base + 5, { corrupt: true });
    const incomplete = makeSnapshot('.deploy-backup-20261106-000000-00000006', base + 6, { incomplete: true });
    const traversal = makeSnapshot('.deploy-backup-20261107-000000-00000007', base + 7, { traversal: true });

    ps([]);
    assert.equal(fs.existsSync(old1), false);
    assert.equal(fs.existsSync(old2), false);
    assert.equal(fs.existsSync(keep1), true);
    assert.equal(fs.existsSync(keep2), true);
    assert.equal(fs.existsSync(corrupt), true, '校验失败的快照不得自动删除');
    assert.equal(fs.existsSync(incomplete), true, '不完整或未知格式的快照不得自动删除');
    assert.equal(fs.existsSync(traversal), true, '路径异常的快照不得自动删除');
    assert.equal(fs.readFileSync(path.join(app, 'outside.txt'), 'utf8'), 'must remain untouched');
    assert.equal(fs.readFileSync(path.join(app, 'monitor-state.json'), 'utf8'), 'current state');
    assert.equal(fs.readFileSync(path.join(appBackup, 'marker'), 'utf8'), 'keep');
    assert.match(fs.readFileSync(path.join(app, 'launcher-trace.log'), 'utf8'), /removed=2/);

    const whatIf1 = makeSnapshot('.deploy-backup-20261108-000000-00000008', base + 8);
    const whatIf2 = makeSnapshot('.deploy-backup-20261109-000000-00000009', base + 9);
    ps(['-WhatIf']);
    assert.equal(fs.existsSync(keep1), true);
    assert.equal(fs.existsSync(keep2), true);
    assert.equal(fs.existsSync(whatIf1), true);
    assert.equal(fs.existsSync(whatIf2), true);
    assert.match(fs.readFileSync(path.join(app, 'launcher-trace.log'), 'utf8'), /would-remove=/);

    const launcher = fs.readFileSync(path.join(root, 'Open-TokenMonitor.ps1'), 'utf8');
    assert.match(launcher, /Start-DeploymentBackupCleanup/);
  } finally { fs.rmSync(temp, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 }); }
});


test('official quota channel is removed while local model and router usage remain', () => {
  const server = fs.readFileSync(path.join(root, 'MonitorServer.ps1'), 'utf8');
  const ui = fs.readFileSync(path.join(root, 'monitor-ui.html'), 'utf8');
  const rollups = fs.readFileSync(path.join(root, 'heatmap-rollups.ps1'), 'utf8');
  const router = fs.readFileSync(path.join(root, 'router-usage.js'), 'utf8');
  const ledger = fs.readFileSync(path.join(root, 'token-ledger.js'), 'utf8');
  assert.doesNotMatch(server, /api\.kimi\.com|auth\.kimi\.com|Get-KimiOfficialUsage|officialUsage/);
  assert.doesNotMatch(ui, /officialUsage|官方实时额度|api\.kimi\.com/);
  assert.doesNotMatch(router, /kimiWindows|limit5h|weekly/);
  assert.doesNotMatch(rollups, /quotaEvents|quotaPrefix|Set-RollupQuotaWindowUsage/);
  assert.match(server, /New-HeatmapFileRollup/);
  assert.match(rollups, /monthGroups/);
  assert.match(ui, /本月模型额度与用量/);
  assert.match(ui, /id="routerFold"/);
});


test('只读备份完整性核查可识别有效与损坏备份且不修改文件', { timeout: 30000 }, () => {
  const temp = fs.mkdtempSync(path.join(root, '.regression-backup-integrity-'));
  const { spawnSync } = require('node:child_process');
  const app = path.join(temp, 'app');
  fs.mkdirSync(app, { recursive: true });
  for (const name of ['monitor-common.ps1','backup-management.ps1','monitor-config.json']) fs.copyFileSync(path.join(root,name),path.join(app,name));
  const backup = path.join(app, 'backups', 'backup-20261113-010000-abcdef01');
  fs.mkdirSync(backup, { recursive: true });
  const files = {
    'monitor-state.json': JSON.stringify({ files: { fixture: {} } }),
    'history.json': JSON.stringify({}),
    'snapshot.json': JSON.stringify({ totals: {}, heatmap: {} }),
    'monitor-config.json': fs.readFileSync(path.join(root, 'monitor-config.json'), 'utf8')
  };
  const manifestFiles = {};
  for (const [name, content] of Object.entries(files)) {
    fs.writeFileSync(path.join(backup, name), content);
    manifestFiles[name] = require('node:crypto').createHash('sha256').update(content).digest('hex').toUpperCase();
  }
  manifestFiles['heatmap-config.json'] = 'absent';
  manifestFiles['heatmap-notes.json'] = 'absent';
  fs.writeFileSync(path.join(backup, 'manifest.json'), JSON.stringify({ schema: 1, createdAt: new Date().toISOString(), configFingerprint: 'fixture', files: manifestFiles }));
  const run = () => spawnSync('powershell.exe', ['-NoProfile','-ExecutionPolicy','Bypass','-File',path.join(root,'Test-BackupIntegrity.ps1'),'-Root',app], { encoding:'utf8', timeout:20000 });
  try {
    const good = run();
    assert.equal(good.status,0,`${good.stdout}\n${good.stderr}`);
    const statePath = path.join(app,'backup-integrity-audit.json');
    let state = JSON.parse(fs.readFileSync(statePath,'utf8'));
    assert.equal(state.status,'passed'); assert.equal(state.checkedCount,1); assert.equal(state.validCount,1); assert.equal(state.invalidCount,0);
    const snapshotPath=path.join(backup,'snapshot.json');fs.writeFileSync(snapshotPath,'damaged snapshot');
    const damagedBefore=fs.readFileSync(snapshotPath);
    const bad=run();
    assert.equal(bad.status,1,`${bad.stdout}\n${bad.stderr}`);
    state=JSON.parse(fs.readFileSync(statePath,'utf8'));
    assert.equal(state.status,'failed');assert.equal(state.invalidCount,1);assert.equal(state.failedBackups[0].id,'backup-20261113-010000-abcdef01');
    assert.deepEqual(fs.readFileSync(snapshotPath),damagedBefore,'核查必须只读，不得修复或覆盖损坏备份');
  } finally { fs.rmSync(temp,{recursive:true,force:true,maxRetries:5,retryDelay:200}); }
});


test('configured source parsers have implementation and fixture coverage', () => {
  const config = JSON.parse(fs.readFileSync(path.join(root, 'monitor-config.json'), 'utf8'));
  const sourceModule = fs.readFileSync(path.join(root, 'monitor-sources.ps1'), 'utf8');
  const serverModule = fs.readFileSync(path.join(root, 'MonitorServer.ps1'), 'utf8');
  const mapMatch = sourceModule.match(/\$script:usageSourceParserMap\s*=\s*@\{([\s\S]*?)\n\}/);
  assert.ok(mapMatch, '来源解析器白名单不存在');
  const entries = [...mapMatch[1].matchAll(/'([^']+)'\s*=\s*'([^']+)'/g)];
  const parserMap = new Map(entries.map(([, key, implementation]) => [key, implementation]));
  assert.equal(parserMap.size, entries.length, '解析器白名单存在重复 key');
  const coveredParsers = new Set(['kimi-code', 'claude-jsonl', 'codex-jsonl']);
  const configuredParsers = [...new Set(config.sources.map(source => source.parser))].sort();
  assert.deepEqual(configuredParsers, [...coveredParsers].sort(), '新增来源解析器时必须补对应契约夹具');
  for (const source of config.sources) {
    const implementation = parserMap.get(source.parser);
    assert.ok(implementation, `${source.id} 使用了未注册解析器 ${source.parser}`);
    assert.match(`${sourceModule}\n${serverModule}`, new RegExp(`function\\s+${implementation}\\s*\\(`, 'i'), `${source.parser} 缺少解析实现`);
  }
});


test('freshness banner follows configured threshold and watcher diagnostics', () => {
  const server = fs.readFileSync(path.join(root, 'MonitorServer.ps1'), 'utf8');
  const ui = fs.readFileSync(path.join(root, 'monitor-ui.html'), 'utf8');
  assert.match(server, /staleDataWarningSeconds\s*=\s*\$cfg\.staleDataWarningSeconds/);
  assert.match(server, /Test-LocalApiOrigin/);
  assert.match(server, /Get-AuditReportPayload/);
  assert.match(ui, /age\s*>\s*staleLimit/);
  assert.match(ui, /freshness\.sourceWatchError/);
  assert.match(ui, /freshness\.sourceWatchEnabled\s*===\s*false/);
  assert.match(ui, /loadPerformanceSummary\(\)/);
  assert.match(ui, /\/api\/observations\?days=7/);
  assert.match(ui, /P95/);
  assert.match(ui, /costCoverageText/);
  assert.match(ui, /pricedModelTokens/);
  assert.match(ui, /unpricedUsedEntries/);
  assert.match(ui, /Notification\.requestPermission\(\)/);
  assert.match(ui, /Notification\.permission!=='granted'/);
  assert.match(ui, /localStorage\.setItem\(notificationEnabledKey/);
});


test('watchdog does not restart an intentional idle exit', { timeout: 30000 }, () => {
  const temp = fs.mkdtempSync(path.join(root, '.regression-watchdog-'));
  const log = path.join(temp, 'monitor.log');
  const script = path.join(root, 'Watch-TokenMonitor.ps1');
  const classify = line => {
    fs.writeFileSync(log, line + '\n');
    const result = spawnSync('powershell.exe', ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', script, '-Root', temp, '-ClassifyOnly', '-ExitLogPath', log, '-ServerStartedAt', '2026-11-07T12:00:00'], { encoding: 'utf8', timeout: 10000 });
    assert.equal(result.status, 0, `${result.stdout}\n${result.stderr}`);
    return result.stdout.trim();
  };
  try {
    assert.equal(classify('2026-11-07 12:30:00 server exit (idle 30 min)'), 'intentional-idle');
    assert.equal(classify('2026-11-07 12:30:00 server exit (listener dead)'), 'unexpected');
    assert.equal(classify('2026-11-07 11:30:00 server exit (idle 30 min)'), 'unexpected');
    const launcher = fs.readFileSync(path.join(root, 'Open-TokenMonitor.ps1'), 'utf8');
    assert.match(launcher, /Start-TokenMonitorSupervisor/);
  } finally { fs.rmSync(temp, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 }); }
});


test('fault supervisor restarts unexpected exits but recognizes idle shutdown', { timeout: 30000 }, () => {
  const temp = fs.mkdtempSync(path.join(root, '.regression-supervisor-'));
  const log = path.join(temp, 'monitor.log'), supervisor = path.join(root, 'Watch-TokenMonitor.ps1');
  const classify = line => {
    fs.writeFileSync(log, line + '\n');
    const result = spawnSync('powershell.exe', ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', supervisor, '-Root', temp, '-ClassifyOnly', '-ExitLogPath', log, '-ServerStartedAt', '2026-11-07T12:00:00'], { encoding: 'utf8', timeout: 10000 });
    assert.equal(result.status, 0, `${result.stdout}\n${result.stderr}`);
    return result.stdout.trim();
  };
  try {
    assert.equal(classify('2026-11-07 12:30:00 server exit (idle 30 min)'), 'intentional-idle');
    assert.equal(classify('2026-11-07 12:30:00 server exit (listener dead)'), 'unexpected');
    assert.equal(classify('2026-11-07 11:30:00 server exit (idle 30 min)'), 'unexpected');
    assert.match(fs.readFileSync(path.join(root, 'Open-TokenMonitor.ps1'), 'utf8'), /Start-TokenMonitorSupervisor/);
  } finally { fs.rmSync(temp, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 }); }
});


test('fault supervisor restarts a crashed server without looping', { timeout: 60000 }, async () => {
  const temp = fs.mkdtempSync(path.join(root, '.regression-supervisor-restart-'));
  const app = path.join(temp, 'app'); fs.mkdirSync(app);
  const { spawn } = require('node:child_process'), net = require('node:net');
  const port = await new Promise((resolve, reject) => { const s=net.createServer();s.once('error',reject);s.listen(0,'127.0.0.1',()=>{const p=s.address().port;s.close(e=>e?reject(e):resolve(p))}) });
  const serverPath = path.join(app, 'MonitorServer.ps1'), startsPath = path.join(app, 'server-starts.txt');
  const fakeServer = `\ufeffparam([int]$Port,[switch]$NoBrowser)
$ErrorActionPreference='Stop'
$count=0;if(Test-Path -LiteralPath (Join-Path $PSScriptRoot 'server-starts.txt')){$count=[int][IO.File]::ReadAllText((Join-Path $PSScriptRoot 'server-starts.txt'))};$count++;[IO.File]::WriteAllText((Join-Path $PSScriptRoot 'server-starts.txt'),[string]$count)
$listener=New-Object Net.HttpListener;$listener.Prefixes.Add("http://127.0.0.1:$Port/");$listener.Start();[IO.File]::WriteAllText((Join-Path $PSScriptRoot "started-$count"),'yes')
if($count -eq 1){Start-Sleep -Seconds 6;$listener.Stop();$listener.Close();exit 1}
while($listener.IsListening){$ctx=$listener.GetContext();$body=[Text.Encoding]::UTF8.GetBytes('{"ok":true,"service":"token-monitor"}');$ctx.Response.StatusCode=200;$ctx.Response.KeepAlive=$false;$ctx.Response.ContentType='application/json';$ctx.Response.ContentLength64=$body.Length;$ctx.Response.OutputStream.Write($body,0,$body.Length);$ctx.Response.Close()}
`;
  fs.writeFileSync(serverPath, fakeServer, 'utf8');
  const supervisor = path.join(root, 'Watch-TokenMonitor.ps1');
  const first = spawn('powershell.exe', ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', serverPath, '-Port', String(port), '-NoBrowser'], { stdio: 'ignore' });
  let watcher;
  const wait = ms => new Promise(resolve => setTimeout(resolve, ms));
  try {
    for(let i=0;i<50&&!fs.existsSync(path.join(app,'started-1'));i++)await wait(100);
    assert.ok(fs.existsSync(path.join(app,'started-1')),'fake server did not start');
    watcher=spawn('powershell.exe',['-NoProfile','-ExecutionPolicy','Bypass','-File',supervisor,'-Port',String(port),'-Root',app],{stdio:'ignore'});
    let recovered=false;
    for(let i=0;i<70;i++){
      if(fs.existsSync(path.join(app,'started-2'))){try{const r=await fetch(`http://127.0.0.1:${port}/api/health`,{signal:AbortSignal.timeout(1000)});if(r.ok){const d=await r.json();if(d.ok&&d.service==='token-monitor'){recovered=true;break}}}catch{}}
      await wait(300);
    }
    assert.equal(recovered,true,'supervisor did not relaunch the crashed server');
    assert.equal(fs.readFileSync(startsPath,'utf8'),'2','crash recovery should launch exactly one replacement');
    let trace='';for(let i=0;i<30;i++){trace=fs.readFileSync(path.join(app,'launcher-trace.log'),'utf8');if(trace.includes('server recovered'))break;await wait(100)}
    assert.match(trace,/unexpected exit observed/);assert.match(trace,/server recovered/);
  } finally {
    if(watcher&&watcher.exitCode===null){watcher.kill();await Promise.race([new Promise(resolve=>watcher.once('exit',resolve)),wait(3000)])}
    if(first.exitCode===null){first.kill();await Promise.race([new Promise(resolve=>first.once('exit',resolve)),wait(3000)])}
    const escaped=serverPath.replaceAll("'","''"),cleanup=`$probePid=$PID;$s='${escaped}';@(Get-CimInstance Win32_Process|Where-Object{$_.ProcessId-ne$probePid-and$_.Name-eq'powershell.exe'-and$_.CommandLine-and$_.CommandLine.IndexOf($s,[StringComparison]::OrdinalIgnoreCase)-ge0-and$_.CommandLine-match'(?i)-Port\\s+${port}\\b'}).ProcessId|ForEach-Object{Stop-Process -Id $_ -Force -ErrorAction SilentlyContinue}`;
    spawnSync('powershell.exe',['-NoProfile','-ExecutionPolicy','Bypass','-Command',cleanup],{encoding:'utf8',timeout:10000});
    fs.rmSync(temp,{recursive:true,force:true,maxRetries:5,retryDelay:200});
  }
});


test('resume recovery, state compaction and automatic audit are wired', () => {
  const config = JSON.parse(fs.readFileSync(path.join(root, 'monitor-config.json'), 'utf8'));
  assert.equal(config.runtime.resumeGapSeconds, 60);
  assert.equal(config.runtime.stateCompactionEnabled, true);
  assert.equal(config.runtime.stateArchivedRetentionDays, 30);
  assert.equal(config.runtime.autoAuditEnabled, true);
  assert.equal(config.runtime.autoAuditIntervalHours, 168);
  assert.equal(config.runtime.backupIntegrityAuditEnabled, true);
  const server = fs.readFileSync(path.join(root, 'MonitorServer.ps1'), 'utf8') + fs.readFileSync(path.join(root, 'monitor-runtime.ps1'), 'utf8');
  const ui = fs.readFileSync(path.join(root, 'monitor-ui.html'), 'utf8');
  assert.match(server, /system resume detected gap=/);
  assert.match(server, /resume = \[bool\]\$script:resumeScanPending/);
  assert.match(server, /state compaction completed archivedRemoved=/);
  assert.match(server, /automatic audit started idleSeconds=/);
  assert.match(server, /backup integrity audit started idleSeconds=/);
  assert.match(server, /Start-AutoBackupIntegrityAuditIfDue/);
  assert.match(server, /Get-BackupIntegrityAuditState/);
  assert.match(server, /Get-VerifiedBackupSet/);
  assert.match(server, /Test-RestorableBackupSet/);
  assert.match(server, /NotePropertyName backupIntegrity -NotePropertyValue \(Get-BackupIntegrityAuditState\)/);
  assert.match(server, /autoAuditLastStatus/);
  assert.match(ui, /自动核查需复核/);
  assert.match(ui, /备份完整性/);
});


test('archived state entries are compacted without changing active scan data', { timeout: 60000 }, () => {
  const temp = fs.mkdtempSync(path.join(root, '.regression-state-compaction-'));
  const app = path.join(temp, 'app'), home = path.join(temp, 'home'), appdata = path.join(temp, 'appdata');
  for (const dir of [app, home, appdata]) fs.mkdirSync(dir);
  const names = ['MonitorServer.ps1', 'monitor-worker-protocol.ps1', 'monitor-runtime.ps1', 'monitor-common.ps1','monitor-sources.ps1','pricing-history.ps1','backup-management.ps1','heatmap-rollups.ps1','monitor-config.json','heatmap-config.json','heatmap-notes.json','router-usage.js','token-ledger.js'];
  for (const name of names) fs.copyFileSync(path.join(root, name), path.join(app, name));
  const configPath = path.join(app, 'monitor-config.json'), config = JSON.parse(fs.readFileSync(configPath, 'utf8'));
  config.runtime.stateCompactionEnabled = true; config.runtime.stateArchivedRetentionDays = 1; config.runtime.stateCompactionIntervalHours = 1; config.sources = config.sources.filter(s => s.id === 'kimi-code');
  fs.writeFileSync(configPath, JSON.stringify(config));
  const dir = path.join(home, '.kimi-code', 'sessions', 'compaction', 'session'); fs.mkdirSync(dir, { recursive: true });
  const log = path.join(dir, 'wire.jsonl');
  const row = JSON.stringify({ type: 'usage.record', time: Date.now(), model: 'devasil/gpt-6.1-terra', usage: { inputOther: 123, output: 4, inputCacheRead: 0, inputCacheCreation: 0 } }) + '\n';
  fs.writeFileSync(log, row);
  const env = { ...process.env, USERPROFILE: home, HOME: home, APPDATA: appdata };
  const scan = () => { const output = path.join(app, 'result.json'); const r = spawnSync('powershell.exe', ['-NoProfile','-ExecutionPolicy','Bypass','-File',path.join(app,'MonitorServer.ps1'),'-Port','18741','-ScanOutput',output,'-OfflineScan'], { env, encoding:'utf8', timeout:30000 }); assert.equal(r.status,0,`${r.stdout}\n${r.stderr}`); return JSON.parse(fs.readFileSync(output,'utf8')).data; };
  try {
    const first = scan();
    const statePath = path.join(app, 'monitor-state.json'), state = JSON.parse(fs.readFileSync(statePath,'utf8'));
    state.files['C:\\old\\archived-wire.jsonl'] = { size: 1, pos: 1, recs: [], invalidRecords: 0, invalidRecordsKnown: true, kind: 'kimi', project: '', writeTicks: 0, creationTicks: 0, boundaryHash: '', hashVersion: 2, heatmapRollup: null, heatmapRollupFingerprint: '', heatmapRollupCount: 0, heatmapRollupAppendStart: -1, archived: true, archivedAt: '2020-01-01T00:00:00Z' };
    state.stateMaintenance = { lastCompactionAt: '' };
    fs.writeFileSync(statePath, JSON.stringify(state));
    const second = scan(), compacted = JSON.parse(fs.readFileSync(statePath,'utf8'));
    assert.equal(second.totals.totalTokens, first.totals.totalTokens);
    assert.equal(Object.prototype.hasOwnProperty.call(compacted.files, 'C:\\old\\archived-wire.jsonl'), false, '旧归档缓存应被压缩移除');
    assert.ok(compacted.stateMaintenance.lastCompactionAt);
  } finally { fs.rmSync(temp, { recursive:true, force:true, maxRetries:5, retryDelay:200 }); }
});


test('idle service launches automatic read-only audit on schedule', { timeout: 90000 }, async () => {
  const temp = fs.mkdtempSync(path.join(root, '.regression-auto-audit-'));
  const app = path.join(temp, 'app'), home = path.join(temp, 'home'), appdata = path.join(temp, 'appdata');
  for (const dir of [app, home, appdata]) fs.mkdirSync(dir);
  const names = ['MonitorServer.ps1', 'monitor-worker-protocol.ps1', 'monitor-runtime.ps1', 'monitor-common.ps1','monitor-sources.ps1','pricing-history.ps1','backup-management.ps1','heatmap-rollups.ps1','commit-recovery.ps1','monitor-config.json','monitor-ui.html','Test-BackupIntegrity.ps1','heatmap-config.json','heatmap-notes.json','router-usage.js','token-ledger.js'];
  for (const name of names) fs.copyFileSync(path.join(root, name), path.join(app, name));
  const configPath = path.join(app, 'monitor-config.json'), config = JSON.parse(fs.readFileSync(configPath, 'utf8'));
  config.runtime.autoAuditEnabled = true; config.runtime.autoAuditIdleSeconds = 30; config.runtime.autoAuditIntervalHours = 24; config.runtime.sourceInventoryReconcileSeconds = 30; config.sources = config.sources.filter(s => s.id === 'kimi-code');
  fs.writeFileSync(configPath, JSON.stringify(config));
  const fakeAudit = '\ufeffparam([switch]$NoOpen)\n[IO.File]::WriteAllText((Join-Path $PSScriptRoot \'auto-audit-ran\'), (Get-Date).ToString(\'o\'))\n';
  fs.writeFileSync(path.join(app, 'Rebuild-Preview.ps1'), fakeAudit, 'utf8');
  const logDir = path.join(home, '.kimi-code', 'sessions', 'auto-audit', 'session'); fs.mkdirSync(logDir, { recursive:true });
  fs.writeFileSync(path.join(logDir, 'wire.jsonl'), JSON.stringify({ type:'usage.record', time:Date.now(), model:'devasil/gpt-6.1-terra', usage:{ inputOther:100, output:1, inputCacheRead:0, inputCacheCreation:0 } })+'\n');
  const { spawn } = require('node:child_process'), net = require('node:net');
  const port = await new Promise((resolve,reject)=>{const s=net.createServer();s.once('error',reject);s.listen(0,'127.0.0.1',()=>{const p=s.address().port;s.close(e=>e?reject(e):resolve(p))})});
  const child = spawn('powershell.exe',['-NoProfile','-ExecutionPolicy','Bypass','-File',path.join(app,'MonitorServer.ps1'),'-Port',String(port),'-NoBrowser','-OfflineScan'],{env:{...process.env,USERPROFILE:home,HOME:home,APPDATA:appdata},stdio:'ignore'});
  const wait=ms=>new Promise(r=>setTimeout(r,ms)),url=`http://127.0.0.1:${port}/api/data`;
  try {
    let ready=false;
    for(let i=0;i<50;i++){try{const r=await fetch(url,{signal:AbortSignal.timeout(3000)}),d=await r.json();if(r.ok&&!d.scanPending&&!d.scanError){ready=true;break}}catch{}await wait(500)}
    assert.equal(ready,true,'automatic audit fixture service did not become ready');
    let ran=false, state=null;
    for(let i=0;i<55;i++){
      if(fs.existsSync(path.join(app,'auto-audit-ran'))){ran=true;try{state=JSON.parse(fs.readFileSync(path.join(app,'auto-audit-state.json'),'utf8'))}catch{};if(state&&state.lastStatus==='completed')break}
      await wait(1000)
    }
    assert.equal(ran,true,'idle service did not launch automatic audit');
    assert.ok(state,'automatic audit state was not written');assert.equal(state.lastStatus,'completed');
    let backupAudit=null;
    for(let i=0;i<15;i++){try{const current=await(await fetch(url)).json();backupAudit=current.backupIntegrity;if(backupAudit&&backupAudit.status==='passed')break}catch{};await wait(500)}
    assert.ok(backupAudit, 'backup integrity audit state was not included in API data');
    assert.equal(backupAudit.status,'passed');assert.equal(backupAudit.checkedCount,1);assert.equal(backupAudit.validCount,1);
  } finally {
    if(child.exitCode===null){child.kill();await Promise.race([new Promise(r=>child.once('exit',r)),wait(3000)])}
    fs.rmSync(temp,{recursive:true,force:true,maxRetries:5,retryDelay:200});
  }
});


test('privacy export, source template and opt-in background install are present', () => {
  const ui = fs.readFileSync(path.join(root, 'monitor-ui.html'), 'utf8');
  const server = fs.readFileSync(path.join(root, 'MonitorServer.ps1'), 'utf8');
  const install = fs.readFileSync(path.join(root, 'Install-BackgroundMonitor.bat'), 'utf8');
  const template = JSON.parse(fs.readFileSync(path.join(root, 'templates', 'source-adapter.template.json'), 'utf8'));
  assert.match(server, /Get-PrivacyExportData/);
  assert.match(server, /redacted/);
  assert.match(ui, /导出脱敏 JSON/);
  assert.match(ui, /dimension=model/);
  assert.match(ui, /copyUnpriced/);
  assert.match(ui, /data-notify-category="scan"/);
  assert.match(install, /Keepalive\.vbs/);
  assert.equal(template.contract.unknownModelPolicy, 'fallback-unpriced');
  assert.ok(fs.existsSync(path.join(root, 'templates', 'README.md')));
});

test('用量柱状图按活跃日 P90 平滑缩放并标记超额峰值', () => {
  const ui = fs.readFileSync(path.join(root, 'monitor-ui.html'), 'utf8');
  const percentileDeclaration = ui.match(/function percentile90\(values\)\s*\{[\s\S]*?\n\}/);
  const heightDeclaration = ui.match(/function barHeightPercent\(value, referenceValue\)\s*\{[\s\S]*?\n\}/);
  assert.ok(percentileDeclaration, '缺少 P90 参考值计算');
  assert.ok(heightDeclaration, '缺少柱高缩放函数');
  const percentile90 = new Function(`${percentileDeclaration[0]}; return percentile90;`)();
  const barHeightPercent = new Function(`${heightDeclaration[0]}; return barHeightPercent;`)();
  assert.equal(percentile90([]), 0);
  assert.equal(percentile90([0, -1, Infinity]), 0);
  assert.equal(percentile90([1, 2, 3, 4, 5, 6, 7, 8, 9, 10]), 9.1);
  assert.equal(percentile90([1e308, 1e308]), 1e308);
  assert.equal(barHeightPercent(0, 1e308), 0);
  assert.equal(barHeightPercent(-1, 1), 0);
  assert.equal(barHeightPercent(Infinity, 1), 0);
  assert.equal(barHeightPercent(1e308, 1e308), 72);
  assert.equal(barHeightPercent(1e308, 1e3), 92);
  assert.equal(barHeightPercent(1, 1e300), 6);
  assert.match(ui, /\.hm-bars \{[^}]*height:170px; overflow:hidden;/);
  assert.match(ui, /\.hm-cell\.hm-bar \{[^}]*min-width:0;[^}]*height:100%;/);
  assert.match(ui, /\.hm-bar i\.over-ref::before/);
  assert.match(ui, /isOverRef = v > reference/);
  assert.match(ui, /data-requests="\$\{requests\}"/);
  assert.match(ui, /请求 \$\{fmt\(c\.dataset\.requests\)\} 次/);
  assert.match(ui, /活跃日 P90 参考/);
  assert.match(ui, /Math\.ceil\(barDays\.length \/ 14\)/);
});

test('分析工作台、会话时间线和自适应刷新已接入', () => {
  const ui = fs.readFileSync(path.join(root, 'monitor-ui.html'), 'utf8');
  assert.match(ui, /id="analysisWorkbench"/);
  assert.match(ui, /function renderAnalysisWorkbench\(data\)/);
  assert.match(ui, /const dim=activeDimension;/, '分析工作台重渲染必须使用当前维度，避免引用未定义变量');
  assert.match(ui, /界面渲染失败：\$\{error\?\.message\|\|'未知错误'\}/, '渲染异常不得误报成服务连接失败');
  assert.match(ui, /panel\.dataset\.analysisBound!==['\"]true['\"]/);
  assert.match(ui, /\/api\/range\?/);
  assert.match(ui, /class="session-timeline"/);
  assert.match(ui, /function scheduleAutoRefresh\(\)/);
  assert.match(ui, /current\.scanPending\?5000/);
  assert.match(ui, /current\.anomaly&&current\.anomaly\.isAnomaly\?10000/);
  assert.match(ui, /id="maintenanceQuality"/);
  assert.match(ui, /id="maintenanceSimulator"/);
  assert.match(ui, /defaultCacheDeltaPercent/);
});


test('事件账本不会合并来源文件内完全重复事件', () => {
  const temp = fs.mkdtempSync(path.join(root, '.regression-ledger-'));
  try {
    const dbPath = path.join(temp, 'usage-ledger.sqlite');
    const inputPath = path.join(temp, 'input.json');
    const outputPath = path.join(temp, 'output.json');
    const records = Array.from({ length: 3 }, (_, index) => ({
      eventId: `record:${index}`, sourceFile: 'same.jsonl', tool: 'Kimi Code', model: 'same-model', ts: 1,
      session: 'same-session', project: 'same-project', day: '2026-11-23', hour: '00',
      input: 10, output: 2, cacheRead: 0, cacheWrite: 0, costCny: 0
    }));
    fs.writeFileSync(inputPath, JSON.stringify({ scanId: 'duplicate-event-test', generatedAt: new Date().toISOString(), records }));
    const result = spawnSync(process.execPath, [path.join(root, 'token-ledger.js'), 'sync', dbPath, inputPath, outputPath], { encoding: 'utf8', timeout: 30000 });
    assert.equal(result.status, 0, `${result.stdout}\n${result.stderr}`);
    const { DatabaseSync } = require('node:sqlite');
    const db = new DatabaseSync(dbPath, { readOnly: true });
    try {
      assert.equal(db.prepare('SELECT COUNT(*) AS count FROM usage_events WHERE active=1').get().count, 3);
    } finally { db.close(); }
  } finally { fs.rmSync(temp, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 }); }
});


test('Kimi agents 目录下的日志按真实 session 目录归类', () => {
  const temp = fs.mkdtempSync(path.join(root, '.regression-session-path-'));
  const app = path.join(temp, 'app'), home = path.join(temp, 'home'), appdata = path.join(temp, 'appdata');
  fs.mkdirSync(app); fs.mkdirSync(home); fs.mkdirSync(appdata);
  const env = { ...process.env, USERPROFILE: home, HOME: home, APPDATA: appdata };
  try {
    for (const name of ['MonitorServer.ps1', 'monitor-worker-protocol.ps1', 'monitor-runtime.ps1', 'monitor-common.ps1', 'monitor-sources.ps1', 'pricing-history.ps1', 'backup-management.ps1', 'heatmap-rollups.ps1', 'commit-recovery.ps1', 'monitor-config.json', 'heatmap-config.json', 'heatmap-notes.json', 'router-usage.js', 'token-ledger.js']) fs.copyFileSync(path.join(root, name), path.join(app, name));
    const configPath = path.join(app, 'monitor-config.json');
    const config = JSON.parse(fs.readFileSync(configPath, 'utf8'));
    config.sources = config.sources.filter(source => source.id === 'kimi-code');
    config.runtime.autoAuditEnabled = false;
    config.runtime.backupIntegrityAuditEnabled = false;
    fs.writeFileSync(configPath, JSON.stringify(config));
    const logPath = path.join(home, '.kimi-code', 'sessions', 'work', 'session_nested', 'agents', 'main', 'wire.jsonl');
    fs.mkdirSync(path.dirname(logPath), { recursive: true });
    const line = JSON.stringify({ type: 'usage.record', time: 1, model: 'devasil/gpt-6.1-terra', usage: { inputOther: 10, output: 2, inputCacheRead: 0, inputCacheCreation: 0 } }) + '\n';
    fs.writeFileSync(logPath, line.repeat(2));
    const output = path.join(app, 'result.json');
    const result = spawnSync('powershell.exe', ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', path.join(app, 'MonitorServer.ps1'), '-Port', '18889', '-ScanOutput', output, '-OfflineScan'], { env, encoding: 'utf8', timeout: 120000 });
    assert.equal(result.status, 0, `${result.stdout}\n${result.stderr}`);
    const data = JSON.parse(fs.readFileSync(output, 'utf8')).data;
    assert.equal(data.bySession.session_nested.requests, 2, JSON.stringify(data.bySession));
    assert.equal(data.bySession.agents, undefined, JSON.stringify(data.bySession));
  } finally { fs.rmSync(temp, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 }); }
});


test('Codex 用量逐段归入 turn_context 中的真实模型', { timeout: 120000 }, () => {
  const temp = fs.mkdtempSync(path.join(root, '.regression-codex-model-'));
  const app = path.join(temp, 'app'), home = path.join(temp, 'home'), appdata = path.join(temp, 'appdata');
  for (const dir of [app, home, appdata]) fs.mkdirSync(dir);
  const names = ['MonitorServer.ps1', 'monitor-worker-protocol.ps1', 'monitor-runtime.ps1', 'monitor-common.ps1', 'monitor-sources.ps1', 'pricing-history.ps1', 'backup-management.ps1', 'heatmap-rollups.ps1', 'commit-recovery.ps1', 'monitor-config.json', 'heatmap-config.json', 'heatmap-notes.json', 'router-usage.js', 'token-ledger.js'];
  for (const name of names) if (fs.existsSync(path.join(root, name))) fs.copyFileSync(path.join(root, name), path.join(app, name));
  const configPath = path.join(app, 'monitor-config.json'), config = JSON.parse(fs.readFileSync(configPath, 'utf8'));
  config.runtime.pricingHistoryMode = 'current';
  config.runtime.backupMirrorPath = path.join(temp, 'mirror');
  config.sources = config.sources.filter(s => s.id === 'codex');
  fs.writeFileSync(configPath, JSON.stringify(config));
  const sessionDir = path.join(home, '.codex', 'sessions', '2026', '12', '04');
  fs.mkdirSync(sessionDir, { recursive: true });
  const row = value => JSON.stringify(value) + String.fromCharCode(10);
  const context = model => row({ type: 'turn_context', payload: { model } });
  const tokens = (input, output, cached) => row({ type: 'event_msg', payload: { type: 'token_count', info: { total_token_usage: { input_tokens: input, output_tokens: output, cached_input_tokens: cached } } } });
  const emptyInfo = row({ type: 'event_msg', payload: { type: 'token_count', info: null } });
  fs.writeFileSync(path.join(sessionDir, 'mixed.jsonl'), context('token:glm-5.3-flash') + tokens(100, 10, 0) + tokens(300, 30, 50) + context('gpt-6.1-terra') + emptyInfo + tokens(600, 60, 150));
  const output = path.join(app, 'result.json');
  const run = spawnSync('powershell.exe', ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', path.join(app, 'MonitorServer.ps1'), '-Port', '18720', '-ScanOutput', output, '-OfflineScan'], { env: { ...process.env, USERPROFILE: home, HOME: home, APPDATA: appdata }, encoding: 'utf8', timeout: 90000 });
  try {
    assert.equal(run.status, 0, `${run.stdout}${run.stderr}`);
    const data = JSON.parse(fs.readFileSync(output, 'utf8')).data;
    const modelRow = name => (Array.isArray(data.byModel) ? data.byModel.find(item => item.name === name) : data.byModel[name]);
    assert.equal(modelRow('token:glm-5.3-flash').totalTokens, 330, JSON.stringify(data.byModel));
    assert.equal(modelRow('gpt-6.1-terra').totalTokens, 330, JSON.stringify(data.byModel));
    assert.equal(modelRow('gpt-5'), undefined, 'Codex 不得再写死 gpt-5 模型名');
    assert.equal(data.totals.totalTokens, 660);
    assert.equal(data.costByGroup.find(g => g.id === 'zhipu').unpricedModels.length, 0, 'GLM-5.3-Flash 应按官方标准价计费');
    assert.equal(data.costByGroup.find(g => g.id === 'gpt').unpricedModels.length, 0, 'gpt-6.1-terra 应按已配置价格计费');
  } finally { fs.rmSync(temp, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 }); }
});

test('worker 交接协议校验和原子 JSON 写入', () => {
  const temp = fs.mkdtempSync(path.join(root, '.regression-worker-protocol-'));
  try {
    const output = path.join(temp, 'request.json');
    const runner = path.join(__dirname, 'worker-protocol-runner.ps1');
    const result = spawnSync('powershell.exe', ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', runner, '-OutputPath', output], { encoding: 'utf8', timeout: 30000 });
    assert.equal(result.status, 0, `${result.stdout}\n${result.stderr}`);
    assert.equal(result.stdout.trim(), 'ok');
    assert.deepEqual(JSON.parse(fs.readFileSync(output, 'utf8')), { id: 'a'.repeat(32), recordCount: 2, recordsReady: true, protocolVersion: 1 });
  } finally { fs.rmSync(temp, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 }); }
});
