use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use tauri::{AppHandle, State};
use token_monitor_core::aggregator::{aggregate_snapshot, build_day_detail, export_csv, export_json};
use token_monitor_core::balance::compute_balance_calibrations;
use token_monitor_core::config::write_json_atomic;
use token_monitor_core::git_roi;
use token_monitor_core::ledger::{
    analyze_same_model_waste, analyze_session, search_blackbox, simulate_what_if,
};
use token_monitor_core::sources::UsageRecord;
use token_monitor_core::wrapped;
use token_monitor_core::xray;

use crate::app_commands::helpers::scan_and_emit;
use crate::{FastCache, SharedEngine};

#[tauri::command]
pub(crate) async fn cmd_get_data(
    app: AppHandle,
    state: State<'_, SharedEngine>,
    fast: State<'_, FastCache>,
    force: Option<bool>,
) -> Result<Value, String> {
    let is_force = force.unwrap_or(false);
    if !is_force {
        if let Ok(fc) = fast.0.lock() {
            if let Some(cached) = fc.as_ref() {
                return Ok(cached.snapshot.clone());
            }
        }
    }
    let eng = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || scan_and_emit(&app, &eng, is_force))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub(crate) async fn cmd_rebuild_index(app: AppHandle, state: State<'_, SharedEngine>) -> Result<Value, String> {
    let eng = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        if let Ok(mut guard) = eng.lock() {
            guard.file_state.clear();
        }
        scan_and_emit(&app, &eng, true)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub(crate) async fn cmd_get_day(
    state: State<'_, SharedEngine>,
    fast: State<'_, FastCache>,
    date: String,
) -> Result<Value, String> {
    if let Some(snap) = fast.0.lock().ok().and_then(|g| g.clone()) {
        if let Some(ref cfg) = snap.cfg {
            if !snap.records.is_empty() {
                let notes: HashMap<String, String> = fs::read_to_string(&snap.notes_path)
                    .ok()
                    .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok())
                    .unwrap_or_default();
                let note = notes.get(&date).map(|s| s.as_str()).unwrap_or("");
                return Ok(build_day_detail(cfg, &snap.records, &date, note, &snap.first_cost_map));
            }
        }
    }
    let mut guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
    if guard.records.is_empty() {
        let _ = guard.perform_scan()?;
    }
    let cfg = guard.cfg.as_ref().ok_or("配置未加载")?;
    let notes = guard.read_notes();
    let note = notes.get(&date).map(|s| s.as_str()).unwrap_or("");
    Ok(build_day_detail(cfg, &guard.records, &date, note, &guard.first_cost_map))
}

#[tauri::command]
pub(crate) async fn cmd_save_note(app: AppHandle, state: State<'_, SharedEngine>, date: String, note: String) -> Result<Value, String> {
    {
        let guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        let mut notes = guard.read_notes();
        let trimmed: String = note.trim().chars().take(200).collect();
        if trimmed.is_empty() {
            notes.remove(&date);
        } else {
            notes.insert(date.clone(), trimmed.clone());
        }
        let v = serde_json::to_value(&notes).map_err(|e| e.to_string())?;
        write_json_atomic(&guard.notes_path, &v)?;
    }
    let _ = scan_and_emit(&app, state.inner(), true);
    Ok(json!({ "ok": true, "date": date }))
}

#[tauri::command]
pub(crate) async fn cmd_session_analysis(
    state: State<'_, SharedEngine>,
    fast: State<'_, FastCache>,
    id: String,
) -> Result<Value, String> {
    if let Some(snap) = fast.0.lock().ok().and_then(|g| g.clone()) {
        if let Some(ref cfg) = snap.cfg {
            if snap.ledger_path.exists() {
                return Ok(analyze_session(&snap.ledger_path, cfg, &id));
            }
        }
    }
    let (ledger_path, cfg) = {
        let mut guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        if !guard.ledger_path.exists() || guard.cfg.is_none() {
            let _ = guard.perform_scan()?;
        }
        (
            guard.ledger_path.clone(),
            guard.cfg.clone().ok_or("配置未加载")?,
        )
    };
    Ok(analyze_session(&ledger_path, &cfg, &id))
}

#[tauri::command]
pub(crate) async fn cmd_simulate_what_if(
    state: State<'_, SharedEngine>,
    fast: State<'_, FastCache>,
    window_days: i64,
    source_model_filter: String,
    max_context_tokens: i64,
    target_model: String,
) -> Result<Value, String> {
    if let Some(snap) = fast.0.lock().ok().and_then(|g| g.clone()) {
        if let Some(ref cfg) = snap.cfg {
            if snap.ledger_path.exists() {
                return Ok(simulate_what_if(
                    &snap.ledger_path,
                    cfg,
                    window_days,
                    &source_model_filter,
                    max_context_tokens,
                    &target_model,
                ));
            }
        }
    }
    let (ledger_path, cfg) = {
        let mut guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        if guard.cfg.is_none() || !guard.ledger_path.exists() {
            let _ = guard.perform_scan()?;
        }
        (
            guard.ledger_path.clone(),
            guard.cfg.clone().ok_or("配置未就绪")?,
        )
    };
    Ok(simulate_what_if(
        &ledger_path,
        &cfg,
        window_days,
        &source_model_filter,
        max_context_tokens,
        &target_model,
    ))
}

