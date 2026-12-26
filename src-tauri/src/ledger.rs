use crate::config::MonitorConfig;
use crate::git_roi::upsert_auto_project_links;
use crate::pricing::{
    calculate_pricing, calculate_pricing_detailed, format_tier_label, get_group_price, get_record_group, round1,
    round2, ResolvedPrice,
};
use crate::sources::{CachedFileEntry, SessionMessageRecord, ToolCallRecord, UsageRecord};
use chrono::{Duration, Local, TimeZone};
use rusqlite::{params, Connection, OpenFlags};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::Path;

fn is_cjk(c: char) -> bool {
    matches!(
        c,
        '\u{4E00}'..='\u{9FFF}'
            | '\u{3400}'..='\u{4DBF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{3040}'..='\u{30FF}'
            | '\u{AC00}'..='\u{D7AF}'
    )
}

/// Inserts spaces around CJK ideographs while preserving ASCII tokens so SQLite FTS5 `unicode61`
/// supports instant substring phrase matching for Chinese/Japanese/Korean + exact code token search.
pub fn normalize_for_fts(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 4);
    let mut last_space = true;
    for ch in text.chars() {
        if is_cjk(ch) {
            if !last_space {
                out.push(' ');
            }
            out.push(ch);
            out.push(' ');
            last_space = true;
        } else if ch.is_whitespace() {
            if !last_space {
                out.push(' ');
                last_space = true;
            }
        } else {
            out.push(ch);
            last_space = false;
        }
    }
    out.trim().to_string()
}

/// Converts a user search query into a safe, injection-proof FTS5 MATCH expression.
pub fn build_fts_query(raw: &str) -> String {
    let mut clauses = Vec::new();
    for part in raw.split_whitespace() {
        let cleaned = part.trim_matches(|c: char| matches!(c, '"' | '\'' | '(' | ')' | '*' | '^' | ';'));
        if cleaned.is_empty() {
            continue;
        }
        if cleaned.chars().any(is_cjk) {
            let norm = normalize_for_fts(cleaned);
            if !norm.is_empty() {
                clauses.push(format!("\"{}\"", norm.replace('"', "")));
            }
        } else if cleaned.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            clauses.push(format!("\"{cleaned}\"*"));
        } else {
            // Contains punctuation like `.`, `-`, `/`, `:` -> exact phrase quote
            clauses.push(format!("\"{}\"", cleaned.replace('"', "")));
        }
    }
    clauses.join(" AND ")
}

const LEDGER_RICH_INDEX_VERSION: i64 = 404;

fn hash_str(s: &str) -> String {
    let mut h = Sha256::new();
    h.update(s.as_bytes());
    hex::encode(h.finalize())
}

fn hash_bytes_short(b: &[u8]) -> String {
    if b.is_empty() {
        return String::new();
    }
    let mut h = Sha256::new();
    h.update(b);
    let full = hex::encode(h.finalize());
    full.chars().take(16).collect()
}

fn hash_tool_call(tc: &ToolCallRecord) -> String {
    hash_str(&format!("{}\u{1f}{}\u{1f}{}\u{1f}{}", tc.source_file, tc.call_key, tc.tool_name, tc.ts))
}

fn hash_message(m: &SessionMessageRecord) -> String {
    hash_str(&format!("{}\u{1f}{}\u{1f}{}", m.source_file, m.msg_key, m.role))
}

pub fn hash_record(r: &UsageRecord) -> String {
    let key = format!(
        "{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}",
        r.source_file,
        r.event_id,
        r.model,
        r.ts,
        r.input,
        r.output,
        r.cache_read,
        r.cache_write
    );
    let mut hasher = Sha256::new();
    hasher.update(key.as_bytes());
    hex::encode(hasher.finalize())
}

