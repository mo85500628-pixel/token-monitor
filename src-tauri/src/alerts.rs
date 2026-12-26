use crate::config::write_json_atomic;
use crate::platform::{protect_secret, unprotect_secret};
use chrono::Local;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const MASK_PLACEHOLDER: &str = "••••••••";
const MAX_RECENT_DELIVERIES: usize = 20;

fn default_provider() -> String {
    "feishu".into()
}

fn default_cooldown() -> u64 {
    300
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebhookAlertConfig {
    #[serde(default)]
    pub enabled: bool,
    /// "feishu" | "dingtalk" | "wecom" | "generic"
    #[serde(default = "default_provider")]
    pub provider: String,
    /// Incoming plaintext only; cleared before persisting to disk.
    #[serde(default)]
    pub webhook_url: String,
    #[serde(default)]
    pub webhook_url_enc: String,
    #[serde(default)]
    pub webhook_url_preview: String,
    #[serde(default = "default_cooldown")]
    pub cooldown_secs: u64,
    #[serde(default = "default_true")]
    pub on_budget_anomaly: bool,
    #[serde(default = "default_true")]
    pub on_context_stoploss: bool,
    #[serde(default = "default_true")]
    pub on_gateway_breaker: bool,
    #[serde(default, skip_serializing)]
    pub clear_url: bool,
}

impl Default for WebhookAlertConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: default_provider(),
            webhook_url: String::new(),
            webhook_url_enc: String::new(),
            webhook_url_preview: String::new(),
            cooldown_secs: default_cooldown(),
            on_budget_anomaly: true,
            on_context_stoploss: true,
            on_gateway_breaker: true,
            clear_url: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlertDeliveryRecord {
    pub timestamp_ms: i64,
    pub category: String,
    pub provider: String,
    pub title: String,
    pub ok: bool,
    pub status: u16,
    pub error: String,
}

#[derive(Default)]
struct AlertRuntimeState {
    last_sent: HashMap<String, i64>,
    recent_deliveries: VecDeque<AlertDeliveryRecord>,
}

pub struct AlertDispatcher {
    app_dir: PathBuf,
    config: Arc<Mutex<WebhookAlertConfig>>,
    state: Arc<Mutex<AlertRuntimeState>>,
}

pub fn alerts_config_path(app_dir: &Path) -> PathBuf {
    app_dir.join("data").join("alerts-config.json")
}

pub fn load_alerts_config(app_dir: &Path) -> WebhookAlertConfig {
    let p = alerts_config_path(app_dir);
    fs::read_to_string(&p)
        .ok()
        .and_then(|s| serde_json::from_str::<WebhookAlertConfig>(s.trim_start_matches('\u{feff}')).ok())
        .unwrap_or_default()
}

fn save_alerts_config_file(app_dir: &Path, cfg: &WebhookAlertConfig) -> Result<(), String> {
    let p = alerts_config_path(app_dir);
    if let Some(parent) = p.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let val = serde_json::to_value(cfg).map_err(|e| e.to_string())?;
    write_json_atomic(&p, &val)
}

fn normalize_provider(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "dingtalk" => "dingtalk".into(),
        "wecom" => "wecom".into(),
        "generic" => "generic".into(),
        _ => "feishu".into(),
    }
}

fn is_valid_http_url(url: &str) -> bool {
    let u = url.trim().to_ascii_lowercase();
    u.starts_with("http://") || u.starts_with("https://")
}

fn is_local_url(url: &str) -> bool {
    let u = url.trim().to_ascii_lowercase();
    u.starts_with("http://127.0.0.1")
        || u.starts_with("http://localhost")
        || u.starts_with("http://[::1]")
        || u.starts_with("https://127.0.0.1")
        || u.starts_with("https://localhost")
        || u.starts_with("https://[::1]")
}

fn mask_webhook_url(url: &str) -> String {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Some(scheme_pos) = trimmed.find("://") {
        let after_scheme = &trimmed[scheme_pos + 3..];
        let host_end = after_scheme.find('/').unwrap_or(after_scheme.len());
        let prefix = &trimmed[..scheme_pos + 3 + host_end];
        let tail: String = if trimmed.chars().count() > prefix.chars().count() + 6 {
            let chars: Vec<char> = trimmed.chars().collect();
            chars[chars.len().saturating_sub(4)..].iter().collect()
        } else {
            String::new()
        };
        if tail.is_empty() {
            format!("{prefix}/****")
        } else {
            format!("{prefix}/...{tail}")
        }
    } else {
        "****".into()
    }
}