#[tauri::command]
pub(crate) async fn cmd_finops_radar(
    state: State<'_, SharedEngine>,
    fast: State<'_, FastCache>,
    window_days: Option<i64>,
) -> Result<Value, String> {
    let win = window_days.unwrap_or(30);
    if let Some(snap) = fast.0.lock().ok().and_then(|g| g.clone()) {
        if let Some(ref cfg) = snap.cfg {
            if snap.ledger_path.exists() {
                return Ok(analyze_same_model_waste(&snap.ledger_path, cfg, win));
            }
        }
    }
    let (ledger_path, cfg) = {
        let mut guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        if guard.cfg.is_none() || !guard.ledger_path.exists() {
            let _ = guard.perform_scan()?;
        }
        (
            guard.ledger_path.clone(),
            guard.cfg.clone().ok_or("配置未就绪")?,
        )
    };
    Ok(analyze_same_model_waste(&ledger_path, &cfg, win))
}

#[tauri::command]
pub(crate) async fn cmd_export_data(
    state: State<'_, SharedEngine>,
    fast: State<'_, FastCache>,
    format: String,
    dimension: Option<String>,
    redact: Option<bool>,
) -> Result<Value, String> {
    let snap = if let Some(cached) = fast.0.lock().ok().and_then(|g| g.clone()) {
        cached.snapshot.clone()
    } else {
        let mut guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        guard.get_or_scan(false)?
    };
    let is_redacted = redact.unwrap_or(false);
    let suffix = if is_redacted { "-redacted" } else { "" };
    if format == "csv" {
        let dim = dimension.unwrap_or_else(|| "day".into());
        let content = export_csv(&snap, &dim, is_redacted);
        Ok(json!({
            "ok": true,
            "filename": format!("token-usage-{dim}{suffix}.csv"),
            "mime": "text/csv;charset=utf-8",
            "content": content
        }))
    } else {
        let content = export_json(&snap, is_redacted);
        Ok(json!({
            "ok": true,
            "filename": format!("token-usage{suffix}.json"),
            "mime": "application/json;charset=utf-8",
            "content": content
        }))
    }
}