pub fn ensure_db(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA synchronous=NORMAL;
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
         );
         CREATE TABLE IF NOT EXISTS turn_tools (
           call_hash TEXT PRIMARY KEY,
           source_file TEXT NOT NULL DEFAULT '',
           session TEXT NOT NULL DEFAULT '',
           project TEXT NOT NULL DEFAULT '',
           tool TEXT NOT NULL DEFAULT '',
           tool_name TEXT NOT NULL DEFAULT '',
           mcp_server TEXT NOT NULL DEFAULT '',
           args_bytes INTEGER NOT NULL DEFAULT 0,
           result_bytes INTEGER NOT NULL DEFAULT 0,
           est_tokens INTEGER NOT NULL DEFAULT 0,
           is_error INTEGER NOT NULL DEFAULT 0,
           error_kind TEXT NOT NULL DEFAULT '',
           target_path TEXT NOT NULL DEFAULT '',
           timestamp_ms INTEGER NOT NULL DEFAULT 0
         );
         CREATE INDEX IF NOT EXISTS idx_tools_session ON turn_tools(session, timestamp_ms);
         CREATE INDEX IF NOT EXISTS idx_tools_source ON turn_tools(source_file);
         CREATE INDEX IF NOT EXISTS idx_tools_name ON turn_tools(tool_name, mcp_server);
         CREATE INDEX IF NOT EXISTS idx_tools_ts ON turn_tools(timestamp_ms);
         CREATE TABLE IF NOT EXISTS session_messages (
           id INTEGER PRIMARY KEY AUTOINCREMENT,
           msg_hash TEXT UNIQUE NOT NULL,
           source_file TEXT NOT NULL DEFAULT '',
           session TEXT NOT NULL DEFAULT '',
           tool TEXT NOT NULL DEFAULT '',
           project TEXT NOT NULL DEFAULT '',
           model TEXT NOT NULL DEFAULT '',
           role TEXT NOT NULL DEFAULT '',
           content TEXT NOT NULL DEFAULT '',
           search_text TEXT NOT NULL DEFAULT '',
           has_error INTEGER NOT NULL DEFAULT 0,
           timestamp_ms INTEGER NOT NULL DEFAULT 0
         );
         CREATE INDEX IF NOT EXISTS idx_smsg_session ON session_messages(session, timestamp_ms);
         CREATE INDEX IF NOT EXISTS idx_smsg_source ON session_messages(source_file);
         CREATE INDEX IF NOT EXISTS idx_smsg_error ON session_messages(has_error, timestamp_ms);
         CREATE VIRTUAL TABLE IF NOT EXISTS session_messages_fts USING fts5(
           search_text,
           project,
           tool,
           model,
           session,
           role,
           content='session_messages',
           content_rowid='id',
           tokenize='unicode61'
         );
         CREATE TRIGGER IF NOT EXISTS smsg_ai AFTER INSERT ON session_messages BEGIN
           INSERT INTO session_messages_fts(rowid, search_text, project, tool, model, session, role)
           VALUES (new.id, new.search_text, new.project, new.tool, new.model, new.session, new.role);
         END;
         CREATE TRIGGER IF NOT EXISTS smsg_ad AFTER DELETE ON session_messages BEGIN
           INSERT INTO session_messages_fts(session_messages_fts, rowid, search_text, project, tool, model, session, role)
           VALUES ('delete', old.id, old.search_text, old.project, old.tool, old.model, old.session, old.role);
         END;
         CREATE TRIGGER IF NOT EXISTS smsg_au AFTER UPDATE ON session_messages BEGIN
           INSERT INTO session_messages_fts(session_messages_fts, rowid, search_text, project, tool, model, session, role)
           VALUES ('delete', old.id, old.search_text, old.project, old.tool, old.model, old.session, old.role);
           INSERT INTO session_messages_fts(rowid, search_text, project, tool, model, session, role)
           VALUES (new.id, new.search_text, new.project, new.tool, new.model, new.session, new.role);
         END;
         CREATE TABLE IF NOT EXISTS git_project_links (
           project TEXT PRIMARY KEY,
           repo_path TEXT NOT NULL,
           auto_detected INTEGER NOT NULL DEFAULT 1,
           updated_at TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS git_daily_metrics (
           repo_path TEXT NOT NULL,
           day TEXT NOT NULL,
           commits INTEGER NOT NULL DEFAULT 0,
           lines_added INTEGER NOT NULL DEFAULT 0,
           lines_deleted INTEGER NOT NULL DEFAULT 0,
           files_changed INTEGER NOT NULL DEFAULT 0,
           last_commit_hash TEXT NOT NULL DEFAULT '',
           updated_at TEXT NOT NULL,
           PRIMARY KEY (repo_path, day)
         );
         CREATE TABLE IF NOT EXISTS sync_devices (
           device_id TEXT PRIMARY KEY,
           device_name TEXT NOT NULL DEFAULT '',
           last_synced_at TEXT NOT NULL DEFAULT '',
           event_count INTEGER NOT NULL DEFAULT 0
         );",
    )
    .map_err(|e| e.to_string())?;

    let mut cols: HashSet<String> = HashSet::new();
    if let Ok(mut stmt) = conn.prepare("PRAGMA table_info(usage_events)") {
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(1)) {
            for col in rows.flatten() {
                cols.insert(col);
            }
        }
    }
    let migrations: [(&str, &str); 8] = [
        ("first_cost_cny", "ALTER TABLE usage_events ADD COLUMN first_cost_cny REAL"),
        ("device_id", "ALTER TABLE usage_events ADD COLUMN device_id TEXT NOT NULL DEFAULT ''"),
        ("reasoning_tokens", "ALTER TABLE usage_events ADD COLUMN reasoning_tokens INTEGER NOT NULL DEFAULT 0"),
        ("cache_write_5m_tokens", "ALTER TABLE usage_events ADD COLUMN cache_write_5m_tokens INTEGER NOT NULL DEFAULT 0"),
        ("cache_write_1h_tokens", "ALTER TABLE usage_events ADD COLUMN cache_write_1h_tokens INTEGER NOT NULL DEFAULT 0"),
        ("parent_session", "ALTER TABLE usage_events ADD COLUMN parent_session TEXT NOT NULL DEFAULT ''"),
        ("duration_ms", "ALTER TABLE usage_events ADD COLUMN duration_ms INTEGER NOT NULL DEFAULT 0"),
        ("pricing_tier", "ALTER TABLE usage_events ADD COLUMN pricing_tier TEXT NOT NULL DEFAULT ''"),
    ];
    for (col_name, ddl) in migrations {
        if !cols.contains(col_name) {
            let _ = conn.execute(ddl, []);
        }
    }
    let _ = conn.execute("CREATE INDEX IF NOT EXISTS idx_usage_parent_sess ON usage_events(parent_session)", []);
    let _ = conn.execute("CREATE INDEX IF NOT EXISTS idx_usage_device ON usage_events(device_id, active)", []);

    let mut sf_cols: HashSet<String> = HashSet::new();
    if let Ok(mut stmt) = conn.prepare("PRAGMA table_info(source_files)") {
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(1)) {
            for col in rows.flatten() {
                sf_cols.insert(col);
            }
        }
    }
    if !sf_cols.contains("head_hash") {
        let _ = conn.execute("ALTER TABLE source_files ADD COLUMN head_hash TEXT NOT NULL DEFAULT ''", []);
    }
    Ok(())
}

pub fn load_first_cost_map(db_path: &Path) -> HashMap<String, f64> {
    let mut map = HashMap::new();
    if !db_path.exists() {
        return map;
    }
    let Ok(conn) = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return map;
    };
    let Ok(mut stmt) = conn.prepare("SELECT event_hash, first_cost_cny FROM usage_events WHERE first_cost_cny IS NOT NULL") else {
        return map;
    };
    if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?))) {
        for (h, c) in rows.flatten() {
            if c.is_finite() {
                map.insert(h, c);
            }
        }
    }
    map
}

