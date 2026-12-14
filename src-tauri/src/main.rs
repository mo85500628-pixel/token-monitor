#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![recursion_limit = "256"]

mod aggregator;
mod balance;
mod config;
mod ledger;
mod pricing;
mod sources;

use crate::aggregator::{aggregate_snapshot, build_day_detail, export_csv, export_json};
use crate::balance::{
    list_configured_key_status, load_cached_balances, refresh_all_balances, set_provider_api_key, BalanceSnapshot,
};
use crate::config::{load_monitor_config, write_json_atomic, MonitorConfig};
use crate::ledger::{analyze_session, load_first_cost_map, simulate_what_if, sync_ledger_incremental};
use crate::sources::{read_router_usage, scan_all_sources, CachedFileEntry, UsageRecord};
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

struct EngineCore {
    app_dir: PathBuf,
    config_path: PathBuf,
    ledger_path: PathBuf,
    notes_path: PathBuf,
    history_path: PathBuf,
    snapshot_path: PathBuf,
    secrets_path: PathBuf,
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
    fast_cache: Arc<Mutex<Option<Value>>>,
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
        let initial_snap: Option<Value> = fs::read_to_string(&snapshot_path)
            .ok()
            .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok());
        let initial_cfg = load_monitor_config(&config_path, &app_dir).ok();
        Self {
            ledger_path: data_dir.join("usage-ledger.sqlite"),
            notes_path: data_dir.join("heatmap-notes.json"),
            history_path: data_dir.join("history.json"),
            snapshot_path,
            secrets_path: data_dir.join("secrets.json"),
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
            cache: initial_snap.clone(),
            fast_cache: Arc::new(Mutex::new(initial_snap)),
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
        );

        let gen_at = data
            .get("generatedAt")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let ledger_info = sync_ledger_incremental(
            &self.ledger_path,
            &cfg,
            &scan_out.changed_files,
            &scan_out.removed_files,
            &self.records,
            &self.file_state,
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

        let elapsed_ms = (t0.elapsed().as_secs_f64() * 10000.0).round() / 10.0;
        self.last_scan_ms = elapsed_ms;
        self.last_scan_at = Some(Instant::now());

        if let Some(obj) = data.as_object_mut() {
            obj.insert("ledger".into(), ledger_info);
            obj.insert("scanDurationMs".into(), json!(elapsed_ms));
            obj.insert("scanPending".into(), json!(false));
            obj.insert("scanError".into(), json!(false));
        }

        self.update_history(&data, &cfg.pricing_fingerprint);
        let _ = write_json_atomic(&self.snapshot_path, &data);
        if let Ok(mut fc) = self.fast_cache.lock() {
            *fc = Some(data.clone());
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

fn resolve_app_root() -> PathBuf {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        let mut cur = exe.parent().map(|p| p.to_path_buf());
        for _ in 0..5 {
            if let Some(dir) = cur {
                candidates.push(dir.clone());
                cur = dir.parent().map(|p| p.to_path_buf());
            } else {
                break;
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd);
    }
    for dir in &candidates {
        if dir.join("monitor-config.json").is_file() {
            return dir.clone();
        }
    }
    // Portable single-exe fallback: use exe's directory if writable, else %LOCALAPPDATA%\TokenMonitor
    if let Some(exe_dir) = candidates.first() {
        let probe = exe_dir.join(".tm-write-test");
        if fs::write(&probe, b"1").is_ok() {
            let _ = fs::remove_file(&probe);
            return exe_dir.clone();
        }
    }
    let fallback = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("TokenMonitor");
    let _ = fs::create_dir_all(&fallback);
    fallback
}

fn format_tokens(n: i64) -> String {
    if n >= 1_000_000_000 {
        format!("{:.2}B", n as f64 / 1e9)
    } else if n >= 1_000_000 {
        format!("{:.2}M", n as f64 / 1e6)
    } else if n >= 1_000 {
        format!("{:.1}K", n as f64 / 1e3)
    } else {
        n.to_string()
    }
}

#[cfg(target_os = "windows")]
fn send_windows_toast(title: &str, message: &str) {
    let safe_title = title.replace('\'', "").replace(['<', '>', '&', '"'], " ");
    let safe_msg = message.replace('\'', "").replace(['<', '>', '&', '"'], " ");
    let ps = format!(
        "[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] > $null; \
         $xml = [Windows.UI.Notifications.ToastNotificationManager]::GetTemplateContent([Windows.UI.Notifications.ToastTemplateType]::ToastText02); \
         $nodes = $xml.GetElementsByTagName('text'); \
         $nodes.Item(0).AppendChild($xml.CreateTextNode('{safe_title}')) > $null; \
         $nodes.Item(1).AppendChild($xml.CreateTextNode('{safe_msg}')) > $null; \
         $toast = [Windows.UI.Notifications.ToastNotification]::new($xml); \
         [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('Token Monitor').Show($toast)"
    );
    let mut cmd = Command::new("powershell.exe");
    cmd.args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &ps])
        .creation_flags(CREATE_NO_WINDOW);
    let _ = cmd.spawn();
}

#[cfg(not(target_os = "windows"))]
fn send_windows_toast(_title: &str, _message: &str) {}