pub fn build_webhook_payload(
    provider: &str,
    title: &str,
    message: &str,
    level: &str,
    meta: &Value,
) -> Value {
    let text = format!("[Token Monitor] {title}\n{message}");
    match provider.trim().to_ascii_lowercase().as_str() {
        "feishu" => json!({
            "msg_type": "text",
            "content": { "text": text }
        }),
        "dingtalk" => json!({
            "msgtype": "text",
            "text": { "content": text }
        }),
        "wecom" => json!({
            "msgtype": "text",
            "text": { "content": text }
        }),
        _ => json!({
            "source": "token-monitor",
            "version": crate::APP_VERSION,
            "level": level,
            "title": title,
            "message": message,
            "timestampMs": Local::now().timestamp_millis(),
            "meta": meta,
        }),
    }
}

fn build_agent(url: &str) -> ureq::Agent {
    if is_local_url(url) {
        ureq::AgentBuilder::new()
            .try_proxy_from_env(false)
            .timeout(Duration::from_secs(8))
            .build()
    } else {
        ureq::AgentBuilder::new()
            .try_proxy_from_env(true)
            .timeout(Duration::from_secs(8))
            .build()
    }
}

fn post_webhook(url: &str, payload: &Value) -> (bool, u16, String) {
    let agent = build_agent(url);
    match agent
        .post(url)
        .set("Content-Type", "application/json")
        .send_json(payload)
    {
        Ok(resp) => {
            let status = resp.status();
            let ok = (200..300).contains(&status);
            let err = if ok {
                String::new()
            } else {
                format!("HTTP {status}")
            };
            (ok, status, err)
        }
        Err(ureq::Error::Status(code, resp)) => {
            let body = resp.into_string().unwrap_or_default();
            let short: String = body.trim().chars().take(160).collect();
            let err = if short.is_empty() {
                format!("HTTP {code}")
            } else {
                format!("HTTP {code}: {short}")
            };
            (false, code, err)
        }
        Err(ureq::Error::Transport(t)) => (false, 0, format!("网络请求失败: {t}")),
    }
}

fn push_delivery(state: &Arc<Mutex<AlertRuntimeState>>, rec: AlertDeliveryRecord) {
    if let Ok(mut st) = state.lock() {
        st.recent_deliveries.push_back(rec);
        while st.recent_deliveries.len() > MAX_RECENT_DELIVERIES {
            st.recent_deliveries.pop_front();
        }
    }
}

impl AlertDispatcher {
    pub fn new(app_dir: PathBuf) -> Self {
        let cfg = load_alerts_config(&app_dir);
        Self {
            app_dir,
            config: Arc::new(Mutex::new(cfg)),
            state: Arc::new(Mutex::new(AlertRuntimeState::default())),
        }
    }

    pub fn get_config_sanitized(&self) -> Value {
        let cfg = self.config.lock().map(|g| g.clone()).unwrap_or_default();
        let deliveries: Vec<AlertDeliveryRecord> = self
            .state
            .lock()
            .map(|st| st.recent_deliveries.iter().rev().cloned().collect())
            .unwrap_or_default();
        json!({
            "ok": true,
            "enabled": cfg.enabled,
            "provider": normalize_provider(&cfg.provider),
            "hasWebhookUrl": !cfg.webhook_url_enc.is_empty(),
            "webhookUrlPreview": cfg.webhook_url_preview,
            "cooldownSecs": cfg.cooldown_secs,
            "onBudgetAnomaly": cfg.on_budget_anomaly,
            "onContextStoploss": cfg.on_context_stoploss,
            "onGatewayBreaker": cfg.on_gateway_breaker,
            "recentDeliveries": deliveries,
        })
    }

    pub fn save_config(&self, mut next: WebhookAlertConfig) -> Result<Value, String> {
        let prev = self.config.lock().map(|g| g.clone()).unwrap_or_default();
        next.provider = normalize_provider(&next.provider);
        next.cooldown_secs = next.cooldown_secs.min(86_400);

        let incoming = next.webhook_url.trim().to_string();
        if next.clear_url {
            next.webhook_url_enc.clear();
            next.webhook_url_preview.clear();
        } else if !incoming.is_empty() && incoming != MASK_PLACEHOLDER {
            if !is_valid_http_url(&incoming) {
                return Err("Webhook URL 必须以 http:// 或 https:// 开头".into());
            }
            next.webhook_url_enc = protect_secret(&incoming)?;
            next.webhook_url_preview = mask_webhook_url(&incoming);
        } else {
            next.webhook_url_enc = prev.webhook_url_enc;
            next.webhook_url_preview = prev.webhook_url_preview;
        }
        next.webhook_url.clear();
        next.clear_url = false;

        save_alerts_config_file(&self.app_dir, &next)?;
        if let Ok(mut g) = self.config.lock() {
            *g = next;
        }
        Ok(self.get_config_sanitized())
    }