#[allow(clippy::too_many_arguments)]
pub fn sync_ledger_incremental(
    db_path: &Path,
    cfg: &MonitorConfig,
    changed_files: &[String],
    removed_files: &[String],
    all_records: &[UsageRecord],
    file_state: &HashMap<String, CachedFileEntry>,
    project_roots: &HashMap<String, String>,
    first_cost_map: &mut HashMap<String, f64>,
    generated_at: &str,
) -> Value {
    let now = Local::now().to_rfc3339();
    let Ok(mut conn) = Connection::open(db_path) else {
        return json!({ "ok": false, "enabled": true, "available": false, "error": "无法打开 SQLite 账本" });
    };
    if let Err(e) = ensure_db(&conn) {
        return json!({ "ok": false, "enabled": true, "available": false, "error": e });
    }

    if !project_roots.is_empty() {
        upsert_auto_project_links(&conn, project_roots);
    }

    let tracked_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM source_files WHERE archived=0", [], |r| r.get(0))
        .unwrap_or(0);
    let user_ver: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap_or(0);
    let version_upgrade = user_ver < LEDGER_RICH_INDEX_VERSION && !all_records.is_empty();
    let need_full = (tracked_count == 0 && !all_records.is_empty()) || version_upgrade;

    if !need_full && changed_files.is_empty() && removed_files.is_empty() {
        return get_ledger_summary_from_conn(&conn, "noop");
    }

    // Snapshot existing file signatures so cold startups skip FTS5 delete+reinsert for unchanged files
    let mut existing_sf: HashMap<String, (i64, i64, i64, String, i64, String)> = HashMap::new();
    if !need_full {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT source_file, size, mtime_ms, ctime_ms, project, record_count, head_hash FROM source_files WHERE archived=0",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, String>(6)?,
                ))
            }) {
                for (sf, sz, mt, ct, pr, rc, hh) in rows.flatten() {
                    existing_sf.insert(sf, (sz, mt, ct, pr, rc, hh));
                }
            }
        }
    }

    let Ok(tx) = conn.transaction() else {
        return json!({ "ok": false, "enabled": true, "available": false, "error": "开启事务失败" });
    };

    let upsert_event_sql = "INSERT INTO usage_events
        (event_hash,active,scan_id,source_file,tool,model,day,hour,timestamp_ms,session,project,
         input_tokens,output_tokens,cache_read_tokens,cache_write_tokens,cost_cny,first_cost_cny,updated_at,
         device_id,reasoning_tokens,cache_write_5m_tokens,cache_write_1h_tokens,parent_session,duration_ms,pricing_tier)
        VALUES (?1,1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24)
        ON CONFLICT(event_hash) DO UPDATE SET
          active=1,
          scan_id=excluded.scan_id,
          day=excluded.day,
          hour=excluded.hour,
          session=excluded.session,
          project=excluded.project,
          cost_cny=excluded.cost_cny,
          first_cost_cny=COALESCE(usage_events.first_cost_cny, excluded.first_cost_cny),
          updated_at=excluded.updated_at,
          device_id=CASE WHEN usage_events.device_id='' THEN excluded.device_id ELSE usage_events.device_id END,
          reasoning_tokens=excluded.reasoning_tokens,
          cache_write_5m_tokens=excluded.cache_write_5m_tokens,
          cache_write_1h_tokens=excluded.cache_write_1h_tokens,
          parent_session=excluded.parent_session,
          duration_ms=excluded.duration_ms,
          pricing_tier=excluded.pricing_tier";

    let upsert_file_sql = "INSERT INTO source_files
        (source_file,parser,size,mtime_ms,ctime_ms,record_count,invalid_records,project,archived,updated_at,head_hash)
        VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)
        ON CONFLICT(source_file) DO UPDATE SET
          parser=excluded.parser,
          size=excluded.size,
          mtime_ms=excluded.mtime_ms,
          ctime_ms=excluded.ctime_ms,
          record_count=excluded.record_count,
          invalid_records=excluded.invalid_records,
          project=excluded.project,
          archived=excluded.archived,
          updated_at=excluded.updated_at,
          head_hash=excluded.head_hash";

    let upsert_tool_sql = "INSERT INTO turn_tools
        (call_hash,source_file,session,project,tool,tool_name,mcp_server,args_bytes,result_bytes,est_tokens,is_error,error_kind,target_path,timestamp_ms)
        VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)
        ON CONFLICT(call_hash) DO UPDATE SET
          project=excluded.project,
          result_bytes=excluded.result_bytes,
          est_tokens=excluded.est_tokens,
          is_error=excluded.is_error,
          error_kind=excluded.error_kind";

    let upsert_msg_sql = "INSERT INTO session_messages
        (msg_hash,source_file,session,tool,project,model,role,content,search_text,has_error,timestamp_ms)
        VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)
        ON CONFLICT(msg_hash) DO UPDATE SET
          project=excluded.project,
          role=excluded.role,
          has_error=excluded.has_error
        WHERE session_messages.project != excluded.project
           OR session_messages.role != excluded.role
           OR session_messages.has_error != excluded.has_error";

    let mut failed_writes = 0usize;
    {
        let Ok(mut stmt_ev) = tx.prepare(upsert_event_sql) else {
            return json!({ "ok": false, "available": false, "error": "准备写入语句失败" });
        };
        let Ok(mut stmt_sf) = tx.prepare(upsert_file_sql) else {
            return json!({ "ok": false, "available": false, "error": "准备文件索引语句失败" });
        };
        let Ok(mut stmt_tc) = tx.prepare(upsert_tool_sql) else {
            return json!({ "ok": false, "available": false, "error": "准备工具表语句失败" });
        };
        let Ok(mut stmt_msg) = tx.prepare(upsert_msg_sql) else {
            return json!({ "ok": false, "available": false, "error": "准备消息索引语句失败" });
        };

        if need_full {
            if tx.execute("UPDATE usage_events SET active=0 WHERE active=1 AND (device_id='' OR device_id=?1)", params![&cfg.device_id]).is_err() { failed_writes += 1; }
            if tx.execute("UPDATE source_files SET archived=1, updated_at=?1 WHERE archived=0", params![&now]).is_err() { failed_writes += 1; }
            let _ = tx.execute("DELETE FROM turn_tools", []);
            let _ = tx.execute("DELETE FROM session_messages", []);
            for r in all_records {
                let h = hash_record(r);
                let g = get_record_group(cfg, &r.model);
                let priced = calculate_pricing_detailed(
                    cfg, g, &r.model, r.ts, r.input, r.output, r.cache_read, r.cache_write,
                    r.cache_write_5m, r.cache_write_1h, r.reasoning,
                );
                let cny = priced.cny;
                let tier_lbl = format_tier_label(priced.tier_threshold);
                let first = *first_cost_map.entry(h.clone()).or_insert(cny);
                if stmt_ev.execute(params![
                    h, &now, &r.source_file, &r.tool, &r.model, &r.day, &r.hour, r.ts, &r.session, &r.project,
                    r.input, r.output, r.cache_read, r.cache_write, cny, first, &now,
                    &cfg.device_id, r.reasoning, r.cache_write_5m, r.cache_write_1h, &r.parent_session, r.duration_ms, &tier_lbl
                ]).is_err() {
                    failed_writes += 1;
                }
            }
            for (fp, entry) in file_state {
                let hhash = hash_bytes_short(&entry.head_prefix);
                if stmt_sf.execute(params![
                    fp, &entry.parser, entry.size as i64, entry.mtime_ms, entry.ctime_ms,
                    entry.recs.len() as i64, entry.invalid_records as i64, &entry.project,
                    if entry.archived { 1 } else { 0 }, &now, &hhash
                ]).is_err() {
                    failed_writes += 1;
                }
                if !entry.archived {
                    for tc in &entry.tool_calls {
                        let ch = hash_tool_call(tc);
                        let _ = stmt_tc.execute(params![
                            ch, &tc.source_file, &tc.session, &tc.project, &tc.tool, &tc.tool_name, &tc.mcp_server,
                            tc.args_bytes, tc.result_bytes, tc.est_tokens, if tc.is_error { 1 } else { 0 },
                            &tc.error_kind, &tc.target_path, tc.ts
                        ]);
                    }
                    for m in &entry.messages {
                        let mh = hash_message(m);
                        let search_txt = normalize_for_fts(&m.content);
                        let _ = stmt_msg.execute(params![
                            mh, &m.source_file, &m.session, &m.tool, &m.project, &m.model, &m.role,
                            &m.content, &search_txt, if m.has_error { 1 } else { 0 }, m.ts
                        ]);
                    }
                }
            }
        } else {
            for rem in removed_files {
                if tx.execute("UPDATE usage_events SET active=0 WHERE source_file=?1 AND active=1", params![rem]).is_err() { failed_writes += 1; }
                if tx.execute("UPDATE source_files SET archived=1, updated_at=?1 WHERE source_file=?2", params![&now, rem]).is_err() { failed_writes += 1; }
                let _ = tx.execute("DELETE FROM turn_tools WHERE source_file=?1", params![rem]);
                let _ = tx.execute("DELETE FROM session_messages WHERE source_file=?1", params![rem]);
            }
            for fp in changed_files {
                if let Some(entry) = file_state.get(fp) {
                    if !entry.archived {
                        let slice = if entry.new_recs_start > 0 && entry.new_recs_start <= entry.recs.len() {
                            &entry.recs[entry.new_recs_start..]
                        } else {
                            if tx.execute("UPDATE usage_events SET active=0 WHERE source_file=?1 AND active=1", params![fp]).is_err() {
                                failed_writes += 1;
                            }
                            &entry.recs[..]
                        };
                        for r in slice {
                            let h = hash_record(r);
                            let g = get_record_group(cfg, &r.model);
                            let priced = calculate_pricing_detailed(
                                cfg, g, &r.model, r.ts, r.input, r.output, r.cache_read, r.cache_write,
                                r.cache_write_5m, r.cache_write_1h, r.reasoning,
                            );
                            let cny = priced.cny;
                            let tier_lbl = format_tier_label(priced.tier_threshold);
                            let first = *first_cost_map.entry(h.clone()).or_insert(cny);
                            if stmt_ev.execute(params![
                                h, &now, &r.source_file, &r.tool, &r.model, &r.day, &r.hour, r.ts, &r.session, &r.project,
                                r.input, r.output, r.cache_read, r.cache_write, cny, first, &now,
                                &cfg.device_id, r.reasoning, r.cache_write_5m, r.cache_write_1h, &r.parent_session, r.duration_ms, &tier_lbl
                            ]).is_err() {
                                failed_writes += 1;
                            }
                        }

                        let hhash = hash_bytes_short(&entry.head_prefix);
                        let rich_unchanged = entry.new_recs_start == 0
                            && !hhash.is_empty()
                            && existing_sf.get(fp).map(|(sz, mt, ct, pr, rc, hh)| {
                                *sz == entry.size as i64
                                    && *mt == entry.mtime_ms
                                    && *ct == entry.ctime_ms
                                    && pr == &entry.project
                                    && *rc == entry.recs.len() as i64
                                    && hh == &hhash
                            }).unwrap_or(false);

                        if !rich_unchanged {
                            // Sync tool_calls incrementally
                            let tc_slice = if entry.new_tools_start > 0 && entry.new_tools_start <= entry.tool_calls.len() {
                                &entry.tool_calls[entry.new_tools_start..]
                            } else {
                                let _ = tx.execute("DELETE FROM turn_tools WHERE source_file=?1", params![fp]);
                                &entry.tool_calls[..]
                            };
                            for tc in tc_slice {
                                let ch = hash_tool_call(tc);
                                let _ = stmt_tc.execute(params![
                                    ch, &tc.source_file, &tc.session, &tc.project, &tc.tool, &tc.tool_name, &tc.mcp_server,
                                    tc.args_bytes, tc.result_bytes, tc.est_tokens, if tc.is_error { 1 } else { 0 },
                                    &tc.error_kind, &tc.target_path, tc.ts
                                ]);
                            }

                            // Sync session_messages incrementally
                            let msg_slice = if entry.new_msgs_start > 0 && entry.new_msgs_start <= entry.messages.len() {
                                &entry.messages[entry.new_msgs_start..]
                            } else {
                                let _ = tx.execute("DELETE FROM session_messages WHERE source_file=?1", params![fp]);
                                &entry.messages[..]
                            };
                            for m in msg_slice {
                                let mh = hash_message(m);
                                let search_txt = normalize_for_fts(&m.content);
                                let _ = stmt_msg.execute(params![
                                    mh, &m.source_file, &m.session, &m.tool, &m.project, &m.model, &m.role,
                                    &m.content, &search_txt, if m.has_error { 1 } else { 0 }, m.ts
                                ]);
                            }
                        }

                        if stmt_sf.execute(params![
                            fp, &entry.parser, entry.size as i64, entry.mtime_ms, entry.ctime_ms,
                            entry.recs.len() as i64, entry.invalid_records as i64, &entry.project, 0, &now, &hhash
                        ]).is_err() {
                            failed_writes += 1;
                        }
                    }
                }
            }
        }
        let _ = tx.execute(
            "INSERT INTO sync_devices(device_id,device_name,last_synced_at,event_count) VALUES(?1,?2,?3,?4)
             ON CONFLICT(device_id) DO UPDATE SET device_name=excluded.device_name, last_synced_at=excluded.last_synced_at, event_count=excluded.event_count",
            params![&cfg.device_id, &cfg.device_name, &now, all_records.len() as i64],
        );
        if tx.execute(
            "INSERT OR REPLACE INTO ledger_scans(scan_id,generated_at,event_count,synced_at) VALUES(?1,?2,?3,?4)",
            params![&now, generated_at, all_records.len() as i64, &now],
        ).is_err() {
            failed_writes += 1;
        }
    }

    if let Err(e) = tx.commit() {
        return json!({ "ok": false, "enabled": true, "available": false, "error": e.to_string(), "failedWrites": failed_writes });
    }
    if failed_writes > 0 {
        return json!({
            "ok": false,
            "enabled": true,
            "available": true,
            "error": format!("{failed_writes} 条账本记录写入失败"),
            "failedWrites": failed_writes
        });
    }
    if version_upgrade || user_ver < LEDGER_RICH_INDEX_VERSION {
        let _ = conn.execute_batch(&format!("PRAGMA user_version = {LEDGER_RICH_INDEX_VERSION};"));
    }
    let inactive_cnt: i64 = conn
        .query_row("SELECT COUNT(*) FROM usage_events WHERE active=0", [], |r| r.get(0))
        .unwrap_or(0);
    if inactive_cnt > 5000 || version_upgrade {
        if inactive_cnt > 5000 {
            let _ = conn.execute("DELETE FROM usage_events WHERE active=0", []);
        }
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); VACUUM;");
    }
    get_ledger_summary_from_conn(&conn, if need_full { "full" } else { "incremental" })
}