#[tauri::command]
pub(crate) async fn cmd_session_xray(
    state: State<'_, SharedEngine>,
    fast: State<'_, FastCache>,
    id: String,
) -> Result<Value, String> {
    let (ledger_path, cfg) = if let Some(snap) = fast.0.lock().ok().and_then(|g| g.clone()) {
        if let Some(c) = snap.cfg.clone() {
            (snap.ledger_path.clone(), c)
        } else {
            let guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
            let c = guard.cfg.clone().ok_or_else(|| "配置未加载".to_string())?;
            (guard.ledger_path.clone(), c)
        }
    } else {
        let guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        let c = guard.cfg.clone().ok_or_else(|| "配置未加载".to_string())?;
        (guard.ledger_path.clone(), c)
    };
    tauri::async_runtime::spawn_blocking(move || xray::analyze_session_xray(&ledger_path, &cfg, &id))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) async fn cmd_global_xray(
    state: State<'_, SharedEngine>,
    fast: State<'_, FastCache>,
    window_days: Option<i64>,
) -> Result<Value, String> {
    let ledger_path = if let Some(snap) = fast.0.lock().ok().and_then(|g| g.clone()) {
        snap.ledger_path.clone()
    } else {
        let guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        guard.ledger_path.clone()
    };
    let win = window_days.unwrap_or(30);
    tauri::async_runtime::spawn_blocking(move || xray::analyze_global_xray(&ledger_path, win))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) async fn cmd_search_blackbox(
    state: State<'_, SharedEngine>,
    fast: State<'_, FastCache>,
    query: Option<String>,
    tool: Option<String>,
    project: Option<String>,
    only_errors: Option<bool>,
    window_days: Option<i64>,
    limit: Option<usize>,
) -> Result<Value, String> {
    let ledger_path = if let Some(snap) = fast.0.lock().ok().and_then(|g| g.clone()) {
        snap.ledger_path.clone()
    } else {
        let guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        guard.ledger_path.clone()
    };
    let q = query.unwrap_or_default();
    let t = tool.unwrap_or_default();
    let p = project.unwrap_or_default();
    let err = only_errors.unwrap_or(false);
    let win = window_days.unwrap_or(90);
    let lim = limit.unwrap_or(40);
    tauri::async_runtime::spawn_blocking(move || search_blackbox(&ledger_path, &q, &t, &p, err, win, lim))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) async fn cmd_git_roi(
    state: State<'_, SharedEngine>,
    fast: State<'_, FastCache>,
    window_days: Option<i64>,
    refresh: Option<bool>,
) -> Result<Value, String> {
    let ledger_path = if let Some(snap) = fast.0.lock().ok().and_then(|g| g.clone()) {
        snap.ledger_path.clone()
    } else {
        let guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        guard.ledger_path.clone()
    };
    let win = window_days.unwrap_or(30);
    let do_refresh = refresh.unwrap_or(false);
    tauri::async_runtime::spawn_blocking(move || git_roi::compute_git_roi(&ledger_path, win, do_refresh))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) async fn cmd_link_git_repo(
    state: State<'_, SharedEngine>,
    project: String,
    repo_path: String,
) -> Result<Value, String> {
    let ledger_path = {
        let guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        guard.ledger_path.clone()
    };
    tauri::async_runtime::spawn_blocking(move || match git_roi::set_manual_git_link(&ledger_path, &project, &repo_path) {
        Ok(v) => v,
        Err(e) => json!({ "ok": false, "error": e }),
    })
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) async fn cmd_get_data_for_device(
    state: State<'_, SharedEngine>,
    fast: State<'_, FastCache>,
    device_id: Option<String>,
) -> Result<Value, String> {
    let filter_dev = device_id.unwrap_or_default().trim().to_string();
    if filter_dev.is_empty() || filter_dev == "all" {
        if let Some(snap) = fast.0.lock().ok().and_then(|g| g.clone()) {
            return Ok(snap.snapshot.clone());
        }
    }
    let (db_path, cfg, notes, first_cost_map, balances, calibrations, base_snap) = {
        let guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        let cfg = guard.cfg.clone().ok_or_else(|| "配置未加载".to_string())?;
        let notes = guard.read_notes();
        let base = guard.cache.clone().unwrap_or_else(|| json!({}));
        let cals = compute_balance_calibrations(&guard.calibrations_path, &cfg, &guard.balances, &HashMap::new());
        (
            guard.ledger_path.clone(),
            cfg,
            notes,
            guard.first_cost_map.clone(),
            guard.balances.clone(),
            cals,
            base,
        )
    };
    tauri::async_runtime::spawn_blocking(move || {
        let Ok(conn) = rusqlite::Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY) else {
            return base_snap;
        };
        let Ok(mut stmt) = conn.prepare(
            "SELECT event_hash, source_file, tool, model, day, hour, timestamp_ms, session, project,
                    input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
                    reasoning_tokens, cache_write_5m_tokens, cache_write_1h_tokens, parent_session, duration_ms
             FROM usage_events WHERE active=1 AND (device_id=?1 OR (?1=?2 AND device_id=''))",
        ) else {
            return base_snap;
        };
        let recs: Vec<UsageRecord> = stmt
            .query_map(rusqlite::params![&filter_dev, &cfg.device_id], |r| {
                Ok(UsageRecord {
                    event_id: r.get(0).unwrap_or_default(),
                    source_file: r.get(1).unwrap_or_default(),
                    tool: r.get(2).unwrap_or_default(),
                    model: r.get(3).unwrap_or_default(),
                    day: r.get(4).unwrap_or_default(),
                    hour: r.get(5).unwrap_or_default(),
                    ts: r.get(6).unwrap_or(0),
                    session: r.get(7).unwrap_or_default(),
                    project: r.get(8).unwrap_or_default(),
                    input: r.get(9).unwrap_or(0),
                    output: r.get(10).unwrap_or(0),
                    cache_read: r.get(11).unwrap_or(0),
                    cache_write: r.get(12).unwrap_or(0),
                    reasoning: r.get(13).unwrap_or(0),
                    cache_write_5m: r.get(14).unwrap_or(0),
                    cache_write_1h: r.get(15).unwrap_or(0),
                    parent_session: r.get(16).unwrap_or_default(),
                    duration_ms: r.get(17).unwrap_or(0),
                    cwd: String::new(),
                })
            })
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default();

        let mut filtered = aggregate_snapshot(
            &cfg,
            &recs,
            &[],
            &HashMap::new(),
            0,
            0,
            0,
            &notes,
            &first_cost_map,
            json!({ "available": false }),
            &balances,
            &calibrations,
        );
        if let Some(obj) = filtered.as_object_mut() {
            if let Some(sd) = base_snap.get("syncDevices") {
                obj.insert("syncDevices".into(), sd.clone());
            }
            obj.insert("activeDeviceFilter".into(), json!(filter_dev));
        }
        filtered
    })
    .await
    .map_err(|e| e.to_string())
}


#[tauri::command]
pub(crate) async fn cmd_get_wrapped_stats(
    state: State<'_, SharedEngine>,
    fast: State<'_, FastCache>,
    period: Option<String>,
    redact: Option<bool>,
) -> Result<Value, String> {
    let p = period.unwrap_or_else(|| "month".into());
    let rd = redact.unwrap_or(false);
    if let Some(snap) = fast.0.lock().ok().and_then(|g| g.clone()) {
        if let Some(ref cfg) = snap.cfg {
            if !snap.records.is_empty() {
                return Ok(wrapped::build_wrapped_report(&snap.records, cfg, &snap.ledger_path, &p, rd));
            }
        }
    }
    let mut guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
    if guard.records.is_empty() {
        let _ = guard.perform_scan()?;
    }
    let cfg = guard.cfg.as_ref().ok_or("配置未加载")?;
    Ok(wrapped::build_wrapped_report(&guard.records, cfg, &guard.ledger_path, &p, rd))
}
