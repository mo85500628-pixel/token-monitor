import crypto from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

export function toBool(value, fallback = false) {
  if (typeof value === 'boolean') return value;
  if (value === null || value === undefined || value === '') return fallback;
  if (typeof value === 'number') return value !== 0;
  const s = String(value).trim().toLowerCase();
  if (['true', '1', 'yes', 'on'].includes(s)) return true;
  if (['false', '0', 'no', 'off'].includes(s)) return false;
  return fallback;
}

export function toNumber(value, fallback = 0) {
  const n = Number(value);
  return Number.isFinite(n) ? n : fallback;
}

export function toInt(value, fallback = 0) {
  return Math.trunc(toNumber(value, fallback));
}

export function resolveSourceRoot(template, appDir) {
  const home = process.env.USERPROFILE || process.env.HOME || os.homedir();
  let expanded = String(template || '').replace(/%([^%]+)%/g, (_, name) => process.env[name] ?? '');
  expanded = expanded.replaceAll('{home}', home).replaceAll('{app}', appDir);
  if (path.isAbsolute(expanded)) return path.resolve(expanded);
  return path.resolve(appDir, expanded);
}

export function getDefaultSources() {
  return [
    { id: 'kimi-code', tool: 'Kimi Code', root: '{home}\\.kimi-code\\sessions', filter: 'wire.jsonl', parser: 'kimi-code', enabled: true, optional: false, useProjectIndex: true },
    { id: 'claude-code', tool: 'Claude Code', root: '{home}\\.claude\\projects', filter: '*.jsonl', parser: 'claude-jsonl', enabled: true, optional: true, useProjectIndex: false },
    { id: 'codex', tool: 'Codex', root: '{home}\\.codex\\sessions', filter: '*.jsonl', parser: 'codex-jsonl', enabled: true, optional: true, useProjectIndex: false },
    { id: 'antigravity', tool: 'Antigravity', root: '{home}\\.gemini\\antigravity\\brain', filter: 'transcript.jsonl', parser: 'antigravity-jsonl', enabled: true, optional: true, useProjectIndex: false },
  ];
}

function normalizeGroup(raw, isFallback = false) {
  const g = raw || {};
  const id = String(g.id || (isFallback ? 'unknown' : ''));
  return {
    id,
    providerId: String(g.providerId || id),
    label: String(g.label || (isFallback ? '未分类模型' : id)),
    plan: String(g.plan || (isFallback ? '未配置' : '')),
    enabled: toBool(g.enabled, true),
    match: Array.isArray(g.match) ? g.match.map(String).filter(Boolean) : [],
    quotaMonthlyTokens: toInt(g.quotaMonthlyTokens, 0),
    quotaKind: String(g.quotaKind || (isFallback ? 'unknown' : 'payg')),
    warnFraction: toNumber(g.warnFraction, 0.3333333333),
    trackCache: toBool(g.trackCache, !isFallback),
    cachePolicy: String(g.cachePolicy || (toBool(g.trackCache, !isFallback) ? 'track' : 'exclude')),
    currency: String(g.currency || 'CNY').toUpperCase(),
    memberFeeCny: toNumber(g.memberFeeCny, 0),
    notify: toBool(g.notify, false),
    pricing: g.pricing || { models: [], default: null },
  };
}

function normalizeProviderPlugin(raw, fallbackId = 'unknown', fallbackLabel = '未分类模型', fallbackGroupId = 'unknown') {
  const p = raw || {};
  const groups = Array.isArray(p.groupIds) ? p.groupIds.map(String).filter(Boolean) : [fallbackGroupId];
  const sources = Array.isArray(p.sourceIds) ? p.sourceIds.map(String).filter(Boolean) : [];
  return {
    id: String(p.id || fallbackId),
    label: String(p.label || fallbackLabel),
    enabled: toBool(p.enabled, true),
    groupIds: groups,
    sourceIds: sources,
    billingMode: String(p.billingMode || 'usage'),
    cachePolicy: String(p.cachePolicy || 'track'),
    pricingVersion: String(p.pricingVersion || ''),
  };
}

export function computeConfigPricingFingerprint(rawConfig) {
  const clone = structuredClone(rawConfig);
  for (const key of ['runtime', 'sources', 'priceUpdatedAt', 'priceEffectiveFrom', 'pricingVersion']) {
    delete clone[key];
  }
  return crypto.createHash('sha256').update(JSON.stringify(clone), 'utf8').digest('hex').toUpperCase();
}