fn get_ledger_summary_from_conn(conn: &Connection, mode: &str) -> Value {
    let active_events: i64 = conn
        .query_row("SELECT COUNT(*) FROM usage_events WHERE active=1", [], |r| r.get(0))
        .unwrap_or(0);
    let active_sessions: i64 = conn
        .query_row("SELECT COUNT(DISTINCT session) FROM usage_events WHERE active=1", [], |r| r.get(0))
        .unwrap_or(0);
    json!({
        "ok": true,
        "enabled": true,
        "available": true,
        "syncMode": mode,
        "activeEvents": active_events,
        "activeSessions": active_sessions
    })
}

pub fn analyze_session(db_path: &Path, cfg: &MonitorConfig, session: &str) -> Value {
    if !db_path.exists() {
        return json!({ "ok": false, "error": "事件账本尚未生成" });
    }
    let Ok(conn) = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return json!({ "ok": false, "error": "无法读取事件账本" });
    };
    let use_first = cfg.pricing_history_mode == "preserve-first";
    let sql = if use_first {
        "SELECT timestamp_ms, day, hour, model, project, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, COALESCE(first_cost_cny, cost_cny)
         FROM usage_events WHERE active=1 AND session=?1 ORDER BY timestamp_ms"
    } else {
        "SELECT timestamp_ms, day, hour, model, project, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cost_cny
         FROM usage_events WHERE active=1 AND session=?1 ORDER BY timestamp_ms"
    };
    let Ok(mut stmt) = conn.prepare(sql) else {
        return json!({ "ok": false, "error": "查询准备失败" });
    };

    let mut tot_tokens = 0i64;
    let mut tot_cost = 0.0f64;
    let mut tot_req = 0i64;
    let mut models: HashMap<String, (i64, i64, f64)> = HashMap::new();
    let mut causes: Vec<Value> = Vec::new();
    let mut timeline: Vec<Value> = Vec::new();
    let mut prev_tokens = 0i64;
    let mut had_cached_turn = false;

    if let Ok(rows) = stmt.query_map(params![session], |r| {
        Ok((
            r.get::<_, i64>(0).unwrap_or(0),
            r.get::<_, String>(1).unwrap_or_default(),
            r.get::<_, String>(2).unwrap_or_default(),
            r.get::<_, String>(3).unwrap_or_default(),
            r.get::<_, String>(4).unwrap_or_default(),
            r.get::<_, i64>(5).unwrap_or(0),
            r.get::<_, i64>(6).unwrap_or(0),
            r.get::<_, i64>(7).unwrap_or(0),
            r.get::<_, i64>(8).unwrap_or(0),
            r.get::<_, f64>(9).unwrap_or(0.0),
        ))
    }) {
        for (ts, day, hour, model, project, inp, outp, cr, cw, cost) in rows.flatten() {
            let tokens = inp + outp + cr + cw;
            tot_tokens += tokens;
            tot_cost += cost;
            tot_req += 1;
            let mname = if model.is_empty() { "(unknown)".to_string() } else { model };
            let entry = models.entry(mname.clone()).or_insert((0, 0, 0.0));
            entry.0 += tokens;
            entry.1 += 1;
            entry.2 += cost;

            if prev_tokens > 0 && tokens >= prev_tokens * 3 {
                let ratio = tokens as f64 / prev_tokens as f64;
                causes.push(json!({
                    "type": "burst",
                    "time": ts,
                    "model": mname,
                    "tokens": tokens,
                    "detail": format!("单次请求较前一次增长 {:.1} 倍", ratio)
                }));
            }
            let g = get_record_group(cfg, &mname);
            let supports_cache = g.track_cache && g.id != cfg.fallback_group.id;
            if supports_cache {
                if cr > 0 {
                    had_cached_turn = true;
                } else if had_cached_turn && tokens >= 100_000 {
                    causes.push(json!({
                        "type": "cache-drop",
                        "time": ts,
                        "model": mname,
                        "tokens": tokens,
                        "detail": "大上下文请求缓存突然失效"
                    }));
                }
            }
            prev_tokens = tokens;
            timeline.push(json!({
                "timestamp": ts,
                "day": day,
                "hour": hour,
                "model": mname,
                "project": project,
                "input": inp,
                "output": outp,
                "cacheRead": cr,
                "cacheWrite": cw,
                "tokens": tokens,
                "costCny": round2(cost)
            }));
        }
    }

    let mut model_list: Vec<Value> = models
        .into_iter()
        .map(|(m, (t, req, c))| json!({ "model": m, "tokens": t, "requests": req, "costCny": round2(c) }))
        .collect();
    model_list.sort_by(|a, b| {
        b.get("tokens")
            .and_then(|x| x.as_i64())
            .cmp(&a.get("tokens").and_then(|x| x.as_i64()))
    });

    json!({
        "ok": true,
        "session": session,
        "totals": { "tokens": tot_tokens, "requests": tot_req, "costCny": round2(tot_cost) },
        "models": model_list,
        "causes": causes,
        "timeline": timeline
    })
}

