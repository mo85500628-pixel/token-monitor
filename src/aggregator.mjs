import { calculateRecordPricing, getGroupPrice, getRecordGroup, round1, round2, round4 } from './pricing.mjs';
import { formatLocalDay } from './sources/kimi.mjs';
import { hashRecord } from './ledger.mjs';

function newRec() {
  return { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, requests: 0, trackedInput: 0, trackedRead: 0, trackedWrite: 0 };
}

function addRec(target, rec, trackCache) {
  target.input += rec.input;
  target.output += rec.output;
  target.cacheRead += rec.cacheRead;
  target.cacheWrite += rec.cacheWrite;
  target.requests += 1;
  if (trackCache) {
    target.trackedInput += rec.input;
    target.trackedRead += rec.cacheRead;
    target.trackedWrite += rec.cacheWrite;
  }
}

function addMapRec(map, key, rec, trackCache) {
  let entry = map.get(key);
  if (!entry) {
    entry = newRec();
    map.set(key, entry);
  }
  addRec(entry, rec, trackCache);
}

function recToObj(rec) {
  const totIn = rec.input + rec.cacheRead + rec.cacheWrite;
  const trackedIn = rec.trackedInput + rec.trackedRead + rec.trackedWrite;
  return {
    input: rec.input,
    output: rec.output,
    cacheRead: rec.cacheRead,
    cacheWrite: rec.cacheWrite,
    requests: rec.requests,
    totalTokens: totIn + rec.output,
    cacheHitRate: trackedIn > 0 ? round1((100 * rec.trackedRead) / trackedIn) : 0,
    cacheTracked: trackedIn > 0,
  };
}

function addNestedNumber(map, k1, k2, delta) {
  let inner = map.get(k1);
  if (!inner) {
    inner = new Map();
    map.set(k1, inner);
  }
  inner.set(k2, (inner.get(k2) || 0) + delta);
}

function buildHeatRows(heatDays, tokenMap, costMap, reqMap) {
  const totals = [];
  for (const [key, dayMap] of tokenMap.entries()) {
    let s = 0;
    for (const v of dayMap.values()) s += v;
    totals.push({ key, total: s });
  }
  totals.sort((a, b) => b.total - a.total);
  const top = totals.slice(0, 6);
  const topKeys = new Set(top.map(x => x.key));
  const rows = [];

  for (const item of top) {
    const tMap = tokenMap.get(item.key);
    const cMap = costMap.get(item.key);
    const rMap = reqMap.get(item.key);
    const values = [];
    const costs = [];
    const requests = [];
    for (const h of heatDays) {
      values.push(tMap?.get(h.day) || 0);
      costs.push(round2(cMap?.get(h.day) || 0));
      requests.push(rMap?.get(h.day) || 0);
    }
    rows.push({ name: item.key, members: [item.key], total: item.total, values, costs, requests });
  }

  if (totals.length > topKeys.size) {
    const otherMembers = totals.filter(x => !topKeys.has(x.key)).map(x => x.key);
    const values = [];
    const costs = [];
    const requests = [];
    let sumAll = 0;
    for (const h of heatDays) {
      let sum = 0;
      let csum = 0;
      let rsum = 0;
      for (const key of otherMembers) {
        sum += tokenMap.get(key)?.get(h.day) || 0;
        csum += costMap.get(key)?.get(h.day) || 0;
        rsum += reqMap.get(key)?.get(h.day) || 0;
      }
      values.push(sum);
      costs.push(round2(csum));
      requests.push(rsum);
      sumAll += sum;
    }
    rows.push({ name: '其他', members: otherMembers, total: sumAll, values, costs, requests });
  }

  return rows;
}