export function loadMonitorConfig(configPath, appDir = path.dirname(configPath)) {
  const rawText = fs.readFileSync(configPath, 'utf8').replace(/^\uFEFF/, '');
  const raw = JSON.parse(rawText);
  const runtime = raw.runtime || {};
  const groups = Array.isArray(raw.groups) ? raw.groups.map(g => normalizeGroup(g, false)) : [];
  const fallbackGroup = normalizeGroup(raw.fallbackGroup, true);

  let providerPlugins = [];
  if (Array.isArray(raw.providerPlugins) && raw.providerPlugins.length > 0) {
    const seen = new Set();
    for (const p of raw.providerPlugins) {
      const normalized = normalizeProviderPlugin(p);
      if (!normalized.id) throw new Error('providerPlugins 中有插件缺少 id');
      if (seen.has(normalized.id)) throw new Error(`provider plugin id 重复: ${normalized.id}`);
      seen.add(normalized.id);
      providerPlugins.push(normalized);
    }
  } else {
    for (const g of groups) {
      if (!providerPlugins.some(p => p.id === g.providerId)) {
        providerPlugins.push(normalizeProviderPlugin({
          id: g.providerId,
          label: g.label,
          groupIds: [g.id],
          billingMode: g.quotaKind,
          cachePolicy: g.cachePolicy,
        }, g.providerId, g.label, g.id));
      }
    }
  }

  const rawSources = Array.isArray(raw.sources) && raw.sources.length > 0 ? raw.sources : getDefaultSources();
  const sources = rawSources.map(s => ({
    id: String(s.id || ''),
    tool: String(s.tool || ''),
    rootTemplate: String(s.root || ''),
    root: resolveSourceRoot(s.root || '', appDir),
    filter: String(s.filter || '*'),
    parser: String(s.parser || ''),
    enabled: toBool(s.enabled, true),
    optional: toBool(s.optional, false),
    useProjectIndex: toBool(s.useProjectIndex, false),
  }));

  const priceUpdatedAt = String(raw.priceUpdatedAt || '');
  const priceEffectiveFrom = String(raw.priceEffectiveFrom || priceUpdatedAt || '');
  const pricingVersion = String(raw.pricingVersion || '');
  const pricingFingerprint = computeConfigPricingFingerprint(raw);

  return {
    version: toInt(raw.version, 1),
    usdToCny: toNumber(raw.usdToCny, 7.1),
    primaryGroupId: String(raw.primaryGroupId || (groups[0]?.id || fallbackGroup.id)),
    priceUpdatedAt,
    priceEffectiveFrom,
    pricingVersion,
    pricingFingerprint,
    pricingHistoryMode: String(runtime.pricingHistoryMode || 'preserve-first'),
    backupRetention: toInt(runtime.backupRetention, 8),
    backupMirrorPath: String(runtime.backupMirrorPath || ''),
    staleDataWarningSeconds: toInt(runtime.staleDataWarningSeconds, 90),
    sourceChangeWatchEnabled: toBool(runtime.sourceChangeWatchEnabled, true),
    sourceChangeDebounceSeconds: toInt(runtime.sourceChangeDebounceSeconds, 10),
    sourceInventoryReconcileSeconds: toInt(runtime.sourceInventoryReconcileSeconds, 300),
    stateSaveIntervalSeconds: toInt(runtime.stateSaveIntervalSeconds, 60),
    stateCompactionEnabled: toBool(runtime.stateCompactionEnabled, true),
    stateArchivedRetentionDays: toInt(runtime.stateArchivedRetentionDays, 30),
    autoAuditEnabled: toBool(runtime.autoAuditEnabled, true),
    autoAuditIntervalHours: toInt(runtime.autoAuditIntervalHours, 168),
    autoAuditIdleSeconds: toInt(runtime.autoAuditIdleSeconds, 180),
    routerUsageCacheSeconds: toInt(runtime.routerUsageCacheSeconds, 120),
    anomalyDetection: {
      enabled: toBool(runtime.anomalyDetection?.enabled, true),
      windowDays: toInt(runtime.anomalyDetection?.windowDays, 14),
      warnRatio: toNumber(runtime.anomalyDetection?.warnRatio, 2.5),
      criticalRatio: toNumber(runtime.anomalyDetection?.criticalRatio, 4.0),
      burstTokens: toInt(runtime.anomalyDetection?.burstTokens, 0),
      dailyBudgetCny: toNumber(runtime.anomalyDetection?.dailyBudgetCny, 0),
      notify: toBool(runtime.anomalyDetection?.notify, true),
    },
    budgetPolicies: Array.isArray(runtime.budgetPolicies) ? runtime.budgetPolicies : [],
    sources,
    providerPlugins,
    groups,
    fallbackGroup,
    _groupCache: new Map(),
    _priceCache: new Map(),
  };
}