/// FinOps What-If Simulator: calculates exact savings from routing light/medium context turns to a target model.
pub fn simulate_what_if(
    db_path: &Path,
    cfg: &MonitorConfig,
    window_days: i64,
    source_model_filter: &str,
    max_context_tokens: i64,
    target_model: &str,
) -> Value {
    if !db_path.exists() {
        return json!({ "ok": false, "error": "事件账本尚未生成" });
    }
    let Ok(conn) = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return json!({ "ok": false, "error": "无法读取事件账本" });
    };
    let cutoff = if window_days > 0 {
        (Local::now() - Duration::days(window_days - 1))
            .format("%Y-%m-%d")
            .to_string()
    } else {
        String::new()
    };

    let sim_sql = if cfg.pricing_history_mode == "preserve-first" {
        "SELECT model, timestamp_ms, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, COALESCE(first_cost_cny, cost_cny)
         FROM usage_events WHERE active=1 AND (?1 = '' OR day >= ?1)"
    } else {
        "SELECT model, timestamp_ms, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cost_cny
         FROM usage_events WHERE active=1 AND (?1 = '' OR day >= ?1)"
    };
    let Ok(mut stmt) = conn.prepare(sim_sql) else {
        return json!({ "ok": false, "error": "查询准备失败" });
    };

    let target_group = get_record_group(cfg, target_model);
    let filter_low = source_model_filter.trim().to_lowercase();

    let mut total_requests = 0i64;
    let mut matched_requests = 0i64;
    let mut original_cost = 0.0f64;
    let mut simulated_cost = 0.0f64;
    let mut by_source: HashMap<String, (i64, f64, f64)> = HashMap::new(); // (matched_reqs, orig_cny, sim_cny)

    if let Ok(rows) = stmt.query_map(params![cutoff], |r| {
        Ok((
            r.get::<_, String>(0).unwrap_or_default(),
            r.get::<_, i64>(1).unwrap_or(0),
            r.get::<_, i64>(2).unwrap_or(0),
            r.get::<_, i64>(3).unwrap_or(0),
            r.get::<_, i64>(4).unwrap_or(0),
            r.get::<_, i64>(5).unwrap_or(0),
            r.get::<_, f64>(6).unwrap_or(0.0),
        ))
    }) {
        for (model, ts, inp, outp, cr, cw, orig_cny) in rows.flatten() {
            total_requests += 1;
            original_cost += orig_cny;

            let ctx_tokens = inp + cr + cw;
            let model_matches = filter_low.is_empty() || model.to_lowercase().contains(&filter_low);
            let ctx_matches = max_context_tokens <= 0 || ctx_tokens <= max_context_tokens;

            if model_matches && ctx_matches && !model.eq_ignore_ascii_case(target_model) {
                let alt = calculate_pricing(cfg, target_group, target_model, ts, inp, outp, cr, cw);
                if alt.priced && alt.cny < orig_cny {
                    matched_requests += 1;
                    simulated_cost += alt.cny;
                    let e = by_source.entry(model).or_insert((0, 0.0, 0.0));
                    e.0 += 1;
                    e.1 += orig_cny;
                    e.2 += alt.cny;
                    continue;
                }
            }
            simulated_cost += orig_cny;
        }
    }

    let saved_cny = (original_cost - simulated_cost).max(0.0);
    let saved_pct = if original_cost > 0.0 {
        round1((saved_cny / original_cost) * 100.0)
    } else {
        0.0
    };

    let mut breakdown: Vec<Value> = by_source
        .into_iter()
        .map(|(m, (reqs, orig, sim))| {
            let saved = (orig - sim).max(0.0);
            json!({
                "model": m,
                "requests": reqs,
                "originalCny": round2(orig),
                "simulatedCny": round2(sim),
                "savedCny": round2(saved)
            })
        })
        .collect();
    breakdown.sort_by(|a, b| {
        b.get("savedCny")
            .and_then(|x| x.as_f64())
            .partial_cmp(&a.get("savedCny").and_then(|x| x.as_f64()))
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    json!({
        "ok": true,
        "windowDays": window_days,
        "targetModel": target_model,
        "targetGroup": target_group.label,
        "maxContextTokens": max_context_tokens,
        "totalRequests": total_requests,
        "matchedRequests": matched_requests,
        "originalCostCny": round2(original_cost),
        "simulatedCostCny": round2(simulated_cost),
        "savedCny": round2(saved_cny),
        "savedPercent": saved_pct,
        "breakdown": breakdown
    })
}

/// Same-model FinOps Radar: quantifies wasted spend WITHOUT downgrading your primary model
/// (cache leakage, context snowball buckets, high-input/low-output idle spins, and peak-hour premium).
pub fn analyze_same_model_waste(db_path: &Path, cfg: &MonitorConfig, window_days: i64) -> Value {
    if !db_path.exists() {
        return json!({ "ok": false, "error": "事件账本尚未生成" });
    }
    let Ok(conn) = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return json!({ "ok": false, "error": "无法读取事件账本" });
    };
    let cutoff = if window_days > 0 {
        (Local::now() - Duration::days(window_days - 1))
            .format("%Y-%m-%d")
            .to_string()
    } else {
        String::new()
    };

    let sql = if cfg.pricing_history_mode == "preserve-first" {
        "SELECT session, project, tool, model, day, timestamp_ms, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, COALESCE(first_cost_cny, cost_cny)
         FROM usage_events WHERE active=1 AND (?1 = '' OR day >= ?1)"
    } else {
        "SELECT session, project, tool, model, day, timestamp_ms, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cost_cny
         FROM usage_events WHERE active=1 AND (?1 = '' OR day >= ?1)"
    };
    let Ok(mut stmt) = conn.prepare(sql) else {
        return json!({ "ok": false, "error": "查询准备失败" });
    };

    struct SessAgg {
        project: String,
        model: String,
        tool: String,
        requests: i64,
        cost_cny: f64,
        tracked_in: i64,
        cache_read: i64,
        leakage_cny: f64,
    }

    let mut total_cost = 0.0f64;
    let mut total_requests = 0i64;
    let mut total_cache_leakage = 0.0f64;
    let mut total_peak_premium = 0.0f64;
    let mut spin_count = 0i64;
    let mut spin_cost = 0.0f64;

    let mut sess_map: HashMap<String, SessAgg> = HashMap::new();
    let mut spin_turns: Vec<Value> = Vec::new();
    let mut peak_models: std::collections::HashSet<String> = std::collections::HashSet::new();
    // 4 context buckets: <=64K, 64K-200K, 200K-400K, >400K
    let mut buckets: [(i64, f64, i64); 4] = [(0, 0.0, 0); 4]; // (reqs, cost, output)

    if let Ok(rows) = stmt.query_map(params![cutoff], |r| {
        Ok((
            r.get::<_, String>(0).unwrap_or_default(),
            r.get::<_, String>(1).unwrap_or_default(),
            r.get::<_, String>(2).unwrap_or_default(),
            r.get::<_, String>(3).unwrap_or_default(),
            r.get::<_, String>(4).unwrap_or_default(),
            r.get::<_, i64>(5).unwrap_or(0),
            r.get::<_, i64>(6).unwrap_or(0),
            r.get::<_, i64>(7).unwrap_or(0),
            r.get::<_, i64>(8).unwrap_or(0),
            r.get::<_, i64>(9).unwrap_or(0),
            r.get::<_, f64>(10).unwrap_or(0.0),
        ))
    }) {
        for (session, project, tool, model, day, ts, inp, outp, cr, cw, cost_cny) in rows.flatten() {
            total_requests += 1;
            total_cost += cost_cny;

            let ctx = inp + cr + cw;
            let b_idx = if ctx <= 64_000 {
                0
            } else if ctx <= 200_000 {
                1
            } else if ctx <= 400_000 {
                2
            } else {
                3
            };
            buckets[b_idx].0 += 1;
            buckets[b_idx].1 += cost_cny;
            buckets[b_idx].2 += outp;

            // 1. Idle spin / retry bloat: very large context (>=150K) with tiny output (<=250 or ratio >= 600)
            if ctx >= 150_000 && (outp <= 250 || ctx / outp.max(1) >= 600) && cost_cny >= 0.05 {
                spin_count += 1;
                spin_cost += cost_cny;
                spin_turns.push(json!({
                    "session": session,
                    "project": project,
                    "model": model,
                    "day": day,
                    "contextTokens": ctx,
                    "outputTokens": outp,
                    "costCny": round2(cost_cny)
                }));
            }

            // 2. Same-model cache leakage vs 75% healthy cache hit baseline
            let grp = get_record_group(cfg, &model);
            let tracked_in = inp + cr + cw;
            let mut turn_leak = 0.0f64;
            if tracked_in >= 10_000 && (cr > 0 || cw > 0 || grp.pricing.offpeak.is_some() || !grp.pricing.models.is_empty()) {
                let target_cr = ((inp + cr) as f64 * 0.75) as i64;
                if target_cr > cr {
                    let target_inp = (inp + cr) - target_cr;
                    let ideal = calculate_pricing(cfg, grp, &model, ts, target_inp, outp, target_cr, 0);
                    if ideal.priced && cost_cny > ideal.cny {
                        turn_leak = cost_cny - ideal.cny;
                        total_cache_leakage += turn_leak;
                    }
                }
            }

            let entry = sess_map.entry(session).or_insert(SessAgg {
                project,
                model: model.clone(),
                tool,
                requests: 0,
                cost_cny: 0.0,
                tracked_in: 0,
                cache_read: 0,
                leakage_cny: 0.0,
            });
            entry.requests += 1;
            entry.cost_cny += cost_cny;
            if cr > 0 || cw > 0 || inp > 0 {
                entry.tracked_in += tracked_in;
                entry.cache_read += cr;
            }
            entry.leakage_cny += turn_leak;

            // 3. Peak-hour premium ONLY for models that actually resolve to TimeOfDay pricing
            if matches!(get_group_price(grp, &model), Some(ResolvedPrice::TimeOfDay))
                && grp.pricing.peak.is_some()
                && grp.pricing.offpeak.is_some()
                && ts > 0
            {
                peak_models.insert(model.clone());
                // Use Sunday 00:00 UTC (1704585600000 ms = 2024-01-07T00:00:00Z) as guaranteed off-peak baseline
                let off_p = calculate_pricing(cfg, grp, &model, 1_704_585_600_000, inp, outp, cr, cw);
                if off_p.priced && cost_cny > off_p.cny + 0.001 {
                    total_peak_premium += cost_cny - off_p.cny;
                }
            }
        }
    }

    let mut leakage_sessions: Vec<Value> = sess_map
        .into_iter()
        .filter(|(_, s)| s.leakage_cny >= 0.05)
        .map(|(sid, s)| {
            let hit = if s.tracked_in > 0 {
                round1(100.0 * s.cache_read as f64 / s.tracked_in as f64)
            } else {
                0.0
            };
            json!({
                "session": sid,
                "project": s.project,
                "model": s.model,
                "tool": s.tool,
                "requests": s.requests,
                "costCny": round2(s.cost_cny),
                "cacheHitRate": hit,
                "leakageCny": round2(s.leakage_cny)
            })
        })
        .collect();
    leakage_sessions.sort_by(|a, b| {
        b.get("leakageCny")
            .and_then(|x| x.as_f64())
            .partial_cmp(&a.get("leakageCny").and_then(|x| x.as_f64()))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    leakage_sessions.truncate(6);

    spin_turns.sort_by(|a, b| {
        b.get("costCny")
            .and_then(|x| x.as_f64())
            .partial_cmp(&a.get("costCny").and_then(|x| x.as_f64()))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    spin_turns.truncate(6);

    let bucket_labels = ["≤ 64K", "64K - 200K", "200K - 400K", "> 400K"];
    let mut bucket_json = Vec::with_capacity(4);
    let base_eff = if buckets[0].1 > 0.0 {
        buckets[0].2 as f64 / buckets[0].1
    } else {
        0.0
    };
    let mut compact_advice = String::from("当前各上下文区间产出比均衡，保持现有会话节奏即可。");
    for (i, label) in bucket_labels.iter().enumerate() {
        let (reqs, cost, outp) = buckets[i];
        let eff = if cost > 0.0 { (outp as f64 / cost).round() as i64 } else { 0 };
        if i >= 2 && reqs >= 3 && base_eff > 0.0 && (eff as f64) < base_eff * 0.45 && compact_advice.starts_with("当前") {
            compact_advice = format!(
                "上下文超过 {} 后每元产出降至 {} Token（仅为 ≤64K 时的 {:.0}%），建议在 200K 左右主动 /compact。",
                if i == 2 { "200K" } else { "400K" },
                eff,
                (eff as f64 / base_eff) * 100.0
            );
        }
        bucket_json.push(json!({
            "label": label,
            "requests": reqs,
            "costCny": round2(cost),
            "outputTokens": outp,
            "outputPerCny": eff
        }));
    }

    let avoidable_cny = round2(total_cache_leakage + total_peak_premium);
    let mut peak_model_list: Vec<String> = peak_models.into_iter().collect();
    peak_model_list.sort();
    let has_peak_pricing = !peak_model_list.is_empty();
    json!({
        "ok": true,
        "windowDays": window_days,
        "totalRequests": total_requests,
        "totalCostCny": round2(total_cost),
        "cacheLeakageCny": round2(total_cache_leakage),
        "spinCount": spin_count,
        "spinCostCny": round2(spin_cost),
        "hasPeakPricing": has_peak_pricing,
        "peakModels": peak_model_list,
        "peakPremiumCny": round2(total_peak_premium),
        "avoidableCny": avoidable_cny,
        "compactAdvice": compact_advice,
        "contextBuckets": bucket_json,
        "leakageSessions": leakage_sessions,
        "spinTurns": spin_turns
    })
}

fn extract_clean_snippet(content: &str, raw_query: &str, max_chars: usize) -> String {
    let chars: Vec<char> = content.chars().collect();
    if chars.len() <= max_chars {
        return content.to_string();
    }
    let low = content.to_lowercase();
    let mut hit_byte = None;
    for tok in raw_query.split_whitespace() {
        let t = tok.trim().to_lowercase();
        if t.is_empty() {
            continue;
        }
        if let Some(pos) = low.find(&t) {
            hit_byte = Some(pos);
            break;
        }
    }
    let hit_char = hit_byte
        .map(|b| content[..b.min(content.len())].chars().count())
        .unwrap_or(0);
    let half = max_chars / 2;
    let start = hit_char.saturating_sub(half);
    let end = (start + max_chars).min(chars.len());
    let slice: String = chars[start..end].iter().collect();
    let prefix = if start > 0 { "…" } else { "" };
    let suffix = if end < chars.len() { "…" } else { "" };
    format!("{prefix}{slice}{suffix}")
}

/// Full-text blackbox search powered by SQLite FTS5 across all indexed tools, prompts,
/// assistant outputs, thinking blocks, and tool errors (CJK + ASCII code-friendly).
#[allow(clippy::too_many_arguments)]
pub fn search_blackbox(
    db_path: &Path,
    query: &str,
    tool_filter: &str,
    project_filter: &str,
    only_errors: bool,
    window_days: i64,
    limit: usize,
) -> Value {
    let t0 = std::time::Instant::now();
    if !db_path.exists() {
        return json!({ "ok": false, "error": "事件账本尚未生成" });
    }
    let Ok(conn) = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return json!({ "ok": false, "error": "无法读取事件账本" });
    };

    let lim = limit.clamp(1, 100) as i64;
    let cutoff_ms = if window_days > 0 {
        (Local::now() - Duration::days(window_days - 1)).timestamp_millis()
    } else {
        0
    };
    let tool_f = tool_filter.trim();
    let proj_f = project_filter.trim();
    let err_only = if only_errors { 1i64 } else { 0i64 };
    let q_trimmed = query.trim();

    let total_indexed: i64 = conn
        .query_row("SELECT COUNT(*) FROM session_messages", [], |r| r.get(0))
        .unwrap_or(0);

    let mut hits: Vec<Value> = Vec::new();
    let fts_q = build_fts_query(q_trimmed);

    if !fts_q.is_empty() {
        let sql = "SELECT m.session, m.tool, m.project, m.model, m.role, m.content, m.has_error, m.timestamp_ms, bm25(session_messages_fts) AS rank
                   FROM session_messages_fts
                   JOIN session_messages m ON m.id = session_messages_fts.rowid
                   WHERE session_messages_fts MATCH ?1
                     AND (?2 = '' OR m.tool = ?2)
                     AND (?3 = '' OR m.project = ?3)
                     AND (?4 = 0 OR m.has_error = 1)
                     AND m.timestamp_ms >= ?5
                   ORDER BY rank ASC, m.timestamp_ms DESC
                   LIMIT ?6";
        if let Ok(mut stmt) = conn.prepare(sql) {
            if let Ok(rows) = stmt.query_map(params![&fts_q, tool_f, proj_f, err_only, cutoff_ms, lim], |r| {
                let content: String = r.get(5).unwrap_or_default();
                let ts: i64 = r.get(7).unwrap_or(0);
                let day = chrono::Local
                    .timestamp_millis_opt(ts)
                    .single()
                    .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
                    .unwrap_or_default();
                Ok(json!({
                    "session": r.get::<_, String>(0).unwrap_or_default(),
                    "tool": r.get::<_, String>(1).unwrap_or_default(),
                    "project": r.get::<_, String>(2).unwrap_or_default(),
                    "model": r.get::<_, String>(3).unwrap_or_default(),
                    "role": r.get::<_, String>(4).unwrap_or_default(),
                    "snippet": extract_clean_snippet(&content, q_trimmed, 240),
                    "hasError": r.get::<_, i64>(6).unwrap_or(0) != 0,
                    "timestamp": ts,
                    "timeLabel": day
                }))
            }) {
                hits = rows.flatten().collect();
            }
        }
    } else {
        // Browse recent messages / errors when query is empty
        let sql = "SELECT session, tool, project, model, role, content, has_error, timestamp_ms
                   FROM session_messages
                   WHERE (?1 = '' OR tool = ?1)
                     AND (?2 = '' OR project = ?2)
                     AND (?3 = 0 OR has_error = 1)
                     AND timestamp_ms >= ?4
                   ORDER BY timestamp_ms DESC
                   LIMIT ?5";
        if let Ok(mut stmt) = conn.prepare(sql) {
            if let Ok(rows) = stmt.query_map(params![tool_f, proj_f, err_only, cutoff_ms, lim], |r| {
                let content: String = r.get(5).unwrap_or_default();
                let ts: i64 = r.get(7).unwrap_or(0);
                let day = chrono::Local
                    .timestamp_millis_opt(ts)
                    .single()
                    .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
                    .unwrap_or_default();
                Ok(json!({
                    "session": r.get::<_, String>(0).unwrap_or_default(),
                    "tool": r.get::<_, String>(1).unwrap_or_default(),
                    "project": r.get::<_, String>(2).unwrap_or_default(),
                    "model": r.get::<_, String>(3).unwrap_or_default(),
                    "role": r.get::<_, String>(4).unwrap_or_default(),
                    "snippet": extract_clean_snippet(&content, "", 240),
                    "hasError": r.get::<_, i64>(6).unwrap_or(0) != 0,
                    "timestamp": ts,
                    "timeLabel": day
                }))
            }) {
                hits = rows.flatten().collect();
            }
        }
    }

    let elapsed_ms = (t0.elapsed().as_secs_f64() * 10000.0).round() / 10.0;
    json!({
        "ok": true,
        "query": q_trimmed,
        "ftsQuery": fts_q,
        "elapsedMs": elapsed_ms,
        "totalIndexed": total_indexed,
        "count": hits.len(),
        "hits": hits
    })
}
