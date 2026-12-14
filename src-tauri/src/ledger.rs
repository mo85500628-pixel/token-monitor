use crate::config::MonitorConfig;
use crate::pricing::{calculate_pricing, get_record_group, round1, round2};
use crate::sources::{CachedFileEntry, UsageRecord};
use chrono::{Duration, Local};
use rusqlite::{params, Connection, OpenFlags};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::Path;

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

fn ensure_db(conn: &Connection) -> Result<(), String> {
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
         );",
    )
    .map_err(|e| e.to_string())?;

    let mut has_first = false;
    if let Ok(mut stmt) = conn.prepare("PRAGMA table_info(usage_events)") {
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(1)) {
            for col in rows.flatten() {
                if col == "first_cost_cny" {
                    has_first = true;
                }
            }
        }
    }
    if !has_first {
        let _ = conn.execute("ALTER TABLE usage_events ADD COLUMN first_cost_cny REAL", []);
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

pub fn sync_ledger_incremental(
    db_path: &Path,
    cfg: &MonitorConfig,
    changed_files: &[String],
    removed_files: &[String],
    all_records: &[UsageRecord],
    file_state: &HashMap<String, CachedFileEntry>,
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

    let tracked_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM source_files WHERE archived=0", [], |r| r.get(0))
        .unwrap_or(0);
    let need_full = tracked_count == 0 && !all_records.is_empty();

    if !need_full && changed_files.is_empty() && removed_files.is_empty() {
        return get_ledger_summary_from_conn(&conn, "noop");
    }

    let Ok(tx) = conn.transaction() else {
        return json!({ "ok": false, "enabled": true, "available": false, "error": "开启事务失败" });
    };

    let upsert_event_sql = "INSERT INTO usage_events
        (event_hash,active,scan_id,source_file,tool,model,day,hour,timestamp_ms,session,project,input_tokens,output_tokens,cache_read_tokens,cache_write_tokens,cost_cny,first_cost_cny,updated_at)
        VALUES (?1,1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)
        ON CONFLICT(event_hash) DO UPDATE SET
          active=1,
          scan_id=excluded.scan_id,
          day=excluded.day,
          hour=excluded.hour,
          session=excluded.session,
          project=excluded.project,
          cost_cny=excluded.cost_cny,
          first_cost_cny=COALESCE(usage_events.first_cost_cny, excluded.first_cost_cny),
          updated_at=excluded.updated_at";

    let upsert_file_sql = "INSERT INTO source_files
        (source_file,parser,size,mtime_ms,ctime_ms,record_count,invalid_records,project,archived,updated_at)
        VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)
        ON CONFLICT(source_file) DO UPDATE SET
          parser=excluded.parser,
          size=excluded.size,
          mtime_ms=excluded.mtime_ms,
          ctime_ms=excluded.ctime_ms,
          record_count=excluded.record_count,
          invalid_records=excluded.invalid_records,
          project=excluded.project,
          archived=excluded.archived,
          updated_at=excluded.updated_at";

    let mut failed_writes = 0usize;
    {
        let Ok(mut stmt_ev) = tx.prepare(upsert_event_sql) else {
            return json!({ "ok": false, "available": false, "error": "准备写入语句失败" });
        };
        let Ok(mut stmt_sf) = tx.prepare(upsert_file_sql) else {
            return json!({ "ok": false, "available": false, "error": "准备文件索引语句失败" });
        };

        if need_full {
            if tx.execute("UPDATE usage_events SET active=0 WHERE active=1", []).is_err() { failed_writes += 1; }
            if tx.execute("UPDATE source_files SET archived=1, updated_at=?1 WHERE archived=0", params![&now]).is_err() { failed_writes += 1; }
            for r in all_records {
                let h = hash_record(r);
                let g = get_record_group(cfg, &r.model);
                let cny = calculate_pricing(cfg, g, &r.model, r.ts, r.input, r.output, r.cache_read, r.cache_write).cny;
                let first = *first_cost_map.entry(h.clone()).or_insert(cny);
                if stmt_ev.execute(params![
                    h, &now, &r.source_file, &r.tool, &r.model, &r.day, &r.hour, r.ts, &r.session, &r.project,
                    r.input, r.output, r.cache_read, r.cache_write, cny, first, &now
                ]).is_err() {
                    failed_writes += 1;
                }
            }
            for (fp, entry) in file_state {
                if stmt_sf.execute(params![
                    fp, &entry.parser, entry.size as i64, entry.mtime_ms, entry.ctime_ms,
                    entry.recs.len() as i64, entry.invalid_records as i64, &entry.project,
                    if entry.archived { 1 } else { 0 }, &now
                ]).is_err() {
                    failed_writes += 1;
                }
            }
        } else {
            for rem in removed_files {
                if tx.execute("UPDATE usage_events SET active=0 WHERE source_file=?1 AND active=1", params![rem]).is_err() { failed_writes += 1; }
                if tx.execute("UPDATE source_files SET archived=1, updated_at=?1 WHERE source_file=?2", params![&now, rem]).is_err() { failed_writes += 1; }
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
                            let cny = calculate_pricing(cfg, g, &r.model, r.ts, r.input, r.output, r.cache_read, r.cache_write).cny;
                            let first = *first_cost_map.entry(h.clone()).or_insert(cny);
                            if stmt_ev.execute(params![
                                h, &now, &r.source_file, &r.tool, &r.model, &r.day, &r.hour, r.ts, &r.session, &r.project,
                                r.input, r.output, r.cache_read, r.cache_write, cny, first, &now
                            ]).is_err() {
                                failed_writes += 1;
                            }
                        }
                        if stmt_sf.execute(params![
                            fp, &entry.parser, entry.size as i64, entry.mtime_ms, entry.ctime_ms,
                            entry.recs.len() as i64, entry.invalid_records as i64, &entry.project, 0, &now
                        ]).is_err() {
                            failed_writes += 1;
                        }
                    }
                }
            }
        }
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
    let inactive_cnt: i64 = conn
        .query_row("SELECT COUNT(*) FROM usage_events WHERE active=0", [], |r| r.get(0))
        .unwrap_or(0);
    if inactive_cnt > 5000 {
        let _ = conn.execute("DELETE FROM usage_events WHERE active=0", []);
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