fn notify_and_broadcast(app: &AppHandle, engine: &SharedEngine, data: &Value) {
    // 1. Update tray tooltip
    let today_tok = data.pointer("/todayTotals/totalTokens").and_then(|x| x.as_i64()).unwrap_or(0);
    let today_cny = data.pointer("/anomaly/todayCostCny").and_then(|x| x.as_f64()).unwrap_or(0.0);
    let month_cny = data.pointer("/quota/valueCny").and_then(|x| x.as_f64()).unwrap_or(0.0);
    if let Some(tray) = app.tray_by_id("main-tray") {
        let tip = format!(
            "Token Monitor v3.0\n今日 {} · ¥{:.2}\n本月 ¥{:.2}",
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
            if guard.notified_signatures.insert(sig) {
                send_windows_toast("Token Monitor 用量预警", &format!("{day}：{reason}"));
            }
        }
        if let Some(first_ctx) = data.pointer("/finops/contextAlerts/0") {
            let sess = first_ctx.get("session").and_then(|x| x.as_str()).unwrap_or("");
            let advice = first_ctx.get("advice").and_then(|x| x.as_str()).unwrap_or("");
            let sig = format!("ctx|{}|{}", data.get("today").and_then(|x| x.as_str()).unwrap_or(""), sess);
            if !sess.is_empty() && !advice.is_empty() && guard.notified_signatures.insert(sig) {
                send_windows_toast("上下文膨胀止损提醒", advice);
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

struct FastCache(Arc<Mutex<Option<Value>>>);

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
                return Ok(cached.clone());
            }
        }
    }
    scan_and_emit(&app, state.inner(), is_force)
}

#[tauri::command]
async fn cmd_rebuild_index(app: AppHandle, state: State<'_, SharedEngine>) -> Result<Value, String> {
    if let Ok(mut guard) = state.lock() {
        guard.file_state.clear();
    }
    scan_and_emit(&app, state.inner(), true)
}

#[tauri::command]
async fn cmd_get_day(state: State<'_, SharedEngine>, date: String) -> Result<Value, String> {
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
async fn cmd_session_analysis(state: State<'_, SharedEngine>, id: String) -> Result<Value, String> {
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
    window_days: i64,
    source_model_filter: String,
    max_context_tokens: i64,
    target_model: String,
) -> Result<Value, String> {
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
async fn cmd_get_config(app: AppHandle, state: State<'_, SharedEngine>) -> Result<Value, String> {
    let (raw, secrets_path) = {
        let mut guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        if guard.cfg.is_none() {
            guard.cfg = load_monitor_config(&guard.config_path, &guard.app_dir).ok();
        }
        let raw = guard
            .cfg
            .as_ref()
            .map(|c| c.raw.clone())
            .unwrap_or_else(config::default_config_json);
        (raw, guard.secrets_path.clone())
    };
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
    let key_status = list_configured_key_status(&secrets_path);
    Ok(json!({
        "ok": true,
        "config": raw,
        "autoStart": auto_start,
        "hudVisible": hud_visible,
        "appearance": appearance,
        "configuredKeys": key_status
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
                    if let Some(m_patches) = gp.get("models").and_then(|x| x.as_array()) {
                        if let Some(models) = target.pointer_mut("/pricing/models").and_then(|x| x.as_array_mut()) {
                            for mp in m_patches {
                                let Some(mkey) = mp.get("match").and_then(|x| x.as_str()) else { continue };
                                if let Some(tm) = models.iter_mut().find(|m| m.get("match").and_then(|x| x.as_str()) == Some(mkey)) {
                                    for field in ["input", "output", "cacheRead"] {
                                        if let Some(val) = mp.get(field).and_then(|x| x.as_f64()) {
                                            tm[field] = json!(val.max(0.0));
                                        }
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
        cached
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
async fn cmd_export_pricing(state: State<'_, SharedEngine>) -> Result<Value, String> {
    let guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
    let current: Value = fs::read_to_string(&guard.config_path)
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
    #[cfg(not(target_os = "windows"))]
    Ok(json!({ "ok": false, "path": "" }))
}

// ---------------- Native File Watcher ----------------

fn spawn_live_watcher(app: AppHandle, engine: SharedEngine) {
    std::thread::spawn(move || {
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

    let core = EngineCore::new(app_root);
    let fast_cache = FastCache(core.fast_cache.clone());
    let ui_store = UiStateStore::new(core.ui_state_path.clone());
    let engine: SharedEngine = Arc::new(Mutex::new(core));

    tauri::Builder::default()
        .manage(engine.clone())
        .manage(fast_cache)
        .manage(ui_store)
        .manage(PopoverState::new())
        .invoke_handler(tauri::generate_handler![
            cmd_get_data,
            cmd_rebuild_index,
            cmd_get_day,
            cmd_save_note,
            cmd_session_analysis,
            cmd_simulate_what_if,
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
                .tooltip("Token Monitor v3.0")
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
        .expect("error while running Token Monitor v3.0");
}

// ---------------- Rust Unit & 10,000-Record Stress Tests ----------------

#[cfg(test)]
mod tests {
    use super::*;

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
            let inp = if i == 1999 { 150_000 } else { 6000 };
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
            "150K 无缓存会话应触发止损预警"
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
}
