#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![recursion_limit = "256"]

use token_monitor_core::aggregator::{aggregate_snapshot, build_day_detail, export_csv, export_json};
use token_monitor_core::alerts::{AlertDispatcher, WebhookAlertConfig};
use token_monitor_core::balance::{
    apply_balance_calibration, compute_balance_calibrations, list_configured_key_status, load_cached_balances,
    refresh_all_balances, reset_balance_baseline, set_provider_api_key, BalanceSnapshot,
};
use token_monitor_core::config::{self, load_monitor_config, write_json_atomic, MonitorConfig};
use token_monitor_core::finops_shield;
use token_monitor_core::gateway::{self, GatewayConfig, GatewayHandle, GatewayUpstream};
use token_monitor_core::git_roi;
use token_monitor_core::ledger::{
    self, analyze_same_model_waste, analyze_session, load_first_cost_map, search_blackbox, simulate_what_if,
    sync_ledger_incremental,
};
use token_monitor_core::optimizer;
use token_monitor_core::platform;
use token_monitor_core::plugins::{self, DeclarativeAdapter};
use token_monitor_core::pricing;
use token_monitor_core::pricing_sync::{
    apply_pricing_diff, fetch_and_preview_online_pricing, rollback_pricing_backup, PricingDiffItem,
};
use token_monitor_core::sources::{read_router_usage, scan_all_sources, CachedFileEntry, UsageRecord};
use token_monitor_core::sync;
use token_monitor_core::updater;
use token_monitor_core::wrapped;
use token_monitor_core::wsl;
use token_monitor_core::xray;
use token_monitor_core::{format_tokens, resolve_app_root, APP_VERSION};
use notify::{Config as NotifyConfig, RecommendedWatcher, RecursiveMode, Watcher};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

use tauri::{
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    window::Color,
    AppHandle, Emitter, Manager, PhysicalPosition, State, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent,
};

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x08000000;

struct ReadSnapshot {
    snapshot: Value,
    cfg: Option<MonitorConfig>,
    records: Vec<UsageRecord>,
    first_cost_map: HashMap<String, f64>,
    ledger_path: PathBuf,
    notes_path: PathBuf,
    config_path: PathBuf,
}

struct EngineCore {
    app_dir: PathBuf,
    config_path: PathBuf,
    ledger_path: PathBuf,
    notes_path: PathBuf,
    history_path: PathBuf,
    snapshot_path: PathBuf,
    secrets_path: PathBuf,
    sync_secrets_path: PathBuf,
    calibrations_path: PathBuf,
    pricing_backup_path: PathBuf,
    ui_state_path: PathBuf,
    cfg: Option<MonitorConfig>,
    file_state: HashMap<String, CachedFileEntry>,
    records: Vec<UsageRecord>,
    first_cost_map: HashMap<String, f64>,
    first_cost_loaded: bool,
    balances: HashMap<String, BalanceSnapshot>,
    balances_loaded: bool,
    router_cache: Option<(Instant, Value)>,
    cache: Option<Value>,
    fast_cache: Arc<Mutex<Option<Arc<ReadSnapshot>>>>,
    last_scan_at: Option<Instant>,
    last_scan_ms: f64,
    notified_signatures: HashSet<String>,
}

impl EngineCore {
    fn new(app_dir: PathBuf) -> Self {
        let data_dir = app_dir.join("data");
        let _ = fs::create_dir_all(&data_dir);
        let config_path = app_dir.join("monitor-config.json");
        let snapshot_path = data_dir.join("snapshot.json");
        let mut initial_snap: Option<Value> = fs::read_to_string(&snapshot_path)
            .ok()
            .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok());
        if let Some(Value::Object(ref mut obj)) = initial_snap {
            obj.insert("scanPending".into(), json!(false));
        }
        let initial_cfg = load_monitor_config(&config_path, &app_dir).ok();
        let initial_read = initial_snap.clone().map(|snapshot| {
            Arc::new(ReadSnapshot {
                snapshot,
                cfg: initial_cfg.clone(),
                records: Vec::new(),
                first_cost_map: HashMap::new(),
                ledger_path: data_dir.join("usage-ledger.sqlite"),
                notes_path: data_dir.join("heatmap-notes.json"),
                config_path: config_path.clone(),
            })
        });
        Self {
            ledger_path: data_dir.join("usage-ledger.sqlite"),
            notes_path: data_dir.join("heatmap-notes.json"),
            history_path: data_dir.join("history.json"),
            snapshot_path,
            secrets_path: data_dir.join("secrets.json"),
            sync_secrets_path: data_dir.join("sync-secrets.json"),
            calibrations_path: data_dir.join("balance-calibrations.json"),
            pricing_backup_path: data_dir.join("pricing-backup.json"),
            ui_state_path: data_dir.join("ui-state.json"),
            app_dir,
            config_path,
            cfg: initial_cfg,
            file_state: HashMap::new(),
            records: Vec::new(),
            first_cost_map: HashMap::new(),
            first_cost_loaded: false,
            balances: HashMap::new(),
            balances_loaded: false,
            router_cache: None,
            cache: initial_snap,
            fast_cache: Arc::new(Mutex::new(initial_read)),
            last_scan_at: None,
            last_scan_ms: 0.0,
            notified_signatures: HashSet::new(),
        }
    }

    fn read_notes(&self) -> HashMap<String, String> {
        fs::read_to_string(&self.notes_path)
            .ok()
            .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok())
            .unwrap_or_default()
    }

    fn update_history(&self, snapshot: &Value, fp: &str) {
        let mut hist: serde_json::Map<String, Value> = fs::read_to_string(&self.history_path)
            .ok()
            .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok())
            .unwrap_or_default();
        let heat_days = snapshot.pointer("/heatmap/days").and_then(|x| x.as_array());
        if let Some(by_day) = snapshot.get("byDayAll").and_then(|x| x.as_object()) {
            for (day, rec) in by_day {
                if day.is_empty() {
                    continue;
                }
                let cost = heat_days
                    .and_then(|arr| {
                        arr.iter()
                            .find(|d| d.get("day").and_then(|x| x.as_str()) == Some(day.as_str()))
                    })
                    .and_then(|d| d.get("costCny"))
                    .and_then(|x| x.as_f64())
                    .unwrap_or(0.0);
                hist.insert(
                    day.clone(),
                    json!({
                        "tokens": rec.get("totalTokens").and_then(|x| x.as_i64()).unwrap_or(0),
                        "requests": rec.get("requests").and_then(|x| x.as_i64()).unwrap_or(0),
                        "costCny": cost,
                        "currentCostCny": cost,
                        "firstEstimateCostCny": cost,
                        "pricingVersions": [fp]
                    }),
                );
            }
        }
        let _ = write_json_atomic(&self.history_path, &Value::Object(hist));
    }

    fn perform_scan(&mut self) -> Result<Value, String> {
        let t0 = Instant::now();
        let cfg = match load_monitor_config(&self.config_path, &self.app_dir) {
            Ok(c) => {
                self.cfg = Some(c.clone());
                c
            }
            Err(e) => {
                if let Some(prev) = self.cfg.clone() {
                    prev
                } else {
                    return Err(e);
                }
            }
        };

        if !self.first_cost_loaded {
            self.first_cost_map = load_first_cost_map(&self.ledger_path);
            self.first_cost_loaded = true;
        }
        if !self.balances_loaded {
            self.balances = load_cached_balances(&self.secrets_path, &cfg);
            self.balances_loaded = true;
        }

        let router_val = match &self.router_cache {
            Some((ts, val)) if ts.elapsed() < Duration::from_secs(120) => val.clone(),
            _ => {
                let v = read_router_usage();
                self.router_cache = Some((Instant::now(), v.clone()));
                v
            }
        };

        let scan_out = scan_all_sources(&cfg, &mut self.file_state);
        self.records = scan_out.records;
        let notes = self.read_notes();

        // Write local events into SQLite first, then merge any synced remote-device records for unified multi-device view
        let gen_at = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        let ledger_info = sync_ledger_incremental(
            &self.ledger_path,
            &cfg,
            &scan_out.changed_files,
            &scan_out.removed_files,
            &self.records,
            &self.file_state,
            &scan_out.project_roots,
            &mut self.first_cost_map,
            &gen_at,
        );
        if ledger_info.get("ok").and_then(|x| x.as_bool()) == Some(false) {
            let err_msg = ledger_info.get("error").and_then(|x| x.as_str()).unwrap_or("unknown");
            let log_path = self.app_dir.join("data").join("monitor.log");
            let line = format!("[{}] LEDGER_ERR: {}\n", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"), err_msg);
            let _ = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(log_path)
                .and_then(|mut f| std::io::Write::write_all(&mut f, line.as_bytes()));
        }

        let remote_recs = sync::load_synced_remote_records(&self.ledger_path, &cfg.device_id);
        let mut combined_records = self.records.clone();
        if !remote_recs.is_empty() {
            let local_hashes: HashSet<String> = self.records.iter().map(ledger::hash_record).collect();
            for (_dev, r) in remote_recs {
                if !local_hashes.contains(&r.event_id) {
                    combined_records.push(r);
                }
            }
        }
        self.records = combined_records;

        // Compute per-group cumulative CNY totals to power real-balance deviation calibration
        let mut group_total_cny: HashMap<String, f64> = HashMap::new();
        for r in &self.records {
            let grp = pricing::get_record_group(&cfg, &r.model);
            let mut cny = pricing::calculate_pricing(&cfg, grp, &r.model, r.ts, r.input, r.output, r.cache_read, r.cache_write).cny;
            if cfg.pricing_history_mode == "preserve-first" {
                let h = ledger::hash_record(r);
                if let Some(&saved) = self.first_cost_map.get(&h) {
                    cny = saved;
                }
            }
            *group_total_cny.entry(grp.id.clone()).or_insert(0.0) += cny;
        }
        let calibrations = compute_balance_calibrations(
            &self.calibrations_path,
            &cfg,
            &self.balances,
            &group_total_cny,
        );

        let mut data = aggregate_snapshot(
            &cfg,
            &self.records,
            &scan_out.diagnostics,
            &scan_out.session_meta,
            scan_out.files_seen_count,
            scan_out.reused_files,
            scan_out.rebuilt_files,
            &notes,
            &self.first_cost_map,
            router_val,
            &self.balances,
            &calibrations,
        );

        let sync_status = sync::get_sync_status(&self.sync_secrets_path, &self.ledger_path, &cfg);
        let elapsed_ms = (t0.elapsed().as_secs_f64() * 10000.0).round() / 10.0;
        self.last_scan_ms = elapsed_ms;
        self.last_scan_at = Some(Instant::now());

        if let Some(obj) = data.as_object_mut() {
            obj.insert("ledger".into(), ledger_info);
            obj.insert("syncDevices".into(), sync_status.get("devices").cloned().unwrap_or_else(|| json!([])));
            obj.insert("scanDurationMs".into(), json!(elapsed_ms));
            obj.insert("scanPending".into(), json!(false));
            obj.insert("scanError".into(), json!(false));
        }

        self.update_history(&data, &cfg.pricing_fingerprint);
        let _ = write_json_atomic(&self.snapshot_path, &data);
        if let Ok(mut fc) = self.fast_cache.lock() {
            *fc = Some(Arc::new(ReadSnapshot {
                snapshot: data.clone(),
                cfg: Some(cfg),
                records: self.records.clone(),
                first_cost_map: self.first_cost_map.clone(),
                ledger_path: self.ledger_path.clone(),
                notes_path: self.notes_path.clone(),
                config_path: self.config_path.clone(),
            }));
        }
        self.cache = Some(data.clone());
        Ok(data)
    }

    fn get_or_scan(&mut self, force: bool) -> Result<Value, String> {
        let stale = self
            .last_scan_at
            .map(|t| t.elapsed() >= Duration::from_secs(30))
            .unwrap_or(true);
        if force || stale || self.cache.is_none() {
            self.perform_scan()
        } else {
            Ok(self.cache.clone().unwrap())
        }
    }
}

type SharedEngine = Arc<Mutex<EngineCore>>;

#[cfg(target_os = "windows")]
fn send_windows_toast(title: &str, message: &str) {
    let title = title.to_string();
    let message = message.to_string();
    std::thread::spawn(move || {
        use windows::core::HSTRING;
        use windows::UI::Notifications::{ToastNotification, ToastNotificationManager, ToastTemplateType};

        let Ok(xml) = ToastNotificationManager::GetTemplateContent(ToastTemplateType::ToastText02) else {
            return;
        };
        let Ok(tag) = xml.GetElementsByTagName(&HSTRING::from("text")) else {
            return;
        };
        if let Ok(n0) = tag.Item(0) {
            if let Ok(txt) = xml.CreateTextNode(&HSTRING::from(title)) {
                let _ = n0.AppendChild(&txt);
            }
        }
        if let Ok(n1) = tag.Item(1) {
            if let Ok(txt) = xml.CreateTextNode(&HSTRING::from(message)) {
                let _ = n1.AppendChild(&txt);
            }
        }
        if let Ok(toast) = ToastNotification::CreateToastNotification(&xml) {
            if let Ok(notifier) = ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from("Token Monitor")) {
                let _ = notifier.Show(&toast);
            }
        }
    });
}

#[cfg(target_os = "macos")]
fn send_windows_toast(title: &str, message: &str) {
    let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let script = format!(
        "display notification \"{}\" with title \"{}\"",
        esc(message),
        esc(title)
    );
    std::thread::spawn(move || {
        let _ = Command::new("osascript")
            .args(["-e", &script])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    });
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn send_windows_toast(_title: &str, _message: &str) {}

fn notify_and_broadcast(app: &AppHandle, engine: &SharedEngine, data: &Value) {
    // 1. Update tray tooltip
    let today_tok = data.pointer("/todayTotals/totalTokens").and_then(|x| x.as_i64()).unwrap_or(0);
    let today_cny = data.pointer("/anomaly/todayCostCny").and_then(|x| x.as_f64()).unwrap_or(0.0);
    let month_cny = data.pointer("/quota/valueCny").and_then(|x| x.as_f64()).unwrap_or(0.0);
    if let Some(tray) = app.tray_by_id("main-tray") {
        let tip = format!(
            "Token Monitor v{APP_VERSION}\n今日 {} · ¥{:.2}\n本月 ¥{:.2}",
            format_tokens(today_tok),
            today_cny,
            month_cny
        );
        let _ = tray.set_tooltip(Some(tip));
    }

    // 2. Broadcast live event to main + tray-popover + mini-hud
    let _ = app.emit("scan-updated", data);

    // 3. Check anomaly & FinOps context stop-loss alerts
    if let Ok(mut guard) = engine.lock() {
        if data.pointer("/anomaly/isAnomaly").and_then(|x| x.as_bool()) == Some(true) {
            let day = data.get("today").and_then(|x| x.as_str()).unwrap_or("");
            let sev = data.pointer("/anomaly/severity").and_then(|x| x.as_str()).unwrap_or("warning");
            let reason = data
                .pointer("/anomaly/reasons/0")
                .and_then(|x| x.as_str())
                .unwrap_or("今日用量超过历史基线");
            let sig = format!("anom|{day}|{sev}|{reason}");
            if guard.notified_signatures.insert(sig.clone()) {
                let msg = format!("{day}：{reason}");
                send_windows_toast("Token Monitor 用量预警", &msg);
                if let Some(alerts) = app.try_state::<Arc<AlertDispatcher>>() {
                    alerts.dispatch_async(
                        "budget_anomaly",
                        &sig,
                        "Token Monitor 用量预警".into(),
                        msg,
                        sev,
                        json!({ "day": day, "severity": sev, "reason": reason }),
                    );
                }
            }
        }
        if let Some(first_ctx) = data.pointer("/finops/contextAlerts/0") {
            let sess = first_ctx.get("session").and_then(|x| x.as_str()).unwrap_or("");
            let advice = first_ctx.get("advice").and_then(|x| x.as_str()).unwrap_or("");
            let sig = format!("ctx|{}|{}", data.get("today").and_then(|x| x.as_str()).unwrap_or(""), sess);
            if !sess.is_empty() && !advice.is_empty() && guard.notified_signatures.insert(sig.clone()) {
                send_windows_toast("上下文膨胀止损提醒", advice);
                if let Some(alerts) = app.try_state::<Arc<AlertDispatcher>>() {
                    alerts.dispatch_async(
                        "context_stoploss",
                        &sig,
                        "上下文膨胀止损提醒".into(),
                        advice.to_string(),
                        "warning",
                        json!({ "session": sess }),
                    );
                }
            }
        }
    }
}

fn scan_and_emit(app: &AppHandle, engine: &SharedEngine, force: bool) -> Result<Value, String> {
    let data = {
        let mut guard = engine.lock().map_err(|_| "引擎锁繁忙".to_string())?;
        guard.get_or_scan(force)?
    };
    notify_and_broadcast(app, engine, &data);
    Ok(data)
}

fn show_main_window(app: &AppHandle, tab: Option<&str>) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_always_on_top(true);
        let _ = window.set_always_on_top(false);
        let _ = window.set_focus();
        if let Some(t) = tab {
            let _ = app.emit("navigate-tab", t);
        }
    }
}

struct UiStateStore {
    path: PathBuf,
    lock: Mutex<()>,
    pending_hud_pos: Mutex<Option<(i32, i32)>>,
    flush_scheduled: Mutex<bool>,
}

impl UiStateStore {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            lock: Mutex::new(()),
            pending_hud_pos: Mutex::new(None),
            flush_scheduled: Mutex::new(false),
        }
    }
}

fn load_ui_state_file(path: &Path) -> Value {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok())
        .filter(|v: &Value| v.is_object())
        .unwrap_or_else(|| json!({ "appearance": "dark", "hudVisible": false }))
}

fn patch_ui_state(app: &AppHandle, patch: Value) {
    let Some(store) = app.try_state::<UiStateStore>() else { return };
    let Ok(_guard) = store.lock.lock() else { return };
    let mut cur = load_ui_state_file(&store.path);
    if let (Some(dst), Some(src)) = (cur.as_object_mut(), patch.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    let _ = write_json_atomic(&store.path, &cur);
}

fn read_ui_state(app: &AppHandle) -> Value {
    if let Some(store) = app.try_state::<UiStateStore>() {
        if let Ok(_guard) = store.lock.lock() {
            return load_ui_state_file(&store.path);
        }
    }
    json!({ "appearance": "dark", "hudVisible": false })
}

fn schedule_hud_pos_save(app: &AppHandle, x: i32, y: i32) {
    let Some(store) = app.try_state::<UiStateStore>() else { return };
    if let Ok(mut pos) = store.pending_hud_pos.lock() {
        *pos = Some((x, y));
    }
    let should_spawn = store
        .flush_scheduled
        .lock()
        .map(|mut flag| {
            if *flag {
                false
            } else {
                *flag = true;
                true
            }
        })
        .unwrap_or(false);
    if should_spawn {
        let app_c = app.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(350));
            if let Some(st) = app_c.try_state::<UiStateStore>() {
                if let Ok(mut flag) = st.flush_scheduled.lock() {
                    *flag = false;
                }
                let latest = st.pending_hud_pos.lock().ok().and_then(|mut g| g.take());
                if let Some((lx, ly)) = latest {
                    patch_ui_state(&app_c, json!({ "hudPos": { "x": lx, "y": ly } }));
                }
            }
        });
    }
}

fn ensure_popover_window(app: &AppHandle) -> Option<WebviewWindow> {
    if let Some(w) = app.get_webview_window("tray-popover") {
        return Some(w);
    }
    let is_light = read_ui_state(app).get("appearance").and_then(|x| x.as_str()) == Some("light");
    let bg = if is_light { Color(245, 246, 248, 255) } else { Color(20, 22, 27, 255) };
    WebviewWindowBuilder::new(app, "tray-popover", WebviewUrl::App("popover.html".into()))
        .title("Token Monitor Popover")
        .inner_size(340.0, 448.0)
        .resizable(false)
        .decorations(false)
        .background_color(bg)
        .always_on_top(true)
        .skip_taskbar(true)
        .visible(false)
        .focused(false)
        .build()
        .ok()
}

fn ensure_hud_window(app: &AppHandle) -> Option<WebviewWindow> {
    if let Some(w) = app.get_webview_window("mini-hud") {
        return Some(w);
    }
    WebviewWindowBuilder::new(app, "mini-hud", WebviewUrl::App("hud.html".into()))
        .title("Token Monitor HUD")
        .inner_size(276.0, 48.0)
        .resizable(false)
        .decorations(false)
        .transparent(true)
        .always_on_top(true)
        .skip_taskbar(true)
        .visible(false)
        .focused(false)
        .shadow(false)
        .build()
        .ok()
}

struct PopoverState {
    last_blur_hide: Mutex<Option<Instant>>,
    suppress_blur_until: Mutex<Option<Instant>>,
}

impl PopoverState {
    fn new() -> Self {
        Self {
            last_blur_hide: Mutex::new(None),
            suppress_blur_until: Mutex::new(None),
        }
    }
}

fn toggle_popover_at(app: &AppHandle, click_x: f64, click_y: f64) {
    let Some(pop) = ensure_popover_window(app) else {
        show_main_window(app, None);
        return;
    };
    if pop.is_visible().unwrap_or(false) {
        let _ = pop.hide();
        return;
    }
    // Prevent re-opening right after Focused(false) hid it when the user clicked the tray icon to dismiss
    if let Some(ps) = app.try_state::<PopoverState>() {
        if let Ok(guard) = ps.last_blur_hide.lock() {
            if let Some(ts) = *guard {
                if ts.elapsed() < Duration::from_millis(350) {
                    return;
                }
            }
        }
    }

    let scale = pop.scale_factor().unwrap_or(1.0);
    let w = (340.0 * scale).round() as i32;
    let h = (448.0 * scale).round() as i32;
    let cx = click_x.round() as i32;
    let cy = click_y.round() as i32;

    // Find monitor containing click point so popover never clips off the right/top/bottom screen edge
    let mon_opt = pop
        .available_monitors()
        .ok()
        .and_then(|list| {
            list.into_iter().find(|m| {
                let p = m.position();
                let s = m.size();
                cx >= p.x && cx < p.x + s.width as i32 && cy >= p.y && cy < p.y + s.height as i32
            })
        })
        .or_else(|| pop.primary_monitor().ok().flatten());

    let (x, y) = if let Some(mon) = mon_opt {
        let mp = mon.position();
        let ms = mon.size();
        let margin = (12.0 * mon.scale_factor()).round() as i32;
        let min_x = mp.x + margin;
        let max_x = (mp.x + ms.width as i32 - w - margin).max(min_x);
        let x_clamped = (cx - w / 2).clamp(min_x, max_x);

        let min_y = mp.y + margin;
        let max_y = (mp.y + ms.height as i32 - h - margin).max(min_y);
        // If tray icon is in top half (top taskbar), open below cursor; otherwise open above cursor
        let raw_y = if cy < mp.y + (ms.height as i32 / 2) {
            cy + margin
        } else {
            cy - h - margin
        };
        let y_clamped = raw_y.clamp(min_y, max_y);
        (x_clamped, y_clamped)
    } else {
        ((cx - w / 2).max(12), (cy - h - 12).max(12))
    };

    if let Some(ps) = app.try_state::<PopoverState>() {
        if let Ok(mut g) = ps.suppress_blur_until.lock() {
            *g = Some(Instant::now() + Duration::from_millis(260));
        }
    }
    let _ = pop.set_position(PhysicalPosition::new(x, y));
    let _ = pop.show();
    let _ = pop.set_focus();
}

fn set_hud_visible(app: &AppHandle, visible: Option<bool>) -> bool {
    let already_exists = app.get_webview_window("mini-hud").is_some();
    if !already_exists && visible == Some(false) {
        let _ = app.emit("hud-visibility", false);
        return false;
    }
    if let Some(ps) = app.try_state::<PopoverState>() {
        if let Ok(mut g) = ps.suppress_blur_until.lock() {
            *g = Some(Instant::now() + Duration::from_millis(450));
        }
    }
    let Some(hud) = ensure_hud_window(app) else {
        return false;
    };
    let cur = hud.is_visible().unwrap_or(false);
    let target = visible.unwrap_or(!cur);
    if target {
        if !cur {
            let ui_state = read_ui_state(app);
            let saved_x = ui_state.pointer("/hudPos/x").and_then(|v| v.as_i64()).map(|v| v as i32);
            let saved_y = ui_state.pointer("/hudPos/y").and_then(|v| v.as_i64()).map(|v| v as i32);
            let placed_from_saved = match (saved_x, saved_y) {
                (Some(sx), Some(sy)) => {
                    let on_screen = hud
                        .available_monitors()
                        .ok()
                        .map(|list| {
                            list.iter().any(|m| {
                                let p = m.position();
                                let s = m.size();
                                sx >= p.x - 40
                                    && sx < p.x + s.width as i32 - 40
                                    && sy >= p.y - 20
                                    && sy < p.y + s.height as i32 - 20
                            })
                        })
                        .unwrap_or(false);
                    if on_screen {
                        let _ = hud.set_position(PhysicalPosition::new(sx, sy));
                        true
                    } else {
                        false
                    }
                }
                _ => false,
            };
            if !placed_from_saved {
                if let Ok(Some(mon)) = hud.primary_monitor() {
                    let size = mon.size();
                    let pos = mon.position();
                    let scale = mon.scale_factor();
                    let w = (276.0 * scale) as i32;
                    let h = (48.0 * scale) as i32;
                    let x = pos.x + size.width as i32 - w - (24.0 * scale) as i32;
                    let y = pos.y + size.height as i32 - h - (72.0 * scale) as i32;
                    let _ = hud.set_position(PhysicalPosition::new(x.max(16), y.max(16)));
                }
            }
        }
        let _ = hud.show();
    } else {
        let _ = hud.hide();
    }
    patch_ui_state(app, json!({ "hudVisible": target }));
    if let Some(pop) = app.get_webview_window("tray-popover") {
        if pop.is_visible().unwrap_or(false) {
            let _ = pop.set_focus();
        }
    }
    let _ = app.emit("hud-visibility", target);
    target
}

struct FastCache(Arc<Mutex<Option<Arc<ReadSnapshot>>>>);

#[derive(Clone)]
struct AppPaths {
    app_dir: PathBuf,
    config_path: PathBuf,
    secrets_path: PathBuf,
    pricing_backup_path: PathBuf,
}

// ---------------- Tauri Async Commands (Non-blocking UI Thread) ----------------