function computeAnomaly(heatDays, settings) {
  const window = settings.windowDays;
  const enabled = settings.enabled;
  const warnRatio = settings.warnRatio;
  const criticalRatio = settings.criticalRatio;
  const burstTokens = settings.burstTokens;
  const dailyBudget = settings.dailyBudgetCny;
  const today = heatDays.length ? heatDays[heatDays.length - 1] : null;
  const baseline = [];
  if (heatDays.length > 1) {
    const start = Math.max(0, heatDays.length - 1 - window);
    for (let i = start; i < heatDays.length - 1; i++) {
      const v = Number(heatDays[i]?.tokens || 0);
      if (v > 0 && Number.isFinite(v)) baseline.push(v);
    }
  }
  const sorted = baseline.sort((a, b) => a - b);
  const median = sorted.length ? sorted[Math.floor((sorted.length - 1) / 2)] : 0;
  const p90Index = sorted.length ? Math.min(sorted.length - 1, Math.ceil(0.9 * (sorted.length - 1))) : 0;
  const p90 = sorted.length ? sorted[p90Index] : 0;
  const todayTokens = Number(today?.tokens || 0);
  const todayRequests = Number(today?.requests || 0);
  const todayCost = Number(today?.costCny || 0);
  const ratio = median > 0 ? todayTokens / median : 0;
  const budgetRatio = dailyBudget > 0 ? todayCost / dailyBudget : 0;

  let severity = 'normal';
  const reasons = [];
  if (!enabled) {
    severity = 'disabled';
  } else if (todayTokens > 0) {
    if (ratio >= criticalRatio) {
      severity = 'critical';
      reasons.push(`Tokens 达到历史中位数 ${round1(ratio)} 倍`);
    } else if (ratio >= warnRatio) {
      severity = 'warning';
      reasons.push(`Tokens 达到历史中位数 ${round1(ratio)} 倍`);
    }
    if (p90 > 0 && todayTokens > p90) reasons.push('超过历史 P90');
    if (burstTokens > 0 && todayTokens >= burstTokens) {
      severity = severity === 'critical' ? 'critical' : 'warning';
      reasons.push(`超过单日阈值 ${Math.round(burstTokens)} Tokens`);
    }
    if (dailyBudget > 0 && todayCost >= dailyBudget) {
      severity = 'critical';
      reasons.push(`费用达到日预算 ${round2(todayCost)} / ${round2(dailyBudget)} 元`);
    } else if (dailyBudget > 0 && todayCost >= dailyBudget * 0.8) {
      if (severity === 'normal') severity = 'warning';
      reasons.push('费用接近日预算');
    }
  }

  return {
    enabled,
    isAnomaly: severity === 'warning' || severity === 'critical',
    today: today?.day || '',
    todayTokens: Math.trunc(todayTokens),
    todayRequests: Math.trunc(todayRequests),
    todayCostCny: round2(todayCost),
    baselineDays: sorted.length,
    baselineMedian: Math.trunc(median),
    baselineP90: Math.trunc(p90),
    ratio: round2(ratio),
    budgetRatio: round2(budgetRatio),
    severity,
    reasons,
    config: { windowDays: window, warnRatio, criticalRatio, burstTokens, dailyBudgetCny: dailyBudget },
  };
}

function evaluateBudgets(records, cfg, today) {
  const policies = (cfg.budgetPolicies || []).filter(p => p && (Number(p.dailyTokenLimit) > 0 || Number(p.dailyCostLimitCny) > 0));
  if (!policies.length) return [];
  const rows = records.filter(r => !today || r.day === today);
  return policies.map(policy => {
    const id = String(policy.id || 'budget');
    const scope = String(policy.scope || 'global');
    const match = String(policy.match || '');
    const selected = rows.filter(r => {
      if (scope === 'global' || !match) return true;
      if (scope === 'model') return r.model === match;
      if (scope === 'project') return r.project === match;
      if (scope === 'session') return r.session === match;
      if (scope === 'provider') {
        const g = getRecordGroup(cfg, r.model);
        return g.providerId === match || g.id === match;
      }
      return false;
    });
    let tokens = 0;
    let cost = 0;
    for (const r of selected) {
      tokens += r.input + r.output + r.cacheRead + r.cacheWrite;
      const g = getRecordGroup(cfg, r.model);
      cost += calculateRecordPricing(cfg, g, r).cny;
    }
    const tokenLimit = Math.trunc(Number(policy.dailyTokenLimit) || 0);
    const costLimit = Number(policy.dailyCostLimitCny) || 0;
    const warnFraction = Number(policy.warnFraction ?? 0.8);
    const tokenRatio = tokenLimit > 0 ? tokens / tokenLimit : 0;
    const costRatio = costLimit > 0 ? cost / costLimit : 0;
    const ratio = Math.max(tokenRatio, costRatio);
    const status = ratio >= 1 ? 'critical' : (ratio >= warnFraction ? 'warning' : 'normal');
    return {
      id, scope, match, today, tokens, costCny: round2(cost), requests: selected.length,
      tokenLimit, costLimitCny: costLimit, warnFraction,
      tokenRatio: Math.round(tokenRatio * 1000) / 1000,
      costRatio: Math.round(costRatio * 1000) / 1000,
      status,
      notify: policy.notify !== false,
    };
  });
}

