import crypto from 'node:crypto';
import fs from 'node:fs';
import { DatabaseSync } from 'node:sqlite';

function finite(value, fallback = 0) {
  const n = Number(value);
  return Number.isFinite(n) ? n : fallback;
}

function integer(value, fallback = 0) {
  return Math.trunc(finite(value, fallback));
}

export function hashRecord(record) {
  const identity = record.eventId || record.offset || record.line || '';
  const key = [
    record.sourceFile || '',
    identity,
    record.tool || '',
    record.model || '',
    record.ts || '',
    record.session || '',
    record.project || '',
    record.input || 0,
    record.output || 0,
    record.cacheRead || 0,
    record.cacheWrite || 0,
  ].join('\u001f');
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
      first_cost_cny REAL,
      updated_at TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS idx_usage_active_day ON usage_events(active, day);
    CREATE INDEX IF NOT EXISTS idx_usage_active_session ON usage_events(active, session);
    CREATE INDEX IF NOT EXISTS idx_usage_active_model ON usage_events(active, model);
    CREATE INDEX IF NOT EXISTS idx_usage_active_project ON usage_events(active, project);
    CREATE INDEX IF NOT EXISTS idx_usage_source_file ON usage_events(source_file, active);
    CREATE TABLE IF NOT EXISTS ledger_scans (
      scan_id TEXT PRIMARY KEY,
      generated_at TEXT NOT NULL,
      event_count INTEGER NOT NULL,
      synced_at TEXT NOT NULL
    );
    CREATE TABLE IF NOT EXISTS source_files (
      source_file TEXT PRIMARY KEY,
      parser TEXT NOT NULL DEFAULT '',
      size INTEGER NOT NULL DEFAULT 0,
      mtime_ms INTEGER NOT NULL DEFAULT 0,
      ctime_ms INTEGER NOT NULL DEFAULT 0,
      record_count INTEGER NOT NULL DEFAULT 0,
      invalid_records INTEGER NOT NULL DEFAULT 0,
      project TEXT NOT NULL DEFAULT '',
      archived INTEGER NOT NULL DEFAULT 0,
      updated_at TEXT NOT NULL
    );`);

  // Backward-compatible schema migration for existing usage-ledger.sqlite
  const cols = db.prepare('PRAGMA table_info(usage_events)').all();
  if (!cols.some(c => c.name === 'first_cost_cny')) {
    db.exec('ALTER TABLE usage_events ADD COLUMN first_cost_cny REAL');
  }
}

export function loadFirstCostMap(dbPath) {
  const map = new Map();
  if (!fs.existsSync(dbPath)) return map;
  const db = new DatabaseSync(dbPath, { readOnly: true, timeout: 5000 });
  try {
    const cols = db.prepare('PRAGMA table_info(usage_events)').all();
    if (!cols.some(c => c.name === 'first_cost_cny')) return map;
    const rows = db.prepare('SELECT event_hash, first_cost_cny FROM usage_events WHERE first_cost_cny IS NOT NULL').all();
    for (const r of rows) {
      map.set(r.event_hash, finite(r.first_cost_cny));
    }
  } catch { /* ignore */ }
  finally { db.close(); }
  return map;
}

export function syncLedgerIncremental(dbPath, {
  changedFiles = [],
  removedFiles = [],
  allRecords = [],
  fileState = {},
  scanId,
  generatedAt,
  costByRecord,
  forceFull = false,
} = {}) {
  const now = new Date().toISOString();
  const id = String(scanId || now);
  const genAt = String(generatedAt || now);
  const db = new DatabaseSync(dbPath, { timeout: 5000 });
  try {
    ensureDatabase(db);
    const trackedCount = db.prepare('SELECT COUNT(*) AS count FROM source_files WHERE archived=0').all()[0]?.count || 0;
    const needFull = forceFull || (trackedCount === 0 && allRecords.length > 0);

    if (!needFull && changedFiles.length === 0 && removedFiles.length === 0) {
      return { ok: true, enabled: true, available: true, mode: 'noop', scanId: id, activeCount: allRecords.length, dbPath };
    }

    const upsertEvent = db.prepare(`INSERT INTO usage_events
      (event_hash,active,scan_id,source_file,tool,model,day,hour,timestamp_ms,session,project,input_tokens,output_tokens,cache_read_tokens,cache_write_tokens,cost_cny,first_cost_cny,updated_at)
      VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)
      ON CONFLICT(event_hash) DO UPDATE SET
        active=1,
        scan_id=excluded.scan_id,
        day=excluded.day,
        hour=excluded.hour,
        session=excluded.session,
        project=excluded.project,
        cost_cny=excluded.cost_cny,
        first_cost_cny=COALESCE(usage_events.first_cost_cny, excluded.first_cost_cny),
        updated_at=excluded.updated_at`);

    const upsertSourceFile = db.prepare(`INSERT INTO source_files
      (source_file,parser,size,mtime_ms,ctime_ms,record_count,invalid_records,project,archived,updated_at)
      VALUES (?,?,?,?,?,?,?,?,?,?)
      ON CONFLICT(source_file) DO UPDATE SET
        parser=excluded.parser,
        size=excluded.size,
        mtime_ms=excluded.mtime_ms,
        ctime_ms=excluded.ctime_ms,
        record_count=excluded.record_count,
        invalid_records=excluded.invalid_records,
        project=excluded.project,
        archived=excluded.archived,
        updated_at=excluded.updated_at`);

    const deactivateFileEvents = db.prepare('UPDATE usage_events SET active=0 WHERE source_file=? AND active=1');
    const archiveSourceFile = db.prepare('UPDATE source_files SET archived=1, updated_at=? WHERE source_file=?');
    const insertScan = db.prepare('INSERT OR REPLACE INTO ledger_scans(scan_id,generated_at,event_count,synced_at) VALUES(?,?,?,?)');

    db.exec('BEGIN IMMEDIATE');
    if (needFull) {
      db.prepare('UPDATE usage_events SET active=0 WHERE active=1').run();
      db.prepare('UPDATE source_files SET archived=1, updated_at=? WHERE archived=0').run(now);
      for (const r of allRecords) {
        const hash = String(r.eventHash || hashRecord(r));
        const costCny = costByRecord ? finite(costByRecord(r)) : finite(r.costCny);
        const firstCostCny = r.firstCostCny !== undefined && r.firstCostCny !== null ? finite(r.firstCostCny) : costCny;
        upsertEvent.run(
          hash, 1, id,
          String(r.sourceFile || ''), String(r.tool || ''), String(r.model || ''),
          String(r.day || ''), String(r.hour || ''), integer(r.ts),
          String(r.session || ''), String(r.project || ''),
          integer(r.input), integer(r.output), integer(r.cacheRead), integer(r.cacheWrite),
          costCny, firstCostCny, now
        );
      }
      for (const [filePath, entry] of Object.entries(fileState)) {
        upsertSourceFile.run(
          filePath, String(entry.parser || ''), integer(entry.size), integer(entry.mtimeMs), integer(entry.ctimeMs),
          Array.isArray(entry.recs) ? entry.recs.length : 0, integer(entry.invalidRecords),
          String(entry.project || ''), entry.archived ? 1 : 0, now
        );
      }
    } else {
      for (const removedPath of removedFiles) {
        deactivateFileEvents.run(removedPath);
        archiveSourceFile.run(now, removedPath);
      }
      for (const filePath of changedFiles) {
        deactivateFileEvents.run(filePath);
        const entry = fileState[filePath];
        if (!entry || entry.archived) {
          archiveSourceFile.run(now, filePath);
          continue;
        }
        for (const r of entry.recs || []) {
          const hash = String(r.eventHash || hashRecord(r));
          const costCny = costByRecord ? finite(costByRecord(r)) : finite(r.costCny);
          const firstCostCny = r.firstCostCny !== undefined && r.firstCostCny !== null ? finite(r.firstCostCny) : costCny;
          upsertEvent.run(
            hash, 1, id,
            String(r.sourceFile || ''), String(r.tool || ''), String(r.model || ''),
            String(r.day || ''), String(r.hour || ''), integer(r.ts),
            String(r.session || ''), String(r.project || ''),
            integer(r.input), integer(r.output), integer(r.cacheRead), integer(r.cacheWrite),
            costCny, firstCostCny, now
          );
        }
        upsertSourceFile.run(
          filePath, String(entry.parser || ''), integer(entry.size), integer(entry.mtimeMs), integer(entry.ctimeMs),
          Array.isArray(entry.recs) ? entry.recs.length : 0, integer(entry.invalidRecords),
          String(entry.project || ''), 0, now
        );
      }
    }

    insertScan.run(id, genAt, allRecords.length, now);
    db.exec('COMMIT');
    return {
      ok: true,
      enabled: true,
      available: true,
      mode: needFull ? 'full' : 'incremental',
      changedFiles: changedFiles.length,
      removedFiles: removedFiles.length,
      scanId: id,
      activeCount: allRecords.length,
      dbPath,
    };
  } catch (error) {
    try { db.exec('ROLLBACK'); } catch { /* ignore */ }
    return { ok: false, enabled: true, available: false, error: error.message };
  } finally {
    db.close();
  }
}

export function syncLedger(dbPath, records, opts = {}) {
  return syncLedgerIncremental(dbPath, { allRecords: records, forceFull: true, ...opts });
}

export function analyzeSessionFromLedger(dbPath, session) {
  if (!fs.existsSync(dbPath)) return null;
  const db = new DatabaseSync(dbPath, { readOnly: true, timeout: 5000 });
  try {
    const events = db.prepare(
      `SELECT timestamp_ms as timestamp,day,hour,model,project,input_tokens as input,output_tokens as output,cache_read_tokens as cacheRead,cache_write_tokens as cacheWrite,cost_cny as costCny
       FROM usage_events WHERE active=1 AND session=? ORDER BY timestamp_ms`
    ).all(session);
    const totals = events.reduce((a, e) => {
      const tokens = integer(e.input) + integer(e.output) + integer(e.cacheRead) + integer(e.cacheWrite);
      a.tokens += tokens;
      a.costCny += finite(e.costCny);
      a.requests++;
      return a;
    }, { tokens: 0, costCny: 0, requests: 0 });

    const models = {};
    const causes = [];
    let previousTokens = 0;
    for (const e of events) {
      const tokens = integer(e.input) + integer(e.output) + integer(e.cacheRead) + integer(e.cacheWrite);
      const name = e.model || '(unknown)';
      if (!models[name]) models[name] = { model: name, tokens: 0, requests: 0, costCny: 0 };
      models[name].tokens += tokens;
      models[name].requests++;
      models[name].costCny += finite(e.costCny);
      if (previousTokens > 0 && tokens >= previousTokens * 3) {
        causes.push({ type: 'burst', time: e.timestamp, model: name, tokens, detail: `单次请求较前一次增长 ${(tokens / previousTokens).toFixed(1)} 倍` });
      }
      if (integer(e.cacheRead) === 0 && previousTokens > 100000) {
        causes.push({ type: 'cache-drop', time: e.timestamp, model: name, tokens, detail: '大上下文请求没有缓存读取' });
      }
      previousTokens = tokens;
    }
    const timeline = events.map(e => ({ ...e, tokens: integer(e.input) + integer(e.output) + integer(e.cacheRead) + integer(e.cacheWrite) }));
    return {
      ok: true,
      session,
      totals: { ...totals, costCny: Math.round(totals.costCny * 100) / 100 },
      models: Object.values(models).sort((a, b) => b.tokens - a.tokens),
      causes,
      timeline,
    };
  } finally {
    db.close();
  }
}

export function getLedgerSummary(dbPath) {
  if (!fs.existsSync(dbPath)) return { ok: true, enabled: true, available: false, activeEvents: 0, activeSessions: 0, lastScan: null };
  const db = new DatabaseSync(dbPath, { readOnly: true, timeout: 5000 });
  try {
    const count = db.prepare('SELECT COUNT(*) AS count FROM usage_events WHERE active=1').all()[0]?.count || 0;
    const sessions = db.prepare('SELECT COUNT(DISTINCT session) AS count FROM usage_events WHERE active=1').all()[0]?.count || 0;
    const last = db.prepare('SELECT generated_at, synced_at, event_count FROM ledger_scans ORDER BY synced_at DESC LIMIT 1').all()[0] || null;
    return { ok: true, enabled: true, available: true, activeEvents: count, activeSessions: sessions, lastScan: last };
  } catch (err) {
    return { ok: false, enabled: true, available: false, error: err.message };
  } finally {
    db.close();
  }
}
