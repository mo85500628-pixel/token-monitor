use crate::config::{write_json_atomic, MonitorConfig};
use crate::pricing::round2;
use chrono::Local;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BalanceSnapshot {
    pub configured: bool,
    pub available: bool,
    pub provider_type: String,
    pub currency: String,
    pub balance: f64,
    pub balance_cny: f64,
    pub updated_at: String,
    pub error: String,
}

pub use crate::platform::{protect_secret as dpapi_encrypt, unprotect_secret as dpapi_decrypt};

#[derive(Default, Serialize, Deserialize)]
struct SecretsStore {
    #[serde(default)]
    keys: HashMap<String, String>,
    #[serde(default)]
    cache: HashMap<String, BalanceSnapshot>,
}

fn read_store(secrets_path: &Path) -> SecretsStore {
    fs::read_to_string(secrets_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_store(secrets_path: &Path, store: &SecretsStore) -> Result<(), String> {
    let v = serde_json::to_value(store).map_err(|e| e.to_string())?;
    write_json_atomic(secrets_path, &v)
}

pub fn set_provider_api_key(secrets_path: &Path, group_id: &str, api_key: &str) -> Result<(), String> {
    let mut store = read_store(secrets_path);
    let trimmed = api_key.trim();
    if trimmed.is_empty() {
        store.keys.remove(group_id);
        store.cache.remove(group_id);
    } else {
        let encrypted = dpapi_encrypt(trimmed)?;
        store.keys.insert(group_id.to_string(), encrypted);
    }
    save_store(secrets_path, &store)
}

pub fn list_configured_key_status(secrets_path: &Path) -> HashMap<String, bool> {
    let store = read_store(secrets_path);
    store.keys.keys().map(|k| (k.clone(), true)).collect()
}

pub fn load_cached_balances(secrets_path: &Path, cfg: &MonitorConfig) -> HashMap<String, BalanceSnapshot> {
    let store = read_store(secrets_path);
    let mut out = HashMap::new();
    for g in &cfg.groups {
        let has_key = store.keys.contains_key(&g.id);
        if let Some(mut snap) = store.cache.get(&g.id).cloned() {
            snap.configured = has_key;
            out.insert(g.id.clone(), snap);
        } else if has_key {
            out.insert(
                g.id.clone(),
                BalanceSnapshot {
                    configured: true,
                    available: false,
                    provider_type: g.balance_provider.clone(),
                    currency: g.currency.clone(),
                    balance: 0.0,
                    balance_cny: 0.0,
                    updated_at: String::new(),
                    error: "尚未刷新".into(),
                },
            );
        }
    }
    out
}

fn parse_str_or_num(v: Option<&Value>) -> Option<f64> {
    let val = v?;
    if let Some(n) = val.as_f64() {
        Some(n)
    } else if let Some(s) = val.as_str() {
        s.parse::<f64>().ok()
    } else {
        None
    }
}

pub fn build_http_agent() -> Result<ureq::Agent, String> {
    let tls = native_tls::TlsConnector::new().map_err(|e| e.to_string())?;
    Ok(ureq::AgentBuilder::new()
        .tls_connector(std::sync::Arc::new(tls))
        .timeout_connect(Duration::from_secs(5))
        .timeout_read(Duration::from_secs(8))
        .build())
}

pub fn fetch_single_balance(
    agent: &ureq::Agent,
    provider_type: &str,
    base_url: &str,
    api_key: &str,
    usd_to_cny: f64,
) -> Result<(String, f64, f64), String> {
    let auth = format!("Bearer {}", api_key.trim());
    match provider_type {
        "deepseek" => {
            let resp: Value = agent
                .get("https://api.deepseek.com/user/balance")
                .set("Authorization", &auth)
                .set("Accept", "application/json")
                .call()
                .map_err(|e| format!("DeepSeek 请求失败: {e}"))?
                .into_json()
                .map_err(|e| e.to_string())?;
            let infos = resp
                .get("balance_infos")
                .and_then(|x| x.as_array())
                .ok_or("响应缺少 balance_infos")?;
            // Prefer CNY if present, otherwise first entry
            let chosen = infos
                .iter()
                .find(|x| x.get("currency").and_then(|c| c.as_str()) == Some("CNY"))
                .or_else(|| infos.first())
                .ok_or("余额列表为空")?;
            let cur = chosen.get("currency").and_then(|x| x.as_str()).unwrap_or("CNY").to_uppercase();
            let bal = parse_str_or_num(chosen.get("total_balance")).unwrap_or(0.0);
            let cny = if cur == "USD" { bal * usd_to_cny } else { bal };
            Ok((cur, round2(bal), round2(cny)))
        }
        "openrouter" => {
            let resp: Value = agent
                .get("https://openrouter.ai/api/v1/credits")
                .set("Authorization", &auth)
                .call()
                .map_err(|e| format!("OpenRouter 请求失败: {e}"))?
                .into_json()
                .map_err(|e| e.to_string())?;
            let data = resp.get("data").ok_or("响应缺少 data")?;
            let total = parse_str_or_num(data.get("total_credits")).unwrap_or(0.0);
            let usage = parse_str_or_num(data.get("total_usage")).unwrap_or(0.0);
            let rem = (total - usage).max(0.0);
            Ok(("USD".into(), round2(rem), round2(rem * usd_to_cny)))
        }
        "siliconflow" => {
            let resp: Value = agent
                .get("https://api.siliconflow.cn/v1/user/info")
                .set("Authorization", &auth)
                .call()
                .map_err(|e| format!("硅基流动请求失败: {e}"))?
                .into_json()
                .map_err(|e| e.to_string())?;
            let data = resp.get("data").ok_or("响应缺少 data")?;
            let bal = parse_str_or_num(data.get("totalBalance").or_else(|| data.get("balance"))).unwrap_or(0.0);
            Ok(("CNY".into(), round2(bal), round2(bal)))
        }
        "moonshot" => {
            let resp: Value = agent
                .get("https://api.moonshot.cn/v1/users/me/balance")
                .set("Authorization", &auth)
                .call()
                .map_err(|e| format!("Moonshot 请求失败: {e}"))?
                .into_json()
                .map_err(|e| e.to_string())?;
            let data = resp.get("data").ok_or("响应缺少 data")?;
            let bal = parse_str_or_num(data.get("available_balance")).unwrap_or(0.0);
            Ok(("CNY".into(), round2(bal), round2(bal)))
        }
        "newapi" | "oneapi" => {
            let root = base_url.trim().trim_end_matches('/');
            if root.is_empty() {
                return Err("请先配置中转站 Base URL".into());
            }
            let sub: Value = agent
                .get(&format!("{root}/v1/dashboard/billing/subscription"))
                .set("Authorization", &auth)
                .call()
                .map_err(|e| format!("中转站额度查询失败: {e}"))?
                .into_json()
                .map_err(|e| e.to_string())?;
            let limit_usd = parse_str_or_num(sub.get("hard_limit_usd")).unwrap_or(0.0);
            let usage_resp: Value = agent
                .get(&format!("{root}/v1/dashboard/billing/usage"))
                .set("Authorization", &auth)
                .call()
                .ok()
                .and_then(|r| r.into_json::<Value>().ok())
                .unwrap_or_else(|| json!({ "total_usage": 0.0 }));
            let used_usd = parse_str_or_num(usage_resp.get("total_usage")).unwrap_or(0.0) / 100.0;
            let rem = (limit_usd - used_usd).max(0.0);
            Ok(("USD".into(), round2(rem), round2(rem * usd_to_cny)))
        }
        other => Err(format!("暂不支持余额接口类型: {other}")),
    }
}

pub fn refresh_all_balances(
    secrets_path: &Path,
    cfg: &MonitorConfig,
    target_group_id: Option<&str>,
) -> HashMap<String, BalanceSnapshot> {
    let mut store = read_store(secrets_path);
    let Ok(agent) = build_http_agent() else {
        return load_cached_balances(secrets_path, cfg);
    };
    let now_str = Local::now().format("%H:%M:%S").to_string();

    for g in &cfg.groups {
        if let Some(tid) = target_group_id {
            if g.id != tid {
                continue;
            }
        }
        let Some(cipher) = store.keys.get(&g.id).cloned() else {
            continue;
        };
        let ptype = if g.balance_provider.is_empty() {
            g.id.as_str()
        } else {
            g.balance_provider.as_str()
        };
        let snap = match dpapi_decrypt(&cipher) {
            Ok(plain_key) => match fetch_single_balance(&agent, ptype, &g.balance_base_url, &plain_key, cfg.usd_to_cny) {
                Ok((cur, bal, cny)) => BalanceSnapshot {
                    configured: true,
                    available: true,
                    provider_type: ptype.to_string(),
                    currency: cur,
                    balance: bal,
                    balance_cny: cny,
                    updated_at: now_str.clone(),
                    error: String::new(),
                },
                Err(err) => BalanceSnapshot {
                    configured: true,
                    available: false,
                    provider_type: ptype.to_string(),
                    currency: g.currency.clone(),
                    balance: 0.0,
                    balance_cny: 0.0,
                    updated_at: now_str.clone(),
                    error: err,
                },
            },
            Err(err) => BalanceSnapshot {
                configured: true,
                available: false,
                provider_type: ptype.to_string(),
                currency: g.currency.clone(),
                balance: 0.0,
                balance_cny: 0.0,
                updated_at: now_str.clone(),
                error: err,
            },
        };
        store.cache.insert(g.id.clone(), snap);
    }

    let _ = save_store(secrets_path, &store);
    load_cached_balances(secrets_path, cfg)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BalanceBaseline {
    pub balance_cny: f64,
    pub estimated_cny: f64,
    pub set_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BalanceCalibration {
    pub baseline_balance_cny: f64,
    pub baseline_estimated_cny: f64,
    pub baseline_at: String,
    pub actual_spent_cny: f64,
    pub estimated_spent_cny: f64,
    pub diff_cny: f64,
    pub deviation_pct: f64,
    pub suggested_factor: f64,
    pub applied_factor: f64,
    pub needs_attention: bool,
}

fn read_baselines(cal_path: &Path) -> HashMap<String, BalanceBaseline> {
    fs::read_to_string(cal_path)
        .ok()
        .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok())
        .unwrap_or_default()
}

fn save_baselines(cal_path: &Path, map: &HashMap<String, BalanceBaseline>) -> Result<(), String> {
    let val = serde_json::to_value(map).map_err(|e| e.to_string())?;
    write_json_atomic(cal_path, &val)
}

pub fn reset_balance_baseline(cal_path: &Path, group_id: &str) -> Result<(), String> {
    let mut map = read_baselines(cal_path);
    map.remove(group_id);
    save_baselines(cal_path, &map)
}

pub fn apply_balance_calibration(config_path: &Path, group_id: &str, factor: f64) -> Result<(), String> {
    if !factor.is_finite() || factor < 0.25 || factor > 4.0 {
        return Err("校准系数需在 0.25 ~ 4.0 之间".into());
    }
    let raw_txt = fs::read_to_string(config_path).map_err(|e| format!("读取配置失败: {e}"))?;
    let mut current: Value =
        serde_json::from_str(raw_txt.trim_start_matches('\u{feff}')).map_err(|e| e.to_string())?;
    let Some(groups) = current.get_mut("groups").and_then(|x| x.as_array_mut()) else {
        return Err("配置缺少 groups".into());
    };
    let Some(target) = groups
        .iter_mut()
        .find(|g| g.get("id").and_then(|x| x.as_str()) == Some(group_id))
    else {
        return Err(format!("未找到供应商分组: {group_id}"));
    };
    let rounded = (factor * 1000.0).round() / 1000.0;
    target["calibrationFactor"] = json!(rounded);
    write_json_atomic(config_path, &current)
}

pub fn compute_balance_calibrations(
    cal_path: &Path,
    cfg: &MonitorConfig,
    balances: &HashMap<String, BalanceSnapshot>,
    group_total_cny: &HashMap<String, f64>,
) -> HashMap<String, BalanceCalibration> {
    let mut baselines = read_baselines(cal_path);
    let mut changed = false;
    let mut out = HashMap::new();
    let now_str = Local::now().format("%Y-%m-%d %H:%M").to_string();

    for g in &cfg.groups {
        let Some(bal) = balances.get(&g.id) else {
            continue;
        };
        if !bal.available {
            continue;
        }
        let cur_bal = bal.balance_cny;
        let cur_est = group_total_cny.get(&g.id).copied().unwrap_or(0.0);

        let entry = baselines.entry(g.id.clone()).or_insert_with(|| {
            changed = true;
            BalanceBaseline {
                balance_cny: cur_bal,
                estimated_cny: cur_est,
                set_at: now_str.clone(),
            }
        });
        // If user recharged (current balance jumped above baseline), auto-reset baseline cleanly
        if cur_bal > entry.balance_cny + 0.5 {
            entry.balance_cny = cur_bal;
            entry.estimated_cny = cur_est;
            entry.set_at = now_str.clone();
            changed = true;
        }

        let actual_spent = (entry.balance_cny - cur_bal).max(0.0);
        let est_spent = (cur_est - entry.estimated_cny).max(0.0);
        let diff = est_spent - actual_spent;
        let dev_pct = if actual_spent > 0.05 {
            ((diff / actual_spent) * 1000.0).round() / 10.0
        } else {
            0.0
        };
        let suggested = if actual_spent > 0.2 && est_spent > 0.05 {
            let raw_factor = (actual_spent / est_spent) * g.calibration_factor.max(0.25);
            ((raw_factor.clamp(0.25, 4.0)) * 1000.0).round() / 1000.0
        } else {
            g.calibration_factor
        };
        let needs_attention = actual_spent >= 1.0 && dev_pct.abs() >= 10.0;

        out.insert(
            g.id.clone(),
            BalanceCalibration {
                baseline_balance_cny: round2(entry.balance_cny),
                baseline_estimated_cny: round2(entry.estimated_cny),
                baseline_at: entry.set_at.clone(),
                actual_spent_cny: round2(actual_spent),
                estimated_spent_cny: round2(est_spent),
                diff_cny: round2(diff),
                deviation_pct: dev_pct,
                suggested_factor: suggested,
                applied_factor: g.calibration_factor,
                needs_attention,
            },
        );
    }

    if changed {
        let _ = save_baselines(cal_path, &baselines);
    }
    out
}