function buildRecommendations(byModelObj, cfg) {
  const opportunities = [];
  const options = [];
  for (const [name, record] of Object.entries(byModelObj)) {
    const tokens = Number(record.totalTokens || 0);
    if (tokens <= 0) continue;
    const group = getRecordGroup(cfg, name);
    const price = getGroupPrice(cfg, group, name);
    if (record.cacheTracked === true && record.cacheRead > 0 && record.cacheHitRate < 50) {
      opportunities.push({ type: 'cache', model: name, severity: 'warning', detail: 'cache hit rate below 50 percent', tokens });
    }
    if (!price) {
      opportunities.push({ type: 'pricing', model: name, severity: 'warning', detail: 'model has no configured price', tokens });
    }
  }
  for (const group of cfg.groups) {
    for (const modelPrice of Array.isArray(group.pricing?.models) ? group.pricing.models : []) {
      const inputPrice = Number(modelPrice?.input || 0);
      const outputPrice = Number(modelPrice?.output || 0);
      if (inputPrice <= 0 && outputPrice <= 0) continue;
      const factor = group.currency === 'USD' ? cfg.usdToCny : 1;
      const average = ((inputPrice + outputPrice) / 2) * factor;
      options.push({ group: group.label, model: String(modelPrice.match || ''), estimatedCnyPerMillion: round4(average), currency: group.currency });
    }
  }
  options.sort((a, b) => a.estimatedCnyPerMillion - b.estimatedCnyPerMillion);
  opportunities.sort((a, b) => b.tokens - a.tokens);
  return {
    generatedAt: new Date().toISOString(),
    opportunities: opportunities.slice(0, 12),
    cheapestOptions: options.slice(0, 12),
    note: 'price options are advisory only',
  };
}

function buildProjectInsights(records, projectDayCost) {
  const projects = new Map();
  for (const r of records) {
    const project = r.project || '(未关联项目)';
    let entry = projects.get(project);
    if (!entry) {
      entry = { tokens: 0, requests: 0, sessions: new Set(), models: new Set(), lastDay: '' };
      projects.set(project, entry);
    }
    entry.tokens += r.input + r.output + r.cacheRead + r.cacheWrite;
    entry.requests++;
    if (r.session) entry.sessions.add(r.session);
    if (r.model) entry.models.add(r.model);
    if (r.day && r.day > entry.lastDay) entry.lastDay = r.day;
  }
  const out = [];
  for (const [name, v] of projects.entries()) {
    let costCny = 0;
    const costMap = projectDayCost.get(name);
    if (costMap) {
      for (const c of costMap.values()) costCny += c;
    }
    out.push({
      name,
      tokens: v.tokens,
      requests: v.requests,
      costCny: round2(costCny),
      sessions: v.sessions.size,
      models: v.models.size,
      lastDay: v.lastDay,
    });
  }
  out.sort((a, b) => b.tokens - a.tokens);
  return out;
}

