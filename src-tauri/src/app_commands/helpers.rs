use notify::{Config as NotifyConfig, RecommendedWatcher, RecursiveMode, Watcher};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::process::{Command, Stdio};
use std::sync::mpsc::channel;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{
    window::Color, AppHandle, Emitter, Manager, PhysicalPosition, WebviewUrl, WebviewWindow,
    WebviewWindowBuilder,
};
use token_monitor_core::alerts::AlertDispatcher;
use token_monitor_core::config::write_json_atomic;
use token_monitor_core::{format_tokens, APP_VERSION};

use crate::{PopoverState, SharedEngine, UiStateStore};

#[cfg(target_os = "windows")]
pub(crate) fn send_windows_toast(title: &str, message: &str) {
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
pub(crate) fn send_windows_toast(title: &str, message: &str) {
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
pub(crate) fn send_windows_toast(_title: &str, _message: &str) {}

pub(crate) fn notify_and_broadcast(app: &AppHandle, engine: &SharedEngine, data: &Value) {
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

pub(crate) fn scan_and_emit(app: &AppHandle, engine: &SharedEngine, force: bool) -> Result<Value, String> {
    let data = {
        let mut guard = engine.lock().map_err(|_| "引擎锁繁忙".to_string())?;
        guard.get_or_scan(force)?
    };
    notify_and_broadcast(app, engine, &data);
    Ok(data)
}

pub(crate) fn show_main_window(app: &AppHandle, tab: Option<&str>) {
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

pub(crate) fn load_ui_state_file(path: &Path) -> Value {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok())
        .filter(|v: &Value| v.is_object())
        .unwrap_or_else(|| json!({ "appearance": "dark", "hudVisible": false }))
}

pub(crate) fn patch_ui_state(app: &AppHandle, patch: Value) {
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

pub(crate) fn read_ui_state(app: &AppHandle) -> Value {
    if let Some(store) = app.try_state::<UiStateStore>() {
        if let Ok(_guard) = store.lock.lock() {
            return load_ui_state_file(&store.path);
        }
    }
    json!({ "appearance": "dark", "hudVisible": false })
}

pub(crate) fn schedule_hud_pos_save(app: &AppHandle, x: i32, y: i32) {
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

pub(crate) fn ensure_popover_window(app: &AppHandle) -> Option<WebviewWindow> {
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

pub(crate) fn ensure_hud_window(app: &AppHandle) -> Option<WebviewWindow> {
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

pub(crate) fn toggle_popover_at(app: &AppHandle, click_x: f64, click_y: f64) {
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

pub(crate) fn set_hud_visible(app: &AppHandle, visible: Option<bool>) -> bool {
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

pub(crate) fn spawn_live_watcher(app: AppHandle, engine: SharedEngine) {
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
