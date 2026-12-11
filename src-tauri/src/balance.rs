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

#[cfg(target_os = "windows")]
mod dpapi {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    pub fn encrypt(plain: &str) -> Result<String, String> {
        let mut bytes = plain.as_bytes().to_vec();
        if bytes.is_empty() {
            return Ok(String::new());
        }
        let in_blob = CRYPT_INTEGER_BLOB {
            cbData: bytes.len() as u32,
            pbData: bytes.as_mut_ptr(),
        };
        let mut out_blob = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: null_mut(),
        };
        let ok = unsafe {
            CryptProtectData(
                &in_blob,
                null(),
                null(),
                null_mut(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out_blob,
            )
        };
        if ok == 0 || out_blob.pbData.is_null() {
            return Err("DPAPI 加密失败".into());
        }
        let slice = unsafe { std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize) };
        let encoded = format!("dpapi:{}", hex::encode(slice));
        unsafe {
            LocalFree(out_blob.pbData as _);
        }
        Ok(encoded)
    }

    pub fn decrypt(cipher: &str) -> Result<String, String> {
        let Some(hex_part) = cipher.strip_prefix("dpapi:") else {
            return Err("密文格式无效".into());
        };
        let mut raw = hex::decode(hex_part).map_err(|e| e.to_string())?;
        if raw.is_empty() {
            return Ok(String::new());
        }
        let in_blob = CRYPT_INTEGER_BLOB {
            cbData: raw.len() as u32,
            pbData: raw.as_mut_ptr(),
        };
        let mut out_blob = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: null_mut(),
        };
        let ok = unsafe {
            CryptUnprotectData(
                &in_blob,
                null_mut(),
                null(),
                null_mut(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out_blob,
            )
        };
        if ok == 0 || out_blob.pbData.is_null() {
            return Err("DPAPI 解密失败".into());
        }
        let slice = unsafe { std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize) };
        let plain = String::from_utf8_lossy(slice).to_string();
        unsafe {
            LocalFree(out_blob.pbData as _);
        }
        Ok(plain)
    }
}

#[cfg(not(target_os = "windows"))]
mod dpapi {
    pub fn encrypt(plain: &str) -> Result<String, String> {
        Ok(format!("hex:{}", hex::encode(plain.as_bytes())))
    }
    pub fn decrypt(cipher: &str) -> Result<String, String> {
        let hex_part = cipher.strip_prefix("hex:").ok_or("invalid")?;
        let bytes = hex::decode(hex_part).map_err(|e| e.to_string())?;
        Ok(String::from_utf8_lossy(&bytes).to_string())
    }
}

pub use dpapi::{decrypt as dpapi_decrypt, encrypt as dpapi_encrypt};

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

fn build_http_agent() -> Result<ureq::Agent, String> {
    let tls = native_tls::TlsConnector::new().map_err(|e| e.to_string())?;
    Ok(ureq::AgentBuilder::new()
        .tls_connector(std::sync::Arc::new(tls))
        .timeout_connect(Duration::from_secs(5))
        .timeout_read(Duration::from_secs(8))
        .build())
}

fn fetch_single_balance(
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
