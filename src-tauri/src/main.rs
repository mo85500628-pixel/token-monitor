#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![recursion_limit = "256"]

mod app_commands;

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::{
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Manager, WindowEvent,
};
use token_monitor_core::aggregator::aggregate_snapshot;
use token_monitor_core::alerts::AlertDispatcher;
use token_monitor_core::balance::{
    compute_balance_calibrations, load_cached_balances, BalanceSnapshot,
};
use token_monitor_core::config::{load_monitor_config, write_json_atomic, MonitorConfig};
use token_monitor_core::gateway::{self, GatewayHandle};
use token_monitor_core::ledger::{self, load_first_cost_map, sync_ledger_incremental};
use token_monitor_core::pricing;
use token_monitor_core::sources::{read_router_usage, scan_all_sources, CachedFileEntry, UsageRecord};
use token_monitor_core::sync;
use token_monitor_core::{resolve_app_root, APP_VERSION};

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

struct FastCache(Arc<Mutex<Option<Arc<ReadSnapshot>>>>);

#[derive(Clone)]
struct AppPaths {
    app_dir: PathBuf,
    config_path: PathBuf,
    secrets_path: PathBuf,
    pricing_backup_path: PathBuf,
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
                app_commands::helpers::show_main_window(&app, None);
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
            app_commands::data::cmd_get_data,
            app_commands::data::cmd_rebuild_index,
            app_commands::data::cmd_get_day,
            app_commands::data::cmd_save_note,
            app_commands::data::cmd_session_analysis,
            app_commands::data::cmd_simulate_what_if,
            app_commands::data::cmd_finops_radar,
            app_commands::config::cmd_get_config,
            app_commands::config::cmd_save_config,
            app_commands::config::cmd_set_autostart,
            app_commands::config::cmd_add_provider,
            app_commands::config::cmd_delete_provider,
            app_commands::config::cmd_add_model,
            app_commands::config::cmd_merge_default_catalog,
            app_commands::config::cmd_save_source,
            app_commands::config::cmd_delete_source,
            app_commands::config::cmd_set_balance_key,
            app_commands::config::cmd_refresh_balances,
            app_commands::data::cmd_export_data,
            app_commands::config::cmd_export_pricing,
            app_commands::config::cmd_import_pricing,
            app_commands::window::cmd_toggle_hud,
            app_commands::window::cmd_window_action,
            app_commands::window::cmd_open_main_window,
            app_commands::window::cmd_set_appearance,
            app_commands::window::cmd_pick_folder,
            app_commands::ecosystem::cmd_check_update,
            app_commands::ecosystem::cmd_download_and_apply_update,
            app_commands::ecosystem::cmd_rollback_update,
            app_commands::config::cmd_preview_online_pricing,
            app_commands::config::cmd_apply_online_pricing,
            app_commands::config::cmd_rollback_online_pricing,
            app_commands::config::cmd_save_quota_windows,
            app_commands::config::cmd_reset_balance_baseline,
            app_commands::config::cmd_apply_balance_calibration,
            app_commands::data::cmd_session_xray,
            app_commands::data::cmd_global_xray,
            app_commands::data::cmd_search_blackbox,
            app_commands::data::cmd_git_roi,
            app_commands::data::cmd_link_git_repo,
            app_commands::ecosystem::cmd_get_ecosystem_configs,
            app_commands::ecosystem::cmd_install_claude_integration,
            app_commands::ecosystem::cmd_generate_optimization,
            app_commands::ecosystem::cmd_discover_wsl_sources,
            app_commands::ecosystem::cmd_add_wsl_sources,
            app_commands::ecosystem::cmd_get_sync_status,
            app_commands::ecosystem::cmd_save_sync_config,
            app_commands::ecosystem::cmd_run_sync_now,
            app_commands::data::cmd_get_data_for_device,
            app_commands::gateway::cmd_gateway_status,
            app_commands::gateway::cmd_gateway_start,
            app_commands::gateway::cmd_gateway_stop,
            app_commands::gateway::cmd_gateway_save_config,
            app_commands::gateway::cmd_gateway_reset_breaker,
            app_commands::gateway::cmd_gateway_probe_upstream,
            app_commands::gateway::cmd_gateway_probe_headroom,
            app_commands::gateway::cmd_gateway_offload_stats,
            app_commands::gateway::cmd_gateway_clear_offloads,
            app_commands::ecosystem::cmd_list_plugins,
            app_commands::ecosystem::cmd_sniff_plugin,
            app_commands::ecosystem::cmd_save_plugin,
            app_commands::ecosystem::cmd_delete_plugin,
            app_commands::ecosystem::cmd_test_plugin,
            app_commands::gateway::cmd_get_alert_config,
            app_commands::gateway::cmd_save_alert_config,
            app_commands::gateway::cmd_test_alert_webhook,
            app_commands::data::cmd_get_wrapped_stats,
            app_commands::ecosystem::cmd_get_platform_info,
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
                    "open" => app_commands::helpers::show_main_window(app, None),
                    "hud" => {
                        app_commands::helpers::set_hud_visible(app, None);
                    }
                    "refresh" => {
                        let app_c = app.clone();
                        let eng_c = eng_for_menu.clone();
                        std::thread::spawn(move || {
                            let _ = app_commands::helpers::scan_and_emit(&app_c, &eng_c, true);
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
                        app_commands::helpers::toggle_popover_at(tray.app_handle(), position.x, position.y);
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

            app_commands::helpers::show_main_window(&app.handle(), None);
            app_commands::helpers::spawn_live_watcher(app.handle().clone(), engine.clone());

            // Pre-warm hidden tray-popover and restore mini-hud if user kept it open
            let app_prewarm = app.handle().clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(1600));
                let app_ui = app_prewarm.clone();
                let _ = app_prewarm.run_on_main_thread(move || {
                    let _ = app_commands::helpers::ensure_popover_window(&app_ui);
                    let _ = app_commands::helpers::ensure_hud_window(&app_ui);
                    if app_commands::helpers::read_ui_state(&app_ui).get("hudVisible").and_then(|x| x.as_bool()) == Some(true) {
                        app_commands::helpers::set_hud_visible(&app_ui, Some(true));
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
                    app_commands::helpers::schedule_hud_pos_save(window.app_handle(), pos.x, pos.y);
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

#[cfg(test)]
#[path = "main_tests.rs"]
mod tests;
