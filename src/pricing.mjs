import { toBool, toNumber } from './config.mjs';

export function getRecordGroup(cfg, model) {
  const m = String(model || '');
  if (cfg._groupCache.has(m)) return cfg._groupCache.get(m);

  const lowerM = m.toLowerCase();
  let best = null;
  let bestLen = -1;
  for (const g of cfg.groups) {
    if (g.enabled === false) continue;
    const plugin = cfg.providerPlugins.find(p => p.id === g.providerId);
    if (plugin && plugin.enabled === false) continue;
    for (const pattern of g.match) {
      const s = String(pattern || '');
      if (s.length > 0 && s.length > bestLen && lowerM.includes(s.toLowerCase())) {
        best = g;
        bestLen = s.length;
      }
    }
  }
  const result = best || cfg.fallbackGroup;
  cfg._groupCache.set(m, result);
  return result;
}

export function getGroupPrice(cfg, group, model) {
  const m = String(model || '');
  const key = `${group.id}|${m}`;
  if (cfg._priceCache.has(key)) return cfg._priceCache.get(key);

  const pricing = group.pricing;
  let result = null;
  if (pricing) {
    const lowerM = m.toLowerCase();
    let best = null;
    let bestLen = -1;
    for (const entry of Array.isArray(pricing.models) ? pricing.models : []) {
      const s = String(entry?.match || '');
      if (s.length > 0 && s.length > bestLen && lowerM.includes(s.toLowerCase())) {
        best = entry;
        bestLen = s.length;
      }
    }
    if (best) {
      result = best;
    } else if (pricing.default != null) {
      result = pricing.default;
    } else if (pricing.peak != null || pricing.offpeak != null) {
      result = pricing;
    }
  }
  cfg._priceCache.set(key, result);
  return result;
}

export function getPriceRate(group, price, tsMs) {
  if (price && price.peak != null) {
    const off = price.offpeak;
    let isPeak = true;
    if (tsMs > 0) {
      const dt = new Date(tsMs);
      const dayOfWeek = dt.getUTCDay(); // 0=Sun, 6=Sat
      const weekday = dayOfWeek !== 0 && dayOfWeek !== 6;
      const pricing = group.pricing;
      const weekdaysOnly = pricing && pricing.weekdaysOnly !== undefined ? toBool(pricing.weekdaysOnly, true) : true;
      isPeak = false;
      if (!weekdaysOnly || weekday) {
        const utcHour = dt.getUTCHours();
        for (const w of Array.isArray(pricing?.peakHoursUtc) ? pricing.peakHoursUtc : []) {
          if (!Array.isArray(w) || w.length < 2) continue;
          if (utcHour >= Number(w[0]) && utcHour < Number(w[1])) {
            isPeak = true;
            break;
          }
        }
      }
    }
    if (isPeak && price.peak != null) return price.peak;
    if (!isPeak && off != null) return off;
  }
  return price;
}

export function calculateRecordPricing(cfg, group, rec, resolvedPrice = undefined) {
  const currency = group.currency || 'CNY';
  const price = resolvedPrice !== undefined ? resolvedPrice : getGroupPrice(cfg, group, rec.model);
  if (!price) {
    return { cost: 0, cny: 0, currentCostCny: 0, firstCostCny: 0, priced: false, currency, cacheSavingCny: 0 };
  }
  const ts = rec.ts > 0 ? rec.ts : 0;
  const rate = getPriceRate(group, price, ts);
  const inP = toNumber(rate?.input, 0);
  const outP = toNumber(rate?.output, 0);
  const crP = toNumber(rate?.cacheRead, 0);
  const cwP = toNumber(rate?.cacheWrite, 0);

  const cost = ((rec.input * inP) + (rec.cacheWrite * cwP) + (rec.cacheRead * crP) + (rec.output * outP)) / 1e6;
  const cny = currency === 'USD' ? cost * cfg.usdToCny : cost;

  let cacheSavingCny = 0;
  if (rec.cacheRead > 0 && inP > crP) {
    cacheSavingCny = (rec.cacheRead * (inP - crP)) / 1e6;
    if (currency === 'USD') cacheSavingCny *= cfg.usdToCny;
  }

  return {
    cost,
    cny,
    currentCostCny: cny,
    firstCostCny: cny,
    priced: true,
    currency,
    cacheSavingCny,
  };
}

export function roundHalfToEven(n, digits = 0) {
  const num = Number(n) || 0;
  const factor = 10 ** digits;
  const scaled = num * factor;
  const floored = Math.floor(scaled);
  const diff = scaled - floored;
  const eps = 1e-12;
  let rounded;
  if (Math.abs(diff - 0.5) <= eps) {
    rounded = floored % 2 === 0 ? floored : floored + 1;
  } else {
    rounded = Math.round(scaled);
  }
  return rounded / factor;
}

export function round2(n) {
  return roundHalfToEven(n, 2);
}

export function round4(n) {
  return roundHalfToEven(n, 4);
}

export function round1(n) {
  return roundHalfToEven(n, 1);
}