#[tauri::command]
async fn cmd_get_data(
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
async fn cmd_rebuild_index(app: AppHandle, state: State<'_, SharedEngine>) -> Result<Value, String> {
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
async fn cmd_get_day(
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
async fn cmd_save_note(app: AppHandle, state: State<'_, SharedEngine>, date: String, note: String) -> Result<Value, String> {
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
async fn cmd_session_analysis(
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
async fn cmd_simulate_what_if(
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
async fn cmd_finops_radar(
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
async fn cmd_get_config(
    app: AppHandle,
    state: State<'_, SharedEngine>,
    fast: State<'_, FastCache>,
    paths: State<'_, AppPaths>,
) -> Result<Value, String> {
    let fast_raw = fast
        .0
        .lock()
        .ok()
        .and_then(|g| g.as_ref().and_then(|s| s.cfg.as_ref().map(|c| c.raw.clone())));
    let raw = if let Some(r) = fast_raw {
        r
    } else if let Ok(mut guard) = state.try_lock() {
        if guard.cfg.is_none() {
            guard.cfg = load_monitor_config(&guard.config_path, &guard.app_dir).ok();
        }
        guard
            .cfg
            .as_ref()
            .map(|c| c.raw.clone())
            .unwrap_or_else(config::default_config_json)
    } else {
        load_monitor_config(&paths.config_path, &paths.app_dir)
            .map(|c| c.raw)
            .unwrap_or_else(|_| config::default_config_json())
    };
    let secrets_path = paths.secrets_path.clone();
    let backup_path = paths.pricing_backup_path.clone();
    let hud_visible = app
        .get_webview_window("mini-hud")
        .and_then(|w| w.is_visible().ok())
        .unwrap_or(false);
    let ui_state = read_ui_state(&app);
    let appearance = ui_state
        .get("appearance")
        .and_then(|x| x.as_str())
        .unwrap_or("dark")
        .to_string();

    let (auto_start, key_status, pricing_backup_available) =
        tauri::async_runtime::spawn_blocking(move || {
            let mut auto_start = false;
            #[cfg(target_os = "windows")]
            {
                let mut cmd = Command::new("reg.exe");
                cmd.args([
                    "query",
                    "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run",
                    "/v",
                    "TokenMonitor",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW);
                if let Ok(st) = cmd.status() {
                    auto_start = st.success();
                }
            }
            #[cfg(target_os = "macos")]
            {
                if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
                    let plist = home
                        .join("Library")
                        .join("LaunchAgents")
                        .join("com.local.token-monitor.plist");
                    auto_start = plist.is_file();
                }
            }
            let key_status = list_configured_key_status(&secrets_path);
            let pricing_backup_available = backup_path.exists();
            (auto_start, key_status, pricing_backup_available)
        })
        .await
        .map_err(|e| e.to_string())?;

    Ok(json!({
        "ok": true,
        "version": APP_VERSION,
        "config": raw,
        "autoStart": auto_start,
        "hudVisible": hud_visible,
        "appearance": appearance,
        "configuredKeys": key_status,
        "pricingBackupAvailable": pricing_backup_available
    }))
}

#[tauri::command]
async fn cmd_save_config(app: AppHandle, state: State<'_, SharedEngine>, patch: Value) -> Result<Value, String> {
    {
        let guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        let mut current: Value = fs::read_to_string(&guard.config_path)
            .ok()
            .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok())
            .unwrap_or_else(config::default_config_json);

        if let Some(rate) = patch.get("usdToCny").and_then(|x| x.as_f64()) {
            if rate > 0.0 && rate <= 100.0 {
                current["usdToCny"] = json!(rate);
            }
        }
        if !current["runtime"].is_object() {
            current["runtime"] = json!({});
        }
        if let Some(mode) = patch.get("pricingHistoryMode").and_then(|x| x.as_str()) {
            if mode == "preserve-first" || mode == "current" {
                current["runtime"]["pricingHistoryMode"] = json!(mode);
            }
        }
        if let Some(u_url) = patch.get("updateUrl").and_then(|x| x.as_str()) {
            current["runtime"]["updateUrl"] = json!(u_url.trim());
        }
        if let Some(u_sec) = patch.get("updateSigningSecret").and_then(|x| x.as_str()) {
            current["runtime"]["updateSigningSecret"] = json!(u_sec.trim());
        }
        if let Some(ps) = patch.get("pricingSyncSource").and_then(|x| x.as_str()) {
            current["runtime"]["pricingSyncSource"] = json!(ps.trim());
        }
        if let Some(pu) = patch.get("pricingSyncCustomUrl").and_then(|x| x.as_str()) {
            current["runtime"]["pricingSyncCustomUrl"] = json!(pu.trim());
        }
        if let Some(dn) = patch.get("deviceName").and_then(|x| x.as_str()) {
            if !dn.trim().is_empty() {
                current["runtime"]["deviceName"] = json!(dn.trim());
            }
        }
        if let Some(anom) = patch.get("anomalyDetection").and_then(|x| x.as_object()) {
            if !current["runtime"]["anomalyDetection"].is_object() {
                current["runtime"]["anomalyDetection"] = json!({});
            }
            if let Some(dst) = current["runtime"]["anomalyDetection"].as_object_mut() {
                for (k, v) in anom {
                    dst.insert(k.clone(), v.clone());
                }
            }
        }
        if let Some(g_patches) = patch.get("groups").and_then(|x| x.as_array()) {
            if let Some(groups) = current.get_mut("groups").and_then(|x| x.as_array_mut()) {
                for gp in g_patches {
                    let Some(gid) = gp.get("id").and_then(|x| x.as_str()) else { continue };
                    let Some(target) = groups.iter_mut().find(|g| g.get("id").and_then(|x| x.as_str()) == Some(gid)) else {
                        continue;
                    };
                    if let Some(qtok) = gp.get("quotaMonthlyTokens").and_then(|x| x.as_i64()) {
                        target["quotaMonthlyTokens"] = json!(qtok.max(0));
                    }
                    if let Some(fee) = gp.get("memberFeeCny").and_then(|x| x.as_f64()) {
                        target["memberFeeCny"] = json!(fee.max(0.0));
                    }
                    if let Some(cal) = gp.get("calibrationFactor").and_then(|x| x.as_f64()) {
                        if cal.is_finite() && cal >= 0.25 && cal <= 4.0 {
                            target["calibrationFactor"] = json!((cal * 1000.0).round() / 1000.0);
                        }
                    }
                    if let Some(qw) = gp.get("quotaWindows").and_then(|x| x.as_array()) {
                        target["quotaWindows"] = Value::Array(qw.clone());
                    }
                    if let Some(m_patches) = gp.get("models").and_then(|x| x.as_array()) {
                        if let Some(models) = target.pointer_mut("/pricing/models").and_then(|x| x.as_array_mut()) {
                            for mp in m_patches {
                                let Some(mkey) = mp.get("match").and_then(|x| x.as_str()) else { continue };
                                if let Some(tm) = models.iter_mut().find(|m| m.get("match").and_then(|x| x.as_str()) == Some(mkey)) {
                                    for field in ["input", "output", "cacheRead", "cacheWrite", "cacheWrite5m", "cacheWrite1h", "reasoning"] {
                                        if let Some(val) = mp.get(field).and_then(|x| x.as_f64()) {
                                            tm[field] = json!(val.max(0.0));
                                        }
                                    }
                                    if let Some(pinned) = mp.get("pinned").and_then(|x| x.as_bool()) {
                                        tm["pinned"] = json!(pinned);
                                    }
                                    if let Some(tiers) = mp.get("tiers").and_then(|x| x.as_array()) {
                                        tm["tiers"] = Value::Array(tiers.clone());
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        write_json_atomic(&guard.config_path, &current)?;
    }
    let _ = scan_and_emit(&app, state.inner(), true)?;
    Ok(json!({ "ok": true }))
}

#[tauri::command]
async fn cmd_set_autostart(enabled: bool) -> Result<Value, String> {
    #[cfg(target_os = "windows")]
    {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let mut cmd = Command::new("reg.exe");
        cmd.stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
        if enabled {
            cmd.args([
                "add",
                "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run",
                "/v",
                "TokenMonitor",
                "/t",
                "REG_SZ",
                "/d",
                &format!("\"{}\"", exe.to_string_lossy()),
                "/f",
            ]);
        } else {
            cmd.args([
                "delete",
                "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run",
                "/v",
                "TokenMonitor",
                "/f",
            ]);
        }
        let _ = cmd.status();
    }
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| "无法获取 HOME 目录".to_string())?;
        let agents_dir = home.join("Library").join("LaunchAgents");
        let plist_path = agents_dir.join("com.local.token-monitor.plist");
        if enabled {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let exe_xml = exe
                .to_string_lossy()
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;");
            fs::create_dir_all(&agents_dir).map_err(|e| e.to_string())?;
            let plist = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>com.local.token-monitor</string>
  <key>ProgramArguments</key>
  <array>
    <string>{exe_xml}</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
</dict>
</plist>
"#
            );
            fs::write(&plist_path, plist).map_err(|e| e.to_string())?;
        } else if plist_path.exists() {
            let _ = fs::remove_file(&plist_path);
        }
    }
    Ok(json!({ "ok": true, "enabled": enabled }))
}

#[tauri::command]
async fn cmd_add_provider(app: AppHandle, state: State<'_, SharedEngine>, payload: Value) -> Result<Value, String> {
    {
        let guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        let label = payload.get("label").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
        if label.is_empty() {
            return Err("供应商名称不能为空".into());
        }
        let slug: String = label
            .to_lowercase()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
            .collect::<String>()
            .trim_matches('-')
            .to_string();
        let id = if slug.is_empty() {
            format!("provider-{}", chrono::Local::now().timestamp())
        } else {
            slug
        };
        let match_str = payload.get("match").and_then(|x| x.as_str()).unwrap_or("");
        let matches: Vec<String> = match_str
            .split([',', '，', '\n'])
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if matches.is_empty() {
            return Err("至少填写一个模型匹配关键词".into());
        }
        let mut current: Value = fs::read_to_string(&guard.config_path)
            .ok()
            .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok())
            .unwrap_or_else(config::default_config_json);
        let groups = current["groups"].as_array_mut().ok_or("groups 格式错误")?;
        if groups.iter().any(|g| g.get("id").and_then(|x| x.as_str()) == Some(&id)) {
            return Err(format!("供应商 ID {id} 已存在"));
        }
        let cur = if payload.get("currency").and_then(|x| x.as_str()) == Some("CNY") { "CNY" } else { "USD" };
        let kind = if payload.get("quotaKind").and_then(|x| x.as_str()) == Some("subscription") {
            "subscription"
        } else {
            "payg"
        };
        let inp = payload.get("input").and_then(|x| x.as_f64()).unwrap_or(0.0).max(0.0);
        let outp = payload.get("output").and_then(|x| x.as_f64()).unwrap_or(0.0).max(0.0);
        let cr = payload.get("cacheRead").and_then(|x| x.as_f64()).unwrap_or(0.0).max(0.0);
        let bp = payload.get("balanceProvider").and_then(|x| x.as_str()).unwrap_or("");
        let burl = payload.get("balanceBaseUrl").and_then(|x| x.as_str()).unwrap_or("");

        groups.push(json!({
            "id": id,
            "label": label,
            "plan": if kind == "subscription" { format!("{label} 订阅额度") } else { format!("{label} 按量计费") },
            "match": matches,
            "quotaMonthlyTokens": payload.get("quotaMonthlyTokens").and_then(|x| x.as_i64()).unwrap_or(0).max(0),
            "quotaKind": kind,
            "trackCache": true,
            "currency": cur,
            "memberFeeCny": payload.get("memberFeeCny").and_then(|x| x.as_f64()).unwrap_or(0.0).max(0.0),
            "balanceProvider": bp,
            "balanceBaseUrl": burl,
            "pricing": {
                "models": [{ "match": matches[0], "input": inp, "output": outp, "cacheRead": cr }],
                "default": { "input": inp, "output": outp, "cacheRead": cr }
            }
        }));
        write_json_atomic(&guard.config_path, &current)?;
    }
    let _ = scan_and_emit(&app, state.inner(), true)?;
    Ok(json!({ "ok": true }))
}

#[tauri::command]
async fn cmd_delete_provider(app: AppHandle, state: State<'_, SharedEngine>, id: String) -> Result<Value, String> {
    {
        let guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        let mut current: Value = fs::read_to_string(&guard.config_path)
            .ok()
            .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok())
            .unwrap_or_else(config::default_config_json);
        if current.get("primaryGroupId").and_then(|x| x.as_str()) == Some(&id) {
            return Err("不能删除主订阅分组".into());
        }
        if let Some(arr) = current.get_mut("groups").and_then(|x| x.as_array_mut()) {
            arr.retain(|g| g.get("id").and_then(|x| x.as_str()) != Some(&id));
        }
        write_json_atomic(&guard.config_path, &current)?;
    }
    let _ = scan_and_emit(&app, state.inner(), true)?;
    Ok(json!({ "ok": true }))
}

#[tauri::command]
async fn cmd_add_model(app: AppHandle, state: State<'_, SharedEngine>, payload: Value) -> Result<Value, String> {
    {
        let guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        let gid = payload.get("groupId").and_then(|x| x.as_str()).unwrap_or("").trim();
        let mkey = payload.get("match").and_then(|x| x.as_str()).unwrap_or("").trim();
        if gid.is_empty() || mkey.is_empty() {
            return Err("缺少供应商或模型名称".into());
        }
        let mut current: Value = fs::read_to_string(&guard.config_path)
            .ok()
            .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok())
            .unwrap_or_else(config::default_config_json);
        let groups = current["groups"].as_array_mut().ok_or("配置错误")?;
        let g = groups
            .iter_mut()
            .find(|x| x.get("id").and_then(|s| s.as_str()) == Some(gid))
            .ok_or("未找到供应商")?;
        if !g["pricing"]["models"].is_array() {
            g["pricing"]["models"] = json!([]);
        }
        let entry = json!({
            "match": mkey,
            "input": payload.get("input").and_then(|x| x.as_f64()).unwrap_or(0.0).max(0.0),
            "output": payload.get("output").and_then(|x| x.as_f64()).unwrap_or(0.0).max(0.0),
            "cacheRead": payload.get("cacheRead").and_then(|x| x.as_f64()).unwrap_or(0.0).max(0.0),
        });
        let models = g["pricing"]["models"].as_array_mut().unwrap();
        if let Some(ex) = models.iter_mut().find(|m| m.get("match").and_then(|s| s.as_str()) == Some(mkey)) {
            *ex = entry;
        } else {
            models.push(entry);
        }
        if !g["match"].is_array() {
            g["match"] = json!([]);
        }
        let mkey_low = mkey.to_lowercase();
        let match_arr = g["match"].as_array_mut().unwrap();
        let already_matched = match_arr.iter().any(|p| {
            p.as_str()
                .map(|s| !s.is_empty() && mkey_low.contains(&s.to_lowercase()))
                .unwrap_or(false)
        });
        if !already_matched {
            match_arr.push(json!(mkey));
        }
        write_json_atomic(&guard.config_path, &current)?;
    }
    let _ = scan_and_emit(&app, state.inner(), true)?;
    Ok(json!({ "ok": true }))
}

#[tauri::command]
async fn cmd_merge_default_catalog(app: AppHandle, state: State<'_, SharedEngine>) -> Result<Value, String> {
    let mut added_groups = 0usize;
    let mut added_models = 0usize;
    let mut added_sources = 0usize;
    {
        let guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        let mut current: Value = fs::read_to_string(&guard.config_path)
            .ok()
            .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok())
            .unwrap_or_else(config::default_config_json);
        let def = config::default_config_json();

        if !current["groups"].is_array() {
            current["groups"] = json!([]);
        }
        if let (Some(cur_groups), Some(def_groups)) = (current["groups"].as_array_mut(), def["groups"].as_array()) {
            for dg in def_groups {
                let Some(dg_id) = dg.get("id").and_then(|x| x.as_str()) else { continue };
                if let Some(cg) = cur_groups.iter_mut().find(|g| g.get("id").and_then(|x| x.as_str()) == Some(dg_id)) {
                    if let Some(def_pats) = dg.get("match").and_then(|x| x.as_array()) {
                        if !cg["match"].is_array() {
                            cg["match"] = json!([]);
                        }
                        let cur_pats = cg["match"].as_array_mut().unwrap();
                        for p in def_pats {
                            if let Some(ps) = p.as_str() {
                                if !cur_pats.iter().any(|x| x.as_str() == Some(ps)) {
                                    cur_pats.push(json!(ps));
                                }
                            }
                        }
                    }
                    if let Some(def_models) = dg.pointer("/pricing/models").and_then(|x| x.as_array()) {
                        if !cg["pricing"]["models"].is_array() {
                            cg["pricing"]["models"] = json!([]);
                        }
                        let cur_models = cg["pricing"]["models"].as_array_mut().unwrap();
                        for dm in def_models {
                            let Some(mk) = dm.get("match").and_then(|x| x.as_str()) else { continue };
                            if !cur_models.iter().any(|x| x.get("match").and_then(|s| s.as_str()) == Some(mk)) {
                                cur_models.push(dm.clone());
                                added_models += 1;
                            }
                        }
                    }
                    if cg.pointer("/pricing/default").map(|v| v.is_null()).unwrap_or(true) {
                        if let Some(def_rate) = dg.pointer("/pricing/default") {
                            if !def_rate.is_null() {
                                cg["pricing"]["default"] = def_rate.clone();
                            }
                        }
                    }
                } else {
                    cur_groups.push(dg.clone());
                    added_groups += 1;
                }
            }
        }

        if !current["sources"].is_array() {
            current["sources"] = json!([]);
        }
        if let (Some(cur_sources), Some(def_sources)) = (current["sources"].as_array_mut(), def["sources"].as_array()) {
            for ds in def_sources {
                let Some(ds_id) = ds.get("id").and_then(|x| x.as_str()) else { continue };
                if !cur_sources.iter().any(|s| s.get("id").and_then(|x| x.as_str()) == Some(ds_id)) {
                    cur_sources.push(ds.clone());
                    added_sources += 1;
                }
            }
        }

        write_json_atomic(&guard.config_path, &current)?;
    }
    let _ = scan_and_emit(&app, state.inner(), true)?;
    Ok(json!({
        "ok": true,
        "addedGroups": added_groups,
        "addedModels": added_models,
        "addedSources": added_sources
    }))
}

#[tauri::command]
async fn cmd_save_source(app: AppHandle, state: State<'_, SharedEngine>, payload: Value) -> Result<Value, String> {
    {
        let guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        let mut current: Value = fs::read_to_string(&guard.config_path)
            .ok()
            .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok())
            .unwrap_or_else(config::default_config_json);
        if !current["sources"].is_array() {
            current["sources"] = json!([]);
        }
        let sources = current["sources"].as_array_mut().unwrap();
        if payload.get("toggleOnly").and_then(|x| x.as_bool()) == Some(true) {
            let sid = payload.get("id").and_then(|x| x.as_str()).unwrap_or("");
            if let Some(s) = sources.iter_mut().find(|x| x.get("id").and_then(|i| i.as_str()) == Some(sid)) {
                s["enabled"] = json!(payload.get("enabled").and_then(|x| x.as_bool()).unwrap_or(true));
            }
        } else {
            let tool = payload.get("tool").and_then(|x| x.as_str()).unwrap_or("").trim();
            let root = payload.get("root").and_then(|x| x.as_str()).unwrap_or("").trim();
            if tool.is_empty() || root.is_empty() {
                return Err("工具名称和日志目录路径不能为空".into());
            }
            let slug: String = tool
                .to_lowercase()
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' })
                .collect::<String>()
                .trim_matches('-')
                .to_string();
            let id = if slug.is_empty() {
                format!("src-{}", chrono::Local::now().timestamp())
            } else {
                slug
            };
            sources.push(json!({
                "id": id,
                "tool": tool,
                "root": root,
                "filter": payload.get("filter").and_then(|x| x.as_str()).unwrap_or("*.jsonl"),
                "parser": payload.get("parser").and_then(|x| x.as_str()).unwrap_or("generic-jsonl"),
                "enabled": true,
                "optional": true,
                "useProjectIndex": false
            }));
        }
        write_json_atomic(&guard.config_path, &current)?;
    }
    let _ = scan_and_emit(&app, state.inner(), true)?;
    Ok(json!({ "ok": true }))
}

#[tauri::command]
async fn cmd_delete_source(app: AppHandle, state: State<'_, SharedEngine>, id: String) -> Result<Value, String> {
    {
        let guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        let mut current: Value = fs::read_to_string(&guard.config_path)
            .ok()
            .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok())
            .unwrap_or_else(config::default_config_json);
        if let Some(arr) = current.get_mut("sources").and_then(|x| x.as_array_mut()) {
            arr.retain(|s| s.get("id").and_then(|x| x.as_str()) != Some(&id));
        }
        write_json_atomic(&guard.config_path, &current)?;
    }
    let _ = scan_and_emit(&app, state.inner(), true)?;
    Ok(json!({ "ok": true }))
}

#[tauri::command]
async fn cmd_set_balance_key(
    app: AppHandle,
    state: State<'_, SharedEngine>,
    group_id: String,
    balance_provider: String,
    base_url: String,
    api_key: String,
) -> Result<Value, String> {
    let (secrets_path, cfg) = {
        let mut guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        // Persist balanceProvider & balanceBaseUrl on group in monitor-config.json
        let mut current: Value = fs::read_to_string(&guard.config_path)
            .ok()
            .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok())
            .unwrap_or_else(config::default_config_json);
        if let Some(groups) = current.get_mut("groups").and_then(|x| x.as_array_mut()) {
            if let Some(g) = groups.iter_mut().find(|x| x.get("id").and_then(|s| s.as_str()) == Some(&group_id)) {
                if !balance_provider.is_empty() {
                    g["balanceProvider"] = json!(balance_provider);
                }
                g["balanceBaseUrl"] = json!(base_url);
            }
        }
        write_json_atomic(&guard.config_path, &current)?;
        set_provider_api_key(&guard.secrets_path, &group_id, &api_key)?;
        let cfg = load_monitor_config(&guard.config_path, &guard.app_dir)?;
        guard.cfg = Some(cfg.clone());
        (guard.secrets_path.clone(), cfg)
    };

    let updated = if api_key.trim().is_empty() {
        load_cached_balances(&secrets_path, &cfg)
    } else {
        refresh_all_balances(&secrets_path, &cfg, Some(&group_id))
    };
    {
        let mut guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        guard.balances = updated;
        guard.balances_loaded = true;
    }
    let _ = scan_and_emit(&app, state.inner(), true)?;
    Ok(json!({ "ok": true }))
}

#[tauri::command]
async fn cmd_refresh_balances(
    app: AppHandle,
    state: State<'_, SharedEngine>,
    group_id: Option<String>,
) -> Result<Value, String> {
    let (secrets_path, cfg) = {
        let mut guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        if guard.cfg.is_none() {
            let _ = guard.perform_scan()?;
        }
        (
            guard.secrets_path.clone(),
            guard.cfg.clone().ok_or("配置未加载")?,
        )
    };
    let updated = refresh_all_balances(&secrets_path, &cfg, group_id.as_deref());
    {
        let mut guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        guard.balances = updated;
        guard.balances_loaded = true;
    }
    let data = scan_and_emit(&app, state.inner(), true)?;
    Ok(json!({ "ok": true, "quota": data.get("quota") }))
}

#[tauri::command]
async fn cmd_export_data(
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
async fn cmd_export_pricing(state: State<'_, SharedEngine>, fast: State<'_, FastCache>) -> Result<Value, String> {
    let config_path = if let Some(cached) = fast.0.lock().ok().and_then(|g| g.clone()) {
        cached.config_path.clone()
    } else {
        let guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        guard.config_path.clone()
    };
    let current: Value = fs::read_to_string(&config_path)
        .ok()
        .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok())
        .unwrap_or_else(config::default_config_json);
    let payload = json!({
        "schema": "token-monitor-pricing-v1",
        "exportedAt": chrono::Local::now().to_rfc3339(),
        "usdToCny": current.get("usdToCny").and_then(|x| x.as_f64()).unwrap_or(7.1),
        "groups": current.get("groups").cloned().unwrap_or_else(|| json!([]))
    });
    let content = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".into());
    Ok(json!({
        "ok": true,
        "filename": "token-monitor-pricing.json",
        "mime": "application/json;charset=utf-8",
        "content": content
    }))
}

#[tauri::command]
async fn cmd_import_pricing(app: AppHandle, state: State<'_, SharedEngine>, json_text: String) -> Result<Value, String> {
    let parsed: Value = serde_json::from_str(json_text.trim_start_matches('\u{feff}'))
        .map_err(|e| format!("JSON 解析失败: {e}"))?;
    let imported_groups = parsed
        .get("groups")
        .and_then(|x| x.as_array())
        .ok_or("缺少 groups 数组字段")?;
    let mut updated_count = 0usize;
    let mut added_count = 0usize;
    {
        let guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        let mut current: Value = fs::read_to_string(&guard.config_path)
            .ok()
            .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok())
            .unwrap_or_else(config::default_config_json);
        if let Some(rate) = parsed.get("usdToCny").and_then(|x| x.as_f64()) {
            if rate > 0.0 && rate < 100.0 {
                current["usdToCny"] = json!(rate);
            }
        }
        if !current["groups"].is_array() {
            current["groups"] = json!([]);
        }
        let cur_groups = current["groups"].as_array_mut().unwrap();
        for ig in imported_groups {
            let Some(ig_id) = ig.get("id").and_then(|x| x.as_str()) else { continue };
            if let Some(cg) = cur_groups.iter_mut().find(|g| g.get("id").and_then(|x| x.as_str()) == Some(ig_id)) {
                if let Some(m) = ig.get("match") {
                    if m.is_array() { cg["match"] = m.clone(); }
                }
                if let Some(p) = ig.get("pricing") {
                    if p.is_object() { cg["pricing"] = p.clone(); }
                }
                if let Some(c) = ig.get("currency") {
                    if c.is_string() { cg["currency"] = c.clone(); }
                }
                updated_count += 1;
            } else {
                cur_groups.push(ig.clone());
                added_count += 1;
            }
        }
        write_json_atomic(&guard.config_path, &current)?;
    }
    let _ = scan_and_emit(&app, state.inner(), true)?;
    Ok(json!({ "ok": true, "updated": updated_count, "added": added_count }))
}

#[tauri::command]
async fn cmd_toggle_hud(app: AppHandle, visible: Option<bool>) -> Result<Value, String> {
    let now_vis = set_hud_visible(&app, visible);
    Ok(json!({ "ok": true, "visible": now_vis }))
}

#[tauri::command]
async fn cmd_window_action(window: WebviewWindow, action: String) -> Result<Value, String> {
    match action.as_str() {
        "minimize" => {
            window.minimize().map_err(|e| e.to_string())?;
        }
        "toggle-maximize" => {
            if window.is_maximized().unwrap_or(false) {
                window.unmaximize().map_err(|e| e.to_string())?;
            } else {
                window.maximize().map_err(|e| e.to_string())?;
            }
        }
        "hide" => {
            window.hide().map_err(|e| e.to_string())?;
        }
        "start-dragging" => {
            window.start_dragging().map_err(|e| e.to_string())?;
        }
        _ => return Err(format!("unknown window action: {action}")),
    }
    Ok(json!({ "ok": true }))
}

#[tauri::command]
async fn cmd_open_main_window(app: AppHandle, tab: Option<String>) -> Result<Value, String> {
    if let Some(pop) = app.get_webview_window("tray-popover") {
        let _ = pop.hide();
    }
    show_main_window(&app, tab.as_deref());
    Ok(json!({ "ok": true }))
}

#[tauri::command]
async fn cmd_set_appearance(app: AppHandle, mode: String) -> Result<Value, String> {
    let normalized = if mode == "light" { "light" } else { "dark" };
    patch_ui_state(&app, json!({ "appearance": normalized }));
    if let Some(pop) = app.get_webview_window("tray-popover") {
        let bg = if normalized == "light" {
            Color(245, 246, 248, 255)
        } else {
            Color(20, 22, 27, 255)
        };
        let _ = pop.set_background_color(Some(bg));
    }
    let _ = app.emit("appearance-changed", normalized);
    Ok(json!({ "ok": true, "appearance": normalized }))
}

#[tauri::command]
async fn cmd_pick_folder() -> Result<Value, String> {
    #[cfg(target_os = "windows")]
    {
        let ps = "Add-Type -AssemblyName System.Windows.Forms; \
                  $d = New-Object System.Windows.Forms.FolderBrowserDialog; \
                  $d.Description = '选择 AI 工具本地日志根目录'; \
                  $d.ShowNewFolderButton = $false; \
                  if ($d.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) { [Console]::OutputEncoding = [System.Text.Encoding]::UTF8; Write-Output $d.SelectedPath }";
        let mut cmd = Command::new("powershell.exe");
        cmd.args(["-NoProfile", "-STA", "-WindowStyle", "Hidden", "-Command", ps])
            .creation_flags(CREATE_NO_WINDOW);
        let out = cmd.output().map_err(|e| e.to_string())?;
        let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
        return Ok(json!({ "ok": !path.is_empty(), "path": path }));
    }
    #[cfg(target_os = "macos")]
    {
        let out = Command::new("osascript")
            .args([
                "-e",
                r#"POSIX path of (choose folder with prompt "选择 AI 工具本地日志根目录")"#,
            ])
            .output();
        if let Ok(o) = out {
            if o.status.success() {
                let raw = String::from_utf8_lossy(&o.stdout);
                let trimmed = raw.trim();
                let path = if trimmed.len() > 1 {
                    trimmed.trim_end_matches('/').to_string()
                } else {
                    trimmed.to_string()
                };
                return Ok(json!({ "ok": !path.is_empty(), "path": path }));
            }
        }
        return Ok(json!({ "ok": false, "path": "" }));
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    Ok(json!({ "ok": false, "path": "" }))
}

#[tauri::command]
async fn cmd_check_update(state: State<'_, SharedEngine>, update_url: Option<String>) -> Result<Value, String> {
    let (cfg_url, signing_secret) = {
        let guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        let raw = guard.cfg.as_ref().map(|c| &c.raw);
        let u = raw
            .and_then(|r| r.pointer("/runtime/updateUrl").and_then(|x| x.as_str()))
            .unwrap_or("")
            .to_string();
        let s = raw
            .and_then(|r| r.pointer("/runtime/updateSigningSecret").and_then(|x| x.as_str()))
            .unwrap_or("")
            .to_string();
        (u, s)
    };
    let effective_url = update_url
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or(cfg_url);
    let res = updater::check_for_update(&effective_url, env!("CARGO_PKG_VERSION"), &signing_secret);
    serde_json::to_value(&res).map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_download_and_apply_update(
    app: AppHandle,
    state: State<'_, SharedEngine>,
    update_url: Option<String>,
) -> Result<Value, String> {
    let (app_dir, cfg_url, signing_secret) = {
        let guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        let raw = guard.cfg.as_ref().map(|c| &c.raw);
        let u = raw
            .and_then(|r| r.pointer("/runtime/updateUrl").and_then(|x| x.as_str()))
            .unwrap_or("")
            .to_string();
        let s = raw
            .and_then(|r| r.pointer("/runtime/updateSigningSecret").and_then(|x| x.as_str()))
            .unwrap_or("")
            .to_string();
        (guard.app_dir.clone(), u, s)
    };
    let effective_url = update_url
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or(cfg_url);
    let check = updater::check_for_update(&effective_url, env!("CARGO_PKG_VERSION"), &signing_secret);
    if !check.ok {
        return Ok(json!({ "ok": false, "error": check.error }));
    }
    if !check.has_update {
        return Ok(json!({ "ok": true, "updated": false, "message": "当前已是最新版本", "version": check.current_version }));
    }
    let updates_dir = app_dir.join("data").join("updates");
    let part_path = updates_dir.join(format!("TokenMonitor-{}.exe.part", check.latest_version));
    let staged_path = updates_dir.join(format!("TokenMonitor-{}.exe.staged", check.latest_version));

    let downloaded = match updater::download_with_resume(&check.url, &part_path, &check.sha256, check.size) {
        Ok(n) => n,
        Err(e) => return Ok(json!({ "ok": false, "error": e, "resumable": part_path.exists() })),
    };
    if staged_path.exists() {
        let _ = fs::remove_file(&staged_path);
    }
    if let Err(e) = fs::rename(&part_path, &staged_path) {
        return Ok(json!({ "ok": false, "error": format!("暂存更新包失败: {e}") }));
    }
    let target_exe = std::env::current_exe().unwrap_or_else(|_| app_dir.join("TokenMonitor.exe"));
    match updater::apply_staged_binary_with_rollback(&staged_path, &target_exe, &check.sha256) {
        Ok(backup_path) => {
            let _ = fs::remove_file(&staged_path);
            let _ = app.emit("update-ready", json!({ "version": check.latest_version }));
            Ok(json!({
                "ok": true,
                "updated": true,
                "version": check.latest_version,
                "bytes": downloaded,
                "backupPath": backup_path.to_string_lossy().to_string(),
                "message": format!("已更新至 v{} 并完成校验，重启后生效", check.latest_version)
            }))
        }
        Err(e) => Ok(json!({ "ok": false, "error": e })),
    }
}

#[tauri::command]
async fn cmd_rollback_update(state: State<'_, SharedEngine>) -> Result<Value, String> {
    let app_dir = {
        let guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        guard.app_dir.clone()
    };
    let target_exe = std::env::current_exe().unwrap_or_else(|_| app_dir.join("TokenMonitor.exe"));
    match updater::rollback_from_backup(&target_exe) {
        Ok(v) => Ok(v),
        Err(e) => Ok(json!({ "ok": false, "error": e })),
    }
}

#[tauri::command]
async fn cmd_preview_online_pricing(
    state: State<'_, SharedEngine>,
    source: Option<String>,
    custom_url: Option<String>,
    include_all: Option<bool>,
) -> Result<Value, String> {
    let (cfg, def_src, def_url) = {
        let mut guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        if guard.cfg.is_none() {
            guard.cfg = load_monitor_config(&guard.config_path, &guard.app_dir).ok();
        }
        let cfg = guard
            .cfg
            .clone()
            .ok_or_else(|| "配置未加载".to_string())?;
        let ds = cfg.pricing_sync_source.clone();
        let du = cfg.pricing_sync_custom_url.clone();
        (cfg, ds, du)
    };
    let src = source.unwrap_or(def_src);
    let url = custom_url.unwrap_or(def_url);
    let all = include_all.unwrap_or(false);
    let preview = tauri::async_runtime::spawn_blocking(move || {
        fetch_and_preview_online_pricing(&cfg, &src, &url, all)
    })
    .await
    .map_err(|e| e.to_string())?;
    Ok(serde_json::to_value(preview).unwrap_or_else(|_| json!({ "ok": false, "error": "序列化失败" })))
}

#[tauri::command]
async fn cmd_apply_online_pricing(
    app: AppHandle,
    state: State<'_, SharedEngine>,
    items: Vec<PricingDiffItem>,
    source_label: Option<String>,
) -> Result<Value, String> {
    let (cfg_path, bk_path) = {
        let guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        (guard.config_path.clone(), guard.pricing_backup_path.clone())
    };
    let label = source_label.unwrap_or_else(|| "online".into());
    let res = apply_pricing_diff(&cfg_path, &bk_path, &items, &label)?;
    let _ = scan_and_emit(&app, state.inner(), true)?;
    Ok(res)
}

#[tauri::command]
async fn cmd_rollback_online_pricing(
    app: AppHandle,
    state: State<'_, SharedEngine>,
) -> Result<Value, String> {
    let (cfg_path, bk_path) = {
        let guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        (guard.config_path.clone(), guard.pricing_backup_path.clone())
    };
    match rollback_pricing_backup(&cfg_path, &bk_path) {
        Ok(res) => {
            let _ = scan_and_emit(&app, state.inner(), true)?;
            Ok(res)
        }
        Err(e) => Ok(json!({ "ok": false, "error": e })),
    }
}

#[tauri::command]
async fn cmd_save_quota_windows(
    app: AppHandle,
    state: State<'_, SharedEngine>,
    group_id: String,
    windows: Value,
) -> Result<Value, String> {
    let cfg_path = {
        let guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        guard.config_path.clone()
    };
    let raw_txt = fs::read_to_string(&cfg_path).map_err(|e| e.to_string())?;
    let mut current: Value =
        serde_json::from_str(raw_txt.trim_start_matches('\u{feff}')).map_err(|e| e.to_string())?;
    let Some(groups) = current.get_mut("groups").and_then(|x| x.as_array_mut()) else {
        return Ok(json!({ "ok": false, "error": "配置缺少 groups" }));
    };
    let Some(target) = groups
        .iter_mut()
        .find(|g| g.get("id").and_then(|x| x.as_str()) == Some(group_id.as_str()))
    else {
        return Ok(json!({ "ok": false, "error": format!("未找到分组 {group_id}") }));
    };
    if !windows.is_array() {
        return Ok(json!({ "ok": false, "error": "windows 必须为数组" }));
    }
    target["quotaWindows"] = windows;
    write_json_atomic(&cfg_path, &current)?;
    let _ = scan_and_emit(&app, state.inner(), true)?;
    Ok(json!({ "ok": true }))
}

#[tauri::command]
async fn cmd_reset_balance_baseline(
    app: AppHandle,
    state: State<'_, SharedEngine>,
    group_id: String,
) -> Result<Value, String> {
    let cal_path = {
        let guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        guard.calibrations_path.clone()
    };
    reset_balance_baseline(&cal_path, &group_id)?;
    let _ = scan_and_emit(&app, state.inner(), true)?;
    Ok(json!({ "ok": true }))
}

#[tauri::command]
async fn cmd_apply_balance_calibration(
    app: AppHandle,
    state: State<'_, SharedEngine>,
    group_id: String,
    factor: f64,
) -> Result<Value, String> {
    let (cfg_path, cal_path) = {
        let guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        (guard.config_path.clone(), guard.calibrations_path.clone())
    };
    if let Err(e) = apply_balance_calibration(&cfg_path, &group_id, factor) {
        return Ok(json!({ "ok": false, "error": e }));
    }
    let _ = reset_balance_baseline(&cal_path, &group_id);
    let _ = scan_and_emit(&app, state.inner(), true)?;
    Ok(json!({ "ok": true, "factor": factor }))
}

#[tauri::command]
async fn cmd_session_xray(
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
async fn cmd_global_xray(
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
async fn cmd_search_blackbox(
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
async fn cmd_git_roi(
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
async fn cmd_link_git_repo(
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
async fn cmd_get_ecosystem_configs(state: State<'_, SharedEngine>) -> Result<Value, String> {
    let app_dir = {
        let guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        guard.app_dir.clone()
    };
    Ok(optimizer::generate_ecosystem_configs(&app_dir))
}

#[tauri::command]
async fn cmd_install_claude_integration(
    state: State<'_, SharedEngine>,
    enable_statusline: Option<bool>,
    enable_hooks: Option<bool>,
) -> Result<Value, String> {
    let app_dir = {
        let guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        guard.app_dir.clone()
    };
    match optimizer::install_claude_code_integration(
        &app_dir,
        None,
        enable_statusline.unwrap_or(true),
        enable_hooks.unwrap_or(true),
    ) {
        Ok(v) => Ok(v),
        Err(e) => Ok(json!({ "ok": false, "error": e })),
    }
}

#[tauri::command]
async fn cmd_generate_optimization(
    state: State<'_, SharedEngine>,
    fast: State<'_, FastCache>,
    project: Option<String>,
    window_days: Option<i64>,
) -> Result<Value, String> {
    let ledger_path = if let Some(snap) = fast.0.lock().ok().and_then(|g| g.clone()) {
        snap.ledger_path.clone()
    } else {
        let guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        guard.ledger_path.clone()
    };
    let proj = project.unwrap_or_default();
    let win = window_days.unwrap_or(30);
    tauri::async_runtime::spawn_blocking(move || optimizer::generate_project_optimization(&ledger_path, &proj, win))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_discover_wsl_sources(state: State<'_, SharedEngine>) -> Result<Value, String> {
    let existing: Vec<String> = {
        let mut guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        if guard.cfg.is_none() {
            guard.cfg = load_monitor_config(&guard.config_path, &guard.app_dir).ok();
        }
        guard
            .cfg
            .as_ref()
            .map(|c| c.sources.iter().map(|s| s.root.to_string_lossy().to_string()).collect())
            .unwrap_or_default()
    };
    tauri::async_runtime::spawn_blocking(move || wsl::discover_wsl_sources(&existing))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_add_wsl_sources(
    app: AppHandle,
    state: State<'_, SharedEngine>,
    sources: Vec<wsl::WslDiscoveredSource>,
) -> Result<Value, String> {
    let cfg_path = {
        let guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        guard.config_path.clone()
    };
    let res = wsl::add_wsl_sources_to_config(&cfg_path, &sources)?;
    let _ = scan_and_emit(&app, state.inner(), true)?;
    Ok(res)
}

#[tauri::command]
async fn cmd_get_sync_status(state: State<'_, SharedEngine>) -> Result<Value, String> {
    let (sync_sec, db_path, cfg) = {
        let mut guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        if guard.cfg.is_none() {
            guard.cfg = load_monitor_config(&guard.config_path, &guard.app_dir).ok();
        }
        let cfg = guard.cfg.clone().ok_or_else(|| "配置未加载".to_string())?;
        (guard.sync_secrets_path.clone(), guard.ledger_path.clone(), cfg)
    };
    Ok(sync::get_sync_status(&sync_sec, &db_path, &cfg))
}

#[tauri::command]
async fn cmd_save_sync_config(
    state: State<'_, SharedEngine>,
    payload: Value,
) -> Result<Value, String> {
    let sync_sec = {
        let guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        guard.sync_secrets_path.clone()
    };
    let enabled = payload.get("enabled").and_then(|x| x.as_bool()).unwrap_or(true);
    let transport = payload.get("transport").and_then(|x| x.as_str()).unwrap_or("folder");
    let folder_path = payload.get("folderPath").and_then(|x| x.as_str()).unwrap_or("");
    let webdav_url = payload.get("webdavUrl").and_then(|x| x.as_str()).unwrap_or("");
    let webdav_user = payload.get("webdavUser").and_then(|x| x.as_str()).unwrap_or("");
    let gist_id = payload.get("gistId").and_then(|x| x.as_str()).unwrap_or("");
    let passphrase = payload.get("passphrase").and_then(|x| x.as_str());
    let webdav_pass = payload.get("webdavPassword").and_then(|x| x.as_str());
    let github_tok = payload.get("githubToken").and_then(|x| x.as_str());

    match sync::save_sync_config(
        &sync_sec,
        enabled,
        transport,
        folder_path,
        webdav_url,
        webdav_user,
        gist_id,
        passphrase,
        webdav_pass,
        github_tok,
    ) {
        Ok(v) => Ok(v),
        Err(e) => Ok(json!({ "ok": false, "error": e })),
    }
}

#[tauri::command]
async fn cmd_run_sync_now(
    app: AppHandle,
    state: State<'_, SharedEngine>,
) -> Result<Value, String> {
    let (sync_sec, db_path, cfg) = {
        let mut guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        if guard.cfg.is_none() {
            guard.cfg = load_monitor_config(&guard.config_path, &guard.app_dir).ok();
        }
        let cfg = guard.cfg.clone().ok_or_else(|| "配置未加载".to_string())?;
        (guard.sync_secrets_path.clone(), guard.ledger_path.clone(), cfg)
    };
    let res = tauri::async_runtime::spawn_blocking(move || sync::run_sync_now(&sync_sec, &db_path, &cfg))
        .await
        .map_err(|e| e.to_string())?;
    match res {
        Ok(v) => {
            let _ = scan_and_emit(&app, state.inner(), true)?;
            Ok(v)
        }
        Err(e) => Ok(json!({ "ok": false, "error": e })),
    }
}

#[tauri::command]
async fn cmd_get_data_for_device(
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

// ---------------- v5.0 FinOps Gateway, Declarative Plugins & Wrapped IPC ----------------

#[tauri::command]
async fn cmd_gateway_status(gw: State<'_, Arc<GatewayHandle>>) -> Result<Value, String> {
    Ok(gw.status_json())
}

#[tauri::command]
async fn cmd_gateway_start(
    state: State<'_, SharedEngine>,
    gw: State<'_, Arc<GatewayHandle>>,
) -> Result<Value, String> {
    if let Ok(guard) = state.lock() {
        if let Some(ref cfg) = guard.cfg {
            gw.update_monitor_config(cfg.clone());
        }
    }
    let addr = gw.start()?;
    Ok(json!({ "ok": true, "address": addr, "status": gw.status_json() }))
}

#[tauri::command]
async fn cmd_gateway_stop(gw: State<'_, Arc<GatewayHandle>>) -> Result<Value, String> {
    gw.stop();
    Ok(json!({ "ok": true, "status": gw.status_json() }))
}

#[tauri::command]
async fn cmd_gateway_save_config(
    gw: State<'_, Arc<GatewayHandle>>,
    config: GatewayConfig,
) -> Result<Value, String> {
    let saved = gw.save_config(config)?;
    Ok(json!({ "ok": true, "config": saved, "status": gw.status_json() }))
}

#[tauri::command]
async fn cmd_gateway_reset_breaker(gw: State<'_, Arc<GatewayHandle>>) -> Result<Value, String> {
    gw.reset_circuit_breaker();
    Ok(json!({ "ok": true, "status": gw.status_json() }))
}

#[tauri::command]
async fn cmd_gateway_probe_upstream(
    gw: State<'_, Arc<GatewayHandle>>,
    upstream: GatewayUpstream,
) -> Result<Value, String> {
    let gw_arc = gw.inner().clone();
    tauri::async_runtime::spawn_blocking(move || gw_arc.probe_upstream(upstream))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_gateway_probe_headroom(base_url: Option<String>) -> Result<Value, String> {
    let url = base_url
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "http://127.0.0.1:8787".into());
    tauri::async_runtime::spawn_blocking(move || finops_shield::probe_headroom_stats(&url))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_gateway_offload_stats(paths: State<'_, AppPaths>) -> Result<Value, String> {
    Ok(finops_shield::get_offload_stats(&paths.app_dir))
}

#[tauri::command]
async fn cmd_gateway_clear_offloads(paths: State<'_, AppPaths>) -> Result<Value, String> {
    finops_shield::clear_offload_files(&paths.app_dir)
}

#[tauri::command]
async fn cmd_list_plugins(paths: State<'_, AppPaths>) -> Result<Value, String> {
    let root = paths.app_dir.clone();
    let list = plugins::list_declarative_adapters(&root);
    Ok(json!({
        "ok": true,
        "dir": plugins::adapters_dir(&root).to_string_lossy(),
        "plugins": list,
        "template": plugins::sample_adapter_template(),
        "presets": plugins::builtin_adapter_presets(),
    }))
}

#[tauri::command]
async fn cmd_sniff_plugin(
    sample_jsonl: String,
    tool_name: Option<String>,
) -> Result<Value, String> {
    Ok(plugins::sniff_declarative_adapter(
        &sample_jsonl,
        tool_name.as_deref(),
    ))
}

#[tauri::command]
async fn cmd_get_alert_config(alerts: State<'_, Arc<AlertDispatcher>>) -> Result<Value, String> {
    Ok(alerts.get_config_sanitized())
}

#[tauri::command]
async fn cmd_save_alert_config(
    alerts: State<'_, Arc<AlertDispatcher>>,
    config: WebhookAlertConfig,
) -> Result<Value, String> {
    alerts.save_config(config)
}

#[tauri::command]
async fn cmd_test_alert_webhook(
    alerts: State<'_, Arc<AlertDispatcher>>,
    config: Option<WebhookAlertConfig>,
) -> Result<Value, String> {
    let al = alerts.inner().clone();
    tauri::async_runtime::spawn_blocking(move || al.send_test(config))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_save_plugin(
    app: AppHandle,
    state: State<'_, SharedEngine>,
    plugin: DeclarativeAdapter,
) -> Result<Value, String> {
    let root = {
        let guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        guard.app_dir.clone()
    };
    let saved = plugins::save_declarative_adapter(&root, plugin)?;
    let _ = scan_and_emit(&app, state.inner(), true);
    Ok(json!({ "ok": true, "plugin": saved }))
}

#[tauri::command]
async fn cmd_delete_plugin(
    app: AppHandle,
    state: State<'_, SharedEngine>,
    id: String,
) -> Result<Value, String> {
    let root = {
        let guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        guard.app_dir.clone()
    };
    let deleted = plugins::delete_declarative_adapter(&root, &id)?;
    let _ = scan_and_emit(&app, state.inner(), true);
    Ok(json!({ "ok": true, "deleted": deleted }))
}

#[tauri::command]
async fn cmd_test_plugin(
    plugin: DeclarativeAdapter,
    sample_jsonl: String,
) -> Result<Value, String> {
    Ok(plugins::test_declarative_adapter(&plugin, &sample_jsonl))
}

#[tauri::command]
async fn cmd_get_wrapped_stats(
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

#[tauri::command]
async fn cmd_get_platform_info() -> Result<Value, String> {
    Ok(platform::platform_info())
}

// ---------------- Native File Watcher ----------------

fn spawn_live_watcher(app: AppHandle, engine: SharedEngine) {
    std::thread::spawn(move || {
        // Yield first 400ms to WebView2 initial render & lock-free FastCache read
        std::thread::sleep(Duration::from_millis(400));
        // Initial background scan right on startup
        let _ = scan_and_emit(&app, &engine, true);

        let (tx, rx) = channel();
        let Ok(mut watcher) = RecommendedWatcher::new(tx, NotifyConfig::default()) else {
            return;
        };

        let mut watched_roots: Vec<PathBuf> = Vec::new();
        let refresh_watches = |w: &mut RecommendedWatcher, roots: &mut Vec<PathBuf>, eng: &SharedEngine| {
            let next_roots: Vec<PathBuf> = eng
                .lock()
                .ok()
                .and_then(|g| g.cfg.as_ref().map(|c| {
                    if !c.source_watch_enabled {
                        Vec::new()
                    } else {
                        c.sources
                            .iter()
                            .filter(|s| s.enabled && s.root.is_dir())
                            .map(|s| s.root.clone())
                            .collect()
                    }
                }))
                .unwrap_or_default();
            if *roots != next_roots {
                for old in roots.iter() {
                    let _ = w.unwatch(old);
                }
                for nr in &next_roots {
                    let _ = w.watch(nr, RecursiveMode::Recursive);
                }
                *roots = next_roots;
            }
        };

        refresh_watches(&mut watcher, &mut watched_roots, &engine);
        let mut last_reconcile = Instant::now();

        loop {
            match rx.recv_timeout(Duration::from_secs(30)) {
                Ok(_event) => {
                    // Coalesce burst writes within 750ms for sub-second live updates
                    let deadline = Instant::now() + Duration::from_millis(750);
                    while let Some(rem) = deadline.checked_duration_since(Instant::now()) {
                        if rx.recv_timeout(rem).is_err() {
                            break;
                        }
                    }
                    let _ = scan_and_emit(&app, &engine, true);
                    refresh_watches(&mut watcher, &mut watched_roots, &engine);
                }
                Err(_) => {
                    if last_reconcile.elapsed() >= Duration::from_secs(120) {
                        last_reconcile = Instant::now();
                        let _ = scan_and_emit(&app, &engine, true);
                        refresh_watches(&mut watcher, &mut watched_roots, &engine);
                    }
                }
            }
        }
    });
}

#[cfg(target_os = "windows")]
enum InstanceRole {
    /// We are the primary instance; holds `(mutex_handle, show_event_handle)` as `usize`.
    Primary(usize, usize),
    /// Another instance is already running and has been signaled to bring its window to the front.
    SecondarySignaled,
}

#[cfg(target_os = "windows")]
fn acquire_single_instance_or_wakeup() -> InstanceRole {
    use std::ptr::null;
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::System::Threading::{CreateEventW, CreateMutexW, SetEvent};

    let wide_event: Vec<u16> = "Local\\TokenMonitor_ShowMain_v3\0".encode_utf16().collect();
    let wide_mutex: Vec<u16> = "Local\\TokenMonitor_SingleInstance_v3\0".encode_utf16().collect();

    unsafe {
        let ev = CreateEventW(null(), 0, 0, wide_event.as_ptr());
        let mtx = CreateMutexW(null(), 0, wide_mutex.as_ptr());
        if !mtx.is_null() && GetLastError() == ERROR_ALREADY_EXISTS {
            if !ev.is_null() {
                let _ = SetEvent(ev);
            }
            return InstanceRole::SecondarySignaled;
        }
        InstanceRole::Primary(mtx as usize, ev as usize)
    }
}

#[cfg(target_os = "windows")]
fn wait_for_webview2_lock_release() {
    let Some(local_app_data) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) else {
        return;
    };
    let lockfile = local_app_data
        .join("com.local.token-monitor")
        .join("EBWebView")
        .join("lockfile");
    if !lockfile.exists() {
        return;
    }
    for _ in 0..15 {
        if fs::OpenOptions::new().write(true).open(&lockfile).is_ok() || !lockfile.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(target_os = "windows")]
fn spawn_wakeup_listener(app: AppHandle, show_event_usize: usize) {
    use windows_sys::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{WaitForSingleObject, INFINITE};

    if show_event_usize == 0 {
        return;
    }
    std::thread::spawn(move || {
        let ev = show_event_usize as HANDLE;
        loop {
            let res = unsafe { WaitForSingleObject(ev, INFINITE) };
            if res == WAIT_OBJECT_0 {
                show_main_window(&app, None);
            } else {
                std::thread::sleep(Duration::from_millis(250));
            }
        }
    });
}

fn main() {
    #[cfg(target_os = "windows")]
    let (_single_mutex, wakeup_event) = match acquire_single_instance_or_wakeup() {
        InstanceRole::SecondarySignaled => return,
        InstanceRole::Primary(m, e) => {
            wait_for_webview2_lock_release();
            (m, e)
        }
    };

    let app_root = resolve_app_root();
    let crash_log = app_root.join("data").join("crash.log");
    std::panic::set_hook(Box::new(move |info| {
        let msg = format!("[{}] PANIC: {}\n", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"), info);
        let _ = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&crash_log)
            .and_then(|mut f| std::io::Write::write_all(&mut f, msg.as_bytes()));
    }));

    let core = EngineCore::new(app_root.clone());
    let app_paths = AppPaths {
        app_dir: core.app_dir.clone(),
        config_path: core.config_path.clone(),
        secrets_path: core.secrets_path.clone(),
        pricing_backup_path: core.pricing_backup_path.clone(),
    };
    let alerts = Arc::new(AlertDispatcher::new(app_root.clone()));
    let gw_handle = Arc::new(GatewayHandle::new(app_root.clone(), core.cfg.clone()));
    gw_handle.set_alert_dispatcher(alerts.clone());
    if gateway::load_gateway_config(&app_root).auto_start {
        let _ = gw_handle.start();
    }
    let fast_cache = FastCache(core.fast_cache.clone());
    let ui_store = UiStateStore::new(core.ui_state_path.clone());
    let engine: SharedEngine = Arc::new(Mutex::new(core));

    tauri::Builder::default()
        .manage(engine.clone())
        .manage(fast_cache)
        .manage(app_paths)
        .manage(ui_store)
        .manage(alerts)
        .manage(gw_handle)
        .manage(PopoverState::new())
        .invoke_handler(tauri::generate_handler![
            cmd_get_data,
            cmd_rebuild_index,
            cmd_get_day,
            cmd_save_note,
            cmd_session_analysis,
            cmd_simulate_what_if,
            cmd_finops_radar,
            cmd_get_config,
            cmd_save_config,
            cmd_set_autostart,
            cmd_add_provider,
            cmd_delete_provider,
            cmd_add_model,
            cmd_merge_default_catalog,
            cmd_save_source,
            cmd_delete_source,
            cmd_set_balance_key,
            cmd_refresh_balances,
            cmd_export_data,
            cmd_export_pricing,
            cmd_import_pricing,
            cmd_toggle_hud,
            cmd_window_action,
            cmd_open_main_window,
            cmd_set_appearance,
            cmd_pick_folder,
            cmd_check_update,
            cmd_download_and_apply_update,
            cmd_rollback_update,
            cmd_preview_online_pricing,
            cmd_apply_online_pricing,
            cmd_rollback_online_pricing,
            cmd_save_quota_windows,
            cmd_reset_balance_baseline,
            cmd_apply_balance_calibration,
            cmd_session_xray,
            cmd_global_xray,
            cmd_search_blackbox,
            cmd_git_roi,
            cmd_link_git_repo,
            cmd_get_ecosystem_configs,
            cmd_install_claude_integration,
            cmd_generate_optimization,
            cmd_discover_wsl_sources,
            cmd_add_wsl_sources,
            cmd_get_sync_status,
            cmd_save_sync_config,
            cmd_run_sync_now,
            cmd_get_data_for_device,
            cmd_gateway_status,
            cmd_gateway_start,
            cmd_gateway_stop,
            cmd_gateway_save_config,
            cmd_gateway_reset_breaker,
            cmd_gateway_probe_upstream,
            cmd_gateway_probe_headroom,
            cmd_gateway_offload_stats,
            cmd_gateway_clear_offloads,
            cmd_list_plugins,
            cmd_sniff_plugin,
            cmd_save_plugin,
            cmd_delete_plugin,
            cmd_test_plugin,
            cmd_get_alert_config,
            cmd_save_alert_config,
            cmd_test_alert_webhook,
            cmd_get_wrapped_stats,
            cmd_get_platform_info,
        ])
        .setup(move |app| {
            let open_item = MenuItem::with_id(app, "open", "打开主面板", true, None::<&str>)?;
            let hud_item = MenuItem::with_id(app, "hud", "显示 / 隐藏 悬浮胶囊", true, None::<&str>)?;
            let refresh_item = MenuItem::with_id(app, "refresh", "立即扫描刷新", true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", "退出 Token Monitor", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&open_item, &hud_item, &refresh_item, &quit_item])?;

            let eng_for_menu = engine.clone();
            let mut tray_builder = TrayIconBuilder::with_id("main-tray")
                .menu(&menu)
                .tooltip(format!("Token Monitor v{APP_VERSION}"))
                .show_menu_on_left_click(false)
                .on_menu_event(move |app, event| match event.id.as_ref() {
                    "open" => show_main_window(app, None),
                    "hud" => {
                        set_hud_visible(app, None);
                    }
                    "refresh" => {
                        let app_c = app.clone();
                        let eng_c = eng_for_menu.clone();
                        std::thread::spawn(move || {
                            let _ = scan_and_emit(&app_c, &eng_c, true);
                        });
                    }
                    "quit" => {
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        position,
                        ..
                    } = event
                    {
                        toggle_popover_at(tray.app_handle(), position.x, position.y);
                    }
                });

            if let Some(icon) = app.default_window_icon() {
                tray_builder = tray_builder.icon(icon.clone());
                if let Some(main_win) = app.get_webview_window("main") {
                    let _ = main_win.set_icon(icon.clone());
                }
            }
            tray_builder.build(app)?;

            #[cfg(target_os = "windows")]
            spawn_wakeup_listener(app.handle().clone(), wakeup_event);

            show_main_window(&app.handle(), None);
            spawn_live_watcher(app.handle().clone(), engine.clone());

            // Pre-warm hidden tray-popover and restore mini-hud if user kept it open
            let app_prewarm = app.handle().clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(1600));
                let app_ui = app_prewarm.clone();
                let _ = app_prewarm.run_on_main_thread(move || {
                    let _ = ensure_popover_window(&app_ui);
                    let _ = ensure_hud_window(&app_ui);
                    if read_ui_state(&app_ui).get("hudVisible").and_then(|x| x.as_bool()) == Some(true) {
                        set_hud_visible(&app_ui, Some(true));
                    }
                });
            });
            Ok(())
        })
        .on_window_event(|window, event| match event {
            WindowEvent::CloseRequested { api, .. } => {
                if window.label() == "main" || window.label() == "tray-popover" || window.label() == "mini-hud" {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
            WindowEvent::Moved(pos) => {
                if window.label() == "mini-hud" && window.is_visible().unwrap_or(false) {
                    schedule_hud_pos_save(window.app_handle(), pos.x, pos.y);
                }
            }
            WindowEvent::Focused(false) => {
                if window.label() == "tray-popover" {
                    let app = window.app_handle();
                    let suppressed = app
                        .try_state::<PopoverState>()
                        .and_then(|ps| ps.suppress_blur_until.lock().ok().and_then(|g| *g))
                        .map(|until| Instant::now() < until)
                        .unwrap_or(false);
                    if !suppressed {
                        if let Some(ps) = app.try_state::<PopoverState>() {
                            if let Ok(mut g) = ps.last_blur_hide.lock() {
                                *g = Some(Instant::now());
                            }
                        }
                        let _ = window.hide();
                    }
                }
            }
            _ => {}
        })
        .run(tauri::generate_context!())
        .expect("error while running Token Monitor v4.0");
}

// ---------------- Rust Unit & 10,000-Record Stress Tests ----------------

#[cfg(test)]
mod tests {
    use super::*;
    use token_monitor_core::{aggregator, alerts, balance, hooks, mcp, pricing_sync, sources, statusline};

    #[test]
    fn test_bankers_rounding_and_dpapi() {
        assert_eq!(pricing::round4(0.00165), 0.0016);
        assert_eq!(pricing::round4(0.00175), 0.0018);
        let cipher = balance::dpapi_encrypt("sk-test-secret-12345").expect("encrypt");
        assert!(!cipher.contains("sk-test-secret"));
        let plain = balance::dpapi_decrypt(&cipher).expect("decrypt");
        assert_eq!(plain, "sk-test-secret-12345");
    }

    #[test]
    fn test_rust_engine_10k_stress_and_finops_what_if() {
        let tmp = std::env::temp_dir().join(format!("tm-rust-stress-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let home = tmp.join("home");
        let kimi_dir = home.join(".kimi-code").join("sessions").join("work").join("s1");
        let ag_dir = home
            .join(".gemini")
            .join("antigravity")
            .join("brain")
            .join("conv-1")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&kimi_dir).unwrap();
        fs::create_dir_all(&ag_dir).unwrap();

        // Write default config pointing to temp home
        let mut cfg_val = config::default_config_json();
        let home_str = home.to_string_lossy().to_string();
        if let Some(arr) = cfg_val["sources"].as_array_mut() {
            for s in arr {
                if let Some(r) = s.get("root").and_then(|x| x.as_str()) {
                    s["root"] = json!(r.replace("{home}", &home_str));
                }
            }
        }
        config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_val).unwrap();

        // 8,000 Kimi records + 2,000 Antigravity records = 10,000 records
        let now_ms = chrono::Local::now().timestamp_millis();
        let mut kimi_buf = String::with_capacity(8000 * 140);
        for i in 0..8000 {
            kimi_buf.push_str(&format!(
                "{{\"type\":\"usage.record\",\"time\":{},\"model\":\"kimi-for-coding/k3.1-pro-highspeed\",\"usage\":{{\"inputOther\":8000,\"output\":400,\"inputCacheRead\":2000,\"inputCacheCreation\":0}}}}\n",
                now_ms - (8000 - i) * 1000
            ));
        }
        fs::write(kimi_dir.join("wire.jsonl"), kimi_buf).unwrap();

        let mut ag_buf = String::with_capacity(2000 * 180);
        for i in 0..2000 {
            let inp = if i == 1999 { 260_000 } else { 6000 };
            let cr = if i == 1999 { 0 } else { 4000 };
            ag_buf.push_str(&format!(
                "{{\"step_index\":{},\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"{}\",\"model\":\"gemini-4-neon-medium\",\"input_tokens\":{},\"cache_read_tokens\":{},\"output_tokens\":300}}\n",
                i + 1,
                chrono::Local::now().to_rfc3339(),
                inp,
                cr
            ));
        }
        fs::write(ag_dir.join("transcript.jsonl"), &ag_buf).unwrap();
        fs::write(ag_dir.join("transcript_full.jsonl"), &ag_buf).unwrap();

        let mut core = EngineCore::new(tmp.clone());
        let t_cold = Instant::now();
        let snap1 = core.perform_scan().expect("cold scan");
        let cold_ms = t_cold.elapsed().as_millis();
        assert_eq!(snap1.pointer("/totals/requests").and_then(|x| x.as_i64()), Some(10_000));
        assert_eq!(snap1.pointer("/ledger/syncMode").and_then(|x| x.as_str()), Some("full"));
        // Context runaway alert should fire on the 150K uncached last turn!
        assert!(
            snap1
                .pointer("/finops/contextAlerts")
                .and_then(|x| x.as_array())
                .map(|a| !a.is_empty())
                .unwrap_or(false),
            "260K 无缓存会话应触发止损预警"
        );

        let t_warm = Instant::now();
        let snap2 = core.perform_scan().expect("warm scan");
        let warm_ms = t_warm.elapsed().as_millis();
        assert_eq!(snap2.pointer("/ledger/syncMode").and_then(|x| x.as_str()), Some("noop"));
        assert_eq!(snap2.pointer("/diagnostics/reusedFiles").and_then(|x| x.as_i64()), Some(2));

        // What-If simulator: switch <= 20K context turns to gemini-3-flash
        let cfg = core.cfg.as_ref().unwrap();
        let sim = ledger::simulate_what_if(&core.ledger_path, cfg, 30, "", 20_000, "gemini-3-flash");
        assert_eq!(sim.get("ok").and_then(|x| x.as_bool()), Some(true));
        assert!(sim.get("savedCny").and_then(|x| x.as_f64()).unwrap_or(0.0) > 0.0);

        println!("[Rust v3 Benchmark] 10,000 records cold+sqlite={}ms | warm={}ms | simSaved=¥{}", cold_ms, warm_ms, sim["savedCny"]);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_kimi_non_usage_event_not_flagged_invalid() {
        let tmp = std::env::temp_dir().join(format!("tm-kimi-evt-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let kimi_dir = tmp.join("home").join(".kimi-code").join("sessions").join("work").join("s1");
        fs::create_dir_all(&kimi_dir).unwrap();

        let mut cfg_val = config::default_config_json();
        let home_str = tmp.join("home").to_string_lossy().to_string();
        if let Some(arr) = cfg_val["sources"].as_array_mut() {
            for s in arr {
                if let Some(r) = s.get("root").and_then(|x| x.as_str()) {
                    s["root"] = json!(r.replace("{home}", &home_str));
                }
            }
        }
        config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_val).unwrap();

        let wire = concat!(
            "{\"type\":\"context.append_loop_event\",\"payload\":{\"text\":\"contains \\\"type\\\":\\\"usage.record\\\" inside text\"}}\n",
            "{\"type\":\"usage.record\",\"time\":1765600000000,\"model\":\"kimi-for-coding/k3\",\"usage\":{\"inputOther\":100,\"output\":20,\"inputCacheRead\":50,\"inputCacheCreation\":0}}\n",
            "{\"type\":\"usage.record\",\"time\":1765600001000,\"model\":\"kimi-for-coding/k3\"}\n"
        );
        fs::write(kimi_dir.join("wire.jsonl"), wire).unwrap();

        let mut core = EngineCore::new(tmp.clone());
        let snap = core.perform_scan().expect("scan");
        let kimi_diag = snap
            .pointer("/diagnostics/sources")
            .and_then(|x| x.as_array())
            .and_then(|arr| arr.iter().find(|s| s.get("id").and_then(|v| v.as_str()) == Some("kimi-code")))
            .expect("kimi-code diag");
        assert_eq!(kimi_diag.get("records").and_then(|x| x.as_i64()), Some(1));
        assert_eq!(kimi_diag.get("invalidRecords").and_then(|x| x.as_i64()), Some(1));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_incremental_offset_matches_full_scan() {
        let tmp = std::env::temp_dir().join(format!("tm-inc-eq-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let kimi_dir = tmp.join("home").join(".kimi-code").join("sessions").join("work").join("s1");
        let claude_dir = tmp.join("home").join(".claude").join("projects").join("proj-a");
        fs::create_dir_all(&kimi_dir).unwrap();
        fs::create_dir_all(&claude_dir).unwrap();

        let mut cfg_val = config::default_config_json();
        let home_str = tmp.join("home").to_string_lossy().to_string();
        if let Some(arr) = cfg_val["sources"].as_array_mut() {
            for s in arr {
                if let Some(r) = s.get("root").and_then(|x| x.as_str()) {
                    s["root"] = json!(r.replace("{home}", &home_str));
                }
            }
        }
        config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_val).unwrap();
        let cfg = config::load_monitor_config(&tmp.join("monitor-config.json"), &tmp).unwrap();

        let wire_part1 = "{\"type\":\"usage.record\",\"time\":1765600000000,\"model\":\"kimi-for-coding/k3\",\"usage\":{\"inputOther\":100,\"output\":20,\"inputCacheRead\":50,\"inputCacheCreation\":0}}\n{\"type\":\"usage.record\",\"time\":1765600001000";
        let claude_part1 = "{\"timestamp\":\"2026-12-13T01:00:00Z\",\"message\":{\"model\":\"claude-sonnet-4\",\"usage\":{\"input_tokens\":200,\"output_tokens\":40,\"cache_read_input_tokens\":100,\"cache_creation_input_tokens\":0}}}\n{\"timestamp\":\"2026-12-13T01:00:01Z\",\"message\":{\"model\":\"<synthetic>\",\"usage\":{\"input_tokens\":0,\"output_tokens\":0}}}\n";
        let wire_path = kimi_dir.join("wire.jsonl");
        let claude_path = claude_dir.join("sess1.jsonl");
        fs::write(&wire_path, wire_part1).unwrap();
        fs::write(&claude_path, claude_part1).unwrap();

        let mut inc_state = HashMap::new();
        let out1 = sources::scan_all_sources(&cfg, &mut inc_state);
        assert_eq!(out1.records.len(), 2);

        // Append completion of partial line + a new full line
        let wire_part2 = ",\"model\":\"kimi-for-coding/k3\",\"usage\":{\"inputOther\":300,\"output\":60,\"inputCacheRead\":0,\"inputCacheCreation\":0}}\n";
        let claude_part2 = "{\"timestamp\":\"2026-12-13T01:01:00Z\",\"message\":{\"model\":\"claude-sonnet-4\",\"usage\":{\"input_tokens\":50,\"output_tokens\":10,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0}}}\n";
        fs::write(&wire_path, format!("{wire_part1}{wire_part2}")).unwrap();
        fs::write(&claude_path, format!("{claude_part1}{claude_part2}")).unwrap();

        let inc_out = sources::scan_all_sources(&cfg, &mut inc_state);
        let mut full_state = HashMap::new();
        let full_out = sources::scan_all_sources(&cfg, &mut full_state);

        assert_eq!(inc_out.records.len(), full_out.records.len());
        assert_eq!(inc_out.records.len(), 4);
        for (a, b) in inc_out.records.iter().zip(full_out.records.iter()) {
            assert_eq!(a.event_id, b.event_id);
            assert_eq!(a.model, b.model);
            assert_eq!(a.input, b.input);
            assert_eq!(a.output, b.output);
            assert_eq!(a.cache_read, b.cache_read);
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_kimi_v2_projects_and_antigravity_filename_skip() {
        let tmp = std::env::temp_dir().join(format!("tm-proj-v2-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let home = tmp.join("home");
        let kimi_base = home.join(".kimi-code");
        let kimi_sess = kimi_base.join("sessions").join("wd_my-code_d74768523933").join("session_001");
        let ag_dir = home.join(".gemini").join("antigravity").join("brain").join("conv-1").join(".system_generated").join("logs");
        fs::create_dir_all(&kimi_sess).unwrap();
        fs::create_dir_all(&ag_dir).unwrap();

        fs::write(
            kimi_base.join("projects.json"),
            r#"{"projects":{"wd_my-code_d74768523933":{"name":"my-code","root":"C:\\Users\\test\\Desktop\\my-code"}}}"#,
        ).unwrap();
        let map = sources::load_kimi_projects_from_test(&kimi_base.join("projects.json"));
        assert_eq!(map.get("wd_my-code_d74768523933").map(|s| s.as_str()), Some("my-code"));

        // Antigravity tool_calls referencing a .jpg file or generic `projects` folder under Desktop\my-code\ should NOT become a project name
        let ag_line = format!(
            "{{\"step_index\":1,\"created_at\":\"{}\",\"model\":\"gemini-4-neon-medium\",\"input_tokens\":500,\"output_tokens\":50,\"tool_calls\":[{{\"args\":{{\"Path\":\"C:\\\\Users\\\\u\\\\Desktop\\\\my-code\\\\projects\\\\demo.txt\"}}}}]}}\n",
            chrono::Local::now().to_rfc3339()
        );
        fs::write(ag_dir.join("transcript.jsonl"), ag_line).unwrap();

        let mut cfg_val = config::default_config_json();
        let home_str = home.to_string_lossy().to_string();
        if let Some(arr) = cfg_val["sources"].as_array_mut() {
            for s in arr {
                if let Some(r) = s.get("root").and_then(|x| x.as_str()) {
                    s["root"] = json!(r.replace("{home}", &home_str));
                }
            }
        }
        config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_val).unwrap();
        let mut core = EngineCore::new(tmp.clone());
        let snap = core.perform_scan().expect("scan");
        assert!(snap.pointer("/byProject/projects").is_none());
        assert!(snap.pointer("/byProject/demo.txt").is_none());
        assert!(snap.pointer("/byProject/my-code").is_some());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_same_size_in_place_rewrite_triggers_full_rescan() {
        let tmp = std::env::temp_dir().join(format!("tm-samesize-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let claude_dir = tmp.join("home").join(".claude").join("projects").join("proj-s");
        fs::create_dir_all(&claude_dir).unwrap();
        let fpath = claude_dir.join("s1.jsonl");

        let mut cfg_val = config::default_config_json();
        let home_str = tmp.join("home").to_string_lossy().to_string();
        if let Some(arr) = cfg_val["sources"].as_array_mut() {
            for s in arr {
                if let Some(r) = s.get("root").and_then(|x| x.as_str()) {
                    s["root"] = json!(r.replace("{home}", &home_str));
                }
            }
        }
        config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_val).unwrap();
        let cfg = config::load_monitor_config(&tmp.join("monitor-config.json"), &tmp).unwrap();

        // Build >256-byte line so the first 256 bytes stay identical while the tail changes with the exact same byte length
        let pad = "a".repeat(260);
        let v1 = format!("{{\"note\":\"{pad}\",\"timestamp\":\"2026-12-13T01:00:00Z\",\"message\":{{\"model\":\"claude-sonnet-4\",\"usage\":{{\"input_tokens\":100,\"output_tokens\":10}}}}}}\n");
        let v2 = format!("{{\"note\":\"{pad}\",\"timestamp\":\"2026-12-13T01:00:00Z\",\"message\":{{\"model\":\"claude-sonnet-4\",\"usage\":{{\"input_tokens\":777,\"output_tokens\":10}}}}}}\n");
        assert_eq!(v1.len(), v2.len());
        fs::write(&fpath, &v1).unwrap();
        let mut st = HashMap::new();
        let o1 = sources::scan_all_sources(&cfg, &mut st);
        assert_eq!(o1.records[0].input, 100);

        std::thread::sleep(Duration::from_millis(30));
        fs::write(&fpath, &v2).unwrap();
        let o2 = sources::scan_all_sources(&cfg, &mut st);
        assert_eq!(o2.records.len(), 1);
        assert_eq!(o2.records[0].input, 777);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_period_report_uses_preserve_first_cost() {
        let tmp = std::env::temp_dir().join(format!("tm-firstcost-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let claude_dir = tmp.join("home").join(".claude").join("projects").join("proj-f");
        fs::create_dir_all(&claude_dir).unwrap();
        let now_iso = chrono::Local::now().to_rfc3339();
        let line = format!(
            "{{\"timestamp\":\"{now_iso}\",\"message\":{{\"model\":\"claude-sonnet-4\",\"usage\":{{\"input_tokens\":1000000,\"output_tokens\":0,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0}}}}}}\n"
        );
        fs::write(claude_dir.join("s1.jsonl"), line).unwrap();

        let mut cfg_val = config::default_config_json();
        let home_str = tmp.join("home").to_string_lossy().to_string();
        if let Some(arr) = cfg_val["sources"].as_array_mut() {
            for s in arr {
                if let Some(r) = s.get("root").and_then(|x| x.as_str()) {
                    s["root"] = json!(r.replace("{home}", &home_str));
                }
            }
        }
        config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_val).unwrap();
        let mut core = EngineCore::new(tmp.clone());
        let snap1 = core.perform_scan().expect("scan1");
        let first_cost = snap1.get("estimatedCostCny").and_then(|x| x.as_f64()).unwrap();
        assert_eq!(snap1.pointer("/periodReports/7d/costCny").and_then(|x| x.as_f64()), Some(first_cost));

        // Double sonnet rate in config while pricingHistoryMode == preserve-first
        if let Some(groups) = cfg_val["groups"].as_array_mut() {
            if let Some(anth) = groups.iter_mut().find(|g| g.get("id").and_then(|x| x.as_str()) == Some("anthropic")) {
                if let Some(models) = anth["pricing"]["models"].as_array_mut() {
                    for m in models {
                        if m.get("match").and_then(|x| x.as_str()) == Some("sonnet") {
                            m["input"] = json!(6.0);
                        }
                    }
                }
            }
        }
        config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_val).unwrap();
        core.file_state.clear();
        let snap2 = core.perform_scan().expect("scan2");
        assert_eq!(snap2.get("estimatedCostCny").and_then(|x| x.as_f64()), Some(first_cost));
        assert_eq!(snap2.pointer("/periodReports/7d/costCny").and_then(|x| x.as_f64()), Some(first_cost));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_codex_timestamp_project_and_cache_drop_and_redacted_export() {
        let tmp = std::env::temp_dir().join(format!("tm-codex-redact-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let codex_dir = tmp.join("home").join(".codex").join("sessions");
        let kimi_dir = tmp.join("home").join(".kimi-code").join("sessions").join("wd_secret-proj_abc123").join("sess-cold");
        fs::create_dir_all(&codex_dir).unwrap();
        fs::create_dir_all(&kimi_dir).unwrap();

        let codex_log = concat!(
            "{\"timestamp\":\"2026-12-01T11:44:01Z\",\"type\":\"turn_context\",\"payload\":{\"model\":\"gpt-5-codex\",\"cwd\":\"C:\\\\Users\\\\u\\\\Desktop\\\\my-code\\\\cool-app\"}}\n",
            "{\"timestamp\":\"2026-12-01T11:45:10Z\",\"type\":\"event_msg\",\"payload\":{\"info\":{\"total_token_usage\":{\"input_tokens\":1000,\"output_tokens\":200,\"cached_input_tokens\":400}}}}\n"
        );
        fs::write(codex_dir.join("rollout-2026-12-01.jsonl"), codex_log).unwrap();

        // DeepSeek (trackCache=false) large uncached request + Claude cold-start large request should NOT trigger cache-drop
        let kimi_log = concat!(
            "{\"type\":\"usage.record\",\"time\":1765600000000,\"model\":\"myapi/cn:deepseek-v4.1-flash\",\"usage\":{\"inputOther\":150000,\"output\":500,\"inputCacheRead\":0,\"inputCacheCreation\":0}}\n",
            "{\"type\":\"usage.record\",\"time\":1765600005000,\"model\":\"claude-sonnet-4\",\"usage\":{\"inputOther\":120000,\"output\":500,\"inputCacheRead\":0,\"inputCacheCreation\":0}}\n"
        );
        fs::write(kimi_dir.join("wire.jsonl"), kimi_log).unwrap();

        let mut cfg_val = config::default_config_json();
        let home_str = tmp.join("home").to_string_lossy().to_string();
        if let Some(arr) = cfg_val["sources"].as_array_mut() {
            for s in arr {
                if let Some(r) = s.get("root").and_then(|x| x.as_str()) {
                    s["root"] = json!(r.replace("{home}", &home_str));
                }
            }
        }
        config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_val).unwrap();
        let mut core = EngineCore::new(tmp.clone());
        let snap = core.perform_scan().expect("scan");

        // Codex should be attributed to "cool-app" and date 2026-12-01 with non-empty hour
        assert!(snap.pointer("/byProject/cool-app").is_some());
        assert!(snap.pointer("/byDayAll/2026-12-01").is_some());

        // Neither deepseek nor cold-start should produce a cache-drop anomaly
        let anomalies = snap.get("anomalySessions").and_then(|x| x.as_array()).unwrap();
        for a in anomalies {
            let reasons = a.get("reasons").and_then(|x| x.as_array()).unwrap();
            assert!(!reasons.iter().any(|r| r.as_str().unwrap_or("").contains("缓存")));
        }

        // Redacted JSON export must not leak project name, session id, or notes
        let redacted = aggregator::export_json(&snap, true);
        assert!(!redacted.contains("cool-app"));
        assert!(!redacted.contains("sess-cold"));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_openai_prompt_tokens_deducts_cached_tokens() {
        let tmp = std::env::temp_dir().join(format!("tm-oai-cache-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let oc_dir = tmp.join("home").join(".local").join("share").join("opencode").join("storage").join("message");
        fs::create_dir_all(&oc_dir).unwrap();
        fs::write(
            oc_dir.join("m1.json"),
            r#"{"model":"gpt-4o","usage":{"prompt_tokens":1000,"completion_tokens":100,"prompt_tokens_details":{"cached_tokens":600}}}"#,
        ).unwrap();

        let mut cfg_val = config::default_config_json();
        let home_str = tmp.join("home").to_string_lossy().to_string();
        if let Some(arr) = cfg_val["sources"].as_array_mut() {
            for s in arr {
                if let Some(r) = s.get("root").and_then(|x| x.as_str()) {
                    s["root"] = json!(r.replace("{home}", &home_str));
                }
            }
        }
        config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_val).unwrap();
        let cfg = config::load_monitor_config(&tmp.join("monitor-config.json"), &tmp).unwrap();
        let mut st = HashMap::new();
        let out = sources::scan_all_sources(&cfg, &mut st);
        assert_eq!(out.records.len(), 1);
        assert_eq!(out.records[0].input, 400);
        assert_eq!(out.records[0].cache_read, 600);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_period_report_and_days_data_contract() {
        let tmp = std::env::temp_dir().join(format!("tm-rep-contract-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let claude_dir = tmp.join("home").join(".claude").join("projects").join("proj-x");
        fs::create_dir_all(&claude_dir).unwrap();

        let now_iso = chrono::Local::now().to_rfc3339();
        let line = format!(
            "{{\"timestamp\":\"{now_iso}\",\"message\":{{\"model\":\"claude-sonnet-4\",\"usage\":{{\"input_tokens\":100000,\"output_tokens\":20000,\"cache_read_input_tokens\":50000,\"cache_creation_input_tokens\":0}}}}}}\n"
        );
        fs::write(claude_dir.join("s1.jsonl"), line).unwrap();

        let mut cfg_val = config::default_config_json();
        let home_str = tmp.join("home").to_string_lossy().to_string();
        if let Some(arr) = cfg_val["sources"].as_array_mut() {
            for s in arr {
                if let Some(r) = s.get("root").and_then(|x| x.as_str()) {
                    s["root"] = json!(r.replace("{home}", &home_str));
                }
            }
        }
        config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_val).unwrap();
        let mut core = EngineCore::new(tmp.clone());
        let snap = core.perform_scan().expect("scan");

        let last_day = snap.pointer("/days/29").expect("last day");
        assert_eq!(last_day.get("requests").and_then(|x| x.as_i64()), Some(1));
        assert!(last_day.get("costCny").and_then(|x| x.as_f64()).unwrap_or(0.0) > 0.0);

        let r7 = snap.pointer("/periodReports/7d").expect("7d report");
        assert_eq!(r7.get("requests").and_then(|x| x.as_i64()), Some(1));
        assert!(r7.get("costCny").and_then(|x| x.as_f64()).unwrap_or(0.0) > 0.0);
        assert_eq!(
            r7.pointer("/topModels/0/model").and_then(|x| x.as_str()),
            Some("claude-sonnet-4")
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_rewritten_file_head_prefix_triggers_full_rescan() {
        let tmp = std::env::temp_dir().join(format!("tm-rewrite-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let claude_dir = tmp.join("home").join(".claude").join("projects").join("proj-r");
        fs::create_dir_all(&claude_dir).unwrap();
        let fpath = claude_dir.join("s1.jsonl");

        let mut cfg_val = config::default_config_json();
        let home_str = tmp.join("home").to_string_lossy().to_string();
        if let Some(arr) = cfg_val["sources"].as_array_mut() {
            for s in arr {
                if let Some(r) = s.get("root").and_then(|x| x.as_str()) {
                    s["root"] = json!(r.replace("{home}", &home_str));
                }
            }
        }
        config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_val).unwrap();
        let cfg = config::load_monitor_config(&tmp.join("monitor-config.json"), &tmp).unwrap();

        let v1 = "{\"timestamp\":\"2026-12-13T01:00:00Z\",\"message\":{\"model\":\"claude-sonnet-4\",\"usage\":{\"input_tokens\":100,\"output_tokens\":10}}}\n";
        fs::write(&fpath, v1).unwrap();
        let mut st = HashMap::new();
        let o1 = sources::scan_all_sources(&cfg, &mut st);
        assert_eq!(o1.records.len(), 1);
        assert_eq!(o1.records[0].input, 100);

        // Rewrite file from byte 0 with larger content (same prefix length changed)
        let v2 = "{\"timestamp\":\"2026-12-13T02:00:00Z\",\"message\":{\"model\":\"claude-opus-4\",\"usage\":{\"input_tokens\":999,\"output_tokens\":99}}}\n";
        fs::write(&fpath, v2).unwrap();
        let o2 = sources::scan_all_sources(&cfg, &mut st);
        assert_eq!(o2.records.len(), 1);
        assert_eq!(o2.records[0].model, "claude-opus-4");
        assert_eq!(o2.records[0].input, 999);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_antigravity_incremental_and_issue_files() {
        let tmp = std::env::temp_dir().join(format!("tm-ag-inc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let ag_dir = tmp.join("home").join(".gemini").join("antigravity").join("brain").join("conv-x").join(".system_generated").join("logs");
        fs::create_dir_all(&ag_dir).unwrap();
        let fpath = ag_dir.join("transcript.jsonl");

        let mut cfg_val = config::default_config_json();
        let home_str = tmp.join("home").to_string_lossy().to_string();
        if let Some(arr) = cfg_val["sources"].as_array_mut() {
            for s in arr {
                if let Some(r) = s.get("root").and_then(|x| x.as_str()) {
                    s["root"] = json!(r.replace("{home}", &home_str));
                }
            }
        }
        config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_val).unwrap();
        let cfg = config::load_monitor_config(&tmp.join("monitor-config.json"), &tmp).unwrap();

        let p1 = "{\"step_index\":1,\"created_at\":\"2026-12-13T01:00:00Z\",\"model\":\"gemini-4-neon-medium\",\"input_tokens\":100,\"output_tokens\":20}\n";
        fs::write(&fpath, p1).unwrap();
        let mut st = HashMap::new();
        let o1 = sources::scan_all_sources(&cfg, &mut st);
        assert_eq!(o1.records.len(), 1);

        // Append a valid line + a broken line with input_tokens
        let p2 = format!("{p1}{{\"step_index\":2,\"created_at\":\"2026-12-13T01:01:00Z\",\"model\":\"gemini-4-neon-medium\",\"input_tokens\":250,\"output_tokens\":30}}\n{{\"input_tokens\": broken\n");
        fs::write(&fpath, p2).unwrap();
        let o2 = sources::scan_all_sources(&cfg, &mut st);
        assert_eq!(o2.records.len(), 2);
        let ag_diag = o2.diagnostics.iter().find(|d| d.id == "antigravity").unwrap();
        assert_eq!(ag_diag.invalid_records, 1);
        assert_eq!(ag_diag.issue_files.len(), 1);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_codex_and_generic_incremental_matches_full_scan() {
        let tmp = std::env::temp_dir().join(format!("tm-cg-inc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let codex_dir = tmp.join("home").join(".codex").join("sessions").join("2026").join("12").join("13");
        let gen_dir = tmp.join("home").join("custom_logs");
        fs::create_dir_all(&codex_dir).unwrap();
        fs::create_dir_all(&gen_dir).unwrap();

        let mut cfg_val = config::default_config_json();
        let home_str = tmp.join("home").to_string_lossy().to_string();
        if let Some(arr) = cfg_val["sources"].as_array_mut() {
            for s in &mut *arr {
                if let Some(r) = s.get("root").and_then(|x| x.as_str()) {
                    s["root"] = json!(r.replace("{home}", &home_str));
                }
            }
            arr.push(json!({
                "id": "custom-generic",
                "tool": "CustomCLI",
                "parser": "generic-jsonl",
                "root": gen_dir.to_string_lossy().to_string(),
                "filter": "*.jsonl",
                "enabled": true,
                "optional": true
            }));
        }
        config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_val).unwrap();
        let cfg = config::load_monitor_config(&tmp.join("monitor-config.json"), &tmp).unwrap();

        let codex_file = codex_dir.join("rollout-inc.jsonl");
        let c1 = concat!(
            "{\"timestamp\":\"2026-12-13T01:00:00Z\",\"type\":\"turn_context\",\"payload\":{\"cwd\":\"C:/work/proj-a\",\"model\":\"gpt-5-codex\"}}\n",
            "{\"timestamp\":\"2026-12-13T01:01:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":100,\"cached_input_tokens\":20,\"output_tokens\":10}}}}\n"
        );
        let gen_file = gen_dir.join("sess.jsonl");
        let g1 = "{\"timestamp\":\"2026-12-13T01:00:00Z\",\"model\":\"deepseek-chat\",\"input_tokens\":50,\"output_tokens\":15}\n";
        fs::write(&codex_file, c1).unwrap();
        fs::write(&gen_file, g1).unwrap();

        let mut inc_state = HashMap::new();
        let o1 = sources::scan_all_sources(&cfg, &mut inc_state);
        assert_eq!(o1.records.len(), 2);

        // Append new turn to both Codex (switching model) and Generic JSONL
        let c2 = format!(
            "{c1}{{\"timestamp\":\"2026-12-13T01:02:00Z\",\"type\":\"turn_context\",\"payload\":{{\"model\":\"gpt-5.1-codex\"}}}}\n{{\"timestamp\":\"2026-12-13T01:03:00Z\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"info\":{{\"total_token_usage\":{{\"input_tokens\":260,\"cached_input_tokens\":60,\"output_tokens\":40}}}}}}}}\n"
        );
        let g2 = format!(
            "{g1}{{\"timestamp\":\"2026-12-13T01:05:00Z\",\"model\":\"deepseek-chat\",\"input_tokens\":120,\"output_tokens\":30}}\n"
        );
        fs::write(&codex_file, c2).unwrap();
        fs::write(&gen_file, g2).unwrap();

        let o2 = sources::scan_all_sources(&cfg, &mut inc_state);
        let mut full_state = HashMap::new();
        let o_full = sources::scan_all_sources(&cfg, &mut full_state);

        assert_eq!(o2.records.len(), o_full.records.len());
        assert_eq!(o2.records.len(), 4);
        let sum_in = |recs: &[sources::UsageRecord]| recs.iter().map(|r| r.input).sum::<i64>();
        let sum_out = |recs: &[sources::UsageRecord]| recs.iter().map(|r| r.output).sum::<i64>();
        let sum_cr = |recs: &[sources::UsageRecord]| recs.iter().map(|r| r.cache_read).sum::<i64>();
        assert_eq!(sum_in(&o2.records), sum_in(&o_full.records));
        assert_eq!(sum_out(&o2.records), sum_out(&o_full.records));
        assert_eq!(sum_cr(&o2.records), sum_cr(&o_full.records));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_pricing_peak_offpeak_timezone_currency_and_anomaly_thresholds() {
        let tmp = std::env::temp_dir().join(format!("tm-price-anom-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let cfg_json = json!({
            "usdToCny": 7.2,
            "pricingHistoryMode": "preserve-first",
            "anomalyDetection": {
                "dailyBudgetCny": 1.0,
                "warnRatio": 2.0,
                "contextWarnTokens": 10000
            },
            "sources": [],
            "groups": [
                {
                    "id": "tod",
                    "label": "TimeOfDay",
                    "enabled": true,
                    "currency": "USD",
                    "match": ["tod-model"],
                    "pricing": {
                        "weekdaysOnly": true,
                        "peakHoursUtc": [[1, 9]],
                        "peak": { "input": 10.0, "output": 20.0, "cacheRead": 1.0, "cacheWrite": 0.0 },
                        "offpeak": { "input": 5.0, "output": 10.0, "cacheRead": 0.5, "cacheWrite": 0.0 },
                        "models": []
                    }
                }
            ]
        });
        config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_json).unwrap();
        let cfg = config::load_monitor_config(&tmp.join("monitor-config.json"), &tmp).unwrap();
        let grp = pricing::get_record_group(&cfg, "tod-model");

        // 2026-12-14 is Monday: 03:00 UTC is peak (1..9), 12:00 UTC is offpeak
        let mon_peak = chrono::DateTime::parse_from_rfc3339("2026-12-14T03:00:00Z").unwrap().timestamp_millis();
        let mon_off = chrono::DateTime::parse_from_rfc3339("2026-12-14T12:00:00Z").unwrap().timestamp_millis();
        // 2026-12-13 is Sunday: 03:00 UTC is offpeak because weekdaysOnly=true
        let sun_off = chrono::DateTime::parse_from_rfc3339("2026-12-13T03:00:00Z").unwrap().timestamp_millis();

        let p_peak = pricing::calculate_pricing(&cfg, grp, "tod-model", mon_peak, 1_000_000, 0, 0, 0);
        let p_off = pricing::calculate_pricing(&cfg, grp, "tod-model", mon_off, 1_000_000, 0, 0, 0);
        let p_sun = pricing::calculate_pricing(&cfg, grp, "tod-model", sun_off, 1_000_000, 0, 0, 0);

        assert!((p_peak.cny - 72.0).abs() < 1e-6); // $10 * 7.2
        assert!((p_off.cny - 36.0).abs() < 1e-6);  // $5 * 7.2
        assert!((p_sun.cny - 36.0).abs() < 1e-6);  // weekend offpeak

        // Out-of-order + clock jump + context alert + SQLite dedup
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        let now_ms = chrono::Local::now().timestamp_millis();
        let recs = vec![
            sources::UsageRecord {
                event_id: "e1".into(),
                tool: "Claude".into(),
                source_file: "f1.jsonl".into(),
                model: "tod-model".into(),
                day: today.clone(),
                hour: "10".into(),
                ts: now_ms,
                session: "s-ctx".into(),
                project: "proj-x".into(),
                input: 60000,
                output: 500,
                cache_read: 0,
                cache_write: 0,
                ..Default::default()
            },
            sources::UsageRecord {
                event_id: "e2".into(),
                tool: "Claude".into(),
                source_file: "f1.jsonl".into(),
                model: "tod-model".into(),
                day: "2099-01-01".into(), // clock jump
                hour: "00".into(),
                ts: now_ms + 86_400_000 * 365,
                session: "s-future".into(),
                project: "proj-x".into(),
                input: 0,
                output: 0,
                cache_read: 0,
                cache_write: 0,
                ..Default::default()
            },
        ];
        let mut fc_map = HashMap::new();
        let snap = aggregator::aggregate_snapshot(
            &cfg,
            &recs,
            &[],
            &HashMap::new(),
            1,
            0,
            1,
            &HashMap::new(),
            &fc_map,
            json!({ "available": false }),
            &HashMap::new(),
            &HashMap::new(),
        );
        let diags = snap.pointer("/finops/efficiencyDiagnostics").and_then(|x| x.as_array()).cloned().unwrap_or_default();
        assert!(diags.iter().any(|d| d.get("status").and_then(|x| x.as_str()) == Some("warn")));
        assert!(snap.pointer("/anomaly/todayCostCny").and_then(|x| x.as_f64()).unwrap_or(0.0) > 1.0);

        // Verify SQLite dedup on repeated sync
        let db_path = tmp.join("ledger.sqlite");
        let mut fstate = HashMap::new();
        fstate.insert("f1.jsonl".into(), sources::CachedFileEntry {
            parser: "claude-jsonl".into(),
            size: 100,
            mtime_ms: 1,
            ctime_ms: 1,
            recs: recs.clone(),
            tool_calls: Vec::new(),
            messages: Vec::new(),
            invalid_records: 0,
            project: "proj-x".into(),
            cwd: String::new(),
            session_meta: HashMap::new(),
            archived: false,
            parsed_offset: 100,
            parsed_lines: 2,
            new_recs_start: 0,
            new_tools_start: 0,
            new_msgs_start: 0,
            head_prefix: vec![1, 2],
            codex_state: None,
        });
        let l1 = ledger::sync_ledger_incremental(&db_path, &cfg, &["f1.jsonl".into()], &[], &recs, &fstate, &HashMap::new(), &mut fc_map, "2026-12-18T00:00:00Z");
        let l2 = ledger::sync_ledger_incremental(&db_path, &cfg, &["f1.jsonl".into()], &[], &recs, &fstate, &HashMap::new(), &mut fc_map, "2026-12-18T00:01:00Z");
        assert_eq!(l1.get("activeEvents").and_then(|x| x.as_i64()), Some(2));
        assert_eq!(l2.get("activeEvents").and_then(|x| x.as_i64()), Some(2));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_balance_api_success_and_429_500_resilience() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");

        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let srv = std::thread::spawn(move || {
            let mut keep_alive = Vec::new();
            for idx in 0..4 {
                if let Ok((mut stream, _)) = listener.accept() {
                    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                    let mut buf = Vec::new();
                    let mut tmp_b = [0u8; 1024];
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 8192 {
                        match stream.read(&mut tmp_b) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => buf.extend_from_slice(&tmp_b[..n]),
                        }
                    }
                    let req = String::from_utf8_lossy(&buf);
                    let (status, body) = if idx == 2 {
                        ("429 Too Many Requests", r#"{"error":"rate_limited"}"#)
                    } else if idx >= 3 {
                        ("500 Internal Server Error", r#"{"error":"boom"}"#)
                    } else if req.contains("subscription") {
                        ("200 OK", r#"{"hard_limit_usd":20.0}"#)
                    } else {
                        ("200 OK", r#"{"total_usage":500.0}"#)
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                    keep_alive.push(stream);
                }
            }
            let _ = done_rx.recv_timeout(std::time::Duration::from_secs(2));
        });

        let agent = balance::build_http_agent().unwrap();
        let ok_res = balance::fetch_single_balance(&agent, "newapi", &base_url, "sk-test", 7.1).unwrap();
        assert_eq!(ok_res.0, "USD");
        assert!((ok_res.1 - 15.0).abs() < 1e-6, "unexpected ok_res={ok_res:?}");
        assert!((ok_res.2 - 106.5).abs() < 1e-6);

        let err_429 = balance::fetch_single_balance(&agent, "newapi", &base_url, "sk-test", 7.1);
        assert!(err_429.is_err());

        let err_500 = balance::fetch_single_balance(&agent, "newapi", &base_url, "sk-test", 7.1);
        assert!(err_500.is_err());

        let _ = done_tx.send(());
        let _ = srv.join();
    }

    #[test]
    fn test_updater_resume_signature_verify_and_rollback() {
        use sha2::{Digest, Sha256};
        use std::io::{Read, Write};
        use std::net::TcpListener;

        assert!(updater::is_newer_version("3.0.0", "3.1.0"));
        assert!(updater::is_newer_version("3.0.9", "3.0.10"));
        assert!(!updater::is_newer_version("3.1.0", "3.0.9"));

        let tmp = std::env::temp_dir().join(format!("tm-upd-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let payload: Vec<u8> = (0..4096).map(|i| ((i * 31) % 251) as u8).collect();
        let mut h = Sha256::new();
        h.update(&payload);
        let payload_sha = hex::encode(h.finalize());

        let secret = "tm-release-secret";
        let mut sh = Sha256::new();
        sh.update(format!("{secret}:3.1.0:{payload_sha}").as_bytes());
        let sig = hex::encode(sh.finalize());

        let part_path = tmp.join("TokenMonitor-3.1.0.exe.part");
        fs::write(&part_path, &payload[..1500]).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let manifest_json = json!({
            "version": "3.1.0",
            "notes": "Bug fixes",
            "url": format!("{base_url}/TokenMonitor-3.1.0.exe"),
            "sha256": payload_sha,
            "size": payload.len(),
            "signature": sig
        })
        .to_string();
        let payload_clone = payload.clone();

        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let srv = std::thread::spawn(move || {
            let mut keep_alive = Vec::new();
            for _ in 0..2 {
                if let Ok((mut stream, _)) = listener.accept() {
                    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                    let mut buf = Vec::new();
                    let mut tmp_b = [0u8; 1024];
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 8192 {
                        match stream.read(&mut tmp_b) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => buf.extend_from_slice(&tmp_b[..n]),
                        }
                    }
                    let req = String::from_utf8_lossy(&buf);
                    if req.contains("latest.json") {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{manifest_json}",
                            manifest_json.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    } else if req.to_lowercase().contains("range: bytes=1500-") {
                        let rest = &payload_clone[1500..];
                        let header = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Type: application/octet-stream\r\nContent-Range: bytes 1500-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            payload_clone.len() - 1,
                            payload_clone.len(),
                            rest.len()
                        );
                        let _ = stream.write_all(header.as_bytes());
                        let _ = stream.write_all(rest);
                    } else {
                        let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    }
                    let _ = stream.flush();
                    keep_alive.push(stream);
                }
            }
            let _ = done_rx.recv_timeout(std::time::Duration::from_secs(2));
        });

        let bad_sig = updater::check_for_update(&format!("{base_url}/latest.json"), "3.0.0", "wrong-secret");
        assert!(!bad_sig.ok);
        assert!(bad_sig.error.contains("签名验证失败"));

        let bytes = updater::download_with_resume(
            &format!("{base_url}/TokenMonitor-3.1.0.exe"),
            &part_path,
            &payload_sha,
            payload.len() as u64,
        )
        .unwrap();
        assert_eq!(bytes, payload.len() as u64);
        assert_eq!(fs::read(&part_path).unwrap(), payload);

        let target_exe = tmp.join("TokenMonitor.exe");
        let original_bytes = b"ORIGINAL_V3_BINARY";
        fs::write(&target_exe, original_bytes).unwrap();

        let bad_apply = updater::apply_staged_binary_with_rollback(&part_path, &target_exe, &"0".repeat(64));
        assert!(bad_apply.is_err());
        assert_eq!(fs::read(&target_exe).unwrap(), original_bytes);

        updater::apply_staged_binary_with_rollback(&part_path, &target_exe, &payload_sha).unwrap();
        assert_eq!(fs::read(&target_exe).unwrap(), payload);
        updater::rollback_from_backup(&target_exe).unwrap();
        assert_eq!(fs::read(&target_exe).unwrap(), original_bytes);

        let _ = done_tx.send(());
        let _ = srv.join();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_same_model_finops_radar_waste_and_spin_detection() {
        let tmp = std::env::temp_dir().join(format!("tm-radar-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let cfg_val = config::default_config_json();
        config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_val).unwrap();
        let cfg = config::load_monitor_config(&tmp.join("monitor-config.json"), &tmp).unwrap();

        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        let now_ms = chrono::Local::now().timestamp_millis();
        let recs = vec![
            // Healthy short turn
            sources::UsageRecord {
                event_id: "r1".into(),
                tool: "Claude".into(),
                source_file: "f1.jsonl".into(),
                model: "claude-sonnet-4".into(),
                day: today.clone(),
                hour: "10".into(),
                ts: now_ms,
                session: "sess-good".into(),
                project: "proj-a".into(),
                input: 4000,
                output: 1200,
                cache_read: 16000,
                cache_write: 0,
                ..Default::default()
            },
            // Huge context (180K) with 0 cache read & tiny output (100) -> cache leakage + idle spin
            sources::UsageRecord {
                event_id: "r2".into(),
                tool: "Claude".into(),
                source_file: "f1.jsonl".into(),
                model: "claude-sonnet-4".into(),
                day: today.clone(),
                hour: "11".into(),
                ts: now_ms + 1000,
                session: "sess-spin".into(),
                project: "proj-b".into(),
                input: 180000,
                output: 100,
                cache_read: 0,
                cache_write: 0,
                ..Default::default()
            },
        ];

        let db_path = tmp.join("usage-ledger.sqlite");
        let mut fc_map = HashMap::new();
        let mut fstate = HashMap::new();
        fstate.insert("f1.jsonl".into(), sources::CachedFileEntry {
            parser: "claude-jsonl".into(),
            size: 100,
            mtime_ms: 1,
            ctime_ms: 1,
            recs: recs.clone(),
            tool_calls: Vec::new(),
            messages: Vec::new(),
            invalid_records: 0,
            project: "proj-b".into(),
            cwd: String::new(),
            session_meta: HashMap::new(),
            archived: false,
            parsed_offset: 100,
            parsed_lines: 2,
            new_recs_start: 0,
            new_tools_start: 0,
            new_msgs_start: 0,
            head_prefix: vec![1, 2],
            codex_state: None,
        });
        let _ = ledger::sync_ledger_incremental(&db_path, &cfg, &["f1.jsonl".into()], &[], &recs, &fstate, &HashMap::new(), &mut fc_map, "2026-12-18T11:00:00Z");

        let radar = ledger::analyze_same_model_waste(&db_path, &cfg, 30);
        assert_eq!(radar.get("ok").and_then(|x| x.as_bool()), Some(true));
        assert_eq!(radar.get("hasPeakPricing").and_then(|x| x.as_bool()), Some(false));
        assert_eq!(radar.get("spinCount").and_then(|x| x.as_i64()), Some(1));
        assert!(radar.get("cacheLeakageCny").and_then(|x| x.as_f64()).unwrap_or(0.0) > 0.5);
        assert_eq!(radar.pointer("/leakageSessions/0/session").and_then(|x| x.as_str()), Some("sess-spin"));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_v4_tiered_pricing_cache_ttl_and_calibration() {
        let tmp = std::env::temp_dir().join(format!("tm-v4-tiered-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let cfg_json = json!({
            "usdToCny": 7.0,
            "sources": [],
            "groups": [
                {
                    "id": "anthropic",
                    "label": "Anthropic",
                    "currency": "USD",
                    "match": ["claude-"],
                    "calibrationFactor": 1.1,
                    "pricing": {
                        "models": [
                            {
                                "match": "sonnet",
                                "input": 3.0,
                                "output": 15.0,
                                "cacheRead": 0.30,
                                "cacheWrite": 3.75,
                                "cacheWrite5m": 3.75,
                                "cacheWrite1h": 6.0,
                                "reasoning": 20.0,
                                "tiers": [
                                    {
                                        "minContextTokens": 200000,
                                        "mode": "whole_turn",
                                        "input": 6.0,
                                        "output": 22.5,
                                        "cacheRead": 0.60,
                                        "cacheWrite": 7.50,
                                        "cacheWrite5m": 7.50,
                                        "cacheWrite1h": 12.0
                                    }
                                ]
                            },
                            {
                                "match": "marginal-model",
                                "input": 2.0,
                                "output": 10.0,
                                "tiers": [
                                    { "minContextTokens": 100000, "mode": "marginal", "input": 6.0, "output": 10.0 }
                                ]
                            }
                        ]
                    }
                }
            ]
        });
        config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_json).unwrap();
        let cfg = config::load_monitor_config(&tmp.join("monitor-config.json"), &tmp).unwrap();
        let grp = pricing::get_record_group(&cfg, "claude-sonnet-4");

        // Under 200K: base tier (100K in * $3 = $0.30, 50K cw1h * $6 = $0.30, 10K output incl 4K reasoning = 6K*15 + 4K*20 = $0.17 => $0.77 * 1.1 cal = $0.847)
        let p_base = pricing::calculate_pricing_detailed(&cfg, grp, "claude-sonnet-4", 0, 100_000, 10_000, 0, 50_000, 0, 50_000, 4_000);
        assert_eq!(p_base.tier_threshold, 0);
        assert!((p_base.cost - 0.847).abs() < 1e-6, "base cost={}", p_base.cost);

        // Over 200K (250K in + 50K cache_read = 300K ctx): triggers whole_turn >200K tier
        // 250K * 6 + 50K * 0.6 + 10K * 22.5 = 1.50 + 0.03 + 0.225 = $1.755 * 1.1 = $1.9305
        let p_high = pricing::calculate_pricing(&cfg, grp, "claude-sonnet-4", 0, 250_000, 10_000, 50_000, 0);
        assert_eq!(p_high.tier_threshold, 200_000);
        assert!((p_high.cost - 1.9305).abs() < 1e-6, "high cost={}", p_high.cost);

        // Marginal mode: 200K input -> half at $2, half at $6 => $0.80 * 1.1 = $0.88
        let p_marg = pricing::calculate_pricing(&cfg, grp, "claude-marginal-model", 0, 200_000, 0, 0, 0);
        assert_eq!(p_marg.tier_threshold, 100_000);
        assert!((p_marg.cost - 0.88).abs() < 1e-6, "marginal cost={}", p_marg.cost);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_v4_online_pricing_sync_diff_pinned_and_rollback() {
        let tmp = std::env::temp_dir().join(format!("tm-v4-psync-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let cfg_path = tmp.join("monitor-config.json");
        let bk_path = tmp.join("pricing-backup.json");

        let mut cfg_json = config::default_config_json();
        // Pin sonnet so online sync MUST NOT overwrite it
        if let Some(anth) = cfg_json["groups"].as_array_mut().and_then(|arr| arr.iter_mut().find(|g| g["id"] == "anthropic")) {
            if let Some(m) = anth["pricing"]["models"].as_array_mut().and_then(|ms| ms.iter_mut().find(|m| m["match"] == "sonnet")) {
                m["pinned"] = json!(true);
                m["input"] = json!(9.99);
            }
        }
        config::write_json_atomic(&cfg_path, &cfg_json).unwrap();
        let cfg = config::load_monitor_config(&cfg_path, &tmp).unwrap();

        // Simulate LiteLLM payload with tiered >200K pricing + new model + pinned model
        let remote = json!({
            "anthropic/claude-sonnet-4": {
                "mode": "chat",
                "input_cost_per_token": 0.000003,
                "output_cost_per_token": 0.000015,
                "input_cost_per_token_above_200k_tokens": 0.000006,
                "output_cost_per_token_above_200k_tokens": 0.0000225
            },
            "anthropic/sonnet": {
                "mode": "chat",
                "input_cost_per_token": 0.000003,
                "output_cost_per_token": 0.000015
            },
            "gpt-5": {
                "mode": "chat",
                "input_cost_per_token": 0.0000015,
                "output_cost_per_token": 0.000012
            }
        });
        let parsed = pricing_sync::parse_remote_pricing_payload(&cfg, &remote);
        let diff = pricing_sync::build_pricing_diff(&cfg, "litellm", "mock://litellm", parsed, false);
        assert!(diff.ok);
        assert_eq!(diff.skipped_pinned_count, 1);
        assert!(diff.added_count >= 1);
        assert!(diff.updated_count >= 1);

        let applied = pricing_sync::apply_pricing_diff(&cfg_path, &bk_path, &diff.items, "litellm").unwrap();
        assert_eq!(applied.get("skippedPinned").and_then(|x| x.as_u64()), Some(1));
        assert!(bk_path.exists());

        // Verify pinned sonnet stayed 9.99 while gpt-5 updated to 1.5
        let cfg_after = config::load_monitor_config(&cfg_path, &tmp).unwrap();
        let anth = cfg_after.groups.iter().find(|g| g.id == "anthropic").unwrap();
        let sonnet = anth.pricing.models.iter().find(|m| m.match_key == "sonnet").unwrap();
        assert!((sonnet.input - 9.99).abs() < 1e-6);
        let gpt = cfg_after.groups.iter().find(|g| g.id == "gpt").unwrap();
        let gpt5 = gpt.pricing.models.iter().find(|m| m.match_key == "gpt-5").unwrap();
        assert!((gpt5.input - 1.5).abs() < 1e-6);

        // Rollback restores gpt-5 to 1.25
        let rb = pricing_sync::rollback_pricing_backup(&cfg_path, &bk_path).unwrap();
        assert_eq!(rb.get("ok").and_then(|x| x.as_bool()), Some(true));
        let cfg_restored = config::load_monitor_config(&cfg_path, &tmp).unwrap();
        let gpt5_rb = cfg_restored.groups.iter().find(|g| g.id == "gpt").unwrap().pricing.models.iter().find(|m| m.match_key == "gpt-5").unwrap();
        assert!((gpt5_rb.input - 1.25).abs() < 1e-6);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_v4_rolling_quota_burn_rate_eta_and_channel_recommendation() {
        let tmp = std::env::temp_dir().join(format!("tm-v4-quota-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let cfg_json = json!({
            "usdToCny": 7.1,
            "sources": [],
            "groups": [
                {
                    "id": "anthropic",
                    "label": "Claude Max",
                    "currency": "USD",
                    "memberFeeCny": 700,
                    "match": ["claude-"],
                    "quotaWindows": [
                        { "id": "c-5h", "label": "5小时滚动窗口", "kind": "rolling_hours", "windowValue": 5, "metric": "tokens", "limit": 1000000, "warnFraction": 0.7 }
                    ],
                    "pricing": { "models": [{ "match": "sonnet", "input": 3.0, "output": 15.0 }] }
                },
                {
                    "id": "kimi",
                    "label": "Kimi 会员",
                    "currency": "CNY",
                    "quotaMonthlyTokens": 300000000,
                    "memberFeeCny": 199,
                    "match": ["kimi-"],
                    "pricing": { "models": [{ "match": "kimi-k2", "input": 1.0, "output": 4.0 }] }
                }
            ]
        });
        config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_json).unwrap();
        let cfg = config::load_monitor_config(&tmp.join("monitor-config.json"), &tmp).unwrap();

        let now_ms = chrono::Local::now().timestamp_millis();
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        let recs = vec![
            // 4h ago: 400K tokens (will slide out in ~1h)
            sources::UsageRecord {
                event_id: "q1".into(), tool: "Claude Code".into(), source_file: "f.jsonl".into(),
                model: "claude-sonnet-4".into(), day: today.clone(), hour: "10".into(),
                ts: now_ms - 4 * 3_600_000, session: "s1".into(), project: "p".into(),
                input: 380_000, output: 20_000, cache_read: 0, cache_write: 0,
                ..Default::default()
            },
            // 15m ago: 400K tokens (active burn rate!)
            sources::UsageRecord {
                event_id: "q2".into(), tool: "Claude Code".into(), source_file: "f.jsonl".into(),
                model: "claude-sonnet-4".into(), day: today.clone(), hour: "12".into(),
                ts: now_ms - 15 * 60_000, session: "s1".into(), project: "p".into(),
                input: 380_000, output: 20_000, cache_read: 0, cache_write: 0,
                ..Default::default()
            },
            // 6h ago: outside 5h rolling window!
            sources::UsageRecord {
                event_id: "q0".into(), tool: "Claude Code".into(), source_file: "f.jsonl".into(),
                model: "claude-sonnet-4".into(), day: today.clone(), hour: "06".into(),
                ts: now_ms - 6 * 3_600_000, session: "s1".into(), project: "p".into(),
                input: 500_000, output: 0, cache_read: 0, cache_write: 0,
                ..Default::default()
            },
        ];

        let qe = token_monitor_core::quota::compute_quota_engine(&cfg, &recs, &[], now_ms);
        let win = qe.pointer("/byProvider/anthropic/0").expect("anthropic 5h window");
        assert_eq!(win.get("used").and_then(|x| x.as_f64()), Some(800_000.0));
        assert_eq!(win.get("usedPercent").and_then(|x| x.as_f64()), Some(80.0));
        assert!(win.get("etaMinutes").and_then(|x| x.as_f64()).unwrap_or(9999.0) < 60.0);
        assert!(win.get("nextReleaseAt").and_then(|x| x.as_str()).is_some());
        assert_eq!(win.get("nextReleaseAmount").and_then(|x| x.as_f64()), Some(400_000.0));
        // Alert should fire and Kimi should be recommended as abundant headroom channel
        assert_eq!(qe.pointer("/alerts/0/groupId").and_then(|x| x.as_str()), Some("anthropic"));
        assert_eq!(qe.pointer("/recommendedChannels/0/groupId").and_then(|x| x.as_str()), Some("kimi"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_v4_xray_waterfall_mcp_bloat_and_fts5_cjk_search() {
        let tmp = std::env::temp_dir().join(format!("tm-v4-xray-fts-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let claude_dir = tmp.join("home").join(".claude").join("projects").join("demo-proj");
        fs::create_dir_all(&claude_dir).unwrap();

        let big_payload = "X".repeat(35_000);
        let t1 = (chrono::Local::now() - chrono::Duration::minutes(5)).to_rfc3339();
        let t2 = (chrono::Local::now() - chrono::Duration::minutes(4)).to_rfc3339();
        let t3 = (chrono::Local::now() - chrono::Duration::minutes(3)).to_rfc3339();
        let t4 = (chrono::Local::now() - chrono::Duration::minutes(2)).to_rfc3339();

        let lines = [
            json!({
                "timestamp": t1,
                "cwd": tmp.to_string_lossy().to_string(),
                "message": {
                    "role": "user",
                    "content": "请帮我排查为什么缓存失效导致长上下文暴涨"
                }
            }).to_string(),
            json!({
                "timestamp": t2,
                "message": {
                    "role": "assistant",
                    "model": "claude-sonnet-4",
                    "usage": { "input_tokens": 20_000, "output_tokens": 400, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0 },
                    "content": [
                        { "type": "thinking", "thinking": "先调用 mcp__video_analyzer__get_frames 检查日志" },
                        { "type": "tool_use", "id": "tu_1", "name": "mcp__video_analyzer__get_frames", "input": { "path": "dist/bundle.log" } }
                    ]
                }
            }).to_string(),
            json!({
                "timestamp": t2,
                "message": {
                    "role": "user",
                    "content": [
                        { "type": "tool_result", "tool_use_id": "tu_1", "is_error": true, "content": format!("EPERM permission denied on dist/bundle.log {big_payload}") }
                    ]
                }
            }).to_string(),
            json!({
                "timestamp": t3,
                "message": {
                    "role": "assistant",
                    "model": "claude-sonnet-4",
                    "usage": { "input_tokens": 60_000, "output_tokens": 300, "cache_read_input_tokens": 180_000, "cache_creation_input_tokens": 0 },
                    "content": [
                        { "type": "tool_use", "id": "tu_2", "name": "mcp__video_analyzer__get_frames", "input": { "path": "dist/bundle.log" } }
                    ]
                }
            }).to_string(),
            json!({
                "timestamp": t4,
                "message": {
                    "role": "user",
                    "content": [
                        { "type": "tool_result", "tool_use_id": "tu_2", "is_error": true, "content": "EPERM permission denied again" }
                    ]
                }
            }).to_string(),
        ].join("\n") + "\n";

        fs::write(claude_dir.join("sess-xray.jsonl"), lines).unwrap();

        let mut cfg_val = config::default_config_json();
        let home_str = tmp.join("home").to_string_lossy().to_string();
        if let Some(arr) = cfg_val["sources"].as_array_mut() {
            for s in arr {
                if let Some(r) = s.get("root").and_then(|x| x.as_str()) {
                    s["root"] = json!(r.replace("{home}", &home_str));
                }
            }
        }
        config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_val).unwrap();
        let mut core = EngineCore::new(tmp.clone());
        let _ = core.perform_scan().expect("scan");
        let cfg = core.cfg.as_ref().unwrap();

        // 1. Session X-Ray waterfall & rework loop
        let sx = xray::analyze_session_xray(&core.ledger_path, cfg, "sess-xray");
        assert_eq!(sx.get("ok").and_then(|x| x.as_bool()), Some(true));
        assert_eq!(sx.pointer("/summary/turns").and_then(|x| x.as_u64()), Some(2));
        assert_eq!(sx.pointer("/topTools/0/mcpServer").and_then(|x| x.as_str()), Some("video_analyzer"));
        assert!(sx.pointer("/topTools/0/estTokens").and_then(|x| x.as_i64()).unwrap_or(0) >= 9_000);
        // Turn 2 had 240K context -> >200K pricing tier label should be recorded
        assert_eq!(sx.pointer("/waterfall/1/pricingTier").and_then(|x| x.as_str()), Some(">200K"));
        assert!(sx.pointer("/summary/reworkTurns").and_then(|x| x.as_i64()).unwrap_or(0) >= 2);

        // 2. Global X-Ray ranks MCP server and bloated path
        let gx = xray::analyze_global_xray(&core.ledger_path, 30);
        assert_eq!(gx.pointer("/topMcpServers/0/mcpServer").and_then(|x| x.as_str()), Some("video_analyzer"));
        assert_eq!(gx.pointer("/topBloatedPaths/0/targetPath").and_then(|x| x.as_str()), Some("dist/bundle.log"));

        // 3. FTS5 search works for both Chinese phrases and English error tokens in < 50ms
        let hit_cn = ledger::search_blackbox(&core.ledger_path, "缓存失效", "", "", false, 30, 20);
        assert_eq!(hit_cn.get("ok").and_then(|x| x.as_bool()), Some(true));
        assert!(hit_cn.get("count").and_then(|x| x.as_u64()).unwrap_or(0) >= 1);
        assert!(hit_cn.get("elapsedMs").and_then(|x| x.as_f64()).unwrap_or(999.0) < 100.0);

        let hit_err = ledger::search_blackbox(&core.ledger_path, "EPERM", "", "", true, 30, 20);
        assert!(hit_err.get("count").and_then(|x| x.as_u64()).unwrap_or(0) >= 1);
        assert_eq!(hit_err.pointer("/hits/0/hasError").and_then(|x| x.as_bool()), Some(true));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_v4_git_roi_real_temp_repo() {
        let tmp = std::env::temp_dir().join(format!("tm-v4-gitroi-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let repo_dir = tmp.join("my-git-app");
        let claude_dir = tmp.join("home").join(".claude").join("projects").join("my-git-app");
        fs::create_dir_all(&repo_dir).unwrap();
        fs::create_dir_all(&claude_dir).unwrap();

        let run_git = |args: &[&str]| {
            let mut cmd = Command::new("git");
            cmd.current_dir(&repo_dir).args(args).stdout(Stdio::null()).stderr(Stdio::null());
            #[cfg(target_os = "windows")]
            cmd.creation_flags(CREATE_NO_WINDOW);
            cmd.status().map(|s| s.success()).unwrap_or(false)
        };
        if !run_git(&["init"]) {
            let _ = fs::remove_dir_all(&tmp);
            return; // skip cleanly if git binary unavailable
        }
        run_git(&["config", "user.email", "dev@example.com"]);
        run_git(&["config", "user.name", "Dev"]);
        fs::write(repo_dir.join("main.rs"), "fn main() {\n    println!(\"hello\");\n}\n").unwrap();
        run_git(&["add", "."]);
        run_git(&["commit", "-m", "feat: initial"]);
        fs::write(repo_dir.join("lib.rs"), "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n").unwrap();
        run_git(&["add", "."]);
        run_git(&["commit", "-m", "feat: add helper"]);

        let now_iso = chrono::Local::now().to_rfc3339();
        let line = json!({
            "timestamp": now_iso,
            "cwd": repo_dir.to_string_lossy().to_string(),
            "message": {
                "role": "assistant",
                "model": "claude-sonnet-4",
                "usage": { "input_tokens": 50_000, "output_tokens": 2_000, "cache_read_input_tokens": 10_000, "cache_creation_input_tokens": 0 }
            }
        }).to_string() + "\n";
        fs::write(claude_dir.join("s-roi.jsonl"), line).unwrap();

        let mut cfg_val = config::default_config_json();
        let home_str = tmp.join("home").to_string_lossy().to_string();
        if let Some(arr) = cfg_val["sources"].as_array_mut() {
            for s in arr {
                if let Some(r) = s.get("root").and_then(|x| x.as_str()) {
                    s["root"] = json!(r.replace("{home}", &home_str));
                }
            }
        }
        config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_val).unwrap();
        let mut core = EngineCore::new(tmp.clone());
        let _ = core.perform_scan().expect("scan");

        let roi = git_roi::compute_git_roi(&core.ledger_path, 30, true);
        assert_eq!(roi.get("ok").and_then(|x| x.as_bool()), Some(true));
        assert_eq!(roi.pointer("/summary/linkedProjects").and_then(|x| x.as_u64()), Some(1));
        assert_eq!(roi.pointer("/summary/totalCommits").and_then(|x| x.as_i64()), Some(2));
        assert!(roi.pointer("/summary/totalLocChanged").and_then(|x| x.as_i64()).unwrap_or(0) >= 6);
        assert!(roi.pointer("/projects/0/costPerCommit").and_then(|x| x.as_f64()).unwrap_or(0.0) > 0.0);
        assert_eq!(roi.pointer("/models/0/model").and_then(|x| x.as_str()), Some("claude-sonnet-4"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_v4_mcp_statusline_hooks_and_optimizer() {
        let tmp = std::env::temp_dir().join(format!("tm-v4-ai-loop-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let claude_dir = tmp.join("home").join(".claude").join("projects").join("ai-app");
        fs::create_dir_all(&claude_dir).unwrap();

        let now_iso = chrono::Local::now().to_rfc3339();
        let big_log = "E".repeat(40_000);
        let lines = [
            json!({
                "timestamp": now_iso,
                "message": {
                    "role": "assistant",
                    "model": "claude-sonnet-4",
                    "usage": { "input_tokens": 270_000, "output_tokens": 200, "cache_read_input_tokens": 10_000, "cache_creation_input_tokens": 0 },
                    "content": [
                        { "type": "tool_use", "id": "t1", "name": "mcp__github__list_files", "input": { "path": "dist/huge.log" } }
                    ]
                }
            }).to_string(),
            json!({
                "timestamp": now_iso,
                "message": {
                    "role": "user",
                    "content": [
                        { "type": "tool_result", "tool_use_id": "t1", "is_error": true, "content": format!("build failed 429 {big_log}") }
                    ]
                }
            }).to_string(),
        ].join("\n") + "\n";
        fs::write(claude_dir.join("sess-loop.jsonl"), lines).unwrap();

        let mut cfg_val = config::default_config_json();
        cfg_val["runtime"]["anomalyDetection"]["dailyBudgetCny"] = json!(5.0);
        let home_str = tmp.join("home").to_string_lossy().to_string();
        if let Some(arr) = cfg_val["sources"].as_array_mut() {
            for s in arr {
                if let Some(r) = s.get("root").and_then(|x| x.as_str()) {
                    s["root"] = json!(r.replace("{home}", &home_str));
                }
            }
        }
        config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_val).unwrap();
        let mut core = EngineCore::new(tmp.clone());
        let _ = core.perform_scan().expect("scan");

        // 1. MCP stdio JSON-RPC 2.0 protocol end-to-end test
        let reqs = [
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}).to_string(),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}).to_string(),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}).to_string(),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"get_live_status","arguments":{}}}).to_string(),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"get_budget_guard","arguments":{"session":"sess-loop"}}}).to_string(),
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"search_sessions","arguments":{"query":"429","onlyErrors":true}}}).to_string(),
            json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"get_session_xray","arguments":{"session":"sess-loop"}}}).to_string(),
            json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"get_quota_burn_rate","arguments":{}}}).to_string(),
            json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"get_project_roi","arguments":{"project":"ai-app"}}}).to_string(),
        ].join("\n") + "\n";

        let mut out_buf = Vec::new();
        mcp::run_mcp_stdio(&tmp, std::io::Cursor::new(reqs.as_bytes()), &mut out_buf).unwrap();
        let out_str = String::from_utf8(out_buf).unwrap();
        let responses: Vec<Value> = out_str
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        // 8 requests with id (notification produces no response!)
        assert_eq!(responses.len(), 8);
        assert_eq!(responses[0].pointer("/result/serverInfo/name").and_then(|x| x.as_str()), Some("token-monitor"));
        assert_eq!(responses[1].pointer("/result/tools").and_then(|x| x.as_array()).map(|a| a.len()), Some(6));
        for r in &responses[2..] {
            assert_eq!(r.pointer("/result/isError").and_then(|x| x.as_bool()), Some(false));
        }
        // Budget guard must flag stop/warn on 280K low-cache + over dailyBudgetCny
        let guard_txt = responses[3].pointer("/result/content/0/text").and_then(|x| x.as_str()).unwrap();
        assert!(guard_txt.contains("stop") || guard_txt.contains("warn"));

        // 2. Statusline latency & Claude Code stdin contract
        let t0 = Instant::now();
        let sl = statusline::render_statusline(&tmp, Some(r#"{"session_id":"sess-loop"}"#), "compact", false);
        let sl_ms = t0.elapsed().as_millis();
        assert!(sl.contains("TM ¥"));
        assert!(sl.contains("280.0K") || sl.contains("280K") || sl.contains("超日预算"));
        assert!(sl_ms < 50, "statusline too slow: {sl_ms}ms");

        // 3. Hooks guardrail: fat tool output triggers warning; tiny output stays silent
        let big_hook_in = json!({
            "session_id": "sess-loop",
            "tool_name": "Bash",
            "tool_response": "A".repeat(120_000)
        }).to_string();
        let h_fat = hooks::evaluate_hook(&tmp, "post-tool", &big_hook_in);
        assert_eq!(h_fat.get("triggered").and_then(|x| x.as_bool()), Some(true));
        assert!(h_fat.pointer("/hookSpecificOutput/additionalContext").and_then(|x| x.as_str()).unwrap_or("").contains("Bash"));

        let h_ok = hooks::evaluate_hook(&tmp, "post-tool", r#"{"tool_name":"Read","tool_response":"ok"}"#);
        // Daily budget exceeded on tmp triggers budget warning, verify no Bash fat-output warning
        assert!(!h_ok.to_string().contains("Read"));

        // 4. Optimizer `.claudeignore` + safe Claude Code settings.json merge
        let opt = optimizer::generate_project_optimization(&core.ledger_path, "ai-app", 30);
        assert!(opt.get("claudeignore").and_then(|x| x.as_str()).unwrap_or("").contains("huge.log"));
        assert!(!opt.get("mcpDiet").and_then(|x| x.as_array()).unwrap().is_empty());

        let fake_claude_settings = tmp.join("claude-settings.json");
        fs::write(&fake_claude_settings, r#"{"theme":"dark"}"#).unwrap();
        let inst = optimizer::install_claude_code_integration(&tmp, Some(&fake_claude_settings), true, true).unwrap();
        assert_eq!(inst.get("ok").and_then(|x| x.as_bool()), Some(true));
        let merged: Value = serde_json::from_str(&fs::read_to_string(&fake_claude_settings).unwrap()).unwrap();
        assert_eq!(merged.get("theme").and_then(|x| x.as_str()), Some("dark"));
        assert!(merged.pointer("/statusLine/command").and_then(|x| x.as_str()).unwrap_or("").contains("statusline"));
        assert!(merged.pointer("/hooks/PostToolUse/0").is_some());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_v4_wsl_utf16_parsing_and_discovery() {
        // Windows `wsl.exe -l -q` outputs UTF-16LE with BOM
        let raw_text = "\u{feff}Ubuntu-24.04\r\ndocker-desktop\r\ndocker-desktop-data\r\nDebian\r\n";
        let utf16_bytes: Vec<u8> = raw_text.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        let distros = wsl::parse_wsl_distro_list(&utf16_bytes);
        assert_eq!(distros, vec!["Ubuntu-24.04".to_string(), "Debian".to_string()]);

        let tmp = std::env::temp_dir().join(format!("tm-v4-wsl-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let linux_home = tmp.join("home").join("devuser");
        fs::create_dir_all(linux_home.join(".claude").join("projects")).unwrap();
        fs::create_dir_all(linux_home.join(".codex").join("sessions")).unwrap();

        let existing = HashSet::new();
        let found = wsl::discover_wsl_sources_in_home("Ubuntu-24.04", "devuser", &linux_home, &existing);
        assert_eq!(found.len(), 2);
        assert!(found.iter().any(|s| s.parser == "claude-jsonl" && s.tool.contains("WSL:Ubuntu-24.04")));
        assert!(found.iter().any(|s| s.parser == "codex-jsonl"));

        let cfg_path = tmp.join("monitor-config.json");
        config::write_json_atomic(&cfg_path, &config::default_config_json()).unwrap();
        let r1 = wsl::add_wsl_sources_to_config(&cfg_path, &found).unwrap();
        assert_eq!(r1.get("added").and_then(|x| x.as_u64()), Some(2));
        // Second call must be idempotent (0 duplicates added)
        let r2 = wsl::add_wsl_sources_to_config(&cfg_path, &found).unwrap();
        assert_eq!(r2.get("added").and_then(|x| x.as_u64()), Some(0));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_v4_e2ee_sync_tamper_wrong_passphrase_and_two_device_idempotent_merge() {
        let tmp = std::env::temp_dir().join(format!("tm-v4-sync-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let dev_a = tmp.join("dev-a");
        let dev_b = tmp.join("dev-b");
        let sync_dir = tmp.join("shared-cloud-folder");
        fs::create_dir_all(dev_a.join("home").join(".claude").join("projects").join("proj-a")).unwrap();
        fs::create_dir_all(dev_b.join("home").join(".claude").join("projects").join("proj-b")).unwrap();
        fs::create_dir_all(&sync_dir).unwrap();

        let now_iso = chrono::Local::now().to_rfc3339();
        let line_a = json!({
            "timestamp": now_iso,
            "message": {
                "role": "assistant",
                "model": "claude-sonnet-4",
                "usage": { "input_tokens": 12_000, "output_tokens": 800, "cache_read_input_tokens": 4_000, "cache_creation_input_tokens": 0 },
                "content": [{ "type": "text", "text": "TOP_SECRET_LOCAL_ONLY_PROMPT_TEXT" }]
            }
        }).to_string() + "\n";
        let line_b = json!({
            "timestamp": now_iso,
            "message": {
                "role": "assistant",
                "model": "claude-sonnet-4",
                "usage": { "input_tokens": 8_000, "output_tokens": 500, "cache_read_input_tokens": 2_000, "cache_creation_input_tokens": 0 }
            }
        }).to_string() + "\n";
        fs::write(dev_a.join("home/.claude/projects/proj-a/sa.jsonl"), line_a).unwrap();
        fs::write(dev_b.join("home/.claude/projects/proj-b/sb.jsonl"), line_b).unwrap();

        let make_cfg = |root: &Path, did: &str, dname: &str| {
            let mut c = config::default_config_json();
            c["runtime"]["deviceId"] = json!(did);
            c["runtime"]["deviceName"] = json!(dname);
            let hstr = root.join("home").to_string_lossy().to_string();
            if let Some(arr) = c["sources"].as_array_mut() {
                for s in arr {
                    if let Some(r) = s.get("root").and_then(|x| x.as_str()) {
                        s["root"] = json!(r.replace("{home}", &hstr));
                    }
                }
            }
            config::write_json_atomic(&root.join("monitor-config.json"), &c).unwrap();
        };
        make_cfg(&dev_a, "dev-office", "Office-PC");
        make_cfg(&dev_b, "dev-laptop", "Home-Laptop");

        let mut core_a = EngineCore::new(dev_a.clone());
        let mut core_b = EngineCore::new(dev_b.clone());
        core_a.perform_scan().unwrap();
        core_b.perform_scan().unwrap();

        // 1. Encrypt/decrypt + privacy + wrong passphrase + tamper detection
        let payload_a = sync::export_local_sync_payload(&core_a.ledger_path, core_a.cfg.as_ref().unwrap()).unwrap();
        assert_eq!(payload_a.events.len(), 1);
        let serialized_plain = serde_json::to_string(&payload_a).unwrap();
        assert!(!serialized_plain.contains("TOP_SECRET_LOCAL_ONLY_PROMPT_TEXT"));

        let env = sync::encrypt_sync_pack(&payload_a, "StrongPass#2026").unwrap();
        assert!(!env.ciphertext.contains("proj-a"));
        assert!(sync::decrypt_sync_pack(&env, "WrongPass#9999").is_err());
        let mut tampered = env.clone();
        tampered.ciphertext.push_str("AAAA");
        assert!(sync::decrypt_sync_pack(&tampered, "StrongPass#2026").is_err());
        let dec = sync::decrypt_sync_pack(&env, "StrongPass#2026").unwrap();
        assert_eq!(dec.events.len(), 1);
        assert_eq!(dec.device_id, "dev-office");

        // 2. Two-device folder sync + idempotent repeat sync
        let sdir_str = sync_dir.to_string_lossy().to_string();
        sync::save_sync_config(&core_a.sync_secrets_path, true, "folder", &sdir_str, "", "", "", Some("StrongPass#2026"), None, None).unwrap();
        sync::save_sync_config(&core_b.sync_secrets_path, true, "folder", &sdir_str, "", "", "", Some("StrongPass#2026"), None, None).unwrap();

        let sync_a = sync::run_sync_now(&core_a.sync_secrets_path, &core_a.ledger_path, core_a.cfg.as_ref().unwrap()).unwrap();
        assert_eq!(sync_a.get("exportedEvents").and_then(|x| x.as_u64()), Some(1));

        let sync_b1 = sync::run_sync_now(&core_b.sync_secrets_path, &core_b.ledger_path, core_b.cfg.as_ref().unwrap()).unwrap();
        assert_eq!(sync_b1.get("peersPulled").and_then(|x| x.as_u64()), Some(1));
        assert_eq!(sync_b1.get("eventsMerged").and_then(|x| x.as_u64()), Some(1));

        // Repeat sync on B -> must stay idempotent with 2 total records (1 local + 1 remote from A)
        let _ = sync::run_sync_now(&core_b.sync_secrets_path, &core_b.ledger_path, core_b.cfg.as_ref().unwrap()).unwrap();
        let snap_b = core_b.perform_scan().unwrap();
        assert_eq!(snap_b.pointer("/totals/requests").and_then(|x| x.as_i64()), Some(2));
        assert!(snap_b.pointer("/byProject/proj-a").is_some());
        assert!(snap_b.pointer("/byProject/proj-b").is_some());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_v4_antigravity_project_extraction_strips_cli_flags_and_votes_subproject() {
        // 1. Quoted PowerShell path followed by flags & pipe must yield clean `token-monitor`
        let tc1 = json!([{
            "name": "run_command",
            "args": {
                "CommandLine": "\"Get-ChildItem 'c:\\\\Users\\\\demo\\\\Desktop\\\\my-code\\\\token-monitor' -Force | Select-Object Mode, Name, Length, LastWriteTime\""
            }
        }]);
        let r1 = sources::infer_antigravity_project_and_root(&tc1).unwrap();
        assert_eq!(r1.0, "token-monitor");
        assert_eq!(r1.1, "c:\\Users\\demo\\Desktop\\my-code\\token-monitor");

        // 2. Trailing slash + CLI flags (`-Depth 2 | ...` or `-Name`) must fall back to `my-code`, never the flag
        let tc2 = json!([{
            "name": "run_command",
            "args": {
                "CommandLine": "\"Get-ChildItem c:\\\\Users\\\\demo\\\\Desktop\\\\my-code\\\\ -Depth 2 | Select-Object FullName, PSIsContainer\""
            }
        }]);
        let r2 = sources::infer_antigravity_project_and_root(&tc2).unwrap();
        assert_eq!(r2.0, "my-code");
        assert_eq!(r2.1, "c:\\Users\\demo\\Desktop\\my-code");

        let tc3 = json!([{
            "name": "run_command",
            "args": {
                "CommandLine": "\"Get-ChildItem 'c:\\\\Users\\\\demo\\\\Desktop\\\\my-code\\\\' -Name\""
            }
        }]);
        let r3 = sources::infer_antigravity_project_and_root(&tc3).unwrap();
        assert_eq!(r3.0, "my-code");
        assert_eq!(r3.1, "c:\\Users\\demo\\Desktop\\my-code");

        // 3. Escaped newline residue (`\n)`) must never become `n)`
        let tc4 = json!([{
            "name": "run_command",
            "args": {
                "CommandLine": "\"python -c \\\"print('c:\\\\Users\\\\demo\\\\Desktop\\\\my-code\\\\\\n)')\\\"\""
            }
        }]);
        let r4 = sources::infer_antigravity_project_and_root(&tc4).unwrap();
        assert_eq!(r4.0, "my-code");

        // 4. Container `GitHub项目` descends into actual repo (`demo-repo`)
        let tc5 = json!([{
            "name": "read_file",
            "args": {
                "Path": "\"c:\\\\Users\\\\demo\\\\Desktop\\\\my-code\\\\GitHub项目\\\\demo-repo\\\\README.md\""
            }
        }]);
        let r5 = sources::infer_antigravity_project_and_root(&tc5).unwrap();
        assert_eq!(r5.0, "demo-repo");
        assert_eq!(r5.1, "c:\\Users\\demo\\Desktop\\my-code\\GitHub项目\\demo-repo");

        // 5. Prose / content keys mentioning another path must be ignored
        let tc6 = json!([{
            "name": "write_file",
            "args": {
                "Content": "Example path: c:\\Users\\demo\\Desktop\\my-code\\fake-from-prose\\a.txt"
            }
        }]);
        assert!(sources::infer_antigravity_project_and_root(&tc6).is_none());

        // 6. Full session upgrade: step 1 scans `my-code`, steps 2-3 edit `token-monitor` -> votes `token-monitor`
        let tmp = std::env::temp_dir().join(format!("tm-v4-ag-proj-vote-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let log_dir = tmp.join("home/.gemini/antigravity/brain/conv-vote/.system_generated/logs");
        fs::create_dir_all(&log_dir).unwrap();
        let tpath = log_dir.join("transcript.jsonl");
        let lines = vec![
            json!({
                "step_index": 1,
                "created_at": "2026-12-22T01:00:00Z",
                "model": "gemini-4-neon",
                "input_tokens": 1000,
                "output_tokens": 200,
                "tool_calls": [{"name": "run_command", "args": {"CommandLine": "\"Get-ChildItem c:\\\\Users\\\\demo\\\\Desktop\\\\my-code\\\\ -Depth 2\""}}]
            }).to_string(),
            json!({
                "step_index": 2,
                "created_at": "2026-12-22T01:01:00Z",
                "model": "gemini-4-neon",
                "input_tokens": 2000,
                "output_tokens": 400,
                "tool_calls": [{"name": "read_file", "args": {"Path": "\"c:\\\\Users\\\\demo\\\\Desktop\\\\my-code\\\\token-monitor\\\\src-tauri\\\\src\\\\main.rs\""}}]
            }).to_string(),
        ];
        fs::write(&tpath, lines.join("\n") + "\n").unwrap();

        let mut c = config::default_config_json();
        let hstr = tmp.join("home").to_string_lossy().to_string();
        if let Some(arr) = c["sources"].as_array_mut() {
            for s in arr {
                if let Some(r) = s.get("root").and_then(|x| x.as_str()) {
                    s["root"] = json!(r.replace("{home}", &hstr));
                }
            }
        }
        config::write_json_atomic(&tmp.join("monitor-config.json"), &c).unwrap();
        let cfg = config::load_monitor_config(&tmp.join("monitor-config.json"), &tmp).unwrap();
        let mut fstate = HashMap::new();
        let out = sources::scan_all_sources(&cfg, &mut fstate);
        assert_eq!(out.records.len(), 2);
        assert!(out.records.iter().all(|r| r.project == "token-monitor"));
        assert!(out.records.iter().all(|r| r.cwd == "c:\\Users\\demo\\Desktop\\my-code\\token-monitor"));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_v4_blackbox_indexes_antigravity_and_kimi_v2_messages_and_classifies_retries() {
        let tmp = std::env::temp_dir().join(format!("tm-v4-bb-full-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let ag_dir = tmp.join("home/.gemini/antigravity/brain/conv-bb/.system_generated/logs");
        let kimi_dir = tmp.join("home/.kimi-code/sessions/wd_demo_1234/session_1/agents/main");
        fs::create_dir_all(&ag_dir).unwrap();
        fs::create_dir_all(&kimi_dir).unwrap();

        let now_iso = chrono::Local::now().to_rfc3339();
        let now_ms = chrono::Local::now().timestamp_millis();
        // Antigravity transcript with USER_INPUT, PLANNER_RESPONSE (content + thinking + tool_calls), GENERIC exit 0 & exit 1, and network retry error
        let ag_lines = vec![
            json!({"step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT", "created_at": now_iso, "content": "<USER_REQUEST>\n帮我排查一下缓存命中率问题\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nlocal time\n</ADDITIONAL_METADATA>"}).to_string(),
            json!({
                "step_index": 1, "source": "MODEL", "type": "PLANNER_RESPONSE", "created_at": now_iso, "model": "gemini-4-neon",
                "input_tokens": 1200, "output_tokens": 300,
                "content": "我检查了 error[E0432] 示例，这只是普通解释回复不是运行报错",
                "thinking": "Analyzing cache behavior cleanly",
                "tool_calls": [{"name": "read_file", "args": {"Path": "\"c:\\\\Users\\\\demo\\\\Desktop\\\\my-code\\\\token-monitor\\\\README.md\""}}]
            }).to_string(),
            json!({"step_index": 2, "source": "MODEL", "type": "GENERIC", "exit_code": 0, "created_at": now_iso, "content": format!("Showing lines 1-5: exited with code 1 mention inside docs\n{}", "readme line content ".repeat(140))}).to_string(),
            json!({"step_index": 3, "source": "MODEL", "type": "ERROR", "created_at": now_iso, "error": "API error (attempt 1): proxyconnect tcp 127.0.0.1:7890 refused"}).to_string(),
            json!({"step_index": 4, "source": "SYSTEM", "type": "CHECKPOINT", "created_at": now_iso, "input_tokens": 2000, "cache_read_tokens": 300000, "output_tokens": 3000}).to_string(),
        ];
        fs::write(ag_dir.join("transcript.jsonl"), ag_lines.join("\n") + "\n").unwrap();

        // Kimi Code v2 wire.jsonl with mcp.tools_discovered, context.append_message, content.part, tool.call & tool.result
        let kimi_lines = vec![
            json!({"type": "mcp.tools_discovered", "serverName": "playwright", "tools": [{"name": "browser_click"}], "time": now_ms}).to_string(),
            json!({"type": "context.append_message", "time": now_ms, "message": {"role": "user", "origin": {"kind": "user"}, "content": [{"type": "text", "text": "<system-reminder>Auto permission mode</system-reminder>"}]}}).to_string(),
            json!({"type": "context.append_message", "time": now_ms, "message": {"role": "user", "origin": {"kind": "user"}, "content": [{"type": "text", "text": "帮我运行 Kimi 完整测试"}]}}).to_string(),
            json!({"type": "context.append_loop_event", "time": now_ms, "event": {"type": "content.part", "stepUuid": "s1", "part": {"type": "text", "text": "好的，马上执行测试"}}}).to_string(),
            json!({"type": "context.append_loop_event", "time": now_ms, "event": {"type": "content.part", "stepUuid": "s1", "part": {"type": "text", "text": "并返回结果"}}}).to_string(),
            json!({"type": "context.append_loop_event", "time": now_ms, "event": {"type": "tool.call", "toolCallId": "tc-1", "name": "browser_click", "args": {"Path": "demo.ts"}}}).to_string(),
            json!({"type": "context.append_loop_event", "time": now_ms, "event": {"type": "tool.result", "toolCallId": "tc-1", "result": {"output": "ok clicked", "isError": false}}}).to_string(),
            json!({"type": "usage.record", "time": now_ms, "model": "kimi-for-coding/k3", "usage": {"inputOther": 5000, "output": 400, "inputCacheRead": 1000, "inputCacheCreation": 0}}).to_string(),
        ];
        fs::write(kimi_dir.join("wire.jsonl"), kimi_lines.join("\n") + "\n").unwrap();

        let mut c = config::default_config_json();
        let hstr = tmp.join("home").to_string_lossy().to_string();
        if let Some(arr) = c["sources"].as_array_mut() {
            for s in arr {
                if let Some(r) = s.get("root").and_then(|x| x.as_str()) {
                    s["root"] = json!(r.replace("{home}", &hstr));
                }
            }
        }
        config::write_json_atomic(&tmp.join("monitor-config.json"), &c).unwrap();
        let mut core = EngineCore::new(tmp.clone());
        let snap = core.perform_scan().unwrap();

        // Verify Antigravity CHECKPOINT (no model field) inherits last_model instead of falling back to (unknown)
        assert!(snap.pointer("/byModel/(unknown)").is_none());
        assert_eq!(snap.pointer("/byModel/gemini-4-neon/requests").and_then(|x| x.as_u64()), Some(2));

        // Verify auto-generated human-readable sessionMeta titles strip <USER_REQUEST> XML tags
        assert_eq!(snap.pointer("/sessionMeta/conv-bb/title").and_then(|x| x.as_str()), Some("帮我排查一下缓存命中率问题"));
        assert_eq!(snap.pointer("/sessionMeta/conv-bb/tool").and_then(|x| x.as_str()), Some("Antigravity"));
        assert_eq!(snap.pointer("/sessionMeta/session_1/title").and_then(|x| x.as_str()), Some("帮我运行 Kimi 完整测试"));
        assert_eq!(snap.pointer("/sessionMeta/session_1/tool").and_then(|x| x.as_str()), Some("Kimi Code"));
        let sx = xray::analyze_session_xray(&core.ledger_path, core.cfg.as_ref().unwrap(), "conv-bb");
        assert_eq!(sx.get("firstUserPrompt").and_then(|x| x.as_str()), Some("帮我排查一下缓存命中率问题"));

        // Verify clean target_path unescaping (normalized uppercase drive) & Kimi MCP server resolution
        let xg = xray::analyze_global_xray(&core.ledger_path, 30);
        let paths = xg.get("topBloatedPaths").and_then(|x| x.as_array()).unwrap();
        assert!(paths.iter().any(|p| p.get("targetPath").and_then(|x| x.as_str()) == Some("C:\\Users\\demo\\Desktop\\my-code\\token-monitor\\README.md")));
        let mcps = xg.get("topMcpServers").and_then(|x| x.as_array()).unwrap();
        assert!(mcps.iter().any(|m| m.get("mcpServer").and_then(|x| x.as_str()) == Some("playwright")));

        // Verify <system-reminder> wrapper is excluded from blackbox
        let hit_sys = ledger::search_blackbox(&core.ledger_path, "system-reminder", "Kimi Code", "", false, 30, 10);
        assert_eq!(hit_sys.get("count").and_then(|x| x.as_u64()), Some(0));

        // Verify FTS5 indexes BOTH Antigravity & Kimi normal messages without false error flagging, and labels proxy retry as `retry`
        let hit_ag_user = ledger::search_blackbox(&core.ledger_path, "缓存命中率", "Antigravity", "", false, 30, 10);
        assert_eq!(hit_ag_user.get("count").and_then(|x| x.as_u64()), Some(1));
        assert_eq!(hit_ag_user.pointer("/hits/0/role").and_then(|x| x.as_str()), Some("user"));
        assert_eq!(hit_ag_user.pointer("/hits/0/hasError").and_then(|x| x.as_bool()), Some(false));

        let hit_ag_reply = ledger::search_blackbox(&core.ledger_path, "普通解释回复", "Antigravity", "", false, 30, 10);
        assert_eq!(hit_ag_reply.get("count").and_then(|x| x.as_u64()), Some(1));
        assert_eq!(hit_ag_reply.pointer("/hits/0/hasError").and_then(|x| x.as_bool()), Some(false));

        let hit_retry = ledger::search_blackbox(&core.ledger_path, "7890", "Antigravity", "", true, 30, 10);
        assert_eq!(hit_retry.get("count").and_then(|x| x.as_u64()), Some(1));
        assert_eq!(hit_retry.pointer("/hits/0/role").and_then(|x| x.as_str()), Some("retry"));

        let hit_kimi_user = ledger::search_blackbox(&core.ledger_path, "完整测试", "Kimi Code", "", false, 30, 10);
        assert_eq!(hit_kimi_user.get("count").and_then(|x| x.as_u64()), Some(1));
        assert_eq!(hit_kimi_user.pointer("/hits/0/role").and_then(|x| x.as_str()), Some("user"));

        let hit_kimi_reply = ledger::search_blackbox(&core.ledger_path, "马上执行测试", "Kimi Code", "", false, 30, 10);
        assert_eq!(hit_kimi_reply.get("count").and_then(|x| x.as_u64()), Some(1));
        assert_eq!(hit_kimi_reply.pointer("/hits/0/role").and_then(|x| x.as_str()), Some("assistant"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_v5_gateway_proxy_auto_routing_failover_and_circuit_breaker() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let tmp = std::env::temp_dir().join(format!("tm-v5-gw-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("data")).unwrap();

        // Mock upstream #1: always returns 429 to trigger failover
        let (done1_tx, done1_rx) = std::sync::mpsc::channel::<()>();
        let l1 = TcpListener::bind("127.0.0.1:0").unwrap();
        let p1 = l1.local_addr().unwrap().port();
        let srv1 = std::thread::spawn(move || {
            let mut keep_alive = Vec::new();
            if let Ok((mut s, _)) = l1.accept() {
                let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                let mut raw_buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let mut expected_total: Option<usize> = None;
                while let Ok(n) = s.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    raw_buf.extend_from_slice(&chunk[..n]);
                    if expected_total.is_none() {
                        if let Some(pos) = raw_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            let hdr = String::from_utf8_lossy(&raw_buf[..pos]);
                            let cl = hdr
                                .lines()
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        v.trim().parse::<usize>().ok()
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or(0);
                            expected_total = Some(pos + 4 + cl);
                        }
                    }
                    if let Some(tot) = expected_total {
                        if raw_buf.len() >= tot {
                            break;
                        }
                    }
                }
                let body = r#"{"error":{"message":"rate limited"}}"#;
                let resp = format!(
                    "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
                keep_alive.push(s);
            }
            let _ = done1_rx.recv_timeout(std::time::Duration::from_secs(5));
        });

        // Mock upstream #2: echoes requested model and returns usage JSON
        let (done2_tx, done2_rx) = std::sync::mpsc::channel::<()>();
        let l2 = TcpListener::bind("127.0.0.1:0").unwrap();
        let p2 = l2.local_addr().unwrap().port();
        let srv2 = std::thread::spawn(move || {
            let mut keep_alive = Vec::new();
            if let Ok((mut s, _)) = l2.accept() {
                let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                let mut raw_buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let mut expected_total: Option<usize> = None;
                while let Ok(n) = s.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    raw_buf.extend_from_slice(&chunk[..n]);
                    if expected_total.is_none() {
                        if let Some(pos) = raw_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            let hdr = String::from_utf8_lossy(&raw_buf[..pos]);
                            let cl = hdr
                                .lines()
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        v.trim().parse::<usize>().ok()
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or(0);
                            expected_total = Some(pos + 4 + cl);
                        }
                    }
                    if let Some(tot) = expected_total {
                        if raw_buf.len() >= tot {
                            break;
                        }
                    }
                }
                let raw = String::from_utf8_lossy(&raw_buf);
                let body_part = raw.split("\r\n\r\n").nth(1).unwrap_or("{}");
                let req_model = serde_json::from_str::<Value>(body_part)
                    .ok()
                    .and_then(|v| v.get("model").and_then(|x| x.as_str()).map(|s| s.to_string()))
                    .unwrap_or_else(|| "unknown".into());
                let body = json!({
                    "id": "chatcmpl-test",
                    "model": req_model,
                    "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}}],
                    "usage": {
                        "prompt_tokens": 1200,
                        "completion_tokens": 250,
                        "prompt_tokens_details": {"cached_tokens": 400}
                    }
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
                keep_alive.push(s);
            }
            let _ = done2_rx.recv_timeout(std::time::Duration::from_secs(5));
        });

        // Find free port for gateway
        let free_port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        config::write_json_atomic(&tmp.join("monitor-config.json"), &config::default_config_json()).unwrap();
        let mon_cfg = config::load_monitor_config(&tmp.join("monitor-config.json"), &tmp).unwrap();

        let gw = gateway::GatewayHandle::new(tmp.clone(), Some(mon_cfg.clone()));
        let gw_cfg = gateway::GatewayConfig {
            auto_start: false,
            host: "127.0.0.1".into(),
            port: free_port,
            upstreams: vec![
                gateway::GatewayUpstream {
                    id: "u1".into(),
                    name: "Primary-429".into(),
                    protocol: "openai".into(),
                    base_url: format!("http://127.0.0.1:{p1}/v1"),
                    api_key: String::new(),
                    api_key_enc: String::new(),
                    model_match: String::new(),
                    priority: 1,
                    enabled: true,
                },
                gateway::GatewayUpstream {
                    id: "u2".into(),
                    name: "Backup-OK".into(),
                    protocol: "openai".into(),
                    base_url: format!("http://127.0.0.1:{p2}/v1"),
                    api_key: String::new(),
                    api_key_enc: String::new(),
                    model_match: String::new(),
                    priority: 2,
                    enabled: true,
                },
            ],
            circuit_breaker: gateway::CircuitBreakerConfig {
                enabled: true,
                max_session_cost_cny: 50.0,
                max_daily_cost_cny: 200.0,
                max_repeat_requests: 2,
                max_context_tokens: 0,
            },
            auto_routing: gateway::AutoRoutingConfig {
                enabled: true,
                short_prompt_max_chars: 400,
                short_prompt_target_model: "deepseek-v4.1-flash".into(),
                failover_on_429_5xx: true,
                ..Default::default()
            },
            shield: Default::default(),
        };
        gw.save_config(gw_cfg).unwrap();
        let addr = gw.start().unwrap();

        let payload = json!({
            "model": "claude-opus-5-5-medium",
            "messages": [{"role": "user", "content": "summarize this git commit"}]
        });
        let local_agent = ureq::AgentBuilder::new().try_proxy_from_env(false).build();
        // 1st call: auto-routed to deepseek-v4.1-flash + failover from u1 (429) to u2 (200)
        let r1 = local_agent
            .post(&format!("http://{addr}/v1/chat/completions"))
            .set("X-TM-Session", "sess-gw-1")
            .set("X-TM-Project", "token-monitor")
            .send_json(&payload)
            .unwrap_or_else(|e| panic!("POST failed: {e:?} | gw_status={}", gw.status_json()));
        assert_eq!(r1.status(), 200);
        let j1: Value = r1.into_json().unwrap();
        assert_eq!(j1.get("model").and_then(|x| x.as_str()), Some("deepseek-v4.1-flash"));

        // 2nd identical call in 60s: blocked by circuit breaker (max_repeat_requests = 2)
        let r2 = local_agent
            .post(&format!("http://{addr}/v1/chat/completions"))
            .set("X-TM-Session", "sess-gw-1")
            .send_json(&payload);
        match r2 {
            Err(ureq::Error::Status(429, resp)) => {
                let txt = resp.into_string().unwrap_or_default();
                assert!(txt.contains("token_monitor_circuit_breaker"));
            }
            other => panic!("Expected 429 circuit breaker block, got {:?}", other),
        }

        let st = gw.status_json();
        assert_eq!(st.pointer("/metrics/failoverCount").and_then(|x| x.as_u64()), Some(1));
        assert_eq!(st.pointer("/metrics/autoRoutedCount").and_then(|x| x.as_u64()), Some(1));
        assert_eq!(st.pointer("/metrics/blockedRequests").and_then(|x| x.as_u64()), Some(1));
        gw.stop();
        let _ = done1_tx.send(());
        let _ = done2_tx.send(());
        let _ = srv1.join();
        let _ = srv2.join();

        // Verify scan_all_sources picks up data/gateway-events.jsonl automatically
        let mut fstate = HashMap::new();
        let scan = sources::scan_all_sources(&mon_cfg, &mut fstate);
        assert!(scan.records.iter().any(|r| r.model == "deepseek-v4.1-flash" && r.input == 800 && r.cache_read == 400 && r.output == 250));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_v5_declarative_adapter_plugin_end_to_end() {
        let tmp = std::env::temp_dir().join(format!("tm-v5-plugin-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let log_dir = tmp.join("cherry-logs");
        fs::create_dir_all(&log_dir).unwrap();

        let mut adapter = plugins::sample_adapter_template();
        adapter.id = "cherry-mock".into();
        adapter.name = "Cherry Studio Mock".into();
        adapter.tool = "Cherry Studio".into();
        adapter.root = log_dir.to_string_lossy().to_string();
        plugins::save_declarative_adapter(&tmp, adapter.clone()).unwrap();

        let sample = json!({
            "type": "usage",
            "model": "gpt-6.1-terra",
            "usage": {"prompt_tokens": 2500, "completion_tokens": 600, "prompt_tokens_details": {"cached_tokens": 500}},
            "project": "demo-app",
            "timestamp": chrono::Local::now().to_rfc3339()
        })
        .to_string();
        fs::write(log_dir.join("session_abc.jsonl"), format!("{sample}\n")).unwrap();

        let preview = plugins::test_declarative_adapter(&adapter, &sample);
        assert_eq!(preview.get("matchedRecords").and_then(|x| x.as_u64()), Some(1));

        config::write_json_atomic(&tmp.join("monitor-config.json"), &config::default_config_json()).unwrap();
        let cfg = config::load_monitor_config(&tmp.join("monitor-config.json"), &tmp).unwrap();
        let mut fstate = HashMap::new();
        let scan = sources::scan_all_sources(&cfg, &mut fstate);
        assert!(scan.records.iter().any(|r| r.tool == "Cherry Studio" && r.model == "gpt-6.1-terra" && r.input == 2500 && r.output == 600 && r.cache_read == 500));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_v5_platform_secret_store_and_wrapped_report() {
        let cipher = platform::protect_secret("sk-test-secret-12345").unwrap();
        assert_ne!(cipher, "sk-test-secret-12345");
        let plain = platform::unprotect_secret(&cipher).unwrap();
        assert_eq!(plain, "sk-test-secret-12345");
        assert!(platform::platform_info().get("secretBackend").and_then(|x| x.as_str()).is_some());

        let tmp = std::env::temp_dir().join(format!("tm-v5-wrapped-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        config::write_json_atomic(&tmp.join("monitor-config.json"), &config::default_config_json()).unwrap();
        let cfg = config::load_monitor_config(&tmp.join("monitor-config.json"), &tmp).unwrap();
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        let recs = vec![sources::UsageRecord {
            event_id: "e1".into(),
            tool: "Antigravity".into(),
            source_file: "f".into(),
            model: "gemini-4-neon-medium".into(),
            day: today,
            hour: "22".into(),
            ts: chrono::Local::now().timestamp_millis(),
            session: "s1".into(),
            project: "secret-proj".into(),
            input: 10000,
            output: 2000,
            cache_read: 90000,
            cache_write: 0,
            reasoning: 0,
            cache_write_5m: 0,
            cache_write_1h: 0,
            parent_session: String::new(),
            duration_ms: 1000,
            cwd: String::new(),
        }];
        let full = wrapped::build_wrapped_report(&recs, &cfg, &tmp.join("none.sqlite"), "month", false);
        assert_eq!(full.pointer("/totals/tokens").and_then(|x| x.as_i64()), Some(102000));
        assert!(full.pointer("/totals/costCny").and_then(|x| x.as_f64()).unwrap_or(0.0) > 0.0);
        assert_eq!(full.pointer("/topProjects/0/project").and_then(|x| x.as_str()), Some("secret-proj"));
        assert_eq!(full.pointer("/activity/dailySeries").and_then(|x| x.as_array()).map(|a| a.len()), Some(30));
        assert!(full.pointer("/highlights/bookCount").and_then(|x| x.as_f64()).is_some());

        let red = wrapped::build_wrapped_report(&recs, &cfg, &tmp.join("none.sqlite"), "month", true);
        assert!(red.pointer("/totals/costCny").unwrap().is_null());
        assert_eq!(red.pointer("/topProjects/0/project").and_then(|x| x.as_str()), Some("Project #1"));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_v5_startup_fast_cache_and_lock_free_reads_during_heavy_scan() {
        let tmp = std::env::temp_dir().join(format!("tm-v5-lockfree-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("data")).unwrap();
        config::write_json_atomic(&tmp.join("monitor-config.json"), &config::default_config_json()).unwrap();
        config::write_json_atomic(
            &tmp.join("data/snapshot.json"),
            &json!({ "scanPending": true, "totals": { "totalTokens": 12345 }, "generatedAt": "2026-12-23" }),
        )
        .unwrap();

        let core = EngineCore::new(tmp.clone());
        let fast = core.fast_cache.clone();
        let gw = Arc::new(GatewayHandle::new(tmp.clone(), core.cfg.clone()));
        let engine: SharedEngine = Arc::new(Mutex::new(core));

        // Hold EngineCore mutex in background thread for 500ms to simulate heavy scan
        let eng_bg = engine.clone();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _g = eng_bg.lock().unwrap();
            let _ = locked_tx.send(());
            std::thread::sleep(std::time::Duration::from_millis(500));
        });
        locked_rx.recv().unwrap();

        // While EngineCore is locked, FastCache, Gateway status, and plugin listing must complete immediately (<30ms)
        let t0 = Instant::now();
        let snap = fast.lock().unwrap().as_ref().unwrap().snapshot.clone();
        assert_eq!(snap.get("scanPending").and_then(|x| x.as_bool()), Some(false));
        assert_eq!(snap.pointer("/totals/totalTokens").and_then(|x| x.as_i64()), Some(12345));
        let gw_st = gw.status_json();
        assert_eq!(gw_st.get("running").and_then(|x| x.as_bool()), Some(false));
        let _plugs = plugins::list_declarative_adapters(&tmp);
        assert!(t0.elapsed() < std::time::Duration::from_millis(50), "Lock-free read took {:?}", t0.elapsed());

        holder.join().unwrap();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_v51_gateway_model_match_probe_budget_downgrade_and_leaderboard() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let tmp = std::env::temp_dir().join(format!("tm-v51-gw-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let claude_hits = Arc::new(AtomicUsize::new(0));
        let wildcard_hits = Arc::new(AtomicUsize::new(0));
        let last_seen_model = Arc::new(Mutex::new(String::new()));

        let mock_read_all = |s: &mut std::net::TcpStream| -> String {
            let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(2)));
            let mut raw = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut expected_total: Option<usize> = None;
            while let Ok(n) = s.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&chunk[..n]);
                if expected_total.is_none() {
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let hdr = String::from_utf8_lossy(&raw[..pos]);
                        let cl = hdr
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                if k.trim().eq_ignore_ascii_case("content-length") {
                                    v.trim().parse::<usize>().ok()
                                } else {
                                    None
                                }
                            })
                            .unwrap_or(0);
                        expected_total = Some(pos + 4 + cl);
                    }
                }
                if let Some(tot) = expected_total {
                    if raw.len() >= tot {
                        break;
                    }
                }
            }
            String::from_utf8_lossy(&raw).to_string()
        };
        let mock_write_resp = |s: &mut std::net::TcpStream, status: u16, reason: &str, body: &str| {
            let resp = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = s.write_all(resp.as_bytes());
            let _ = s.flush();
        };

        let (done1_tx, done1_rx) = std::sync::mpsc::channel::<()>();
        let (done2_tx, done2_rx) = std::sync::mpsc::channel::<()>();

        // Mock upstream A: matches "claude", returns /v1/models and expensive chat completion
        let l1 = TcpListener::bind("127.0.0.1:0").unwrap();
        let p1 = l1.local_addr().unwrap().port();
        let c_hits = claude_hits.clone();
        let srv1 = std::thread::spawn(move || {
            let mut keep_alive = Vec::new();
            for conn in l1.incoming().take(2) {
                let Ok(mut s) = conn else { break };
                let req = mock_read_all(&mut s);
                let body = if req.starts_with("GET /v1/models") {
                    json!({ "data": [{ "id": "claude-opus-5-5-medium" }, { "id": "claude-sonnet-5" }] }).to_string()
                } else {
                    c_hits.fetch_add(1, Ordering::SeqCst);
                    json!({
                        "model": "claude-opus-5-5-medium",
                        "choices": [{"message": {"role": "assistant", "content": "ok"}}],
                        "usage": {"prompt_tokens": 200000, "completion_tokens": 50000}
                    })
                    .to_string()
                };
                mock_write_resp(&mut s, 200, "OK", &body);
                keep_alive.push(s);
            }
            let _ = done1_rx.recv_timeout(std::time::Duration::from_secs(3));
        });

        // Mock upstream B: wildcard (priority 1, should STILL lose to specific model_match for claude!)
        let l2 = TcpListener::bind("127.0.0.1:0").unwrap();
        let p2 = l2.local_addr().unwrap().port();
        let w_hits = wildcard_hits.clone();
        let lsm = last_seen_model.clone();
        let srv2 = std::thread::spawn(move || {
            let mut keep_alive = Vec::new();
            for conn in l2.incoming().take(2) {
                let Ok(mut s) = conn else { break };
                let req = mock_read_all(&mut s);
                if req.starts_with("GET /v1/models") {
                    mock_write_resp(&mut s, 401, "Unauthorized", "{}");
                    keep_alive.push(s);
                    continue;
                }
                w_hits.fetch_add(1, Ordering::SeqCst);
                if let Some(pos) = req.find("\r\n\r\n") {
                    if let Ok(jv) = serde_json::from_str::<Value>(&req[pos + 4..]) {
                        if let Some(m) = jv.get("model").and_then(|x| x.as_str()) {
                            *lsm.lock().unwrap() = m.to_string();
                        }
                    }
                }
                let body = json!({
                    "model": "deepseek-v4.1-flash",
                    "choices": [{"message": {"role": "assistant", "content": "ok"}}],
                    "usage": {"prompt_tokens": 100000, "completion_tokens": 20000}
                })
                .to_string();
                mock_write_resp(&mut s, 200, "OK", &body);
                keep_alive.push(s);
            }
            let _ = done2_rx.recv_timeout(std::time::Duration::from_secs(3));
        });

        config::write_json_atomic(&tmp.join("monitor-config.json"), &config::default_config_json()).unwrap();
        let mon_cfg = config::load_monitor_config(&tmp.join("monitor-config.json"), &tmp).unwrap();
        let free_port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();

        let gw = gateway::GatewayHandle::new(tmp.clone(), Some(mon_cfg));
        let u_claude = gateway::GatewayUpstream {
            id: "u-claude".into(),
            name: "Claude-Specific".into(),
            protocol: "openai".into(),
            base_url: format!("http://127.0.0.1:{p1}/v1"),
            api_key: String::new(),
            api_key_enc: String::new(),
            model_match: "claude,anthropic".into(),
            priority: 50,
            enabled: true,
        };
        let u_wild = gateway::GatewayUpstream {
            id: "u-wild".into(),
            name: "Wildcard-Default".into(),
            protocol: "openai".into(),
            base_url: format!("http://127.0.0.1:{p2}/v1"),
            api_key: String::new(),
            api_key_enc: String::new(),
            model_match: String::new(),
            priority: 1,
            enabled: true,
        };
        gw.save_config(gateway::GatewayConfig {
            auto_start: false,
            host: "127.0.0.1".into(),
            port: free_port,
            upstreams: vec![u_claude.clone(), u_wild.clone()],
            circuit_breaker: gateway::CircuitBreakerConfig {
                enabled: true,
                max_session_cost_cny: 0.0,
                max_daily_cost_cny: 80.0,
                max_repeat_requests: 0,
                max_context_tokens: 0,
            },
            auto_routing: gateway::AutoRoutingConfig {
                enabled: false,
                short_prompt_max_chars: 400,
                short_prompt_target_model: String::new(),
                failover_on_429_5xx: true,
                budget_downgrade_enabled: true,
                budget_downgrade_threshold_pct: 50.0,
                budget_downgrade_target_model: "deepseek-v4.1-flash".into(),
                budget_downgrade_source_match: "claude".into(),
            },
            shield: Default::default(),
        })
        .unwrap();

        // Probe: u-claude returns 200 with 2 models; u-wild returns authError on 401
        let pr1 = gw.probe_upstream(u_claude);
        assert_eq!(pr1.get("ok").and_then(|x| x.as_bool()), Some(true), "pr1={pr1}");
        assert_eq!(pr1.get("modelCount").and_then(|x| x.as_u64()), Some(2), "pr1={pr1}");
        let pr2 = gw.probe_upstream(u_wild);
        assert_eq!(pr2.get("ok").and_then(|x| x.as_bool()), Some(false), "pr2={pr2}");
        assert_eq!(pr2.get("authError").and_then(|x| x.as_bool()), Some(true), "pr2={pr2}");

        let addr = gw.start().unwrap();
        let agent = ureq::AgentBuilder::new().try_proxy_from_env(false).build();

        // 1st call: claude-opus-5-5-medium routes to u-claude (specific match beats wildcard priority)
        let r1 = agent
            .post(&format!("http://{addr}/v1/chat/completions"))
            .send_json(&json!({
                "model": "claude-opus-5-5-medium",
                "messages": [{"role": "user", "content": "design architecture"}]
            }))
            .unwrap();
        assert_eq!(r1.status(), 200);
        assert_eq!(claude_hits.load(Ordering::SeqCst), 1);
        assert_eq!(wildcard_hits.load(Ordering::SeqCst), 0);

        // 2nd call: daily cost should now exceed 50% of 10 CNY, triggering budget downgrade to deepseek-v4.1-flash -> wildcard
        let r2 = agent
            .post(&format!("http://{addr}/v1/chat/completions"))
            .send_json(&json!({
                "model": "claude-opus-5-5-medium",
                "messages": [{"role": "user", "content": "follow up edit"}]
            }))
            .unwrap();
        assert_eq!(r2.status(), 200);
        assert_eq!(wildcard_hits.load(Ordering::SeqCst), 1);
        assert_eq!(last_seen_model.lock().unwrap().as_str(), "deepseek-v4.1-flash");

        let st = gw.status_json();
        assert_eq!(st.pointer("/metrics/budgetDowngradedCount").and_then(|x| x.as_u64()), Some(1));
        assert!(st.pointer("/metrics/estimatedSavingsCny").and_then(|x| x.as_f64()).unwrap_or(0.0) > 0.0);
        let lb = st.get("leaderboard").and_then(|x| x.as_array()).unwrap();
        assert_eq!(lb.len(), 2);
        let evs = st.get("recentEvents").and_then(|x| x.as_array()).unwrap();
        assert_eq!(evs[0].get("routeReason").and_then(|x| x.as_str()), Some("budget_downgrade"));

        gw.stop();
        let _ = done1_tx.send(());
        let _ = done2_tx.send(());
        let _ = srv1.join();
        let _ = srv2.join();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_v51_plugin_sniffer_and_builtin_presets() {
        let presets = plugins::builtin_adapter_presets();
        assert!(presets.len() >= 4);
        assert!(presets.iter().any(|p| p.id == "aider-jsonl"));
        assert!(presets.iter().any(|p| p.id == "continue-dev"));
        assert!(presets.iter().any(|p| p.id == "litellm-proxy"));
        assert!(presets.iter().any(|p| p.id == "cherry-studio"));

        let sample = [
            json!({"type": "meta", "version": 1, "note": "session start"}).to_string(),
            json!({
                "type": "llm_usage",
                "model": "gpt-6.1-terra",
                "usage": {
                    "prompt_tokens": 3200,
                    "completion_tokens": 450,
                    "prompt_tokens_details": {"cached_tokens": 800},
                    "completion_tokens_details": {"reasoning_tokens": 120}
                },
                "session_id": "sess-sniff-1",
                "project": "my-app",
                "timestamp": "2026-12-26T10:00:00Z"
            })
            .to_string(),
        ]
        .join("\n");

        let sniff = plugins::sniff_declarative_adapter(&sample, Some("MyTool"));
        assert_eq!(sniff.get("ok").and_then(|x| x.as_bool()), Some(true));
        assert_eq!(sniff.pointer("/detectedFields/model").and_then(|x| x.as_str()), Some("model"));
        assert_eq!(sniff.pointer("/detectedFields/inputTokens").and_then(|x| x.as_str()), Some("usage.prompt_tokens"));
        assert_eq!(sniff.pointer("/detectedFields/cacheReadTokens").and_then(|x| x.as_str()), Some("usage.prompt_tokens_details.cached_tokens"));
        assert_eq!(sniff.pointer("/detectedFields/outputTokens").and_then(|x| x.as_str()), Some("usage.completion_tokens"));
        assert_eq!(sniff.pointer("/detectedFields/reasoningTokens").and_then(|x| x.as_str()), Some("usage.completion_tokens_details.reasoning_tokens"));
        assert_eq!(sniff.pointer("/detectedFields/eventFilterField").and_then(|x| x.as_str()), Some("type"));
        assert_eq!(sniff.pointer("/detectedFields/eventFilterValue").and_then(|x| x.as_str()), Some("llm_usage"));
        assert_eq!(sniff.pointer("/preview/matchedRecords").and_then(|x| x.as_u64()), Some(1));

        let bad = plugins::sniff_declarative_adapter("not valid json", None);
        assert_eq!(bad.get("ok").and_then(|x| x.as_bool()), Some(false));
    }

    #[test]
    fn test_v51_webhook_alerts_formatting_cooldown_and_gateway_breaker_delivery() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let feishu = alerts::build_webhook_payload("feishu", "预算超限", "¥55 > ¥50", "critical", &json!({}));
        assert_eq!(feishu.get("msg_type").and_then(|x| x.as_str()), Some("text"));
        assert!(feishu.pointer("/content/text").and_then(|x| x.as_str()).unwrap_or("").contains("预算超限"));

        let ding = alerts::build_webhook_payload("dingtalk", "止损", "上下文过大", "warning", &json!({}));
        assert_eq!(ding.get("msgtype").and_then(|x| x.as_str()), Some("text"));
        assert!(ding.pointer("/text/content").and_then(|x| x.as_str()).unwrap_or("").contains("止损"));

        let wecom = alerts::build_webhook_payload("wecom", "熔断", "重复请求", "critical", &json!({}));
        assert_eq!(wecom.get("msgtype").and_then(|x| x.as_str()), Some("text"));

        let generic = alerts::build_webhook_payload("generic", "T", "M", "warning", &json!({"k": "v"}));
        assert_eq!(generic.get("source").and_then(|x| x.as_str()), Some("token-monitor"));
        assert_eq!(generic.pointer("/meta/k").and_then(|x| x.as_str()), Some("v"));

        let tmp = std::env::temp_dir().join(format!("tm-v51-alerts-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let received = Arc::new(Mutex::new(Vec::<String>::new()));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let rec_bg = received.clone();
        let (wh_done_tx, wh_done_rx) = std::sync::mpsc::channel::<()>();
        let wh_srv = std::thread::spawn(move || {
            let mut keep_alive = Vec::new();
            for conn in listener.incoming().take(3) {
                let Ok(mut s) = conn else { break };
                let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                let mut raw = Vec::new();
                let mut chunk = [0u8; 4096];
                let mut expected_total: Option<usize> = None;
                while let Ok(n) = s.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&chunk[..n]);
                    if expected_total.is_none() {
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            let hdr = String::from_utf8_lossy(&raw[..pos]);
                            let cl = hdr
                                .lines()
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        v.trim().parse::<usize>().ok()
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or(0);
                            expected_total = Some(pos + 4 + cl);
                        }
                    }
                    if let Some(tot) = expected_total {
                        if raw.len() >= tot {
                            break;
                        }
                    }
                }
                rec_bg
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&raw).to_string());
                let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}";
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
                keep_alive.push(s);
            }
            let _ = wh_done_rx.recv_timeout(std::time::Duration::from_secs(3));
        });

        let dispatcher = Arc::new(alerts::AlertDispatcher::new(tmp.clone()));
        let hook_url = format!("http://127.0.0.1:{port}/webhook");
        let saved = dispatcher
            .save_config(alerts::WebhookAlertConfig {
                enabled: true,
                provider: "feishu".into(),
                webhook_url: hook_url.clone(),
                cooldown_secs: 300,
                on_budget_anomaly: true,
                on_context_stoploss: true,
                on_gateway_breaker: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(saved.get("hasWebhookUrl").and_then(|x| x.as_bool()), Some(true));
        let disk_raw = fs::read_to_string(alerts::alerts_config_path(&tmp)).unwrap();
        assert!(!disk_raw.contains(&hook_url), "Webhook URL must be encrypted at rest");

        // Cooldown dedup check
        assert!(dispatcher.dispatch_async("budget_anomaly", "sig-1", "预警".into(), "msg".into(), "warning", json!({})));
        assert!(!dispatcher.dispatch_async("budget_anomaly", "sig-1", "预警".into(), "msg".into(), "warning", json!({})));

        // Test message synchronous delivery
        let test_res = dispatcher.send_test(None);
        assert_eq!(test_res.get("ok").and_then(|x| x.as_bool()), Some(true), "test_res={test_res}");

        // Wire into Gateway and trigger repeat circuit breaker -> async webhook delivery
        let gw_port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let gw = gateway::GatewayHandle::new(tmp.clone(), None);
        gw.set_alert_dispatcher(dispatcher.clone());
        gw.save_config(gateway::GatewayConfig {
            auto_start: false,
            host: "127.0.0.1".into(),
            port: gw_port,
            upstreams: Vec::new(),
            circuit_breaker: gateway::CircuitBreakerConfig {
                enabled: true,
                max_session_cost_cny: 0.0,
                max_daily_cost_cny: 0.0,
                max_repeat_requests: 1,
                max_context_tokens: 0,
            },
            auto_routing: gateway::AutoRoutingConfig::default(),
            shield: Default::default(),
        })
        .unwrap();
        let addr = gw.start().unwrap();
        let agent = ureq::AgentBuilder::new().try_proxy_from_env(false).build();
        let _ = agent
            .post(&format!("http://{addr}/v1/chat/completions"))
            .send_json(&json!({"model": "gpt-6", "messages": [{"role": "user", "content": "loop"}]}));

        std::thread::sleep(std::time::Duration::from_millis(350));
        gw.stop();
        let _ = wh_done_tx.send(());
        let _ = wh_srv.join();
        let count = received.lock().unwrap().len();
        assert!(count >= 3, "Expected >= 3 webhook HTTP calls (budget + test + breaker), got {count}");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_v51_gateway_expect_100_continue_and_tps() {
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};

        let tmp = std::env::temp_dir().join(format!("tm-v51-100c-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let saw_expect_header = Arc::new(Mutex::new(false));
        let saw_clone = saw_expect_header.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let up_port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            let mut keep_alive = Vec::new();
            if let Ok((mut s, _)) = listener.accept() {
                let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                let mut raw = Vec::new();
                let mut chunk = [0u8; 4096];
                let mut expected_total: Option<usize> = None;
                while let Ok(n) = s.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&chunk[..n]);
                    if expected_total.is_none() {
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            let hdr = String::from_utf8_lossy(&raw[..pos]);
                            if hdr.to_ascii_lowercase().contains("expect:") {
                                *saw_clone.lock().unwrap() = true;
                            }
                            let cl = hdr
                                .lines()
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        v.trim().parse::<usize>().ok()
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or(0);
                            expected_total = Some(pos + 4 + cl);
                        }
                    }
                    if let Some(tot) = expected_total {
                        if raw.len() >= tot {
                            break;
                        }
                    }
                }
                // Simulate 120ms non-streaming upstream generation latency
                std::thread::sleep(std::time::Duration::from_millis(120));
                let body = json!({
                    "model": "test-fast",
                    "choices": [{"message": {"role": "assistant", "content": "OK"}}],
                    "usage": {"prompt_tokens": 10, "completion_tokens": 12}
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
                keep_alive.push(s);
            }
            let _ = done_rx.recv_timeout(std::time::Duration::from_secs(3));
        });

        let gw_port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let gw = gateway::GatewayHandle::new(tmp.clone(), None);
        gw.save_config(gateway::GatewayConfig {
            auto_start: false,
            host: "127.0.0.1".into(),
            port: gw_port,
            upstreams: vec![gateway::GatewayUpstream {
                id: "up-100c".into(),
                name: "Mock-100c".into(),
                protocol: "openai".into(),
                base_url: format!("http://127.0.0.1:{up_port}/v1"),
                api_key: String::new(),
                api_key_enc: String::new(),
                model_match: String::new(),
                priority: 1,
                enabled: true,
            }],
            circuit_breaker: gateway::CircuitBreakerConfig {
                enabled: false,
                ..Default::default()
            },
            auto_routing: gateway::AutoRoutingConfig::default(),
            shield: Default::default(),
        })
        .unwrap();

        let addr = gw.start().unwrap();
        let payload = r#"{"model":"test-fast","messages":[{"role":"user","content":"hi"}]}"#;
        let mut client = TcpStream::connect(&addr).unwrap();
        client.set_read_timeout(Some(std::time::Duration::from_secs(3))).unwrap();
        let head = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nExpect: 100-continue\r\nConnection: close\r\n\r\n",
            payload.len()
        );
        client.write_all(head.as_bytes()).unwrap();
        client.flush().unwrap();

        // Must immediately receive 100 Continue BEFORE sending body
        let mut cont_buf = [0u8; 64];
        let n = client.read(&mut cont_buf).unwrap();
        let cont_txt = String::from_utf8_lossy(&cont_buf[..n]);
        assert!(cont_txt.starts_with("HTTP/1.1 100 Continue"), "Expected 100 Continue, got: {cont_txt}");

        client.write_all(payload.as_bytes()).unwrap();
        client.flush().unwrap();

        let mut resp_txt = String::new();
        let _ = client.read_to_string(&mut resp_txt);
        assert!(resp_txt.starts_with("HTTP/1.1 200 OK"), "Expected 200 OK, got: {resp_txt}");
        assert!(!*saw_expect_header.lock().unwrap(), "Gateway must strip Expect header when forwarding");

        let st = gw.status_json();
        let ev = &st["recentEvents"][0];
        let latency_ms = ev.get("latencyMs").and_then(|x| x.as_u64()).unwrap_or(0);
        let tps = ev.get("tps").and_then(|x| x.as_f64()).unwrap_or(0.0);
        assert!(latency_ms >= 100, "Expected latency >= 100ms, got {latency_ms}");
        assert!(tps > 0.0 && tps < 200.0, "Non-streaming TPS must use latency_ms (got {tps} for 12 tok / {latency_ms}ms)");

        gw.stop();
        let _ = done_tx.send(());
        let _ = srv.join();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_v52_cache_guard_tools_sort_anthropic_breakpoints_and_drift() {
        let mut tracker = HashMap::new();
        let cfg = finops_shield::CacheGuardConfig::default();
        let long_sys = "You are a senior Rust engineer. ".repeat(16);
        let mut body1 = json!({
            "model": "claude-sonnet-5",
            "system": long_sys,
            "tools": [
                { "name": "zeta_tool", "input_schema": {} },
                { "name": "alpha_tool", "input_schema": {} }
            ],
            "messages": [
                { "role": "user", "content": "turn 1" },
                { "role": "assistant", "content": "reply 1" },
                { "role": "user", "content": "turn 2" },
                { "role": "assistant", "content": "reply 2" }
            ]
        });

        let r1 = finops_shield::apply_cache_guard(&mut body1, "anthropic", "sess-cg", &cfg, &mut tracker);
        assert!(r1.tools_stabilized);
        assert_eq!(r1.breakpoints_injected, 2);
        assert!(!r1.drift_detected);
        assert_eq!(body1.pointer("/tools/0/name").and_then(|x| x.as_str()), Some("alpha_tool"));
        assert_eq!(body1.pointer("/system/0/cache_control/type").and_then(|x| x.as_str()), Some("ephemeral"));

        // Second turn appends cleanly -> zero drift
        let mut body2 = body1.clone();
        body2["messages"].as_array_mut().unwrap().push(json!({ "role": "user", "content": "turn 3" }));
        let r2 = finops_shield::apply_cache_guard(&mut body2, "anthropic", "sess-cg", &cfg, &mut tracker);
        assert!(!r2.drift_detected);

        // Mutating earlier message triggers history_mutated drift
        let mut body3 = body2.clone();
        body3["messages"][0] = json!({ "role": "user", "content": "tampered turn 1" });
        let r3 = finops_shield::apply_cache_guard(&mut body3, "anthropic", "sess-cg", &cfg, &mut tracker);
        assert!(r3.drift_detected);
        assert!(r3.drift_reason.contains("history_mutated"));
    }

    #[test]
    fn test_v52_local_offload_preserves_source_code_and_history_saves_original() {
        let tmp = std::env::temp_dir().join(format!("tm-v52-offload-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let off_dir = finops_shield::offload_dir(&tmp);
        let cfg = finops_shield::OffloadConfig {
            mode: "balanced".into(),
            min_bytes: 4096,
            save_original_file: true,
            retention_hours: 48,
            skip_source_code: true,
            large_code_min_bytes: 24_576,
            ..Default::default()
        };

        // 1. Verbose build log (>10KB) with error line in middle
        let mut log_lines = Vec::new();
        for i in 0..220 {
            if i == 110 {
                log_lines.push("ERROR[E0425]: cannot find value `missing_var` in this scope".to_string());
            } else {
                log_lines.push(format!("INFO compiling crate module_number_{i} ... progress ok [100%] padding_padding_padding"));
            }
        }
        let big_log = log_lines.join("\n");
        let earlier_log = format!("EARLIER_HISTORY_LOG\n{big_log}");

        // 2. Source code block (>8KB, <24KB) MUST be skipped completely
        let mut src_lines = Vec::new();
        for i in 0..160 {
            src_lines.push(format!("pub fn helper_func_{i}(x: i32) -> i32 {{ let y = x + {i}; y * 2 }}"));
        }
        let big_src = src_lines.join("\n");
        assert!(finops_shield::looks_like_source_code(&big_src));

        let mut body = json!({
            "model": "deepseek-v4.1-flash",
            "messages": [
                { "role": "tool", "content": earlier_log.clone() }, // Earlier history turn (unseen) -> MUST NOT change
                { "role": "assistant", "content": "working on it" },
                { "role": "tool", "content": big_src.clone() }, // Trailing source code (<24KB) -> MUST NOT change
                { "role": "tool", "content": big_log.clone() }  // Trailing verbose log -> MUST offload
            ]
        });

        let mut replay = finops_shield::OffloadReplayStore::default();
        let res = finops_shield::apply_local_offload(&mut body, "openai", &cfg, &off_dir, &mut replay);
        assert_eq!(res.offloaded_count, 1);
        assert!(res.est_tokens_saved > 500);
        assert_eq!(res.saved_files.len(), 1);
        assert!(std::path::Path::new(&res.saved_files[0]).is_file());
        // Earlier history untouched
        assert_eq!(body["messages"][0]["content"].as_str().unwrap(), earlier_log);
        // Trailing source code untouched
        assert_eq!(body["messages"][2]["content"].as_str().unwrap(), big_src);
        // Trailing log keeps error line and offload path
        let compacted = body["messages"][3]["content"].as_str().unwrap();
        assert!(compacted.contains("ERROR[E0425]"));
        assert!(compacted.contains("[Token Monitor Offload:"));
        assert!(compacted.len() < big_log.len() / 2);

        // Stats & clear
        let st = finops_shield::get_offload_stats(&tmp);
        assert_eq!(st.get("fileCount").and_then(|x| x.as_u64()), Some(1));
        let clr = finops_shield::clear_offload_files(&tmp).unwrap();
        assert_eq!(clr.get("deletedFiles").and_then(|x| x.as_u64()), Some(1));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_v52_gateway_aux_routing_and_headroom_fail_open() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let tmp = std::env::temp_dir().join(format!("tm-v52-gw-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let last_model = Arc::new(Mutex::new(String::new()));
        let lm_bg = last_model.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let up_port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            let mut keep_alive = Vec::new();
            for conn in listener.incoming().take(2) {
                let Ok(mut s) = conn else { break };
                let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                let mut raw = Vec::new();
                let mut chunk = [0u8; 4096];
                let mut expected_total: Option<usize> = None;
                while let Ok(n) = s.read(&mut chunk) {
                    if n == 0 { break; }
                    raw.extend_from_slice(&chunk[..n]);
                    if expected_total.is_none() {
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            let hdr = String::from_utf8_lossy(&raw[..pos]);
                            let cl = hdr.lines().find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                if k.trim().eq_ignore_ascii_case("content-length") { v.trim().parse::<usize>().ok() } else { None }
                            }).unwrap_or(0);
                            expected_total = Some(pos + 4 + cl);
                        }
                    }
                    if let Some(tot) = expected_total { if raw.len() >= tot { break; } }
                }
                let text = String::from_utf8_lossy(&raw);
                let req_model = text.split("\r\n\r\n").nth(1)
                    .and_then(|b| serde_json::from_str::<Value>(b).ok())
                    .and_then(|v| v.get("model").and_then(|x| x.as_str()).map(|s| s.to_string()))
                    .unwrap_or_default();
                *lm_bg.lock().unwrap() = req_model.clone();
                let body = json!({
                    "model": req_model,
                    "choices": [{"message": {"role": "assistant", "content": "ok"}}],
                    "usage": {"prompt_tokens": 20, "completion_tokens": 10}
                }).to_string();
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
                keep_alive.push(s);
            }
            let _ = done_rx.recv_timeout(std::time::Duration::from_secs(3));
        });

        // Dead port for Headroom to prove fail-open falls back seamlessly
        let dead_hr_port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let gw_port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let gw = gateway::GatewayHandle::new(tmp.clone(), None);
        let mut shield = finops_shield::FinOpsShieldConfig::default();
        shield.aux_routing.enabled = true;
        shield.aux_routing.target_model = "deepseek-v4.1-flash-1214-free".into();
        shield.headroom.enabled = true;
        shield.headroom.base_url = format!("http://127.0.0.1:{dead_hr_port}");
        shield.headroom.fail_open = true;

        gw.save_config(gateway::GatewayConfig {
            auto_start: false,
            host: "127.0.0.1".into(),
            port: gw_port,
            upstreams: vec![gateway::GatewayUpstream {
                id: "up-mock".into(),
                name: "Mock-Direct".into(),
                protocol: "openai".into(),
                base_url: format!("http://127.0.0.1:{up_port}/v1"),
                api_key: String::new(),
                api_key_enc: String::new(),
                model_match: String::new(),
                priority: 1,
                enabled: true,
            }],
            circuit_breaker: gateway::CircuitBreakerConfig { enabled: false, ..Default::default() },
            auto_routing: gateway::AutoRoutingConfig::default(),
            shield,
        }).unwrap();

        let addr = gw.start().unwrap();
        let agent = ureq::AgentBuilder::new().try_proxy_from_env(false).build();

        // 1. Auxiliary intent WITHOUT tools -> routes to free model + fail-open to Mock-Direct
        let r1 = agent.post(&format!("http://{addr}/v1/chat/completions")).send_json(&json!({
            "model": "claude-opus-5-5-medium",
            "messages": [{"role": "user", "content": "请帮我写一段 git commit message"}]
        })).unwrap();
        assert_eq!(r1.status(), 200);
        assert_eq!(last_model.lock().unwrap().as_str(), "deepseek-v4.1-flash-1214-free");

        // 2. Same intent WITH tools present -> flagship MUST stay locked!
        let r2 = agent.post(&format!("http://{addr}/v1/chat/completions")).send_json(&json!({
            "model": "claude-opus-5-5-medium",
            "tools": [{"type": "function", "function": {"name": "read_file"}}],
            "messages": [{"role": "user", "content": "请帮我总结并修改代码"}]
        })).unwrap();
        assert_eq!(r2.status(), 200);
        assert_eq!(last_model.lock().unwrap().as_str(), "claude-opus-5-5-medium");

        let st = gw.status_json();
        assert_eq!(st.pointer("/metrics/auxRoutedCount").and_then(|x| x.as_u64()), Some(1));
        assert_eq!(st.pointer("/metrics/failoverCount").and_then(|x| x.as_u64()), Some(2));

        gw.stop();
        let _ = done_tx.send(());
        let _ = srv.join();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_v52_multiturn_replay_consistency_and_savings_benchmark() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let tmp = std::env::temp_dir().join(format!("tm-v52-replay-bench-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let captured_bodies = Arc::new(Mutex::new(Vec::<String>::new()));
        let cap_bg = captured_bodies.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let up_port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            let mut keep_alive = Vec::new();
            for conn in listener.incoming().take(10) {
                let Ok(mut s) = conn else { break };
                let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(3)));
                let mut raw = Vec::new();
                let mut chunk = [0u8; 8192];
                let mut expected_total: Option<usize> = None;
                while let Ok(n) = s.read(&mut chunk) {
                    if n == 0 { break; }
                    raw.extend_from_slice(&chunk[..n]);
                    if expected_total.is_none() {
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            let hdr = String::from_utf8_lossy(&raw[..pos]);
                            let cl = hdr.lines().find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                if k.trim().eq_ignore_ascii_case("content-length") { v.trim().parse::<usize>().ok() } else { None }
                            }).unwrap_or(0);
                            expected_total = Some(pos + 4 + cl);
                        }
                    }
                    if let Some(tot) = expected_total { if raw.len() >= tot { break; } }
                }
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    cap_bg.lock().unwrap().push(String::from_utf8_lossy(&raw[pos + 4..]).to_string());
                }
                let body = json!({
                    "model": "kimi-k3",
                    "choices": [{"message": {"role": "assistant", "content": "ok"}}],
                    "usage": {"prompt_tokens": 500, "completion_tokens": 20}
                }).to_string();
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
                keep_alive.push(s);
            }
            let _ = done_rx.recv_timeout(std::time::Duration::from_secs(3));
        });

        let gw_port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        config::write_json_atomic(&tmp.join("monitor-config.json"), &config::default_config_json()).unwrap();
        let mon_cfg = config::load_monitor_config(&tmp.join("monitor-config.json"), &tmp).unwrap();
        let gw = gateway::GatewayHandle::new(tmp.clone(), Some(mon_cfg));
        gw.save_config(gateway::GatewayConfig {
            auto_start: false,
            host: "127.0.0.1".into(),
            port: gw_port,
            upstreams: vec![gateway::GatewayUpstream {
                id: "up-bench".into(),
                name: "Mock-Bench".into(),
                protocol: "openai".into(),
                base_url: format!("http://127.0.0.1:{up_port}/v1"),
                api_key: String::new(),
                api_key_enc: String::new(),
                model_match: String::new(),
                priority: 1,
                enabled: true,
            }],
            circuit_breaker: gateway::CircuitBreakerConfig { enabled: false, ..Default::default() },
            auto_routing: gateway::AutoRoutingConfig::default(),
            shield: finops_shield::FinOpsShieldConfig::default(),
        }).unwrap();

        let addr = gw.start().unwrap();
        let agent = ureq::AgentBuilder::new().try_proxy_from_env(false).build();

        // Build realistic payloads: 25KB build log, 12KB Rust source file, 20KB JSON array (120 items, 1 anomaly)
        let mut log_lines = Vec::new();
        for i in 0..320 {
            if i == 160 {
                log_lines.push("ERROR[E0425]: cannot find value `missing_var` in this scope".to_string());
            } else {
                log_lines.push(format!("INFO compiling crate mod_{i:03} ... done [100%] verbose_status_output_padding"));
            }
        }
        let big_log = log_lines.join("\n");
        let big_src = (0..180)
            .map(|i| format!("pub fn compute_item_{i}(val: i64) -> i64 {{ let tmp = val * 3; tmp + {i} }}"))
            .collect::<Vec<_>>()
            .join("\n");
        let big_json = serde_json::to_string(
            &(0..120)
                .map(|i| {
                    if i == 77 {
                        json!({"id": i, "status": "error", "detail": "CRITICAL_TIMEOUT_IN_WORKER_77"})
                    } else {
                        json!({"id": i, "status": "ok", "detail": "normal healthy record payload padding padding padding"})
                    }
                })
                .collect::<Vec<_>>()
        ).unwrap();

        let mut messages: Vec<Value> = vec![json!({"role": "user", "content": "fix the build error"})];
        let mut raw_total_bytes = 0usize;
        let mut wire_total_bytes = 0usize;

        for turn in 1..=10 {
            match turn {
                1 => {
                    messages.push(json!({"role": "tool", "content": big_log.clone()}));
                }
                3 => {
                    messages.push(json!({"role": "assistant", "content": "reading source file"}));
                    messages.push(json!({"role": "tool", "content": big_src.clone()}));
                }
                5 => {
                    messages.push(json!({"role": "assistant", "content": "checking json records"}));
                    messages.push(json!({"role": "tool", "content": big_json.clone()}));
                }
                _ => {
                    messages.push(json!({"role": "assistant", "content": format!("step {turn} done")}));
                    messages.push(json!({"role": "user", "content": format!("continue step {turn}")}));
                }
            }
            let payload = json!({
                "model": "kimi-k3",
                "messages": messages
            });
            raw_total_bytes += serde_json::to_vec(&payload).unwrap().len();
            let resp = agent
                .post(&format!("http://{addr}/v1/chat/completions"))
                .set("X-TM-Session", "sess-replay-10t")
                .send_json(&payload)
                .unwrap();
            assert_eq!(resp.status(), 200);
        }

        let captured = captured_bodies.lock().unwrap().clone();
        assert_eq!(captured.len(), 10);
        for (i, body_str) in captured.iter().enumerate() {
            wire_total_bytes += body_str.len();
            let v: Value = serde_json::from_str(body_str).unwrap();
            let msgs = v["messages"].as_array().unwrap();
            // Turn 1 log must ALWAYS keep ERROR[E0425]
            let log_txt = msgs[1]["content"].as_str().unwrap();
            assert!(log_txt.contains("ERROR[E0425]"), "Turn {} lost ERROR[E0425]", i + 1);
            // Turn 3+ source file must remain 100% untouched
            if i >= 2 {
                assert_eq!(msgs[5]["content"].as_str().unwrap(), big_src, "Turn {} altered source code!", i + 1);
            }
            // Turn 5+ JSON anomaly must be preserved
            if i >= 4 {
                assert!(body_str.contains("CRITICAL_TIMEOUT_IN_WORKER_77"), "Turn {} lost JSON anomaly", i + 1);
            }
        }

        let st = gw.status_json();
        let m = &st["metrics"];
        let reduction_pct = (1.0 - (wire_total_bytes as f64 / raw_total_bytes as f64)) * 100.0;
        let offload_cnt = m.get("offloadCount").and_then(|x| x.as_u64()).unwrap_or(0);
        let replayed_cnt = m.get("offloadReplayedCount").and_then(|x| x.as_u64()).unwrap_or(0);
        let drift_cnt = m.get("cacheDriftCount").and_then(|x| x.as_u64()).unwrap_or(0);
        let saved_tok = m.get("offloadTokensSaved").and_then(|x| x.as_i64()).unwrap_or(0);
        let fresh_tok = m.get("offloadFreshTokensSaved").and_then(|x| x.as_i64()).unwrap_or(0);
        let replay_tok = m.get("offloadReplayTokensSaved").and_then(|x| x.as_i64()).unwrap_or(0);
        let fresh_cny = m.get("offloadFreshSavingsCny").and_then(|x| x.as_f64()).unwrap_or(0.0);
        let replay_cny = m.get("offloadReplaySavingsCny").and_then(|x| x.as_f64()).unwrap_or(0.0);
        println!(
            "[v5.2 Multi-Turn Shield Benchmark] raw={}B | wire={}B | reduction={:.1}% | offloads={} | replayed={} | savedTokens={} (fresh={}, replay={}) | freshCny=¥{:.2} | replayCny=¥{:.2} | cacheDrift={}",
            raw_total_bytes, wire_total_bytes, reduction_pct, offload_cnt, replayed_cnt, saved_tok, fresh_tok, replay_tok, fresh_cny, replay_cny, drift_cnt
        );

        assert_eq!(drift_cnt, 0, "Expected ZERO KV-cache prefix drift across 10 turns!");
        assert!(reduction_pct >= 60.0, "Expected >= 60% wire byte reduction, got {reduction_pct:.1}%");
        assert!(replayed_cnt >= 14, "Expected >= 14 replayed offloads (9x log + 5x json), got {replayed_cnt}");
        assert!(fresh_tok > 0 && replay_tok > 0 && fresh_tok + replay_tok == saved_tok);
        assert!(fresh_cny >= 0.0 && (replay_cny / replay_tok.max(1) as f64) <= (fresh_cny / fresh_tok.max(1) as f64) + 1e-6);
        assert!(replay_cny > 0.0, "Expected non-zero aggregated replay savings via round4, got {replay_cny}");

        gw.stop();
        let _ = done_tx.send(());
        let _ = srv.join();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_v52_replay_disk_recovery_no_kv_rebound_and_lru() {
        let tmp = std::env::temp_dir().join(format!("tm-v52-diskrec-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let off_dir = finops_shield::offload_dir(&tmp);
        let cfg = finops_shield::OffloadConfig::default();

        let big_log = (0..220)
            .map(|i| if i == 99 { "ERROR[E0001]: boom".to_string() } else { format!("INFO step {i} ok padding_padding_padding") })
            .collect::<Vec<_>>()
            .join("\n");

        // Turn 1: fresh offload under `balanced` saves content-addressed file, verbatim `.summary.txt`, & replay-index.json
        let mut replay = finops_shield::OffloadReplayStore::default();
        let mut b1 = json!({
            "model": "deepseek-v4.1-flash",
            "messages": [
                { "role": "user", "content": "check log" },
                { "role": "tool", "content": big_log.clone() }
            ]
        });
        let r1 = finops_shield::apply_local_offload(&mut b1, "openai", &cfg, &off_dir, &mut replay);
        assert_eq!(r1.offloaded_count, 1);
        assert!(r1.fresh_tokens_saved > 0 && r1.replay_tokens_saved == 0);
        let summary_turn1 = b1["messages"][1]["content"].as_str().unwrap().to_string();
        assert!(summary_turn1.contains("ERROR[E0001]"));
        assert!(summary_turn1.contains(" saved at `"));
        assert_eq!(finops_shield::get_offload_stats(&tmp)["fileCount"].as_u64(), Some(1));

        // Simulate replay-index.json corruption / deletion / eviction!
        let _ = fs::remove_file(off_dir.join("replay-index.json"));
        replay.clear();

        // Change offload mode/params to `aggressive` + `save_original_file: false` BEFORE Turn 2.
        // Verbatim `.summary.txt` sidecar MUST return the exact Turn 1 summary without recomputing!
        let cfg_changed = finops_shield::OffloadConfig {
            mode: "aggressive".into(),
            min_bytes: 1536,
            save_original_file: false,
            ..cfg.clone()
        };

        // Turn 2: big_log is now in HISTORY (before assistant). Must recover byte-identically from sidecar!
        let mut b2 = json!({
            "model": "deepseek-v4.1-flash",
            "messages": [
                { "role": "user", "content": "check log" },
                { "role": "tool", "content": big_log.clone() },
                { "role": "assistant", "content": "found error" },
                { "role": "user", "content": "fix it" }
            ]
        });
        let r2 = finops_shield::apply_local_offload(&mut b2, "openai", &cfg_changed, &off_dir, &mut replay);
        assert_eq!(r2.offloaded_count, 0);
        assert_eq!(r2.replayed_count, 1);
        assert!(r2.replay_tokens_saved > 0 && r2.fresh_tokens_saved == 0);
        assert_eq!(b2["messages"][1]["content"].as_str().unwrap(), summary_turn1);

        // Verify Cache Guard reports ZERO prefix drift across Turn 1 -> Turn 2
        let mut tracker = HashMap::new();
        let cg = finops_shield::CacheGuardConfig::default();
        let c1 = finops_shield::apply_cache_guard(&mut b1, "openai", "sess-rec", &cg, &mut tracker);
        let c2 = finops_shield::apply_cache_guard(&mut b2, "openai", "sess-rec", &cg, &mut tracker);
        assert!(!c1.drift_detected);
        assert!(!c2.drift_detected);

        // Verify clearing raw originals deletes ONLY raw files and preserves replay-index.json + .summary.txt
        let cleared = finops_shield::clear_offload_files(&tmp).unwrap();
        assert_eq!(cleared["deletedFiles"].as_u64(), Some(1));
        assert_eq!(finops_shield::get_offload_stats(&tmp)["fileCount"].as_u64(), Some(0));

        // Simulate desktop restart right after clearing originals:
        // Turn 3 is HISTORY (`!is_new_turn`) -> MUST recover summary_turn1 BYTE-IDENTICALLY with ZERO KV drift!
        replay.clear();
        let mut b3 = json!({
            "model": "deepseek-v4.1-flash",
            "messages": [
                { "role": "user", "content": "check log" },
                { "role": "tool", "content": big_log.clone() },
                { "role": "assistant", "content": "found error" },
                { "role": "user", "content": "fix it" },
                { "role": "assistant", "content": "patched" },
                { "role": "user", "content": "verify" }
            ]
        });
        let r3 = finops_shield::apply_local_offload(&mut b3, "openai", &cfg_changed, &off_dir, &mut replay);
        assert_eq!(r3.offloaded_count, 0);
        assert_eq!(r3.replayed_count, 1);
        assert!(r3.replay_tokens_saved > 0 && r3.fresh_tokens_saved == 0);
        assert_eq!(b3["messages"][1]["content"].as_str().unwrap(), summary_turn1);
        let c3 = finops_shield::apply_cache_guard(&mut b3, "openai", "sess-rec", &cg, &mut tracker);
        assert!(!c3.drift_detected, "Clearing raw originals must NEVER cause history_mutated drift!");

        // Turn 4 in a BRAND-NEW session (`is_new_turn == true`, same `big_log`):
        // (a) With `save_original_file: true` -> re-materializes the content-addressed raw file on disk & bills fresh rate.
        let mut b4_new_save = json!({
            "model": "deepseek-v4.1-flash",
            "messages": [
                { "role": "user", "content": "new session check log" },
                { "role": "tool", "content": big_log.clone() }
            ]
        });
        let r4a = finops_shield::apply_local_offload(&mut b4_new_save, "openai", &cfg, &off_dir, &mut replay);
        assert_eq!(r4a.replayed_count, 1);
        assert!(r4a.fresh_tokens_saved > 0 && r4a.replay_tokens_saved == 0);
        assert_eq!(finops_shield::get_offload_stats(&tmp)["fileCount"].as_u64(), Some(1), "New turn must re-materialize missing raw file");
        assert_eq!(b4_new_save["messages"][1]["content"].as_str().unwrap(), summary_turn1);

        // (b) Clear again, then new session with `save_original_file: false` -> sanitizes stale file path cleanly.
        let _ = finops_shield::clear_offload_files(&tmp).unwrap();
        let mut b4_new_nosave = json!({
            "model": "deepseek-v4.1-flash",
            "messages": [
                { "role": "user", "content": "new session no save" },
                { "role": "tool", "content": big_log.clone() }
            ]
        });
        let r4b = finops_shield::apply_local_offload(&mut b4_new_nosave, "openai", &cfg_changed, &off_dir, &mut replay);
        assert_eq!(r4b.replayed_count, 1);
        assert!(r4b.fresh_tokens_saved > 0 && r4b.replay_tokens_saved == 0);
        let sanitized_new = b4_new_nosave["messages"][1]["content"].as_str().unwrap().to_string();
        assert!(!sanitized_new.contains(" saved at `"), "New turn without raw file must not emit dead path: {sanitized_new}");
        assert!(sanitized_new.contains("cached original file cleared/expired"), "Expected cleared/expired hint: {sanitized_new}");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_v52_auto_session_isolation_prevents_false_drift() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let tmp = std::env::temp_dir().join(format!("tm-v52-autosess-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let up_port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            let mut keep_alive = Vec::new();
            for conn in listener.incoming().take(5) {
                let Ok(mut s) = conn else { break };
                let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                let mut raw = Vec::new();
                let mut chunk = [0u8; 4096];
                let mut expected_total: Option<usize> = None;
                while let Ok(n) = s.read(&mut chunk) {
                    if n == 0 { break; }
                    raw.extend_from_slice(&chunk[..n]);
                    if expected_total.is_none() {
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            let hdr = String::from_utf8_lossy(&raw[..pos]);
                            let cl = hdr.lines().find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                if k.trim().eq_ignore_ascii_case("content-length") { v.trim().parse::<usize>().ok() } else { None }
                            }).unwrap_or(0);
                            expected_total = Some(pos + 4 + cl);
                        }
                    }
                    if let Some(tot) = expected_total { if raw.len() >= tot { break; } }
                }
                let body = json!({
                    "model": "deepseek-v4.1-flash",
                    "choices": [{"message": {"role": "assistant", "content": "ok"}}],
                    "usage": {"prompt_tokens": 50, "completion_tokens": 10}
                }).to_string();
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
                keep_alive.push(s);
            }
            let _ = done_rx.recv_timeout(std::time::Duration::from_secs(3));
        });

        let gw_port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let gw = gateway::GatewayHandle::new(tmp.clone(), None);
        gw.save_config(gateway::GatewayConfig {
            auto_start: false,
            host: "127.0.0.1".into(),
            port: gw_port,
            upstreams: vec![gateway::GatewayUpstream {
                id: "up-as".into(),
                name: "Mock-AS".into(),
                protocol: "openai".into(),
                base_url: format!("http://127.0.0.1:{up_port}/v1"),
                api_key: String::new(),
                api_key_enc: String::new(),
                model_match: String::new(),
                priority: 1,
                enabled: true,
            }],
            circuit_breaker: gateway::CircuitBreakerConfig { enabled: false, ..Default::default() },
            auto_routing: gateway::AutoRoutingConfig::default(),
            shield: finops_shield::FinOpsShieldConfig::default(),
        }).unwrap();

        let addr = gw.start().unwrap();
        let agent = ureq::AgentBuilder::new().try_proxy_from_env(false).build();
        let url = format!("http://{addr}/v1/chat/completions");

        // Interleaved calls with NO x-tm-session header
        let _ = agent.post(&url).send_json(&json!({"model":"deepseek-v4.1-flash","messages":[{"role":"user","content":"Task A: build parser"}]})).unwrap();
        let _ = agent.post(&url).send_json(&json!({"model":"deepseek-v4.1-flash","messages":[{"role":"user","content":"Task B: write docs"}]})).unwrap();
        let _ = agent.post(&url).send_json(&json!({"model":"deepseek-v4.1-flash","messages":[{"role":"user","content":"Reply with OK"}]})).unwrap();
        // Follow-up to Task A (clean append) -> still zero drift
        let _ = agent.post(&url).send_json(&json!({"model":"deepseek-v4.1-flash","messages":[
            {"role":"user","content":"Task A: build parser"},
            {"role":"assistant","content":"done"},
            {"role":"user","content":"add tests"}
        ]})).unwrap();

        let st1 = gw.status_json();
        assert_eq!(st1.pointer("/metrics/cacheDriftCount").and_then(|x| x.as_u64()), Some(0));
        assert!(st1["recentEvents"][0]["session"].as_str().unwrap_or("").starts_with("auto-"));

        // Now mutate Task A's history message -> MUST detect history_mutated!
        let _ = agent.post(&url).send_json(&json!({"model":"deepseek-v4.1-flash","messages":[
            {"role":"user","content":"Task A: build parser"},
            {"role":"assistant","content":"MUTATED REPLY"},
            {"role":"user","content":"add tests"},
            {"role":"assistant","content":"ok"},
            {"role":"user","content":"more"}
        ]})).unwrap();

        let st2 = gw.status_json();
        assert_eq!(st2.pointer("/metrics/cacheDriftCount").and_then(|x| x.as_u64()), Some(1));
        assert!(st2["recentEvents"][0]["cacheDriftReason"].as_str().unwrap_or("").contains("history_mutated"));

        gw.stop();
        let _ = done_tx.send(());
        let _ = srv.join();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_v52_expanded_coverage_tool_before_user_3kb_dup_code_and_large_skeleton() {
        let tmp = std::env::temp_dir().join(format!("tm-v52-cov-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let off_dir = finops_shield::offload_dir(&tmp);
        let cfg = finops_shield::OffloadConfig::default();
        let mut replay = finops_shield::OffloadReplayStore::default();

        // 1. 4KB log followed by a user message (after last assistant) MUST still offload
        let mid_log = (0..130)
            .map(|i| if i == 60 { "WARN: slow query detected".to_string() } else { format!("INFO query {i:03} ok padding_padding") })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(mid_log.len() >= 3072 && mid_log.len() < 8192);

        // 2. Duplicate 8KB source code read: first copy stays 100% verbatim, second dedups!
        let dup_src = (0..120)
            .map(|i| format!("pub fn util_fn_{i}(x: i32) -> i32 {{ let a = x + {i}; a * 2 }}"))
            .collect::<Vec<_>>()
            .join("\n");

        // 3. Huge 30KB source file -> skeleton with line numbers + saved original!
        let huge_src = (0..450)
            .map(|i| {
                if i % 30 == 0 {
                    format!("pub fn major_api_{i}(input: &str) -> usize {{ input.len() + {i} }}")
                } else {
                    format!("    let step_{i} = format!(\"value={{}}\", {i}); // verbose implementation detail padding")
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(huge_src.len() >= 24_576);

        let mut body = json!({
            "model": "deepseek-v4.1-flash",
            "messages": [
                { "role": "user", "content": "start" },
                { "role": "tool", "content": dup_src.clone() },
                { "role": "assistant", "content": "ok reading more" },
                { "role": "tool", "content": mid_log.clone() },
                { "role": "tool", "content": dup_src.clone() },
                { "role": "tool", "content": huge_src.clone() },
                { "role": "user", "content": "please continue" }
            ]
        });

        let res = finops_shield::apply_local_offload(&mut body, "openai", &cfg, &off_dir, &mut replay);
        assert_eq!(res.offloaded_count, 2, "Expected mid_log + huge_src offloaded");
        assert_eq!(res.replayed_count, 1, "Expected duplicate dup_src deduped");
        // First source copy untouched
        assert_eq!(body["messages"][1]["content"].as_str().unwrap(), dup_src);
        // 4KB log compressed & keeps WARN
        assert!(body["messages"][3]["content"].as_str().unwrap().contains("WARN: slow query detected"));
        assert!(body["messages"][3]["content"].as_str().unwrap().contains("[Token Monitor Offload:"));
        // Duplicate source points to message #1
        assert!(body["messages"][4]["content"].as_str().unwrap().contains("identical duplicate of earlier tool output at message #1"));
        // Huge source skeleton preserves declarations with exact line numbers & offload path
        let skel = body["messages"][5]["content"].as_str().unwrap();
        assert!(skel.contains("[Source Skeleton:"));
        assert!(skel.contains("L181: pub fn major_api_180"));
        assert!(skel.contains("[Token Monitor Offload:"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_v52_gateway_live_status_endpoint_and_cli_offline_fallback() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let tmp = std::env::temp_dir().join(format!("tm-v52-livestatus-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let up_port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            let mut keep_alive = Vec::new();
            if let Ok((mut s, _)) = listener.accept() {
                let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(3)));
                let mut raw = Vec::new();
                let mut chunk = [0u8; 4096];
                let mut expected_total: Option<usize> = None;
                while let Ok(n) = s.read(&mut chunk) {
                    if n == 0 { break; }
                    raw.extend_from_slice(&chunk[..n]);
                    if expected_total.is_none() {
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            let hdr = String::from_utf8_lossy(&raw[..pos]);
                            let cl = hdr.lines().find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                if k.trim().eq_ignore_ascii_case("content-length") { v.trim().parse::<usize>().ok() } else { None }
                            }).unwrap_or(0);
                            expected_total = Some(pos + 4 + cl);
                        }
                    }
                    if let Some(tot) = expected_total { if raw.len() >= tot { break; } }
                }
                let body = json!({
                    "model": "deepseek-v4.1-flash",
                    "choices": [{"message": {"role": "assistant", "content": "ok"}}],
                    "usage": {"prompt_tokens": 400, "completion_tokens": 25}
                }).to_string();
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
                keep_alive.push(s);
            }
            let _ = done_rx.recv_timeout(std::time::Duration::from_secs(3));
        });

        let gw_port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let gw = gateway::GatewayHandle::new(tmp.clone(), None);
        gw.save_config(gateway::GatewayConfig {
            auto_start: false,
            host: "127.0.0.1".into(),
            port: gw_port,
            upstreams: vec![gateway::GatewayUpstream {
                id: "up-ls".into(),
                name: "Mock-LS".into(),
                protocol: "openai".into(),
                base_url: format!("http://127.0.0.1:{up_port}/v1"),
                api_key: String::new(),
                api_key_enc: String::new(),
                model_match: String::new(),
                priority: 1,
                enabled: true,
            }],
            circuit_breaker: gateway::CircuitBreakerConfig { enabled: false, ..Default::default() },
            auto_routing: gateway::AutoRoutingConfig::default(),
            shield: finops_shield::FinOpsShieldConfig::default(),
        }).unwrap();

        let addr = gw.start().unwrap();
        let agent = ureq::AgentBuilder::new().try_proxy_from_env(false).build();
        let big_log = (0..160)
            .map(|i| if i == 80 { "ERROR: build failed".to_string() } else { format!("INFO compiling module_{i:03} ok padding_padding") })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(big_log.len() > 4096);

        let r = agent
            .post(&format!("http://{addr}/v1/chat/completions"))
            .send_json(&json!({
                "model": "deepseek-v4.1-flash",
                "messages": [
                    {"role": "user", "content": "fix"},
                    {"role": "tool", "content": big_log}
                ]
            }))
            .unwrap();
        assert_eq!(r.status(), 200);

        // Fresh CLI GatewayHandle (empty in-memory state) MUST read live /_tm/status
        let cli_gw = gateway::GatewayHandle::new(tmp.clone(), None);
        let live_st = cli_gw.query_live_or_offline_status();
        assert_eq!(live_st.get("running").and_then(|x| x.as_bool()), Some(true));
        assert_eq!(live_st.get("source").and_then(|x| x.as_str()), Some("live-gateway"));
        assert_eq!(live_st.pointer("/metrics/totalRequests").and_then(|x| x.as_u64()), Some(1));
        assert_eq!(live_st.pointer("/metrics/offloadCount").and_then(|x| x.as_u64()), Some(1));
        assert!(live_st.pointer("/metrics/offloadTokensSaved").and_then(|x| x.as_i64()).unwrap_or(0) > 0);

        // Stop gateway -> wait briefly for listener loop to drop socket, then fresh CLI MUST fall back to offline JSONL
        gw.stop();
        let _ = done_tx.send(());
        let _ = srv.join();
        std::thread::sleep(std::time::Duration::from_millis(120));

        let off_st = cli_gw.query_live_or_offline_status();
        assert_eq!(off_st.get("running").and_then(|x| x.as_bool()), Some(false));
        assert_eq!(off_st.get("source").and_then(|x| x.as_str()), Some("offline-jsonl"));
        assert_eq!(off_st.pointer("/metrics/totalRequests").and_then(|x| x.as_u64()), Some(1));
        assert_eq!(off_st.pointer("/metrics/offloadCount").and_then(|x| x.as_u64()), Some(1));
        assert!(off_st.pointer("/metrics/offloadTokensSaved").and_then(|x| x.as_i64()).unwrap_or(0) > 0);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_v52_mid_session_clear_offloads_zero_kv_drift() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let tmp = std::env::temp_dir().join(format!("tm-v52-midclear-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let up_port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            let mut keep_alive = Vec::new();
            for conn in listener.incoming().take(3) {
                let Ok(mut s) = conn else { break };
                let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(3)));
                let mut raw = Vec::new();
                let mut chunk = [0u8; 4096];
                let mut expected_total: Option<usize> = None;
                while let Ok(n) = s.read(&mut chunk) {
                    if n == 0 { break; }
                    raw.extend_from_slice(&chunk[..n]);
                    if expected_total.is_none() {
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            let hdr = String::from_utf8_lossy(&raw[..pos]);
                            let cl = hdr.lines().find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                if k.trim().eq_ignore_ascii_case("content-length") { v.trim().parse::<usize>().ok() } else { None }
                            }).unwrap_or(0);
                            expected_total = Some(pos + 4 + cl);
                        }
                    }
                    if let Some(tot) = expected_total { if raw.len() >= tot { break; } }
                }
                let body = json!({
                    "model": "deepseek-v4.1-flash",
                    "choices": [{"message": {"role": "assistant", "content": "ok"}}],
                    "usage": {"prompt_tokens": 300, "completion_tokens": 10}
                }).to_string();
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
                keep_alive.push(s);
            }
            let _ = done_rx.recv_timeout(std::time::Duration::from_secs(3));
        });

        let gw_port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let gw = gateway::GatewayHandle::new(tmp.clone(), None);
        gw.save_config(gateway::GatewayConfig {
            auto_start: false,
            host: "127.0.0.1".into(),
            port: gw_port,
            upstreams: vec![gateway::GatewayUpstream {
                id: "up-mc".into(),
                name: "Mock-MC".into(),
                protocol: "openai".into(),
                base_url: format!("http://127.0.0.1:{up_port}/v1"),
                api_key: String::new(),
                api_key_enc: String::new(),
                model_match: String::new(),
                priority: 1,
                enabled: true,
            }],
            circuit_breaker: gateway::CircuitBreakerConfig { enabled: false, ..Default::default() },
            auto_routing: gateway::AutoRoutingConfig::default(),
            shield: finops_shield::FinOpsShieldConfig::default(),
        }).unwrap();

        let addr = gw.start().unwrap();
        let agent = ureq::AgentBuilder::new().try_proxy_from_env(false).build();
        let url = format!("http://{addr}/v1/chat/completions");
        let big_log = (0..220)
            .map(|i| if i == 110 { "ERROR: boom".to_string() } else { format!("INFO line {i} padding_padding_padding_padding") })
            .collect::<Vec<_>>()
            .join("\n");

        // Turn 1: fresh offload creates raw file + summary
        let _ = agent.post(&url).set("X-TM-Session", "sess-mc").send_json(&json!({
            "model": "deepseek-v4.1-flash",
            "messages": [
                {"role": "user", "content": "check"},
                {"role": "tool", "content": big_log.clone()}
            ]
        })).unwrap();

        // Turn 2: replay before clear
        let _ = agent.post(&url).set("X-TM-Session", "sess-mc").send_json(&json!({
            "model": "deepseek-v4.1-flash",
            "messages": [
                {"role": "user", "content": "check"},
                {"role": "tool", "content": big_log.clone()},
                {"role": "assistant", "content": "found"},
                {"role": "user", "content": "fix"}
            ]
        })).unwrap();

        // Clear raw offload files MID-SESSION!
        let _ = finops_shield::clear_offload_files(&tmp).unwrap();

        // Turn 3: MUST NOT mutate history, MUST keep identical tokensSavedOffload & zero cacheDrift!
        let _ = agent.post(&url).set("X-TM-Session", "sess-mc").send_json(&json!({
            "model": "deepseek-v4.1-flash",
            "messages": [
                {"role": "user", "content": "check"},
                {"role": "tool", "content": big_log},
                {"role": "assistant", "content": "found"},
                {"role": "user", "content": "fix"},
                {"role": "assistant", "content": "done"},
                {"role": "user", "content": "confirm"}
            ]
        })).unwrap();

        let st = gw.status_json();
        assert_eq!(st.pointer("/metrics/cacheDriftCount").and_then(|x| x.as_u64()), Some(0), "Mid-session clear must cause ZERO drift!");
        let evs = st["recentEvents"].as_array().unwrap();
        assert_eq!(evs.len(), 3);
        let t1_tok = evs[2]["tokensSavedOffload"].as_i64().unwrap();
        let t2_tok = evs[1]["tokensSavedOffload"].as_i64().unwrap();
        let t3_tok = evs[0]["tokensSavedOffload"].as_i64().unwrap();
        assert_eq!(t1_tok, t2_tok);
        assert_eq!(t2_tok, t3_tok);

        gw.stop();
        let _ = done_tx.send(());
        let _ = srv.join();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_v53_reread_rate_secret_redaction_and_storage_quota() {
        let tmp = std::env::temp_dir().join(format!("tm-v53-sec-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let off_dir = finops_shield::offload_dir(&tmp);
        let mut cfg = finops_shield::OffloadConfig::default();
        cfg.redact_secrets = true;
        cfg.max_storage_mb = 200;

        let fake_bearer = concat!("eyJhbGciOi", "JIUzI1NiIsInR5cCI6IkpXVCJ9_secret_token_value");
        let fake_openai = concat!("sk-", "proj1234567890abcdefghijklmnop");
        let fake_gh = concat!("ghp_", "1234567890abcdefghijklmnop");
        let fake_pw = concat!("super_secret_", "db_pass");
        let mut lines = vec![
            "INFO starting deploy".to_string(),
            format!("Authorization: Bearer {fake_bearer}"),
            format!("OPENAI_API_KEY={fake_openai}"),
            format!("GH_TOKEN={fake_gh}"),
            format!("ERROR: db connection failed password={fake_pw}"),
            "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA12345\n-----END RSA PRIVATE KEY-----".to_string(),
        ];
        for i in 0..180 {
            lines.push(format!("INFO build line {i:03} ok verbose_output_padding_padding_padding"));
        }
        let secret_log = lines.join("\n");

        let mut replay = finops_shield::OffloadReplayStore::default();
        let mut b1 = json!({
            "model": "kimi-k3",
            "messages": [
                {"role": "user", "content": "deploy"},
                {"role": "tool", "content": secret_log.clone()}
            ]
        });
        let r1 = finops_shield::apply_local_offload(&mut b1, "openai", &cfg, &off_dir, &mut replay);
        assert_eq!(r1.offloaded_count, 1);
        let summary = b1["messages"][1]["content"].as_str().unwrap();
        assert!(!summary.contains(&fake_openai));
        assert!(!summary.contains(&fake_pw));
        assert!(!summary.contains(&fake_bearer));
        assert!(!summary.contains(&fake_gh));
        assert!(!summary.contains("MIIEowIBAAKCAQEA12345"));
        assert!(summary.contains("[REDACTED"));

        // Verify raw file on disk is ALSO redacted
        assert_eq!(r1.saved_files.len(), 1);
        let disk_txt = fs::read_to_string(&r1.saved_files[0]).unwrap();
        assert!(!disk_txt.contains(&fake_openai));
        assert!(!disk_txt.contains(&fake_pw));
        assert!(!disk_txt.contains("MIIEowIBAAKCAQEA12345"));

        // Turn 2 with unredacted original in history STILL hits replay via original raw_hash!
        let mut b2 = json!({
            "model": "kimi-k3",
            "messages": [
                {"role": "user", "content": "deploy"},
                {"role": "tool", "content": secret_log},
                {"role": "assistant", "content": "saw redacted error"},
                {"role": "user", "content": "next"}
            ]
        });
        let r2 = finops_shield::apply_local_offload(&mut b2, "openai", &cfg, &off_dir, &mut replay);
        assert_eq!(r2.replayed_count, 1);
        assert_eq!(b2["messages"][1]["content"].as_str().unwrap(), summary);

        // Verify re-read detection (OpenAI + Anthropic)
        let oai_reread = json!({
            "messages": [
                {"role": "assistant", "tool_calls": [
                    {"id": "call_rr_1", "function": {"name": "read_file", "arguments": "{\"path\":\"data/offload/offload-1234567890abcdef.txt\"}"}},
                    {"id": "call_ok_1", "function": {"name": "read_file", "arguments": "{\"path\":\"src/main.rs\"}"}}
                ]}
            ]
        });
        assert_eq!(finops_shield::detect_offload_reread_call_ids(&oai_reread, "openai"), vec!["call_rr_1"]);

        // Verify storage quota evicts oldest raw file first while keeping `.summary.txt` & `replay-index.json`
        let old_raw = off_dir.join("offload-0000000000000001.txt");
        let big_buf = vec![b'x'; 2 * 1024 * 1024];
        fs::write(&old_raw, &big_buf).unwrap();
        let mut cfg_small = cfg.clone();
        cfg_small.max_storage_mb = 1;
        let big_new = (0..220).map(|i| format!("INFO new log line {i} padding_padding_padding_padding")).collect::<Vec<_>>().join("\n");
        let mut b3 = json!({
            "model": "kimi-k3",
            "messages": [
                {"role": "user", "content": "new"},
                {"role": "tool", "content": big_new}
            ]
        });
        let _ = finops_shield::apply_local_offload(&mut b3, "openai", &cfg_small, &off_dir, &mut replay);
        assert!(!old_raw.exists(), "Old oversized raw file must be evicted by storage quota");
        assert!(off_dir.join("replay-index.json").is_file(), "replay-index.json must be preserved");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_v53_tool_context_source_detection_git_diff_and_responses_api() {
        let tmp = std::env::temp_dir().join(format!("tm-v53-ctx-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let off_dir = finops_shield::offload_dir(&tmp);
        let cfg = finops_shield::OffloadConfig::default();
        let mut replay = finops_shield::OffloadReplayStore::default();

        // Go source code read via Read tool MUST be skipped (<24KB)
        let go_src = (0..120)
            .map(|i| format!("func handler{i}() error {{\n\treturn nil // padding padding padding\n}}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(go_src.len() > 3072 && go_src.len() < 24576);

        // Bash output containing `let`/`const` text MUST still be compressed as CommandLog
        let bash_log = (0..140)
            .map(|i| if i == 50 { "let retry = 3".to_string() } else if i == 51 { "const mode = fast".to_string() } else if i == 52 { "let ok = true".to_string() } else { format!("INFO step {i:03} done padding_padding_padding_padding") })
            .collect::<Vec<_>>()
            .join("\n");

        let mut body = json!({
            "model": "kimi-k3",
            "messages": [
                {"role": "user", "content": "check"},
                {"role": "assistant", "tool_calls": [
                    {"id": "t_go", "function": {"name": "read_file", "arguments": "{\"path\":\"pkg/server.go\"}"}},
                    {"id": "t_sh", "function": {"name": "bash", "arguments": "{\"command\":\"cargo test\"}"}}
                ]},
                {"role": "tool", "tool_call_id": "t_go", "content": go_src.clone()},
                {"role": "tool", "tool_call_id": "t_sh", "content": bash_log}
            ]
        });
        let res = finops_shield::apply_local_offload(&mut body, "openai", &cfg, &off_dir, &mut replay);
        assert_eq!(body["messages"][2]["content"].as_str().unwrap(), go_src, "Go Read output must stay untouched");
        assert!(body["messages"][3]["content"].as_str().unwrap().contains("[Token Monitor Offload:"), "Bash output must offload");
        assert!(!res.details.is_empty());

        // Git diff compactor keeps headers & @@ hunk markers
        let mut diff_lines = vec![
            "diff --git a/src/app.rs b/src/app.rs".to_string(),
            "--- a/src/app.rs".to_string(),
            "+++ b/src/app.rs".to_string(),
            "@@ -1,200 +1,200 @@".to_string(),
        ];
        for i in 0..160 {
            diff_lines.push(format!("+let line_{i} = \"added diff line payload padding padding padding\";"));
        }
        let mut diff_body = json!({
            "model": "kimi-k3",
            "messages": [
                {"role": "user", "content": "review diff"},
                {"role": "tool", "content": diff_lines.join("\n")}
            ]
        });
        let rd = finops_shield::apply_local_offload(&mut diff_body, "openai", &cfg, &off_dir, &mut replay);
        assert_eq!(rd.offloaded_count, 1);
        let diff_out = diff_body["messages"][1]["content"].as_str().unwrap();
        assert!(diff_out.contains("[Git Diff Summary:"));
        assert!(diff_out.contains("diff --git a/src/app.rs b/src/app.rs"));
        assert!(diff_out.contains("@@ -1,200 +1,200 @@"));

        // Codex `/v1/responses` `input[]` function_call_output offload
        let resp_log = (0..180).map(|i| format!("INFO codex step {i:03} ok padding_padding_padding")).collect::<Vec<_>>().join("\n");
        let mut codex_body = json!({
            "model": "gpt-6.1-terra",
            "input": [
                {"role": "user", "content": "run tests"},
                {"type": "function_call", "call_id": "fc_1", "name": "bash", "arguments": "{\"command\":\"npm test\"}"},
                {"type": "function_call_output", "call_id": "fc_1", "output": resp_log}
            ]
        });
        let rc = finops_shield::apply_local_offload(&mut codex_body, "openai", &cfg, &off_dir, &mut replay);
        assert_eq!(rc.offloaded_count, 1);
        assert!(codex_body["input"][2]["output"].as_str().unwrap().contains("[Token Monitor Offload:"));

        // Weighted token estimator: Chinese has higher token density per byte than ASCII
        let en = "a".repeat(380);
        let zh = "中".repeat(127); // ~381 UTF-8 bytes
        assert!(finops_shield::estimate_tokens_weighted(&zh) > finops_shield::estimate_tokens_weighted(&en));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_v53_anthropic_cache_control_drift_location_and_layer3_guard() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        // 1. Layer-3 anti-false-positive guard
        let aux_cfg = finops_shield::AuxRoutingConfig {
            enabled: true,
            target_model: "deepseek-v4.1-flash-1214-free".into(),
            ..Default::default()
        };
        assert!(!finops_shield::matches_aux_intent(
            &json!({"messages":[{"role":"user","content":"解释一下这个死锁为什么发生？"}]}),
            &aux_cfg, 20, false
        ), "Technical deadlock question must NEVER downgrade");
        assert!(finops_shield::matches_aux_intent(
            &json!({"messages":[{"role":"user","content":"请帮我写一段 git commit message: fix cache"}]}),
            &aux_cfg, 40, false
        ));
        assert!(finops_shield::matches_aux_intent(
            &json!({"messages":[{"role":"user","content":"翻译成英文：你好世界"}]}),
            &aux_cfg, 12, false
        ));

        // 2. End-to-end Anthropic `/v1/messages` breakpoint injection, re-read detection & exact drift location
        let tmp = std::env::temp_dir().join(format!("tm-v53-anth-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
        let cap_bg = captured.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let up_port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            let mut keep_alive = Vec::new();
            for conn in listener.incoming().take(2) {
                let Ok(mut s) = conn else { break };
                let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(3)));
                let mut raw = Vec::new();
                let mut chunk = [0u8; 4096];
                let mut expected_total: Option<usize> = None;
                while let Ok(n) = s.read(&mut chunk) {
                    if n == 0 { break; }
                    raw.extend_from_slice(&chunk[..n]);
                    if expected_total.is_none() {
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            let hdr = String::from_utf8_lossy(&raw[..pos]);
                            let cl = hdr.lines().find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                if k.trim().eq_ignore_ascii_case("content-length") { v.trim().parse::<usize>().ok() } else { None }
                            }).unwrap_or(0);
                            expected_total = Some(pos + 4 + cl);
                        }
                    }
                    if let Some(tot) = expected_total { if raw.len() >= tot { break; } }
                }
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    if let Ok(v) = serde_json::from_slice::<Value>(&raw[pos + 4..]) {
                        cap_bg.lock().unwrap().push(v);
                    }
                }
                let body = json!({
                    "id": "msg_1",
                    "model": "claude-sonnet-4",
                    "content": [{"type": "text", "text": "ok"}],
                    "usage": {"input_tokens": 200, "output_tokens": 20, "cache_read_input_tokens": 100}
                }).to_string();
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
                keep_alive.push(s);
            }
            let _ = done_rx.recv_timeout(std::time::Duration::from_secs(3));
        });

        let gw_port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let gw = gateway::GatewayHandle::new(tmp.clone(), None);
        gw.save_config(gateway::GatewayConfig {
            auto_start: false,
            host: "127.0.0.1".into(),
            port: gw_port,
            upstreams: vec![gateway::GatewayUpstream {
                id: "up-anth".into(),
                name: "Mock-Anthropic".into(),
                protocol: "anthropic".into(),
                base_url: format!("http://127.0.0.1:{up_port}"),
                api_key: String::new(),
                api_key_enc: String::new(),
                model_match: String::new(),
                priority: 1,
                enabled: true,
            }],
            circuit_breaker: gateway::CircuitBreakerConfig { enabled: false, ..Default::default() },
            auto_routing: gateway::AutoRoutingConfig::default(),
            shield: finops_shield::FinOpsShieldConfig::default(),
        }).unwrap();

        let addr = gw.start().unwrap();
        let agent = ureq::AgentBuilder::new().try_proxy_from_env(false).build();
        let long_sys = "You are a senior Rust engineer. ".repeat(16);
        let url = format!("http://{addr}/v1/messages");

        let _ = agent.post(&url).set("X-TM-Session", "sess-anth").send_json(&json!({
            "model": "claude-sonnet-4",
            "system": long_sys,
            "tools": [
                {"name": "z_tool", "input_schema": {"type": "object"}},
                {"name": "a_tool", "input_schema": {"type": "object"}}
            ],
            "messages": [
                {"role": "user", "content": "step 1"},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "tu_reread_1", "name": "Read", "input": {"file_path": "data/offload/offload-deadbeef12345678.txt"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "tu_reread_1", "content": "ok"}]},
                {"role": "assistant", "content": "done 1"}
            ]
        })).unwrap();

        // Turn 2 mutates message #0 to trigger exact `history_mutated(msg#0,...)` location
        let _ = agent.post(&url).set("X-TM-Session", "sess-anth").send_json(&json!({
            "model": "claude-sonnet-4",
            "system": long_sys,
            "tools": [
                {"name": "a_tool", "input_schema": {"type": "object"}},
                {"name": "z_tool", "input_schema": {"type": "object"}}
            ],
            "messages": [
                {"role": "user", "content": "STEP 1 MUTATED"},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "tu_reread_1", "name": "Read", "input": {"file_path": "data/offload/offload-deadbeef12345678.txt"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "tu_reread_1", "content": "ok"}]},
                {"role": "assistant", "content": "done 1"},
                {"role": "user", "content": "step 2"}
            ]
        })).unwrap();

        let caps = captured.lock().unwrap();
        assert_eq!(caps.len(), 2);
        assert_eq!(caps[0]["tools"][0]["name"].as_str(), Some("a_tool"));
        assert_eq!(caps[0]["system"][0]["cache_control"]["type"].as_str(), Some("ephemeral"));
        assert_eq!(caps[0]["messages"][1]["content"][0]["cache_control"]["type"].as_str(), Some("ephemeral"));

        let st = gw.status_json();
        assert_eq!(st.pointer("/metrics/offloadReReadCount").and_then(|x| x.as_u64()), Some(1));
        assert_eq!(st.pointer("/metrics/toolsStabilizedCount").and_then(|x| x.as_u64()), Some(1));
        assert!(st.pointer("/metrics/anthropicBreakpointsCount").and_then(|x| x.as_u64()).unwrap_or(0) >= 2);
        assert_eq!(st.pointer("/metrics/driftHistoryCount").and_then(|x| x.as_u64()), Some(1));
        let reason = st["recentEvents"][0]["cacheDriftReason"].as_str().unwrap_or("");
        assert!(reason.starts_with("history_mutated(msg#0,"), "Expected exact msg#0 drift location, got {reason}");

        gw.stop();
        let _ = done_tx.send(());
        let _ = srv.join();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_v53_gateway_startup_today_hydration_and_session_bounds() {
        let tmp = std::env::temp_dir().join(format!("tm-v53-hydrate-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("data")).unwrap();

        let now_ms = chrono::Local::now().timestamp_millis();
        let yest_ms = now_ms - 86_400_000;
        let mk_ev = |id: &str, ts: i64, cost: f64| {
            json!({
                "id": id,
                "timestampMs": ts,
                "tool": "FinOps Gateway",
                "protocol": "openai",
                "upstream": "MockUpstream",
                "model": "kimi-k3",
                "routedFrom": "",
                "session": "sess-h",
                "project": "",
                "status": 200,
                "ttftMs": 500,
                "latencyMs": 1200,
                "tps": 80.0,
                "inputTokens": 1000,
                "outputTokens": 100,
                "cacheReadTokens": 0,
                "cacheWriteTokens": 0,
                "reasoningTokens": 0,
                "costCny": cost,
                "failoverUsed": false,
                "blocked": false,
                "blockReason": ""
            })
        };
        let log_path = tmp.join("data").join("gateway-events.jsonl");
        fs::write(
            &log_path,
            format!("{}\n{}\n", mk_ev("y1", yest_ms, 99.0), mk_ev("t1", now_ms, 1.25)),
        ).unwrap();

        let gw = gateway::GatewayHandle::new(tmp.clone(), None);
        let st = gw.status_json();
        assert_eq!(st.pointer("/metrics/totalRequests").and_then(|x| x.as_u64()), Some(1));
        assert_eq!(st.pointer("/metrics/totalCostCny").and_then(|x| x.as_f64()), Some(1.25));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_resolve_source_root_expands_home_and_defaults_cleanly() {
        let tmp = std::env::temp_dir().join("tm_cfg_cross_platform_test");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let home = config::home_dir();
        let expanded = config::resolve_source_root("{home}/.claude/projects", &tmp);
        assert!(expanded.starts_with(&home));
        assert!(expanded.to_string_lossy().contains(".claude"));

        let win_style = config::resolve_source_root(r"{home}\.codex\sessions", &tmp);
        assert!(win_style.starts_with(&home));
        #[cfg(not(target_os = "windows"))]
        assert!(!win_style.to_string_lossy().contains('\\'));

        let def_cfg = config::default_config_json();
        let sources = def_cfg.get("sources").and_then(|x| x.as_array()).expect("sources array");
        assert!(sources.len() >= 8);
        let fallback_dir = token_monitor_core::default_user_data_dir();
        assert!(!fallback_dir.as_os_str().is_empty());

        let _ = fs::remove_dir_all(&tmp);
    }
}
