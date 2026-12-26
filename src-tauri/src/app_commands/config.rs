use serde_json::{json, Value};
use std::fs;
#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;
#[cfg(target_os = "macos")]
use std::path::PathBuf;
#[cfg(target_os = "windows")]
use std::process::{Command, Stdio};
use tauri::{AppHandle, Manager, State};
use token_monitor_core::balance::{
    apply_balance_calibration, list_configured_key_status, load_cached_balances,
    refresh_all_balances, reset_balance_baseline, set_provider_api_key,
};
use token_monitor_core::config::{self, load_monitor_config, write_json_atomic};
use token_monitor_core::pricing_sync::{
    apply_pricing_diff, fetch_and_preview_online_pricing, rollback_pricing_backup, PricingDiffItem,
};
use token_monitor_core::APP_VERSION;

use crate::app_commands::helpers::{read_ui_state, scan_and_emit};
#[cfg(target_os = "windows")]
use crate::CREATE_NO_WINDOW;
use crate::{AppPaths, FastCache, SharedEngine};

#[tauri::command]
pub(crate) async fn cmd_get_config(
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
pub(crate) async fn cmd_save_config(app: AppHandle, state: State<'_, SharedEngine>, patch: Value) -> Result<Value, String> {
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
pub(crate) async fn cmd_set_autostart(enabled: bool) -> Result<Value, String> {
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
pub(crate) async fn cmd_add_provider(app: AppHandle, state: State<'_, SharedEngine>, payload: Value) -> Result<Value, String> {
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
pub(crate) async fn cmd_delete_provider(app: AppHandle, state: State<'_, SharedEngine>, id: String) -> Result<Value, String> {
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
pub(crate) async fn cmd_add_model(app: AppHandle, state: State<'_, SharedEngine>, payload: Value) -> Result<Value, String> {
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
pub(crate) async fn cmd_merge_default_catalog(app: AppHandle, state: State<'_, SharedEngine>) -> Result<Value, String> {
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
pub(crate) async fn cmd_save_source(app: AppHandle, state: State<'_, SharedEngine>, payload: Value) -> Result<Value, String> {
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
pub(crate) async fn cmd_delete_source(app: AppHandle, state: State<'_, SharedEngine>, id: String) -> Result<Value, String> {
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
pub(crate) async fn cmd_set_balance_key(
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
pub(crate) async fn cmd_refresh_balances(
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
pub(crate) async fn cmd_export_pricing(state: State<'_, SharedEngine>, fast: State<'_, FastCache>) -> Result<Value, String> {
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
pub(crate) async fn cmd_import_pricing(app: AppHandle, state: State<'_, SharedEngine>, json_text: String) -> Result<Value, String> {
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
pub(crate) async fn cmd_preview_online_pricing(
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
pub(crate) async fn cmd_apply_online_pricing(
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
pub(crate) async fn cmd_rollback_online_pricing(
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
pub(crate) async fn cmd_save_quota_windows(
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
pub(crate) async fn cmd_reset_balance_baseline(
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
pub(crate) async fn cmd_apply_balance_calibration(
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