function buildAnomalySessions(records) {
  const groups = new Map();
  for (const r of records) {
    const session = r.session;
    if (!session) continue;
    const tokens = r.input + r.output + r.cacheRead + r.cacheWrite;
    let entry = groups.get(session);
    if (!entry) {
      entry = { total: 0, requests: 0, maxTokens: 0, maxAt: '', maxModel: '', cacheDrop: false };
      groups.set(session, entry);
    }
    entry.total += tokens;
    entry.requests++;
    if (tokens > entry.maxTokens) {
      entry.maxTokens = tokens;
      entry.maxModel = String(r.model || '');
      entry.maxAt = r.ts > 0 ? new Date(r.ts).toISOString() : String(r.day || '');
    }
    if (tokens >= 100000 && r.cacheRead === 0) entry.cacheDrop = true;
  }
  const result = [];
  for (const [session, entry] of groups.entries()) {
    if (entry.requests <= 0) continue;
    const average = entry.total / entry.requests;
    const ratio = average > 0 ? entry.maxTokens / average : 0;
    const reasons = [];
    if (ratio >= 3.0 && entry.maxTokens >= 100000) {
      reasons.push(`单次请求达到会话平均值的 ${round1(ratio)} 倍`);
    }
    if (entry.cacheDrop) reasons.push('大上下文请求没有缓存读取');
    if (reasons.length === 0) continue;
    const severity = (ratio >= 4.0 || entry.maxTokens >= 500000) ? 'critical' : 'warning';
    result.push({
      session,
      requests: entry.requests,
      totalTokens: entry.total,
      averageTokens: Math.round(average),
      maxTokens: entry.maxTokens,
      maxAt: entry.maxAt,
      maxModel: entry.maxModel,
      ratio: round1(ratio),
      severity,
      reasons,
    });
  }
  result.sort((a, b) => {
    const sevDiff = (b.severity === 'critical' ? 1 : 0) - (a.severity === 'critical' ? 1 : 0);
    return sevDiff !== 0 ? sevDiff : b.maxTokens - a.maxTokens;
  });
  return result.slice(0, 10);
}

