use serde_json::{json, Value};
#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;
#[cfg(any(target_os = "windows", target_os = "macos"))]
use std::process::Command;
use tauri::{window::Color, AppHandle, Emitter, Manager, WebviewWindow};

use crate::app_commands::helpers::{patch_ui_state, set_hud_visible, show_main_window};
#[cfg(target_os = "windows")]
use crate::CREATE_NO_WINDOW;

#[tauri::command]
pub(crate) async fn cmd_toggle_hud(app: AppHandle, visible: Option<bool>) -> Result<Value, String> {
    let now_vis = set_hud_visible(&app, visible);
    Ok(json!({ "ok": true, "visible": now_vis }))
}

#[tauri::command]
pub(crate) async fn cmd_window_action(window: WebviewWindow, action: String) -> Result<Value, String> {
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
pub(crate) async fn cmd_open_main_window(app: AppHandle, tab: Option<String>) -> Result<Value, String> {
    if let Some(pop) = app.get_webview_window("tray-popover") {
        let _ = pop.hide();
    }
    show_main_window(&app, tab.as_deref());
    Ok(json!({ "ok": true }))
}

#[tauri::command]
pub(crate) async fn cmd_set_appearance(app: AppHandle, mode: String) -> Result<Value, String> {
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
pub(crate) async fn cmd_pick_folder() -> Result<Value, String> {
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
