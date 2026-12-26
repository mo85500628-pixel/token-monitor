use serde_json::{json, Value};
use std::fs;
use tauri::{AppHandle, Emitter, State};
use token_monitor_core::config::load_monitor_config;
use token_monitor_core::optimizer;
use token_monitor_core::platform;
use token_monitor_core::plugins::{self, DeclarativeAdapter};
use token_monitor_core::sync;
use token_monitor_core::updater;
use token_monitor_core::wsl;

use crate::app_commands::helpers::scan_and_emit;
use crate::{AppPaths, FastCache, SharedEngine};

#[tauri::command]
pub(crate) async fn cmd_check_update(state: State<'_, SharedEngine>, update_url: Option<String>) -> Result<Value, String> {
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
pub(crate) async fn cmd_download_and_apply_update(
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
pub(crate) async fn cmd_rollback_update(state: State<'_, SharedEngine>) -> Result<Value, String> {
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
pub(crate) async fn cmd_get_ecosystem_configs(state: State<'_, SharedEngine>) -> Result<Value, String> {
    let app_dir = {
        let guard = state.lock().map_err(|_| "锁繁忙".to_string())?;
        guard.app_dir.clone()
    };
    Ok(optimizer::generate_ecosystem_configs(&app_dir))
}

#[tauri::command]
pub(crate) async fn cmd_install_claude_integration(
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
pub(crate) async fn cmd_generate_optimization(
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
pub(crate) async fn cmd_discover_wsl_sources(state: State<'_, SharedEngine>) -> Result<Value, String> {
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
pub(crate) async fn cmd_add_wsl_sources(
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
pub(crate) async fn cmd_get_sync_status(state: State<'_, SharedEngine>) -> Result<Value, String> {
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
pub(crate) async fn cmd_save_sync_config(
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
pub(crate) async fn cmd_run_sync_now(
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
pub(crate) async fn cmd_list_plugins(paths: State<'_, AppPaths>) -> Result<Value, String> {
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
pub(crate) async fn cmd_sniff_plugin(
    sample_jsonl: String,
    tool_name: Option<String>,
) -> Result<Value, String> {
    Ok(plugins::sniff_declarative_adapter(
        &sample_jsonl,
        tool_name.as_deref(),
    ))
}

#[tauri::command]
pub(crate) async fn cmd_save_plugin(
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
pub(crate) async fn cmd_delete_plugin(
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
pub(crate) async fn cmd_test_plugin(
    plugin: DeclarativeAdapter,
    sample_jsonl: String,
) -> Result<Value, String> {
    Ok(plugins::test_declarative_adapter(&plugin, &sample_jsonl))
}

#[tauri::command]
pub(crate) async fn cmd_get_platform_info() -> Result<Value, String> {
    Ok(platform::platform_info())
}
