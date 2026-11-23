// 只读导出 9router 的用量数据为 JSON（供 Token Monitor 调用）
const { DatabaseSync } = require('node:sqlite');
const path = require('path');
const os = require('os');
const fs = require('fs');

const dbPath = path.join(process.env.APPDATA || path.join(os.homedir(), 'AppData', 'Roaming'), '9router', 'db', 'data.sqlite');
const outPath = process.argv[2];   // 可选：写入 UTF-8 文件，避免控制台编码问题

function write(obj) {
  const json = JSON.stringify(obj);
  if (outPath) { fs.writeFileSync(outPath, json, 'utf8'); return; }
  console.log(json);
}

function main() {
  let db;
  try {
    db = new DatabaseSync(dbPath, { readOnly: true, timeout: 2000 });
  } catch (e) {
    write({ available: false, error: String(e.message || e) });
    return;
  }

  const out = { available: true, byProvider: [], byModel: [], daily: [], totals: { requests: 0, promptTokens: 0, completionTokens: 0, cachedTokens: 0, cost: 0 } };

  try {
    const conns = db.prepare('SELECT id, provider, name FROM providerConnections').all();
    const nameOf = {};
    for (const c of conns) nameOf[c.id] = c.name || c.provider || c.id;
    // usageDaily 里的 key 是 provider 类型串，通过 usageHistory 反查对应连接名
    const hist = db.prepare('SELECT provider, connectionId, MAX(timestamp) t FROM usageHistory GROUP BY provider').all();
    const typeToName = {};
    for (const h of hist) typeToName[h.provider] = nameOf[h.connectionId] || h.provider;
    const resolve = k => typeToName[k] || nameOf[k] || k;

    const rows = db.prepare('SELECT dateKey, data FROM usageDaily ORDER BY dateKey').all();
    const byProv = {}, byModel = {};
    for (const r of rows) {
      let d = {};
      try { d = JSON.parse(r.data || '{}'); } catch { continue; }

      const entries = Object.entries(d.byProvider || {});
      for (const [pid, v] of entries) {
        const key = resolve(pid);
        if (!byProv[key]) byProv[key] = { name: key, requests: 0, tokens: 0, cachedTokens: 0, cost: 0 };
        byProv[key].requests += v.requests || 0;
        byProv[key].tokens += (v.promptTokens || 0) + (v.completionTokens || 0);
        byProv[key].cachedTokens += v.cachedTokens || 0;
        byProv[key].cost += v.cost || 0;
      }
      for (const [mk, v] of Object.entries(d.byModel || {})) {
        const [model, pid] = mk.split('|');
        const key = (model || mk) + ' @ ' + (resolve(pid) || '');
        if (!byModel[key]) byModel[key] = { name: key, requests: 0, tokens: 0, cachedTokens: 0, cost: 0 };
        byModel[key].requests += v.requests || 0;
        byModel[key].tokens += (v.promptTokens || 0) + (v.completionTokens || 0);
        byModel[key].cachedTokens += v.cachedTokens || 0;
        byModel[key].cost += v.cost || 0;
      }

      out.totals.requests += d.requests || 0;
      out.totals.promptTokens += d.promptTokens || 0;
      out.totals.completionTokens += d.completionTokens || 0;
      out.totals.cachedTokens += d.cachedTokens || 0;
      out.totals.cost += d.cost || 0;
      out.daily.push({
        date: r.dateKey,
        requests: d.requests || 0,
        tokens: (d.promptTokens || 0) + (d.completionTokens || 0),
        cost: Math.round((d.cost || 0) * 10000) / 10000,
      });
    }

    out.byProvider = Object.values(byProv)
      .map(x => ({ ...x, cost: Math.round(x.cost * 10000) / 10000 }))
      .sort((a, b) => b.tokens - a.tokens);
    out.byModel = Object.values(byModel)
      .map(x => ({ ...x, cost: Math.round(x.cost * 10000) / 10000 }))
      .sort((a, b) => b.tokens - a.tokens)
      .slice(0, 30);
    out.totals.cost = Math.round(out.totals.cost * 10000) / 10000;
  } catch (e) {
    out.available = false;
    out.error = String(e.message || e);
  } finally {
    try { db.close(); } catch { }
  }

  write(out);
}

main();
