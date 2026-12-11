#!/usr/bin/env node
import crypto from 'node:crypto';
import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';
import { spawn, spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { loadMonitorConfig } from './config.mjs';
import { calculateRecordPricing, getRecordGroup, round2 } from './pricing.mjs';
import { scanAllSources } from './sources/index.mjs';
import { aggregateSnapshot } from './aggregator.mjs';
import { SourceWatcher } from './watcher.mjs';
import { analyzeSessionFromLedger, getLedgerSummary, loadFirstCostMap, syncLedgerIncremental } from './ledger.mjs';
import { readRouterUsage } from './router.mjs';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const DEFAULT_APP_DIR = path.resolve(__dirname, '..');

function isLocalOrigin(origin) {
  if (!origin) return true;
  return /^(https?:\/\/(127\.0\.0\.1|localhost|tauri\.localhost)(:\d+)?|tauri:\/\/localhost)$/i.test(String(origin).trim());
}

function readJsonOptional(filePath, fallback) {
  try {
    if (filePath && fs.existsSync(filePath)) {
      return JSON.parse(fs.readFileSync(filePath, 'utf8').replace(/^\uFEFF/, ''));
    }
  } catch { /* ignore */ }
  return fallback;
}

function writeJsonAtomic(filePath, value) {
  const tmp = `${filePath}.${process.pid}.tmp`;
  fs.writeFileSync(tmp, JSON.stringify(value), 'utf8');
  fs.renameSync(tmp, filePath);
}

function sha256Short(text) {
  return crypto.createHash('sha256').update(String(text || ''), 'utf8').digest('hex').slice(0, 16);
}

function getUiVersion(uiPath) {
  try {
    const stat = fs.statSync(uiPath);
    return String(Math.trunc(stat.mtimeMs));
  } catch {
    return '';
  }
}

function sendJson(res, statusCode, payload, extraHeaders = {}) {
  const body = Buffer.from(JSON.stringify(payload), 'utf8');
  res.writeHead(statusCode, {
    'Content-Type': 'application/json; charset=utf-8',
    'Cache-Control': 'no-store',
    'Content-Length': body.length,
    ...extraHeaders,
  });
  res.end(body);
}

function sendHtml(res, statusCode, html) {
  const body = Buffer.from(html, 'utf8');
  res.writeHead(statusCode, {
    'Content-Type': 'text/html; charset=utf-8',
    'Cache-Control': 'no-store',
    'Content-Length': body.length,
  });
  res.end(body);
}

function readRequestBody(req, maxBytes = 10000) {
  return new Promise((resolve, reject) => {
    const chunks = [];
    let total = 0;
    req.on('data', chunk => {
      total += chunk.length;
      if (total > maxBytes) {
        reject(new Error('请求过大'));
        req.destroy();
        return;
      }
      chunks.push(chunk);
    });
    req.on('end', () => resolve(Buffer.concat(chunks).toString('utf8')));
    req.on('error', reject);
  });
}

function redactExportData(data) {
  const clone = structuredClone(data);
  if (clone.byProject) {
    const next = {};
    for (const [k, v] of Object.entries(clone.byProject)) {
      next[k === '(未关联项目)' ? k : `project-${sha256Short(k)}`] = v;
    }
    clone.byProject = next;
  }
  if (clone.bySession) {
    const next = {};
    for (const [k, v] of Object.entries(clone.bySession)) {
      next[`session-${sha256Short(k)}`] = v;
    }
    clone.bySession = next;
  }
  if (clone.sessionMeta) clone.sessionMeta = {};
  if (clone.notes) clone.notes = {};
  if (clone.heatmap?.days) {
    for (const d of clone.heatmap.days) d.note = '';
  }
  if (clone.heatmap?.projectRows) {
    for (const row of clone.heatmap.projectRows) {
      if (row.name !== '其他' && row.name !== '(未关联项目)') {
        row.name = `project-${sha256Short(row.name)}`;
        row.members = [row.name];
      }
    }
  }
  return clone;
}

export function createMonitorApp(options = {}) {
  const appDir = path.resolve(options.appDir || DEFAULT_APP_DIR);
  const dataDir = path.join(appDir, 'data');
  fs.mkdirSync(dataDir, { recursive: true });
  const configPath = path.resolve(options.config || path.join(appDir, 'monitor-config.json'));
  const notesPath = path.join(dataDir, 'heatmap-notes.json');
  const uiConfigPath = path.join(dataDir, 'heatmap-config.json');
  const historyPath = path.join(dataDir, 'history.json');
  const snapshotPath = path.join(dataDir, 'snapshot.json');
  const ledgerPath = path.join(dataDir, 'usage-ledger.sqlite');
  const appUiPath = path.join(appDir, 'app', 'monitor-ui.html');
  const uiHtmlPath = fs.existsSync(appUiPath) ? appUiPath : path.join(appDir, 'monitor-ui.html');
  const loadingHtmlPath = path.join(appDir, 'app', 'index.html');
  const auditStatePath = path.join(dataDir, 'auto-audit-state.json');
  const backupAuditPath = path.join(dataDir, 'backup-integrity-audit.json');
  const observationsPath = path.join(dataDir, 'runtime-observations.jsonl');
  const backupsDir = path.join(dataDir, 'backups');

  const state = {
    cfg: null,
    configError: null,
    fileState: {},
    records: [],
    cache: null,
    cacheTime: 0,
    scanPending: false,
    scanStartedAt: '',
    scanDurationMs: 0,
    scanError: false,
    scanErrorCode: '',
    scanErrorMessage: '',
    lastRequestAt: Date.now(),
    firstCostMap: null,
    notes: readJsonOptional(notesPath, {}),
    ui: readJsonOptional(uiConfigPath, {}),
    watcher: null,
  };

  function loadConfigSafe() {
    try {
      const cfg = loadMonitorConfig(configPath, appDir);
      state.cfg = cfg;
      state.configError = null;
      return cfg;
    } catch (err) {
      state.configError = err.message;
      if (state.cfg) return state.cfg;
      throw err;
    }
  }

  function updateHistoryFile(data) {
    try {
      const history = readJsonOptional(historyPath, {});
      for (const [day, rec] of Object.entries(data.byDayAll || {})) {
        if (!day) continue;
        const heatDay = (data.heatmap?.days || []).find(d => d.day === day);
        const costCny = heatDay ? heatDay.costCny : 0;
        history[day] = {
          tokens: rec.totalTokens,
          requests: rec.requests,
          costCny,
          currentCostCny: costCny,
          firstEstimateCostCny: costCny,
          pricingVersions: [state.cfg.pricingFingerprint],
        };
      }
      writeJsonAtomic(historyPath, history);
      return Object.keys(history).length;
    } catch {
      return Object.keys(data.byDayAll || {}).length;
    }
  }

  function performScan() {
    if (state.scanPending) return state.cache;
    state.scanPending = true;
    state.scanStartedAt = new Date().toISOString();
    const t0 = performance.now();
    try {
      const cfg = loadConfigSafe();
      if (state.watcher) {
        state.watcher.configure(cfg.sources, {
          enabled: cfg.sourceChangeWatchEnabled,
          debounceMs: Math.max(1000, cfg.sourceChangeDebounceSeconds * 1000),
        });
      }
      const scanResult = scanAllSources(cfg, state.fileState);
      state.records = scanResult.records;
      state.notes = readJsonOptional(notesPath, {});
      state.ui = readJsonOptional(uiConfigPath, {});
      if (!state.firstCostMap) {
        state.firstCostMap = loadFirstCostMap(ledgerPath);
      }
      const routerData = readRouterUsage({ ttlSeconds: cfg.routerUsageCacheSeconds || 120 });

      const data = aggregateSnapshot({
        cfg,
        records: scanResult.records,
        diagnostics: scanResult.diagnostics,
        sessionMeta: scanResult.sessionMeta,
        filesSeenCount: scanResult.filesSeenCount,
        reusedFiles: scanResult.reusedFiles,
        rebuiltFiles: scanResult.rebuiltFiles,
        notes: state.notes,
        ui: state.ui,
        router: routerData,
        firstCostMap: state.firstCostMap,
        includeAllToolsInQuota: true,
      });

      const watchStatus = state.watcher ? state.watcher.status() : { sourceWatchEnabled: false, sourceWatchEvents: 0, sourceWatchError: '' };
      Object.assign(data.diagnostics, watchStatus);
      data.configError = state.configError;
      data.uiVersion = getUiVersion(uiHtmlPath);
      data.historyDays = updateHistoryFile(data);

      // Incremental per-file SQLite ledger sync (preserves first_cost_cny)
      const ledgerRes = syncLedgerIncremental(ledgerPath, {
        changedFiles: scanResult.changedFiles,
        removedFiles: scanResult.removedFiles,
        allRecords: scanResult.records,
        fileState: state.fileState,
        scanId: new Date().toISOString(),
        generatedAt: data.generatedAt,
        costByRecord: r => {
          if (!r.model) return 0;
          const g = getRecordGroup(cfg, r.model);
          return calculateRecordPricing(cfg, g, r).cny;
        },
      });
      if (ledgerRes.ok && ledgerRes.mode !== 'noop') {
        for (const r of scanResult.records) {
          if (r.eventHash && r.firstCostCny !== undefined && !state.firstCostMap.has(r.eventHash)) {
            state.firstCostMap.set(r.eventHash, r.firstCostCny);
          }
        }
      }
      data.ledger = ledgerRes.ok ? { ...getLedgerSummary(ledgerPath), syncMode: ledgerRes.mode } : ledgerRes;

      const elapsedMs = Math.round((performance.now() - t0) * 10) / 10;
      data.diagnostics.elapsedMs = elapsedMs;
      state.cache = data;
      state.cacheTime = Date.now();
      state.scanDurationMs = elapsedMs;
      state.scanError = false;
      state.scanErrorCode = '';
      state.scanErrorMessage = '';

      try { writeJsonAtomic(snapshotPath, data); } catch { /* ignore */ }
      return data;
    } catch (err) {
      state.scanError = true;
      state.scanErrorCode = 'scan_failed';
      state.scanErrorMessage = err.message;
      return state.cache;
    } finally {
      state.scanPending = false;
    }
  }

  state.watcher = new SourceWatcher(() => {
    performScan();
  });

  function getApiData(forceRefresh = false) {
    const stale = !state.cache || (Date.now() - state.cacheTime) >= 30000;
    if (forceRefresh || stale) {
      performScan();
    }
    return state.cache;
  }

  function buildDayDetail(date, dimension, value) {
    const cfg = state.cfg;
    const filtered = state.records.filter(r => {
      if (r.day !== date) return false;
      if (dimension === 'model' && value) {
        return value === '(unknown)' ? !r.model : r.model === value;
      }
      if (dimension === 'project' && value) {
        return value === '(未关联项目)' ? !r.project : r.project === value;
      }
      return true;
    });

    const hours = new Array(24).fill(0);
    const byModel = {};
    const bySession = {};
    let input = 0, output = 0, cacheRead = 0, cacheWrite = 0, costCny = 0;

    for (const r of filtered) {
      const tokens = r.input + r.output + r.cacheRead + r.cacheWrite;
      input += r.input; output += r.output; cacheRead += r.cacheRead; cacheWrite += r.cacheWrite;
      if (r.hour) {
        const h = Number(r.hour);
        if (h >= 0 && h < 24) hours[h] += tokens;
      }
      let cny = 0;
      if (r.model && cfg) {
        const g = getRecordGroup(cfg, r.model);
        cny = calculateRecordPricing(cfg, g, r).cny;
        costCny += cny;
      }
      const mk = r.model || '(unknown)';
      if (!byModel[mk]) byModel[mk] = { model: mk, tokens: 0, requests: 0, costCny: 0 };
      byModel[mk].tokens += tokens; byModel[mk].requests++; byModel[mk].costCny += cny;

      const sk = r.session || '(unknown)';
      if (!bySession[sk]) bySession[sk] = { session: sk, tokens: 0, requests: 0, costCny: 0, project: r.project || '' };
      bySession[sk].tokens += tokens; bySession[sk].requests++; bySession[sk].costCny += cny;
    }

    return {
      ok: true,
      date,
      dimension: dimension || '',
      value: value || '',
      totals: { input, output, cacheRead, cacheWrite, totalTokens: input + output + cacheRead + cacheWrite, requests: filtered.length, costCny: round2(costCny) },
      hours,
      models: Object.values(byModel).map(m => ({ ...m, costCny: round2(m.costCny) })).sort((a, b) => b.tokens - a.tokens),
      sessions: Object.values(bySession).map(s => ({ ...s, costCny: round2(s.costCny) })).sort((a, b) => b.tokens - a.tokens).slice(0, 20),
      note: String(state.notes[date] || ''),
    };
  }

  function buildRangeDetail(dimension, value) {
    const cfg = state.cfg;
    const filtered = state.records.filter(r => {
      if (dimension === 'model') return value === '(unknown)' ? !r.model : r.model === value;
      if (dimension === 'project') return value === '(未关联项目)' ? !r.project : r.project === value;
      return false;
    });
    const byDay = {};
    let totalTokens = 0, costCny = 0;
    for (const r of filtered) {
      const tokens = r.input + r.output + r.cacheRead + r.cacheWrite;
      totalTokens += tokens;
      let cny = 0;
      if (r.model && cfg) {
        const g = getRecordGroup(cfg, r.model);
        cny = calculateRecordPricing(cfg, g, r).cny;
        costCny += cny;
      }
      const d = r.day || '';
      if (!byDay[d]) byDay[d] = { day: d, tokens: 0, requests: 0, costCny: 0 };
      byDay[d].tokens += tokens; byDay[d].requests++; byDay[d].costCny += cny;
    }
    return {
      ok: true,
      dimension,
      value,
      totals: { totalTokens, requests: filtered.length, costCny: round2(costCny) },
      days: Object.values(byDay).map(d => ({ ...d, costCny: round2(d.costCny) })).sort((a, b) => a.day.localeCompare(b.day)),
    };
  }

  async function handleRequest(req, res) {
    state.lastRequestAt = Date.now();
    const urlObj = new URL(req.url || '/', 'http://127.0.0.1');
    const pathname = urlObj.pathname;
    const method = req.method || 'GET';

    const origin = req.headers.origin;
    if (pathname.startsWith('/api/') && !isLocalOrigin(origin)) {
      return sendJson(res, 403, { ok: false, error: '来源不允许' });
    }
    const corsHeaders = origin && isLocalOrigin(origin)
      ? {
          'Access-Control-Allow-Origin': origin,
          'Access-Control-Allow-Methods': 'GET, POST, OPTIONS',
          'Access-Control-Allow-Headers': 'Content-Type',
          'Vary': 'Origin',
        }
      : {};
    if (method === 'OPTIONS' && pathname.startsWith('/api/')) {
      res.writeHead(204, { 'Cache-Control': 'no-store', ...corsHeaders });
      return res.end();
    }

    if (pathname === '/loading.html') {
      const html = fs.existsSync(loadingHtmlPath) ? fs.readFileSync(loadingHtmlPath, 'utf8') : '<html><body>Loading...</body></html>';
      return sendHtml(res, 200, html);
    }

    if (pathname === '/' || pathname === '/index.html') {
      const ver = getUiVersion(uiHtmlPath);
      const html = fs.existsSync(uiHtmlPath)
        ? fs.readFileSync(uiHtmlPath, 'utf8').replaceAll('__UI_VERSION_VALUE__', ver)
        : '<html><body>monitor-ui.html missing</body></html>';
      return sendHtml(res, 200, html);
    }

    if (pathname === '/api/health') {
      const ready = Boolean(state.cache);
      const ago = state.cacheTime ? Math.round((Date.now() - state.cacheTime) / 100) / 10 : -1;
      return sendJson(res, 200, {
        ok: true,
        service: 'token-monitor',
        engine: 'node-server-v2',
        ready,
        generatedAt: state.cache?.generatedAt || '',
        cacheAgeSeconds: ago,
      }, corsHeaders);
    }

    if (pathname === '/api/tray-summary') {
      const d = getApiData(false);
      if (!d) return sendJson(res, 503, { ok: false }, corsHeaders);
      return sendJson(res, 200, {
        ok: true,
        today: d.today || '',
        todayTokens: d.todayTotals?.totalTokens || 0,
        todayCostCny: d.anomaly?.todayCostCny || 0,
        monthCostCny: d.quota?.valueCny || 0,
        anomalySeverity: d.anomaly?.isAnomaly ? (d.anomaly.severity || 'warning') : 'normal',
        anomalyReason: d.anomaly?.isAnomaly ? String((d.anomaly.reasons || [])[0] || '今日用量超过基线') : '',
      }, corsHeaders);
    }

    if (pathname === '/api/config') {
      if (method === 'GET') {
        const raw = readJsonOptional(configPath, {});
        let autoStart = false;
        if (process.platform === 'win32') {
          try {
            const q = spawnSync('reg.exe', ['query', 'HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run', '/v', 'TokenMonitor'], { encoding: 'utf8', timeout: 2000 });
            autoStart = q.status === 0;
          } catch { /* ignore */ }
        }
        return sendJson(res, 200, { ok: true, config: raw, autoStart }, corsHeaders);
      }
      if (method === 'POST') {
        if (!/application\/json/i.test(String(req.headers['content-type'] || ''))) {
          return sendJson(res, 415, { ok: false, error: 'Content-Type 必须是 application/json' }, corsHeaders);
        }
        try {
          const rawBody = await readRequestBody(req, 65536);
          const patch = JSON.parse(rawBody);
          const current = readJsonOptional(configPath, {});
          if (patch.usdToCny !== undefined) {
            const rate = Number(patch.usdToCny);
            if (!Number.isFinite(rate) || rate <= 0 || rate > 100) throw new Error('汇率必须是大于 0 的有效数字');
            current.usdToCny = rate;
          }
          if (!current.runtime) current.runtime = {};
          if (patch.pricingHistoryMode && ['preserve-first', 'current'].includes(patch.pricingHistoryMode)) {
            current.runtime.pricingHistoryMode = patch.pricingHistoryMode;
          }
          if (patch.anomalyDetection && typeof patch.anomalyDetection === 'object') {
            current.runtime.anomalyDetection = { ...(current.runtime.anomalyDetection || {}), ...patch.anomalyDetection };
          }
          if (Array.isArray(patch.groups)) {
            for (const gPatch of patch.groups) {
              const target = (current.groups || []).find(g => g.id === gPatch.id);
              if (!target) continue;
              if (gPatch.quotaMonthlyTokens !== undefined) target.quotaMonthlyTokens = Math.max(0, Math.trunc(Number(gPatch.quotaMonthlyTokens) || 0));
              if (gPatch.memberFeeCny !== undefined) target.memberFeeCny = Math.max(0, Number(gPatch.memberFeeCny) || 0);
              if (Array.isArray(gPatch.models) && Array.isArray(target.pricing?.models)) {
                for (const mPatch of gPatch.models) {
                  const tm = target.pricing.models.find(m => m.match === mPatch.match);
                  if (!tm) continue;
                  if (mPatch.input !== undefined) tm.input = Math.max(0, Number(mPatch.input) || 0);
                  if (mPatch.output !== undefined) tm.output = Math.max(0, Number(mPatch.output) || 0);
                  if (mPatch.cacheRead !== undefined) tm.cacheRead = Math.max(0, Number(mPatch.cacheRead) || 0);
                }
              }
            }
          }
          writeJsonAtomic(configPath, current);
          performScan();
          return sendJson(res, 200, { ok: true, config: current }, corsHeaders);
        } catch (err) {
          return sendJson(res, 400, { ok: false, error: err.message }, corsHeaders);
        }
      }
      return sendJson(res, 405, { ok: false, error: 'method not allowed' }, corsHeaders);
    }

    if (pathname === '/api/autostart') {
      if (method !== 'POST') return sendJson(res, 405, { ok: false, error: 'method not allowed' }, corsHeaders);
      if (process.platform !== 'win32') return sendJson(res, 400, { ok: false, error: '仅支持 Windows 开机自启' }, corsHeaders);
      try {
        const rawBody = await readRequestBody(req, 2048);
        const { enabled } = JSON.parse(rawBody);
        const exePath = path.join(appDir, 'TokenMonitor.exe');
        if (enabled) {
          const r = spawnSync('reg.exe', ['add', 'HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run', '/v', 'TokenMonitor', '/t', 'REG_SZ', '/d', `"${exePath}"`, '/f'], { encoding: 'utf8', timeout: 3000 });
          if (r.status !== 0) throw new Error(r.stderr || '注册开机自启失败');
        } else {
          spawnSync('reg.exe', ['delete', 'HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run', '/v', 'TokenMonitor', '/f'], { encoding: 'utf8', timeout: 3000 });
        }
        return sendJson(res, 200, { ok: true, enabled: Boolean(enabled) }, corsHeaders);
      } catch (err) {
        return sendJson(res, 400, { ok: false, error: err.message }, corsHeaders);
      }
    }

    if (pathname === '/api/providers') {
      if (method === 'POST') {
        try {
          const rawBody = await readRequestBody(req, 16384);
          const body = JSON.parse(rawBody);
          const label = String(body.label || '').trim();
          if (!label) throw new Error('供应商名称不能为空');
          const rawId = String(body.id || label).toLowerCase().replace(/[^a-z0-9_-]+/g, '-').replace(/^-+|-+$/g, '') || `provider-${Date.now()}`;
          const match = Array.isArray(body.match)
            ? body.match.map(s => String(s).trim()).filter(Boolean)
            : String(body.match || '').split(/[,，\n]/).map(s => s.trim()).filter(Boolean);
          if (!match.length) throw new Error('至少需要填写一个模型匹配关键词（如 openrouter/）');

          const current = readJsonOptional(configPath, {});
          if (!Array.isArray(current.groups)) current.groups = [];
          if (!Array.isArray(current.providerPlugins)) current.providerPlugins = [];
          if (current.groups.some(g => g.id === rawId)) throw new Error(`供应商 ID "${rawId}" 已存在`);

          const currency = String(body.currency || 'USD').toUpperCase() === 'CNY' ? 'CNY' : 'USD';
          const quotaKind = body.quotaKind === 'subscription' ? 'subscription' : 'payg';
          const quotaMonthlyTokens = quotaKind === 'subscription' ? Math.max(0, Math.trunc(Number(body.quotaMonthlyTokens) || 0)) : 0;
          const memberFeeCny = quotaKind === 'subscription' ? Math.max(0, Number(body.memberFeeCny) || 0) : 0;
          const defPrice = {
            input: Math.max(0, Number(body.input) || 0),
            output: Math.max(0, Number(body.output) || 0),
            cacheRead: Math.max(0, Number(body.cacheRead) || 0),
          };
          const newGroup = {
            id: rawId,
            label,
            plan: String(body.plan || (quotaKind === 'subscription' ? `${label} 订阅额度` : `${label} 按量计费`)),
            match,
            quotaMonthlyTokens,
            quotaKind,
            trackCache: body.trackCache !== false,
            currency,
            ...(memberFeeCny > 0 ? { memberFeeCny } : {}),
            pricing: {
              models: [{ match: match[0], ...defPrice }],
              default: defPrice,
            },
          };
          current.groups.push(newGroup);
          if (!current.providerPlugins.some(p => p.id === rawId)) {
            current.providerPlugins.push({
              id: rawId,
              label,
              enabled: true,
              groupIds: [rawId],
              sourceIds: [],
              billingMode: quotaKind,
              cachePolicy: newGroup.trackCache ? 'track' : 'exclude',
              pricingVersion: current.priceEffectiveFrom || '',
            });
          }
          writeJsonAtomic(configPath, current);
          performScan();
          return sendJson(res, 200, { ok: true, group: newGroup, config: current }, corsHeaders);
        } catch (err) {
          return sendJson(res, 400, { ok: false, error: err.message }, corsHeaders);
        }
      }
      if (method === 'DELETE') {
        const id = urlObj.searchParams.get('id') || '';
        if (!id) return sendJson(res, 400, { ok: false, error: '缺少供应商 id' }, corsHeaders);
        const current = readJsonOptional(configPath, {});
        if (current.primaryGroupId === id) return sendJson(res, 400, { ok: false, error: '不能删除主订阅分组' }, corsHeaders);
        const before = (current.groups || []).length;
        current.groups = (current.groups || []).filter(g => g.id !== id);
        current.providerPlugins = (current.providerPlugins || []).filter(p => p.id !== id);
        if (current.groups.length === before) return sendJson(res, 404, { ok: false, error: '未找到该供应商' }, corsHeaders);
        writeJsonAtomic(configPath, current);
        performScan();
        return sendJson(res, 200, { ok: true, removed: id }, corsHeaders);
      }
      return sendJson(res, 405, { ok: false, error: 'method not allowed' }, corsHeaders);
    }

    if (pathname === '/api/providers/models') {
      if (method !== 'POST') return sendJson(res, 405, { ok: false, error: 'method not allowed' }, corsHeaders);
      try {
        const rawBody = await readRequestBody(req, 8192);
        const body = JSON.parse(rawBody);
        const groupId = String(body.groupId || '').trim();
        const match = String(body.match || '').trim();
        if (!groupId || !match) throw new Error('缺少供应商或模型匹配名');
        const current = readJsonOptional(configPath, {});
        const group = (current.groups || []).find(g => g.id === groupId);
        if (!group) throw new Error('未找到目标供应商');
        if (!group.pricing) group.pricing = { models: [], default: null };
        if (!Array.isArray(group.pricing.models)) group.pricing.models = [];
        const existing = group.pricing.models.find(m => m.match === match);
        const entry = {
          match,
          input: Math.max(0, Number(body.input) || 0),
          output: Math.max(0, Number(body.output) || 0),
          cacheRead: Math.max(0, Number(body.cacheRead) || 0),
        };
        if (existing) Object.assign(existing, entry);
        else group.pricing.models.push(entry);
        writeJsonAtomic(configPath, current);
        performScan();
        return sendJson(res, 200, { ok: true, model: entry }, corsHeaders);
      } catch (err) {
        return sendJson(res, 400, { ok: false, error: err.message }, corsHeaders);
      }
    }

    if (pathname === '/api/sources') {
      const allowedParsers = ['generic-jsonl', 'kimi-code', 'claude-jsonl', 'codex-jsonl', 'antigravity-jsonl'];
      if (method === 'POST') {
        try {
          const rawBody = await readRequestBody(req, 8192);
          const body = JSON.parse(rawBody);
          const current = readJsonOptional(configPath, {});
          if (!Array.isArray(current.sources)) current.sources = [];

          // Toggle existing source enabled state
          if (body.id && body.toggleOnly) {
            const existing = current.sources.find(s => s.id === body.id);
            if (!existing) throw new Error('未找到该数据源');
            existing.enabled = Boolean(body.enabled);
            writeJsonAtomic(configPath, current);
            performScan();
            return sendJson(res, 200, { ok: true, source: existing }, corsHeaders);
          }

          const tool = String(body.tool || '').trim();
          const rootPath = String(body.root || '').trim();
          const filter = String(body.filter || '*.jsonl').trim() || '*.jsonl';
          const parser = allowedParsers.includes(body.parser) ? body.parser : 'generic-jsonl';
          if (!tool || !rootPath) throw new Error('工具名称和日志目录路径不能为空');
          const id = String(body.id || tool).toLowerCase().replace(/[^a-z0-9_-]+/g, '-').replace(/^-+|-+$/g, '') || `src-${Date.now()}`;
          if (current.sources.some(s => s.id === id)) throw new Error(`数据源 ID "${id}" 已存在`);

          const newSource = { id, tool, root: rootPath, filter, parser, enabled: true, optional: true, useProjectIndex: false };
          current.sources.push(newSource);
          writeJsonAtomic(configPath, current);
          performScan();
          return sendJson(res, 200, { ok: true, source: newSource }, corsHeaders);
        } catch (err) {
          return sendJson(res, 400, { ok: false, error: err.message }, corsHeaders);
        }
      }
      if (method === 'DELETE') {
        const id = urlObj.searchParams.get('id') || '';
        if (!id) return sendJson(res, 400, { ok: false, error: '缺少数据源 id' }, corsHeaders);
        const current = readJsonOptional(configPath, {});
        const before = (current.sources || []).length;
        current.sources = (current.sources || []).filter(s => s.id !== id);
        if (current.sources.length === before) return sendJson(res, 404, { ok: false, error: '未找到该数据源' }, corsHeaders);
        writeJsonAtomic(configPath, current);
        performScan();
        return sendJson(res, 200, { ok: true, removed: id }, corsHeaders);
      }
      return sendJson(res, 405, { ok: false, error: 'method not allowed' }, corsHeaders);
    }

    if (pathname === '/api/prepare') {
      const refresh = urlObj.searchParams.get('refresh') === '1';
      getApiData(refresh);
      return sendJson(res, 200, {
        ok: true,
        service: 'token-monitor',
        ready: Boolean(state.cache && !state.scanPending && !state.scanError),
        scanPending: state.scanPending,
        scanError: state.scanError,
        scanErrorCode: state.scanErrorCode,
      });
    }

    if (pathname === '/api/data') {
      const refresh = urlObj.searchParams.get('refresh') === '1';
      const d = getApiData(refresh);
      if (!d) {
        return sendJson(res, 503, {
          ok: false,
          error: state.scanError ? '扫描失败，请点击立即扫描重试' : '首次扫描进行中',
          scanPending: state.scanPending,
          scanErrorCode: state.scanErrorCode,
        });
      }
      const memMB = Math.round((process.memoryUsage().rss / (1024 * 1024)) * 10) / 10;
      const payload = {
        ...d,
        projectInsights: Array.isArray(d.projectInsights) ? d.projectInsights : [],
        scanPending: state.scanPending,
        scanQueued: false,
        scanStartedAt: state.scanPending ? state.scanStartedAt : '',
        scanRetryAt: '',
        scanError: state.scanError,
        scanErrorCode: state.scanErrorCode,
        scanErrorMessage: state.scanErrorMessage,
        scanFinishedAt: state.cacheTime ? new Date(state.cacheTime).toISOString() : '',
        scanDurationMs: state.scanDurationMs,
        scanTimings: { totalMs: state.scanDurationMs, engine: 'node-server-v2' },
        backupIntegrity: readJsonOptional(backupAuditPath, { status: 'never' }),
        resourceStats: {
          servicePid: process.pid,
          workerPid: null,
          serviceMemoryMB: memMB,
          workerMemoryMB: null,
          lastWorkerPeakMB: null,
          lastWorkerCpuSeconds: null,
        },
        uiVersion: getUiVersion(uiHtmlPath),
      };
      return sendJson(res, 200, payload);
    }

    if (pathname === '/api/quality') {
      if (method !== 'GET') return sendJson(res, 405, { ok: false, error: 'method not allowed' });
      const d = getApiData(false);
      if (!d || !d.quality) return sendJson(res, 503, { ok: false, error: '扫描数据尚未就绪' });
      return sendJson(res, 200, { ok: true, quality: d.quality, providerPlugins: d.providerPlugins });
    }

    if (pathname === '/api/archived') {
      if (method !== 'GET') return sendJson(res, 405, { ok: false, error: 'method not allowed' });
      return sendJson(res, 200, { ok: false, error: '归档统计尚未生成' });
    }

    if (pathname === '/api/export.csv') {
      const d = getApiData(false);
      if (!d) return sendJson(res, 503, { ok: false, error: '扫描进行中，请稍后重试' });
      const dimParam = urlObj.searchParams.get('dimension') || 'day';
      const dimension = ['day', 'model', 'project', 'tool'].includes(dimParam) ? dimParam : 'day';
      const redacted = urlObj.searchParams.get('redact') === '1';
      const map = dimension === 'model' ? d.byModel : dimension === 'project' ? d.byProject : dimension === 'tool' ? d.byTool : d.byDayAll;
      const label = dimension === 'day' ? 'date' : dimension;
      const lines = [`${label},input,output,cacheRead,cacheWrite,totalTokens,requests`];
      for (const k of Object.keys(map || {}).sort()) {
        let key = redacted && dimension === 'project' ? `project-${sha256Short(k)}` : k;
        key = key.replaceAll('"', '""');
        if (/[,"\r\n]/.test(key)) key = `"${key}"`;
        const r = map[k];
        lines.push(`${key},${r.input},${r.output},${r.cacheRead},${r.cacheWrite},${r.totalTokens},${r.requests}`);
      }
      const csvBuf = Buffer.concat([Buffer.from([0xef, 0xbb, 0xbf]), Buffer.from(lines.join('\r\n') + '\r\n', 'utf8')]);
      const suffix = redacted ? '-redacted' : '';
      res.writeHead(200, {
        'Content-Type': 'text/csv; charset=utf-8',
        'Cache-Control': 'no-store',
        'Content-Disposition': `attachment; filename="token-usage-${dimension}${suffix}.csv"`,
        'Content-Length': csvBuf.length,
      });
      return res.end(csvBuf);
    }

    if (pathname === '/api/export.json') {
      const d = getApiData(false);
      if (!d) return sendJson(res, 503, { ok: false, error: '扫描进行中，请稍后重试' });
      const redacted = urlObj.searchParams.get('redact') === '1';
      const out = redacted ? redactExportData(d) : d;
      const filename = redacted ? 'token-usage-redacted.json' : 'token-usage.json';
      return sendJson(res, 200, out, { 'Content-Disposition': `attachment; filename="${filename}"` });
    }

    if (pathname === '/api/day') {
      const date = urlObj.searchParams.get('date') || '';
      if (!/^\d{4}-\d{2}-\d{2}$/.test(date)) return sendJson(res, 400, { ok: false, error: '日期格式错误' });
      getApiData(false);
      return sendJson(res, 200, buildDayDetail(date, urlObj.searchParams.get('dimension'), urlObj.searchParams.get('value')));
    }

    if (pathname === '/api/range') {
      const dim = urlObj.searchParams.get('dimension') || '';
      const val = urlObj.searchParams.get('value') || '';
      if (!['model', 'project'].includes(dim) || !val) return sendJson(res, 400, { ok: false, error: '参数无效' });
      getApiData(false);
      return sendJson(res, 200, buildRangeDetail(dim, val));
    }

    if (pathname === '/api/history') {
      const h = readJsonOptional(historyPath, {});
      const list = Object.entries(h)
        .map(([date, v]) => ({
          date,
          tokens: Number(v?.tokens || 0),
          requests: Number(v?.requests || 0),
          costCny: Number(v?.costCny || 0),
          firstEstimateCostCny: Number(v?.firstEstimateCostCny ?? v?.costCny ?? 0),
          currentCostCny: Number(v?.currentCostCny ?? v?.costCny ?? 0),
          pricingVersions: Array.isArray(v?.pricingVersions) ? v.pricingVersions : [],
        }))
        .sort((a, b) => a.date.localeCompare(b.date));
      return sendJson(res, 200, list);
    }

    if (pathname === '/api/notes') {
      if (method !== 'POST') return sendJson(res, 405, { ok: false, error: 'method not allowed' });
      if (!/application\/json/i.test(String(req.headers['content-type'] || ''))) {
        return sendJson(res, 415, { ok: false, error: 'Content-Type 必须是 application/json' });
      }
      try {
        const rawBody = await readRequestBody(req, 10000);
        const parsed = JSON.parse(rawBody);
        const date = String(parsed?.date || '');
        if (!/^\d{4}-\d{2}-\d{2}$/.test(date)) return sendJson(res, 400, { ok: false, error: '日期格式错误' });
        let note = String(parsed?.note || '').trim();
        if (note.length > 200) note = note.slice(0, 200);
        const notes = readJsonOptional(notesPath, {});
        if (note) notes[date] = note;
        else delete notes[date];
        writeJsonAtomic(notesPath, notes);
        state.notes = notes;
        return sendJson(res, 200, { ok: true, date, note });
      } catch (err) {
        return sendJson(res, 400, { ok: false, error: err.message });
      }
    }

    if (pathname === '/api/session-analysis') {
      if (method !== 'GET') return sendJson(res, 405, { ok: false, error: 'method not allowed' });
      const id = urlObj.searchParams.get('id') || '';
      if (!id) return sendJson(res, 400, { ok: false, error: '缺少会话 id' });
      getApiData(false);
      const analysis = analyzeSessionFromLedger(ledgerPath, id);
      if (!analysis) return sendJson(res, 503, { ok: false, error: '事件账本尚未就绪' });
      return sendJson(res, 200, analysis);
    }

    if (pathname === '/api/session') {
      const id = urlObj.searchParams.get('id') || '';
      const rawLimit = Number(urlObj.searchParams.get('limit'));
      const limit = Number.isFinite(rawLimit) && rawLimit > 0 ? Math.min(200, Math.trunc(rawLimit)) : 20;
      getApiData(false);
      const matched = state.records
        .filter(r => id && r.session === id)
        .map(r => {
          const dt = r.ts > 0 ? new Date(r.ts) : null;
          const time = dt
            ? `${dt.getFullYear()}-${String(dt.getMonth() + 1).padStart(2, '0')}-${String(dt.getDate()).padStart(2, '0')} ${String(dt.getHours()).padStart(2, '0')}:${String(dt.getMinutes()).padStart(2, '0')}:${String(dt.getSeconds()).padStart(2, '0')}`
            : r.day;
          return { timestamp: r.ts || 0, time, model: r.model, input: r.input, output: r.output, cacheRead: r.cacheRead, cacheWrite: r.cacheWrite };
        })
        .sort((a, b) => b.timestamp - a.timestamp);
      const items = matched.slice(0, limit);
      return sendJson(res, 200, {
        sessionId: id,
        total: matched.length,
        shown: items.length,
        hasMore: matched.length > items.length,
        latestAt: matched.length ? matched[0].time : '',
        items,
      });
    }

    if (pathname === '/api/audit') {
      if (method !== 'GET') return sendJson(res, 405, { ok: false, error: 'method not allowed' });
      return sendJson(res, 200, { ok: true, audit: readJsonOptional(auditStatePath, null), backupIntegrity: readJsonOptional(backupAuditPath, null) });
    }

    if (pathname === '/api/observations') {
      if (method !== 'GET') return sendJson(res, 405, { ok: false, error: 'method not allowed' });
      let samples = 0;
      try {
        if (fs.existsSync(observationsPath)) {
          samples = fs.readFileSync(observationsPath, 'utf8').trim().split(/\r?\n/).filter(Boolean).length;
        }
      } catch { /* ignore */ }
      return sendJson(res, 200, { ok: true, trend: { samples } });
    }

    if (pathname === '/api/backups') {
      if (method !== 'GET') return sendJson(res, 405, { ok: false, error: 'method not allowed' });
      let items = [];
      try {
        if (fs.existsSync(backupsDir)) {
          items = fs.readdirSync(backupsDir, { withFileTypes: true })
            .filter(d => d.isDirectory() && d.name.startsWith('backup-'))
            .map(d => ({ name: d.name }))
            .sort((a, b) => b.name.localeCompare(a.name));
        }
      } catch { /* ignore */ }
      return sendJson(res, 200, { ok: true, backups: items });
    }

    return sendJson(res, 404, { ok: false, error: 'not found' });
  }

  return {
    state,
    performScan,
    handleRequest,
    close() {
      state.watcher?.close();
    },
  };
}

function parseCliArgs(argv) {
  const args = { port: 8640, config: '', appDir: DEFAULT_APP_DIR, idleExitMinutes: 30, noBrowser: true };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if ((a === '--port' || a === '-p') && argv[i + 1]) args.port = Number(argv[++i]) || 8640;
    else if (a === '--config' && argv[i + 1]) args.config = argv[++i];
    else if (a === '--app-dir' && argv[i + 1]) args.appDir = path.resolve(argv[++i]);
    else if (a === '--idle-exit' && argv[i + 1]) args.idleExitMinutes = Math.max(0, Number(argv[++i]) || 0);
    else if (a === '--no-browser') args.noBrowser = true;
  }
  return args;
}

function openBrowserUrl(url) {
  if (process.platform === 'win32') {
    spawn('cmd', ['/c', 'start', '', url], { detached: true, stdio: 'ignore' }).unref();
  }
}

function probeExistingHealth(port) {
  return new Promise(resolve => {
    const req = http.get({ host: '127.0.0.1', port, path: '/api/health', timeout: 1500 }, res => {
      const chunks = [];
      res.on('data', c => chunks.push(c));
      res.on('end', () => {
        try {
          const json = JSON.parse(Buffer.concat(chunks).toString('utf8'));
          resolve(json && json.ok && json.service === 'token-monitor' ? json : null);
        } catch {
          resolve(null);
        }
      });
    });
    req.on('error', () => resolve(null));
    req.on('timeout', () => { req.destroy(); resolve(null); });
  });
}

if (process.argv[1] && path.resolve(process.argv[1]) === __filename) {
  const args = parseCliArgs(process.argv.slice(2));
  const app = createMonitorApp(args);

  const server = http.createServer((req, res) => {
    Promise.resolve(app.handleRequest(req, res)).catch(err => {
      if (!res.headersSent) sendJson(res, 500, { ok: false, error: err.message });
    });
  });

  let idleTimer = null;
  let reconcileTimer = null;
  const logFile = path.join(args.appDir, 'data', 'monitor.log');
  const writeLog = msg => {
    try {
      const d = new Date();
      const ts = `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}-${String(d.getDate()).padStart(2, '0')} ${String(d.getHours()).padStart(2, '0')}:${String(d.getMinutes()).padStart(2, '0')}:${String(d.getSeconds()).padStart(2, '0')}`;
      fs.appendFileSync(logFile, `${ts} ${msg}\n`, 'utf8');
    } catch { /* ignore */ }
  };

  let shuttingDown = false;
  const shutdown = (reason = 'signal') => {
    if (shuttingDown) return;
    shuttingDown = true;
    if (idleTimer) clearInterval(idleTimer);
    if (reconcileTimer) clearInterval(reconcileTimer);
    app.close();
    writeLog(`server exit (${reason})`);
    server.close(() => process.exit(0));
  };
  process.on('SIGINT', () => shutdown('SIGINT'));
  process.on('SIGTERM', () => shutdown('SIGTERM'));

  server.on('error', async err => {
    if (err.code === 'EADDRINUSE') {
      const existing = await probeExistingHealth(args.port);
      const url = `http://127.0.0.1:${args.port}/`;
      if (existing) {
        const engine = existing.engine || 'PowerShell (MonitorServer.ps1)';
        console.error(`[Token Monitor] 端口 ${args.port} 已有实例运行中（引擎: ${engine}）。`);
        if (!existing.engine) {
          console.error('如需切换到 Node.js 引擎，请先关闭旧的 MonitorServer.ps1 进程（或使用 --port 8641 测试），再重新启动。');
        }
        if (!args.noBrowser) openBrowserUrl(url);
        process.exit(0);
      } else {
        console.error(`[Token Monitor] 端口 ${args.port} 已被其他程序占用，启动失败。`);
        process.exit(1);
      }
    }
    console.error(`[Token Monitor] 服务启动失败: ${err.message}`);
    process.exit(1);
  });

  server.listen(args.port, '127.0.0.1', () => {
    const url = `http://127.0.0.1:${args.port}/`;
    console.log(`Token Monitor (Node.js) listening on ${url}`);
    writeLog(`Token Monitor (Node.js) started on ${url} pid=${process.pid}`);

    // 仅在端口绑定成功后才执行首次扫描与文件写入，避免与旧实例冲突篡改 history.json / snapshot.json
    setImmediate(() => {
      app.performScan();
    });

    if (args.idleExitMinutes > 0) {
      idleTimer = setInterval(() => {
        const idleMs = Date.now() - app.state.lastRequestAt;
        if (idleMs >= args.idleExitMinutes * 60 * 1000 && !app.state.scanPending) {
          shutdown(`idle ${args.idleExitMinutes} min`);
        }
      }, 15000);
    }

    reconcileTimer = setInterval(() => {
      if (!app.state.scanPending) app.performScan();
    }, 300000);

    if (!args.noBrowser) openBrowserUrl(url);
  });
}
