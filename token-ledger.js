const { DatabaseSync } = require('node:sqlite');
const crypto = require('node:crypto');
const fs = require('node:fs');

function fail(message, code = 1) {
  process.stderr.write(String(message) + '\n');
  process.exitCode = code;
}

function readJson(file) { return JSON.parse(fs.readFileSync(file, 'utf8')); }
function writeJson(file, value) { fs.writeFileSync(file, JSON.stringify(value), 'utf8'); }
function finite(value, fallback = 0) { const n = Number(value); return Number.isFinite(n) ? n : fallback; }
function integer(value, fallback = 0) { return Math.trunc(finite(value, fallback)); }
function hashRecord(record) {
  const identity = record.eventId || record.offset || record.line || '';
  const key = [record.sourceFile || '', identity, record.tool || '', record.model || '', record.ts || '', record.session || '', record.project || '', record.input || 0, record.output || 0, record.cacheRead || 0, record.cacheWrite || 0].join('\u001f');
  return crypto.createHash('sha256').update(key, 'utf8').digest('hex');
}
function ensureDatabase(db) {
  db.exec(`PRAGMA journal_mode=WAL;
    PRAGMA busy_timeout=5000;
    CREATE TABLE IF NOT EXISTS usage_events (
      event_hash TEXT PRIMARY KEY,
      active INTEGER NOT NULL DEFAULT 1,
      scan_id TEXT NOT NULL,
      source_file TEXT NOT NULL DEFAULT '',
      tool TEXT NOT NULL DEFAULT '',
      model TEXT NOT NULL DEFAULT '',
      day TEXT NOT NULL DEFAULT '',
      hour TEXT NOT NULL DEFAULT '',
      timestamp_ms INTEGER NOT NULL DEFAULT 0,
      session TEXT NOT NULL DEFAULT '',
      project TEXT NOT NULL DEFAULT '',
      input_tokens INTEGER NOT NULL DEFAULT 0,
      output_tokens INTEGER NOT NULL DEFAULT 0,
      cache_read_tokens INTEGER NOT NULL DEFAULT 0,
      cache_write_tokens INTEGER NOT NULL DEFAULT 0,
      cost_cny REAL NOT NULL DEFAULT 0,
      updated_at TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS idx_usage_active_day ON usage_events(active, day);
    CREATE INDEX IF NOT EXISTS idx_usage_active_session ON usage_events(active, session);
    CREATE INDEX IF NOT EXISTS idx_usage_active_model ON usage_events(active, model);
    CREATE INDEX IF NOT EXISTS idx_usage_active_project ON usage_events(active, project);
    CREATE TABLE IF NOT EXISTS ledger_scans (
      scan_id TEXT PRIMARY KEY,
      generated_at TEXT NOT NULL,
      event_count INTEGER NOT NULL,
      synced_at TEXT NOT NULL
    );`);
}
function sync(dbPath, inputPath, outputPath) {
  const input = readJson(inputPath);
  const records = Array.isArray(input.records) ? input.records : [];
  const scanId = String(input.scanId || new Date().toISOString());
  const generatedAt = String(input.generatedAt || new Date().toISOString());
  const now = new Date().toISOString();
  const db = new DatabaseSync(dbPath, { timeout: 5000 });
  try {
    ensureDatabase(db);
    const markInactive = db.prepare('UPDATE usage_events SET active=0 WHERE active=1');
    const upsert = db.prepare(`INSERT INTO usage_events
      (event_hash,active,scan_id,source_file,tool,model,day,hour,timestamp_ms,session,project,input_tokens,output_tokens,cache_read_tokens,cache_write_tokens,cost_cny,updated_at)
      VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)
      ON CONFLICT(event_hash) DO UPDATE SET active=1,scan_id=excluded.scan_id,day=excluded.day,hour=excluded.hour,session=excluded.session,project=excluded.project,cost_cny=excluded.cost_cny,updated_at=excluded.updated_at`);
    const insertScan = db.prepare('INSERT OR REPLACE INTO ledger_scans(scan_id,generated_at,event_count,synced_at) VALUES(?,?,?,?)');
    db.exec('BEGIN IMMEDIATE');
    if (!input.incremental) markInactive.run();
    let activeCount = 0;
    for (const raw of records) {
      const r = raw || {};
      const hash = String(r.eventHash || hashRecord(r));
      upsert.run(hash, 1, scanId, String(r.sourceFile || ''), String(r.tool || ''), String(r.model || ''), String(r.day || ''), String(r.hour || ''), integer(r.ts), String(r.session || ''), String(r.project || ''), integer(r.input), integer(r.output), integer(r.cacheRead), integer(r.cacheWrite), finite(r.costCny), now);
      activeCount++;
    }
    insertScan.run(scanId, generatedAt, activeCount, now);
    db.exec('COMMIT');
    writeJson(outputPath, { ok: true, scanId, activeCount, dbPath });
  } catch (error) {
    try { db.exec('ROLLBACK'); } catch { }
    throw error;
  } finally { db.close(); }
}
function rows(db, sql, params = []) { return db.prepare(sql).all(...params); }
function analyze(dbPath, session, outputPath) {
  const db = new DatabaseSync(dbPath, { readOnly: true, timeout: 5000 });
  try {
    const events = rows(db, `SELECT timestamp_ms as timestamp,day,hour,model,project,input_tokens as input,output_tokens as output,cache_read_tokens as cacheRead,cache_write_tokens as cacheWrite,cost_cny as costCny FROM usage_events WHERE active=1 AND session=? ORDER BY timestamp_ms`, [session]);
    const totals = events.reduce((a, e) => { const tokens = integer(e.input) + integer(e.output) + integer(e.cacheRead) + integer(e.cacheWrite); a.tokens += tokens; a.costCny += finite(e.costCny); a.requests++; return a; }, { tokens: 0, costCny: 0, requests: 0 });
    const models = {}; const causes = [];
    let previousTokens = 0;
    for (const e of events) {
      const tokens = integer(e.input) + integer(e.output) + integer(e.cacheRead) + integer(e.cacheWrite);
      const name = e.model || '(unknown)';
      if (!models[name]) models[name] = { model: name, tokens: 0, requests: 0, costCny: 0 };
      models[name].tokens += tokens; models[name].requests++; models[name].costCny += finite(e.costCny);
      if (previousTokens > 0 && tokens >= previousTokens * 3) causes.push({ type: 'burst', time: e.timestamp, model: name, tokens, detail: `单次请求较前一次增长 ${(tokens / previousTokens).toFixed(1)} 倍` });
      if (integer(e.cacheRead) === 0 && previousTokens > 100000) causes.push({ type: 'cache-drop', time: e.timestamp, model: name, tokens, detail: '大上下文请求没有缓存读取' });
      previousTokens = tokens;
    }
    const timeline = events.map(e => ({ ...e, tokens: integer(e.input) + integer(e.output) + integer(e.cacheRead) + integer(e.cacheWrite) }));
    const result = { ok: true, session, totals: { ...totals, costCny: Math.round(totals.costCny * 100) / 100 }, models: Object.values(models).sort((a, b) => b.tokens - a.tokens), causes, timeline };
    writeJson(outputPath, result);
  } finally { db.close(); }
}
function summary(dbPath, outputPath) {
  const db = new DatabaseSync(dbPath, { readOnly: true, timeout: 5000 });
  try {
    const count = rows(db, 'SELECT COUNT(*) AS count FROM usage_events WHERE active=1')[0]?.count || 0;
    const sessions = rows(db, 'SELECT COUNT(DISTINCT session) AS count FROM usage_events WHERE active=1')[0]?.count || 0;
    const last = rows(db, 'SELECT generated_at, synced_at, event_count FROM ledger_scans ORDER BY synced_at DESC LIMIT 1')[0] || null;
    writeJson(outputPath, { ok: true, activeEvents: count, activeSessions: sessions, lastScan: last });
  } finally { db.close(); }
}
try {
  const [command, dbPath, input, output] = process.argv.slice(2);
  if (!command || !dbPath) throw new Error('usage: token-ledger.js sync|analyze|summary <db> <input> <output>');
  if (command === 'summary') {
    if (!input) throw new Error('summary requires output path');
    summary(dbPath, input);
  } else {
    if (!input || !output) throw new Error('sync/analyze requires input and output paths');
    if (command === 'sync') sync(dbPath, input, output);
    else if (command === 'analyze') analyze(dbPath, input, output);
    else throw new Error(`unknown command: ${command}`);
  }
} catch (error) { fail(error.stack || error.message || error); }
