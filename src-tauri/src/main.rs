#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::Mutex;
use std::time::Duration;

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

use serde::Deserialize;
use tauri::{
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    Manager, WindowEvent,
};

const PORT: u16 = 8640;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x08000000;

struct ManagedBackend {
    child: Mutex<Option<Child>>,
}

impl ManagedBackend {
    fn stop(&self) {
        if let Ok(mut guard) = self.child.lock() {
            if let Some(mut child) = guard.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TraySummary {
    ok: bool,
    #[serde(default)]
    today: String,
    #[serde(default)]
    today_tokens: u64,
    #[serde(default)]
    today_cost_cny: f64,
    #[serde(default)]
    month_cost_cny: f64,
    #[serde(default)]
    anomaly_severity: String,
    #[serde(default)]
    anomaly_reason: String,
}

fn format_tokens(n: u64) -> String {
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

fn fetch_tray_summary() -> Option<TraySummary> {
    let addr = SocketAddr::from(([127, 0, 0, 1], PORT));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(800)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(1200)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(800)));
    let req = format!(
        "GET /api/tray-summary HTTP/1.0\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
        PORT
    );
    stream.write_all(req.as_bytes()).ok()?;
    let mut buf = String::new();
    stream.read_to_string(&mut buf).ok()?;
    let body = buf.split_once("\r\n\r\n")?.1;
    let parsed: TraySummary = serde_json::from_str(body).ok()?;
    if parsed.ok { Some(parsed) } else { None }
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

fn is_port_open(port: u16) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&addr, Duration::from_millis(350)).is_ok()
}

fn find_app_root() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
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
        candidates.push(cwd.clone());
        if let Some(parent) = cwd.parent() {
            candidates.push(parent.to_path_buf());
        }
    }
    for dir in candidates {
        if dir.join("src").join("server.mjs").is_file() {
            return Some(dir);
        }
    }
    None
}

fn ensure_backend_running() -> Option<Child> {
    if is_port_open(PORT) {
        return None;
    }
    let app_root = find_app_root()?;
    let server_script = app_root.join("src").join("server.mjs");

    let mut cmd = Command::new("node");
    cmd.arg(&server_script)
        .arg("--app-dir")
        .arg(&app_root)
        .arg("--port")
        .arg(PORT.to_string())
        .arg("--idle-exit")
        .arg("0")
        .arg("--no-browser")
        .current_dir(&app_root);

    #[cfg(target_os = "windows")]
    cmd.creation_flags(CREATE_NO_WINDOW);

    cmd.spawn().ok()
}

fn show_main_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

fn main() {
    let spawned_child = ensure_backend_running();

    tauri::Builder::default()
        .manage(ManagedBackend {
            child: Mutex::new(spawned_child),
        })
        .setup(|app| {
            let open_item = MenuItem::with_id(app, "open", "打开 Token Monitor", true, None::<&str>)?;
            let refresh_item = MenuItem::with_id(app, "refresh", "刷新面板", true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&open_item, &refresh_item, &quit_item])?;

            let mut tray_builder = TrayIconBuilder::with_id("main-tray")
                .menu(&menu)
                .tooltip("Token Monitor")
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "open" => show_main_window(app),
                    "refresh" => {
                        if let Some(w) = app.get_webview_window("main") {
                            let _ = w.eval("window.location.reload()");
                        }
                    }
                    "quit" => {
                        if let Some(backend) = app.try_state::<ManagedBackend>() {
                            backend.stop();
                        }
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        show_main_window(tray.app_handle());
                    }
                });

            if let Some(icon) = app.default_window_icon() {
                tray_builder = tray_builder.icon(icon.clone());
            }

            let tray = tray_builder.build(app)?;

            // Live tray tooltip updater + native Windows anomaly notification
            std::thread::spawn(move || {
                let mut last_notified = String::new();
                std::thread::sleep(Duration::from_secs(4));
                loop {
                    if let Some(summary) = fetch_tray_summary() {
                        let tip = format!(
                            "Token Monitor\n今日 {} · ¥{:.2}\n本月 ¥{:.2}",
                            format_tokens(summary.today_tokens),
                            summary.today_cost_cny,
                            summary.month_cost_cny
                        );
                        let _ = tray.set_tooltip(Some(tip));

                        if (summary.anomaly_severity == "warning" || summary.anomaly_severity == "critical")
                            && !summary.anomaly_reason.is_empty()
                        {
                            let sig = format!("{}|{}|{}", summary.today, summary.anomaly_severity, summary.anomaly_reason);
                            if sig != last_notified {
                                last_notified = sig;
                                send_windows_toast(
                                    "Token Monitor 用量预警",
                                    &format!("{}：{}", summary.today, summary.anomaly_reason),
                                );
                            }
                        }
                    }
                    std::thread::sleep(Duration::from_secs(45));
                }
            });

            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running Token Monitor desktop app");
}
