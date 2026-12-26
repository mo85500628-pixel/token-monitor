use serde_json::{json, Value};
use std::sync::Arc;
use tauri::State;
use token_monitor_core::alerts::{AlertDispatcher, WebhookAlertConfig};
use token_monitor_core::finops_shield;
use token_monitor_core::gateway::{GatewayConfig, GatewayHandle, GatewayUpstream};

use crate::{AppPaths, SharedEngine};

#[tauri::command]
pub(crate) async fn cmd_gateway_status(gw: State<'_, Arc<GatewayHandle>>) -> Result<Value, String> {
    Ok(gw.status_json())
}

#[tauri::command]
pub(crate) async fn cmd_gateway_start(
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
pub(crate) async fn cmd_gateway_stop(gw: State<'_, Arc<GatewayHandle>>) -> Result<Value, String> {
    gw.stop();
    Ok(json!({ "ok": true, "status": gw.status_json() }))
}

#[tauri::command]
pub(crate) async fn cmd_gateway_save_config(
    gw: State<'_, Arc<GatewayHandle>>,
    config: GatewayConfig,
) -> Result<Value, String> {
    let saved = gw.save_config(config)?;
    Ok(json!({ "ok": true, "config": saved, "status": gw.status_json() }))
}

#[tauri::command]
pub(crate) async fn cmd_gateway_reset_breaker(gw: State<'_, Arc<GatewayHandle>>) -> Result<Value, String> {
    gw.reset_circuit_breaker();
    Ok(json!({ "ok": true, "status": gw.status_json() }))
}

#[tauri::command]
pub(crate) async fn cmd_gateway_probe_upstream(
    gw: State<'_, Arc<GatewayHandle>>,
    upstream: GatewayUpstream,
) -> Result<Value, String> {
    let gw_arc = gw.inner().clone();
    tauri::async_runtime::spawn_blocking(move || gw_arc.probe_upstream(upstream))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) async fn cmd_gateway_probe_headroom(base_url: Option<String>) -> Result<Value, String> {
    let url = base_url
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "http://127.0.0.1:8787".into());
    tauri::async_runtime::spawn_blocking(move || finops_shield::probe_headroom_stats(&url))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) async fn cmd_gateway_offload_stats(paths: State<'_, AppPaths>) -> Result<Value, String> {
    Ok(finops_shield::get_offload_stats(&paths.app_dir))
}

#[tauri::command]
pub(crate) async fn cmd_gateway_clear_offloads(paths: State<'_, AppPaths>) -> Result<Value, String> {
    finops_shield::clear_offload_files(&paths.app_dir)
}

#[tauri::command]
pub(crate) async fn cmd_get_alert_config(alerts: State<'_, Arc<AlertDispatcher>>) -> Result<Value, String> {
    Ok(alerts.get_config_sanitized())
}

#[tauri::command]
pub(crate) async fn cmd_save_alert_config(
    alerts: State<'_, Arc<AlertDispatcher>>,
    config: WebhookAlertConfig,
) -> Result<Value, String> {
    alerts.save_config(config)
}

#[tauri::command]
pub(crate) async fn cmd_test_alert_webhook(
    alerts: State<'_, Arc<AlertDispatcher>>,
    config: Option<WebhookAlertConfig>,
) -> Result<Value, String> {
    let al = alerts.inner().clone();
    tauri::async_runtime::spawn_blocking(move || al.send_test(config))
        .await
        .map_err(|e| e.to_string())
}