    pub fn dispatch_async(
        &self,
        category: &str,
        signature: &str,
        title: String,
        message: String,
        level: &str,
        meta: Value,
    ) -> bool {
        let cfg = match self.config.lock() {
            Ok(g) => g.clone(),
            Err(_) => return false,
        };
        if !cfg.enabled || cfg.webhook_url_enc.is_empty() {
            return false;
        }
        let allowed = match category {
            "budget_anomaly" => cfg.on_budget_anomaly,
            "context_stoploss" => cfg.on_context_stoploss,
            "gateway_breaker" => cfg.on_gateway_breaker,
            _ => true,
        };
        if !allowed {
            return false;
        }

        let now_ms = Local::now().timestamp_millis();
        let cooldown_ms = (cfg.cooldown_secs as i64).saturating_mul(1000);
        {
            let Ok(mut st) = self.state.lock() else {
                return false;
            };
            if cooldown_ms > 0 {
                if let Some(&prev_ms) = st.last_sent.get(signature) {
                    if now_ms.saturating_sub(prev_ms) < cooldown_ms {
                        return false;
                    }
                }
            }
            st.last_sent.insert(signature.to_string(), now_ms);
        }

        let Ok(url) = unprotect_secret(&cfg.webhook_url_enc) else {
            push_delivery(
                &self.state,
                AlertDeliveryRecord {
                    timestamp_ms: now_ms,
                    category: category.to_string(),
                    provider: normalize_provider(&cfg.provider),
                    title,
                    ok: false,
                    status: 0,
                    error: "无法解密已保存的 Webhook URL".into(),
                },
            );
            return false;
        };
        if !is_valid_http_url(&url) {
            return false;
        }

        let provider = normalize_provider(&cfg.provider);
        let payload = build_webhook_payload(&provider, &title, &message, level, &meta);
        let cat = category.to_string();
        let state_arc = self.state.clone();
        thread::spawn(move || {
            let (ok, status, error) = post_webhook(&url, &payload);
            push_delivery(
                &state_arc,
                AlertDeliveryRecord {
                    timestamp_ms: Local::now().timestamp_millis(),
                    category: cat,
                    provider,
                    title,
                    ok,
                    status,
                    error,
                },
            );
        });
        true
    }

    pub fn send_test(&self, override_cfg: Option<WebhookAlertConfig>) -> Value {
        let saved = self.config.lock().map(|g| g.clone()).unwrap_or_default();
        let provider = override_cfg
            .as_ref()
            .map(|c| normalize_provider(&c.provider))
            .unwrap_or_else(|| normalize_provider(&saved.provider));

        let url = if let Some(ref ov) = override_cfg {
            let raw = ov.webhook_url.trim();
            if !raw.is_empty() && raw != MASK_PLACEHOLDER {
                raw.to_string()
            } else if !saved.webhook_url_enc.is_empty() {
                match unprotect_secret(&saved.webhook_url_enc) {
                    Ok(u) => u,
                    Err(e) => {
                        return json!({
                            "ok": false,
                            "status": 0,
                            "provider": provider,
                            "latencyMs": 0,
                            "error": format!("解密已保存 URL 失败: {e}"),
                        });
                    }
                }
            } else {
                String::new()
            }
        } else if !saved.webhook_url_enc.is_empty() {
            match unprotect_secret(&saved.webhook_url_enc) {
                Ok(u) => u,
                Err(e) => {
                    return json!({
                        "ok": false,
                        "status": 0,
                        "provider": provider,
                        "latencyMs": 0,
                        "error": format!("解密已保存 URL 失败: {e}"),
                    });
                }
            }
        } else {
            String::new()
        };

        if !is_valid_http_url(&url) {
            return json!({
                "ok": false,
                "status": 0,
                "provider": provider,
                "latencyMs": 0,
                "error": "请填写有效的 http:// 或 https:// Webhook URL",
            });
        }

        let title = "测试告警";
        let message = "Webhook 外部告警通道连接正常";
        let payload = build_webhook_payload(
            &provider,
            title,
            message,
            "info",
            &json!({ "test": true }),
        );
        let t0 = Instant::now();
        let (ok, status, error) = post_webhook(&url, &payload);
        let latency_ms = t0.elapsed().as_millis() as u64;

        push_delivery(
            &self.state,
            AlertDeliveryRecord {
                timestamp_ms: Local::now().timestamp_millis(),
                category: "test".into(),
                provider: provider.clone(),
                title: title.into(),
                ok,
                status,
                error: error.clone(),
            },
        );

        json!({
            "ok": ok,
            "status": status,
            "provider": provider,
            "latencyMs": latency_ms,
            "error": error,
        })
    }
}