export function aggregateSnapshot({
  cfg,
  records,
  diagnostics,
  sessionMeta,
  filesSeenCount,
  reusedFiles,
  rebuiltFiles,
  notes = {},
  ui = {},
  router = null,
  firstCostMap = null,
  includeAllToolsInQuota = false,
  now = new Date(),
}) {
  const today = formatLocalDay(now);
  const month = today.slice(0, 7);
  const total = newRec();
  const byTool = new Map();
  const byModel = new Map();
  const byDay = new Map();
  const bySession = new Map();
  const byProject = new Map();

  const dayTokens = new Map();
  const dayRequests = new Map();
  const dayCost = new Map();
  const dayCurrentCost = new Map();
  const dayFirstCost = new Map();
  const dayModelTokens = new Map();
  const projectDay = new Map();
  const modelDay = new Map();
  const projectDayCost = new Map();
  const modelDayCost = new Map();
  const projectDayRequests = new Map();
  const modelDayRequests = new Map();
  const hourDay = new Map();
  const groupsMap = new Map();
  const monthGroups = new Map();

  let cacheSavingCny = 0;
  let currentCostCny = 0;
  let firstEstimateCny = 0;

  const modelInfoCache = new Map();

  for (const r of records) {
    const tokens = r.input + r.output + r.cacheRead + r.cacheWrite;
    const model = String(r.model || '');
    let info = modelInfoCache.get(model);
    if (!info) {
      const group = model ? getRecordGroup(cfg, model) : null;
      const price = group ? getGroupPrice(cfg, group, model) : null;
      info = { group, price, trackCache: Boolean(group && group.trackCache) };
      modelInfoCache.set(model, info);
    }

    const { group, price, trackCache } = info;
    addRec(total, r, trackCache);
    addMapRec(byTool, r.tool, r, trackCache);
    addMapRec(bySession, r.session, r, trackCache);
    const projectName = r.project || '(未关联项目)';
    addMapRec(byProject, projectName, r, trackCache);
    if (model) addMapRec(byModel, model, r, trackCache);
    addMapRec(byDay, r.day || '', r, trackCache);

    let pricedResult = null;
    if (group) {
      pricedResult = calculateRecordPricing(cfg, group, r, price);
      if (firstCostMap && cfg.pricingHistoryMode === 'preserve-first') {
        const h = r.eventHash || hashRecord(r);
        r.eventHash = h;
        const savedFirst = firstCostMap.get(h);
        if (savedFirst !== undefined) {
          pricedResult.firstCostCny = savedFirst;
          pricedResult.cny = savedFirst;
          pricedResult.cost = group.currency === 'USD' && cfg.usdToCny > 0 ? savedFirst / cfg.usdToCny : savedFirst;
        }
      }
      r.firstCostCny = pricedResult.firstCostCny;
      currentCostCny += pricedResult.currentCostCny;
      firstEstimateCny += pricedResult.firstCostCny;
      cacheSavingCny += pricedResult.cacheSavingCny;

      let gEntry = groupsMap.get(group.id);
      if (!gEntry) {
        gEntry = { id: group.id, label: group.label, currency: group.currency, requests: 0, cost: 0, cny: 0, unpriced: new Set() };
        groupsMap.set(group.id, gEntry);
      }
      gEntry.requests++;
      gEntry.cost += pricedResult.cost;
      gEntry.cny += pricedResult.cny;
      if (!pricedResult.priced) gEntry.unpriced.add(model);

      if ((includeAllToolsInQuota || r.tool === 'Kimi Code') && /^\d{4}-\d{2}-\d{2}/.test(r.day || '')) {
        const mKey = r.day.slice(0, 7);
        let mMap = monthGroups.get(mKey);
        if (!mMap) { mMap = new Map(); monthGroups.set(mKey, mMap); }
        let mg = mMap.get(group.id);
        if (!mg) {
          mg = { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, requests: 0, cost: 0, cny: 0, unpriced: new Set() };
          mMap.set(group.id, mg);
        }
        mg.input += r.input;
        mg.output += r.output;
        mg.cacheRead += r.cacheRead;
        mg.cacheWrite += r.cacheWrite;
        mg.requests++;
        mg.cost += pricedResult.cost;
        mg.cny += pricedResult.cny;
        if (!pricedResult.priced) mg.unpriced.add(model);
      }
    }

    if (!r.day) continue;
    const day = r.day;
    const mName = model || '(unknown)';
    dayTokens.set(day, (dayTokens.get(day) || 0) + tokens);
    dayRequests.set(day, (dayRequests.get(day) || 0) + 1);
    addNestedNumber(projectDay, projectName, day, tokens);
    addNestedNumber(modelDay, mName, day, tokens);
    addNestedNumber(projectDayRequests, projectName, day, 1);
    addNestedNumber(modelDayRequests, mName, day, 1);

    if (pricedResult) {
      dayCost.set(day, (dayCost.get(day) || 0) + pricedResult.cny);
      dayCurrentCost.set(day, (dayCurrentCost.get(day) || 0) + pricedResult.currentCostCny);
      dayFirstCost.set(day, (dayFirstCost.get(day) || 0) + pricedResult.firstCostCny);
      addNestedNumber(dayModelTokens, day, model, tokens);
      addNestedNumber(projectDayCost, projectName, day, pricedResult.cny);
      addNestedNumber(modelDayCost, mName, day, pricedResult.cny);
    }

    if (r.hour) {
      addNestedNumber(hourDay, day, r.hour, tokens);
    }
  }

  const todayRec = byDay.get(today) || newRec();
  const todayHours = new Array(24).fill(0);
  const todayHourMap = hourDay.get(today);
  if (todayHourMap) {
    for (const [h, v] of todayHourMap.entries()) {
      const idx = Number(h);
      if (idx >= 0 && idx < 24) todayHours[idx] = v;
    }
  }

  const startOfToday = new Date(now.getFullYear(), now.getMonth(), now.getDate());
  const days = [];
  for (let i = 29; i >= 0; i--) {
    const dt = new Date(startOfToday);
    dt.setDate(dt.getDate() - i);
    const d = formatLocalDay(dt);
    const rec = byDay.get(d);
    days.push({ day: d, total: rec ? (rec.input + rec.output + rec.cacheRead + rec.cacheWrite) : 0 });
  }

  const heatHours = Array.from({ length: 7 }, () => new Array(24).fill(0));
  const hourCutoff = new Date(startOfToday);
  hourCutoff.setDate(hourCutoff.getDate() - 27);
  for (const [dayStr, hMap] of hourDay.entries()) {
    const m = /^(\d{4})-(\d{2})-(\d{2})$/.exec(dayStr);
    if (!m) continue;
    const dt = new Date(Number(m[1]), Number(m[2]) - 1, Number(m[3]));
    if (dt < hourCutoff) continue;
    const wd = (dt.getDay() + 6) % 7;
    for (const [h, v] of hMap.entries()) {
      const idx = Number(h);
      if (idx >= 0 && idx < 24) heatHours[wd][idx] += v;
    }
  }

  const activeDayCost = cfg.pricingHistoryMode === 'preserve-first' ? dayFirstCost : dayCurrentCost;
  const heatDays = [];
  for (let i = 181; i >= 0; i--) {
    const dt = new Date(startOfToday);
    dt.setDate(dt.getDate() - i);
    const d = formatLocalDay(dt);
    let mainModel = '';
    let best = -1;
    const mMap = dayModelTokens.get(d);
    if (mMap) {
      for (const [k, v] of mMap.entries()) {
        if (v > best || (v === best && mainModel && k < mainModel)) {
          best = v;
          mainModel = k;
        }
      }
    }
    heatDays.push({
      day: d,
      tokens: dayTokens.get(d) || 0,
      requests: dayRequests.get(d) || 0,
      costCny: round2(activeDayCost.get(d) || 0),
      mainModel,
      note: String(notes[d] || ''),
    });
  }

  const projectRows = buildHeatRows(heatDays, projectDay, projectDayCost, projectDayRequests);
  const modelRows = buildHeatRows(heatDays, modelDay, modelDayCost, modelDayRequests);

  let totalValueCny = 0;
  const costByGroup = [...groupsMap.values()]
    .sort((a, b) => a.id.localeCompare(b.id))
    .map(g => {
      totalValueCny += g.cny;
      return {
        id: g.id,
        label: g.label,
        currency: g.currency,
        cost: round4(g.cost),
        cny: round2(g.cny),
        unpricedModels: [...g.unpriced].sort(),
      };
    });

  const byToolObj = {};
  for (const [k, v] of byTool.entries()) byToolObj[k] = recToObj(v);
  const byModelObj = {};
  for (const [k, v] of byModel.entries()) byModelObj[k] = recToObj(v);
  const byProjectObj = {};
  for (const [k, v] of byProject.entries()) byProjectObj[k] = recToObj(v);
  const byDayAllObj = {};
  for (const [k, v] of byDay.entries()) byDayAllObj[k] = recToObj(v);

  const bySessionObj = {};
  const topSessions = [...bySession.entries()]
    .sort((a, b) => {
      const diff = (b[1].input + b[1].output + b[1].cacheRead) - (a[1].input + a[1].output + a[1].cacheRead);
      return diff !== 0 ? diff : a[0].localeCompare(b[0]);
    })
    .slice(0, 15);
  for (const [k, v] of topSessions) bySessionObj[k] = recToObj(v);

  // Quality
  const ignoredSet = new Set(Array.isArray(ui.ignoredUnpricedModels) ? ui.ignoredUnpricedModels.map(String) : []);
  const unknownModels = new Set();
  const unpricedModels = new Set();
  const ignoredModels = new Set();
  const cacheUnsupportedModels = new Set();
  let allModelTokens = 0;
  let pricedModelTokens = 0;

  for (const [modelName, modelRec] of Object.entries(byModelObj)) {
    if (modelRec.totalTokens <= 0) continue;
    allModelTokens += modelRec.totalTokens;
    const g = getRecordGroup(cfg, modelName);
    const isUnpriced = costByGroup.some(cg => cg.unpricedModels.includes(modelName));
    if (ignoredSet.has(modelName)) ignoredModels.add(modelName);
    else if (isUnpriced) unpricedModels.add(modelName);
    else pricedModelTokens += modelRec.totalTokens;
    if (g.id === cfg.fallbackGroup.id) unknownModels.add(modelName);
    if (modelRec.cacheTracked === false) cacheUnsupportedModels.add(modelName);
  }

  const invalidRecords = diagnostics.reduce((s, d) => s + (Number(d.invalidRecords) || 0), 0);
  const sourceFailures = diagnostics.reduce((s, d) => s + (Number(d.failedFiles) || 0), 0);
  const sourceProblemCount = diagnostics.filter(d => d.status === 'partial' || d.status === 'error' || d.failedFiles > 0 || d.invalidRecords > 0).length;
  const coverage = allModelTokens > 0 ? round1((100 * pricedModelTokens) / allModelTokens) : null;
  let qualityScore = 100;
  if (sourceFailures > 0) qualityScore -= Math.min(30, sourceFailures * 5);
  if (invalidRecords > 0) qualityScore -= Math.min(25, invalidRecords);
  if (unknownModels.size > 0) qualityScore -= Math.min(20, unknownModels.size * 3);
  if (coverage !== null && coverage < 100) qualityScore -= Math.min(25, Math.ceil((100 - coverage) / 4));
  qualityScore = Math.max(0, Math.min(100, qualityScore));
  const qualityStatus = qualityScore >= 90 ? 'good' : (qualityScore >= 70 ? 'warning' : 'critical');
  const quality = {
    score: qualityScore,
    status: qualityStatus,
    records: records.length,
    files: filesSeenCount,
    sourceFailures,
    invalidRecords,
    sourceProblemCount,
    totalModelTokens: allModelTokens,
    pricedModelTokens,
    pricedCoverage: coverage,
    unknownModels: [...unknownModels],
    unpricedModels: [...unpricedModels],
    ignoredModels: [...ignoredModels],
    cacheUnsupportedModels: [...cacheUnsupportedModels],
    checks: [
      { id: 'sources', label: '来源完整性', status: sourceFailures === 0 ? 'pass' : 'warn', value: `${sourceFailures} 个文件失败` },
      { id: 'records', label: '记录解析', status: invalidRecords === 0 ? 'pass' : 'warn', value: `${invalidRecords} 条异常记录` },
      { id: 'pricing', label: '价格覆盖', status: coverage === null || coverage >= 95 ? 'pass' : (coverage >= 70 ? 'warn' : 'fail'), value: coverage === null ? '暂无模型用量' : `${coverage}% Tokens` },
      { id: 'models', label: '模型归类', status: unknownModels.size === 0 ? 'pass' : 'warn', value: `${unknownModels.size} 个未归类` },
      { id: 'cache', label: '缓存可观测性', status: cacheUnsupportedModels.size === 0 ? 'pass' : 'info', value: `${cacheUnsupportedModels.size} 个模型未上报缓存` },
    ],
  };

  // Quota
  const curMonthMap = monthGroups.get(month) || new Map();
  const orderedGroups = [];
  const seenGroup = new Set();
  for (const g of cfg.groups) {
    if (!seenGroup.has(g.id)) { seenGroup.add(g.id); orderedGroups.push(g); }
  }
  if (!seenGroup.has(cfg.fallbackGroup.id)) orderedGroups.push(cfg.fallbackGroup);

  const providers = [];
  let totalUsed = 0;
  let totalQuota = 0;
  let valueCny = 0;
  for (const g of orderedGroups) {
    const st = curMonthMap.get(g.id);
    const used = st ? (st.input + st.output + st.cacheRead + st.cacheWrite) : 0;
    const isFallback = g.id === cfg.fallbackGroup.id;
    if (isFallback && used === 0 && cfg.primaryGroupId !== g.id) continue;
    const req = st ? st.requests : 0;
    const cost = st ? st.cost : 0;
    const cny = st ? st.cny : 0;
    const unpriced = st ? [...st.unpriced].sort() : [];
    const q = g.quotaMonthlyTokens;
    const pct = q > 0 ? round2((100 * used) / q) : null;
    const warnAt = Math.round(q * g.warnFraction);
    const over = q > 0 ? used >= warnAt : false;
    const payback = g.memberFeeCny > 0 ? round2(cny / g.memberFeeCny) : null;
    providers.push({
      id: g.id, label: g.label, plan: g.plan, kind: g.quotaKind,
      used, quota: q, usedPercent: pct, warnThreshold: warnAt, overWarn: over,
      requests: req, cost: round4(cost), costCny: round2(cny),
      currency: g.currency, payback, memberFeeCny: g.memberFeeCny,
      unpricedModels: unpriced,
    });
    totalUsed += used;
    if (q > 0) totalQuota += q;
    valueCny += cny;
  }

  let primary = providers.find(p => p.id === cfg.primaryGroupId) || providers.find(p => p.quota > 0) || providers[0] || null;
  const quota = {
    month,
    plan: primary ? primary.plan : '',
    monthlyQuota: primary ? primary.quota : 0,
    warnThreshold: primary ? primary.warnThreshold : 0,
    used: primary ? primary.used : 0,
    usedPercent: primary && primary.usedPercent !== null ? primary.usedPercent : 0,
    overWarn: primary ? Boolean(primary.overWarn) : false,
    valueCny: round2(valueCny),
    memberFeeCny: primary ? primary.memberFeeCny : 0,
    payback: primary && primary.payback !== null ? primary.payback : 0,
    totalUsed,
    totalQuota,
    totalPercent: totalQuota > 0 ? round2((100 * totalUsed) / totalQuota) : null,
    usdToCny: cfg.usdToCny,
    providers,
  };
  if (primary && primary.quota > 0) {
    const elapsed = now.getDate();
    const dim = new Date(now.getFullYear(), now.getMonth() + 1, 0).getDate();
    const avg = elapsed > 0 ? primary.used / elapsed : 0;
    const projected = avg * dim;
    const daysLeft = avg > 0 ? Math.max(0, Math.floor((primary.quota - primary.used) / avg)) : null;
    quota.runway = {
      dayOfMonth: elapsed,
      daysInMonth: dim,
      avgPerDay: Math.round(avg),
      projectedUsed: Math.round(projected),
      daysToQuota: daysLeft,
    };
  }

  const generatedAt = `${today} ${String(now.getHours()).padStart(2, '0')}:${String(now.getMinutes()).padStart(2, '0')}:${String(now.getSeconds()).padStart(2, '0')}`;

  return {
    generatedAt,
    today,
    totals: recToObj(total),
    todayTotals: recToObj(todayRec),
    estimatedCostCny: round2(totalValueCny),
    estimatedCostCurrentCny: round2(currentCostCny),
    estimatedCostFirstCny: round2(firstEstimateCny),
    cacheSavingsCny: round2(cacheSavingCny),
    anomaly: computeAnomaly(heatDays, cfg.anomalyDetection),
    budget: evaluateBudgets(records, cfg, today),
    providerPlugins: cfg.providerPlugins,
    pricing: {
      updatedAt: cfg.priceUpdatedAt,
      effectiveFrom: cfg.priceEffectiveFrom,
      version: cfg.pricingVersion,
      mode: cfg.pricingHistoryMode,
    },
    backupPolicy: { retention: cfg.backupRetention, mirrorEnabled: Boolean(cfg.backupMirrorPath) },
    usdToCny: cfg.usdToCny,
    costByGroup,
    configError: null,
    diagnostics: {
      engine: 'node-scanner-v1',
      sourceFiles: filesSeenCount,
      records: records.length,
      sources: diagnostics,
      rebuiltFiles,
      reusedFiles,
    },
    byTool: byToolObj,
    byModel: byModelObj,
    bySession: bySessionObj,
    byProject: byProjectObj,
    byDayAll: byDayAllObj,
    days,
    heatmap: { days: heatDays, hours: heatHours, hourDays: 28, dayDays: 182, projectRows, modelRows },
    notes,
    ui,
    todayHours,
    quota,
    router,
    projectInsights: buildProjectInsights(records, projectDayCost),
    anomalySessions: buildAnomalySessions(records),
    sessionMeta,
    recommendations: buildRecommendations(byModelObj, cfg),
    quality,
  };
}
