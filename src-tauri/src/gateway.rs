use crate::alerts::AlertDispatcher;
use crate::config::{write_json_atomic, MonitorConfig};
use crate::finops_shield::{
    apply_cache_guard, apply_local_offload, derive_session_id, detect_offload_reread_call_ids,
    matches_aux_intent, offload_dir, FinOpsShieldConfig, OffloadReplayStore, SessionPrefixState,
};
use crate::platform::{protect_secret, unprotect_secret};
use crate::pricing::{calculate_pricing, get_record_group, round2};
use chrono::{Local, TimeZone};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GatewayUpstream {
    pub id: String,
    pub name: String,
    /// "openai" | "anthropic" | "gemini"
    #[serde(default = "default_protocol")]
    pub protocol: String,
    pub base_url: String,
    /// Plaintext when coming from UI save; cleared once encrypted into `api_key_enc`
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub api_key_enc: String,
    /// Optional model prefix or substring filter (empty = match all for protocol)
    #[serde(default)]
    pub model_match: String,
    #[serde(default = "default_priority")]
    pub priority: i32,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CircuitBreakerConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Max estimated CNY cost per session before blocking (0 = unlimited)
    #[serde(default = "default_session_cap")]
    pub max_session_cost_cny: f64,
    /// Max estimated CNY cost per day across gateway (0 = unlimited)
    #[serde(default = "default_daily_cap")]
    pub max_daily_cost_cny: f64,
    /// Block if same session sends identical prompt fingerprint >= N times within 60s (0 = disabled)
    #[serde(default = "default_repeat_limit")]
    pub max_repeat_requests: usize,
    /// Block if estimated prompt tokens exceed threshold (0 = unlimited)
    #[serde(default)]
    pub max_context_tokens: i64,
}

impl Default for CircuitBreakerConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_session_cost_cny: 50.0,
            max_daily_cost_cny: 200.0,
            max_repeat_requests: 5,
            max_context_tokens: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoRoutingConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Rewrite short prompts (total message chars <= threshold) to `short_prompt_target_model`
    #[serde(default = "default_short_chars")]
    pub short_prompt_max_chars: usize,
    #[serde(default)]
    pub short_prompt_target_model: String,
    /// Automatically failover to next priority upstream on HTTP 429 or 5xx
    #[serde(default = "default_true")]
    pub failover_on_429_5xx: bool,
    /// Automatically downgrade matching models when daily gateway cost reaches threshold % of budget
    #[serde(default)]
    pub budget_downgrade_enabled: bool,
    #[serde(default = "default_budget_downgrade_pct")]
    pub budget_downgrade_threshold_pct: f64,
    #[serde(default)]
    pub budget_downgrade_target_model: String,
    /// Comma-separated model substrings to downgrade (empty = all models except target)
    #[serde(default)]
    pub budget_downgrade_source_match: String,
}

impl Default for AutoRoutingConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            short_prompt_max_chars: 400,
            short_prompt_target_model: String::new(),
            failover_on_429_5xx: true,
            budget_downgrade_enabled: false,
            budget_downgrade_threshold_pct: default_budget_downgrade_pct(),
            budget_downgrade_target_model: String::new(),
            budget_downgrade_source_match: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GatewayConfig {
    #[serde(default)]
    pub auto_start: bool,
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    pub upstreams: Vec<GatewayUpstream>,
    #[serde(default)]
    pub circuit_breaker: CircuitBreakerConfig,
    #[serde(default)]
    pub auto_routing: AutoRoutingConfig,
    #[serde(default)]
    pub shield: FinOpsShieldConfig,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            auto_start: false,
            host: default_host(),
            port: default_port(),
            upstreams: Vec::new(),
            circuit_breaker: CircuitBreakerConfig::default(),
            auto_routing: AutoRoutingConfig::default(),
            shield: FinOpsShieldConfig::default(),
        }
    }
}

fn default_true() -> bool {
    true
}
fn default_protocol() -> String {
    "openai".into()
}
fn default_priority() -> i32 {
    10
}
fn default_session_cap() -> f64 {
    50.0
}
fn default_daily_cap() -> f64 {
    200.0
}
fn default_repeat_limit() -> usize {
    5
}
fn default_short_chars() -> usize {
    400
}
fn default_budget_downgrade_pct() -> f64 {
    80.0
}
fn default_host() -> String {
    "127.0.0.1".into()
}
fn default_port() -> u16 {
    8641
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GatewayEvent {
    pub id: String,
    pub timestamp_ms: i64,
    pub tool: String,
    pub protocol: String,
    pub upstream: String,
    pub model: String,
    pub routed_from: String,
    pub session: String,
    pub project: String,
    pub status: u16,
    pub ttft_ms: u64,
    pub latency_ms: u64,
    pub tps: f64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub reasoning_tokens: i64,
    pub cost_cny: f64,
    pub failover_used: bool,
    pub blocked: bool,
    pub block_reason: String,
    #[serde(default)]
    pub route_reason: String,
    #[serde(default)]
    pub saved_cost_cny: f64,
    #[serde(default)]
    pub tokens_saved_offload: i64,
    #[serde(default)]
    pub offload_fresh_tokens_saved: i64,
    #[serde(default)]
    pub offload_replay_tokens_saved: i64,
    #[serde(default)]
    pub offload_savings_cny: f64,
    #[serde(default)]
    pub offload_fresh_savings_cny: f64,
    #[serde(default)]
    pub offload_replay_savings_cny: f64,
    #[serde(default)]
    pub offload_replayed_count: u32,
    #[serde(default)]
    pub offload_reread_count: u32,
    #[serde(default)]
    pub tools_checked: bool,
    #[serde(default)]
    pub tools_stabilized: bool,
    #[serde(default)]
    pub offload_details: Vec<String>,
    #[serde(default)]
    pub cache_drift_detected: bool,
    #[serde(default)]
    pub cache_drift_reason: String,
    #[serde(default)]
    pub cache_breakpoints_injected: u32,
}

#[derive(Default)]
struct ChannelModelStats {
    requests: u64,
    success_count: u64,
    error_429_5xx_count: u64,
    ttft_samples: VecDeque<u64>,
    tps_samples: VecDeque<f64>,
    total_tokens: i64,
    total_cost_cny: f64,
}

const SESSION_TRACK_MAX: usize = 2000;
const GATEWAY_LOG_MAX_BYTES: u64 = 20 * 1024 * 1024;
const SEEN_REREAD_MAX: usize = 2048;

#[derive(Default)]
struct GatewayRuntimeState {
    total_requests: u64,
    blocked_requests: u64,
    failover_count: u64,
    auto_routed_count: u64,
    budget_downgraded_count: u64,
    aux_routed_count: u64,
    estimated_savings_cny: f64,
    offload_count: u64,
    offload_replayed_count: u64,
    offload_reread_count: u64,
    offload_tokens_saved: i64,
    offload_fresh_tokens_saved: i64,
    offload_replay_tokens_saved: i64,
    offload_savings_cny: f64,
    offload_fresh_savings_cny: f64,
    offload_replay_savings_cny: f64,
    cache_stabilized_count: u64,
    tools_checked_count: u64,
    tools_stabilized_count: u64,
    anthropic_breakpoints_count: u64,
    cache_drift_count: u64,
    drift_system_count: u64,
    drift_tools_count: u64,
    drift_history_count: u64,
    seen_reread_call_ids: HashSet<String>,
    seen_reread_order: VecDeque<String>,
    prefix_tracker: HashMap<String, SessionPrefixState>,
    error_429_5xx_count: u64,
    total_cost_cny: f64,
    session_cost_cny: HashMap<String, f64>,
    daily_cost_cny: HashMap<String, f64>,
    recent_fingerprints: HashMap<String, VecDeque<(i64, String)>>,
    recent_events: VecDeque<GatewayEvent>,
    ttft_samples: VecDeque<u64>,
    tps_samples: VecDeque<f64>,
    channel_model_stats: HashMap<(String, String), ChannelModelStats>,
}

fn hydrate_today_state(app_dir: &Path) -> GatewayRuntimeState {
    let mut st = GatewayRuntimeState::default();
    let log_path = app_dir.join("data").join("gateway-events.jsonl");
    let today = Local::now().format("%Y-%m-%d").to_string();
    if let Ok(content) = fs::read_to_string(&log_path) {
        for line in content.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(ev) = serde_json::from_str::<GatewayEvent>(trimmed) {
                let ev_day = Local
                    .timestamp_millis_opt(ev.timestamp_ms)
                    .single()
                    .map(|dt| dt.format("%Y-%m-%d").to_string())
                    .unwrap_or_default();
                if ev_day == today {
                    apply_event_to_state(&mut st, &ev, &ev_day);
                }
            }
        }
    }
    st
}

pub struct GatewayHandle {
    pub app_dir: PathBuf,
    running: Arc<AtomicBool>,
    config: Arc<Mutex<GatewayConfig>>,
    monitor_cfg: Arc<Mutex<Option<MonitorConfig>>>,
    alerts: Arc<Mutex<Option<Arc<AlertDispatcher>>>>,
    replay_store: Arc<Mutex<OffloadReplayStore>>,
    state: Arc<Mutex<GatewayRuntimeState>>,
    bound_addr: Arc<Mutex<String>>,
}

impl GatewayHandle {
    pub fn new(app_dir: PathBuf, mon_cfg: Option<MonitorConfig>) -> Self {
        let gw_cfg = load_gateway_config(&app_dir);
        let replay = OffloadReplayStore::load(&offload_dir(&app_dir));
        let initial_state = hydrate_today_state(&app_dir);
        Self {
            app_dir,
            running: Arc::new(AtomicBool::new(false)),
            config: Arc::new(Mutex::new(gw_cfg)),
            monitor_cfg: Arc::new(Mutex::new(mon_cfg)),
            alerts: Arc::new(Mutex::new(None)),
            replay_store: Arc::new(Mutex::new(replay)),
            state: Arc::new(Mutex::new(initial_state)),
            bound_addr: Arc::new(Mutex::new(String::new())),
        }
    }

    pub fn clear_offload_replay(&self) {
        if let Ok(mut r) = self.replay_store.lock() {
            r.clear();
        }
    }

    pub fn set_alert_dispatcher(&self, dispatcher: Arc<AlertDispatcher>) {
        if let Ok(mut g) = self.alerts.lock() {
            *g = Some(dispatcher);
        }
    }

    pub fn update_monitor_config(&self, cfg: MonitorConfig) {
        if let Ok(mut g) = self.monitor_cfg.lock() {
            *g = Some(cfg);
        }
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    pub fn get_config_sanitized(&self) -> Value {
        let cfg = self.config.lock().map(|g| g.clone()).unwrap_or_default();
        sanitize_gateway_config(&cfg)
    }

    pub fn save_config(&self, mut next: GatewayConfig) -> Result<Value, String> {
        let prev = self.config.lock().map(|g| g.clone()).unwrap_or_default();
        let prev_map: HashMap<String, String> = prev
            .upstreams
            .into_iter()
            .map(|u| (u.id, u.api_key_enc))
            .collect();

        if next.host.trim().is_empty() {
            next.host = "127.0.0.1".into();
        }
        if next.port == 0 {
            next.port = 8641;
        }
        next.auto_routing.budget_downgrade_threshold_pct = next
            .auto_routing
            .budget_downgrade_threshold_pct
            .clamp(1.0, 100.0);
        for (idx, u) in next.upstreams.iter_mut().enumerate() {
            if u.id.trim().is_empty() {
                u.id = format!("up-{}", idx + 1);
            }
            u.base_url = u.base_url.trim().trim_end_matches('/').to_string();
            let plain = u.api_key.trim().to_string();
            if !plain.is_empty() && plain != "••••••••" {
                u.api_key_enc = protect_secret(&plain)?;
            } else if u.api_key_enc.is_empty() {
                if let Some(old_enc) = prev_map.get(&u.id) {
                    u.api_key_enc = old_enc.clone();
                }
            }
            u.api_key.clear();
        }
        save_gateway_config_file(&self.app_dir, &next)?;
        if let Ok(mut g) = self.config.lock() {
            *g = next.clone();
        }
        Ok(sanitize_gateway_config(&next))
    }

    pub fn reset_circuit_breaker(&self) {
        if let Ok(mut st) = self.state.lock() {
            st.session_cost_cny.clear();
            st.recent_fingerprints.clear();
        }
    }

    pub fn start(&self) -> Result<String, String> {
        if self.running.load(Ordering::SeqCst) {
            let addr = self.bound_addr.lock().map(|g| g.clone()).unwrap_or_default();
            return Ok(addr);
        }
        let (host, port) = {
            let g = self.config.lock().map_err(|_| "锁繁忙".to_string())?;
            (g.host.clone(), g.port)
        };
        let bind_str = format!("{host}:{port}");
        let listener = TcpListener::bind(&bind_str)
            .map_err(|e| format!("无法绑定本地网关地址 {bind_str}: {e}"))?;
        let actual_addr = listener
            .local_addr()
            .map(|a| a.to_string())
            .unwrap_or(bind_str);
        let _ = listener.set_nonblocking(true);

        self.running.store(true, Ordering::SeqCst);
        if let Ok(mut a) = self.bound_addr.lock() {
            *a = actual_addr.clone();
        }

        let running = self.running.clone();
        let config = self.config.clone();
        let monitor_cfg = self.monitor_cfg.clone();
        let alerts_arc = self.alerts.clone();
        let replay_arc = self.replay_store.clone();
        let state = self.state.clone();
        let bound_addr_arc = self.bound_addr.clone();
        let app_dir = self.app_dir.clone();
        let log_path = self.app_dir.join("data").join("gateway-events.jsonl");

        thread::spawn(move || {
            while running.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _peer)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_nodelay(true);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(120)));
                        let cfg_arc = config.clone();
                        let mon_arc = monitor_cfg.clone();
                        let al_arc = alerts_arc.clone();
                        let rp_arc = replay_arc.clone();
                        let st_arc = state.clone();
                        let ba_arc = bound_addr_arc.clone();
                        let ad = app_dir.clone();
                        let lp = log_path.clone();
                        thread::spawn(move || {
                            handle_connection(stream, cfg_arc, mon_arc, al_arc, rp_arc, st_arc, ba_arc, ad, lp);
                        });
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(25));
                    }
                    Err(_) => {
                        thread::sleep(Duration::from_millis(50));
                    }
                }
            }
        });

        Ok(actual_addr)
    }

    pub fn stop(&self) {
        self.running.store(false, Ordering::SeqCst);
        if let Ok(mut a) = self.bound_addr.lock() {
            a.clear();
        }
    }

    pub fn probe_upstream(&self, upstream: GatewayUpstream) -> Value {
        let base = upstream.base_url.trim().trim_end_matches('/').to_string();
        if !base.to_ascii_lowercase().starts_with("http://")
            && !base.to_ascii_lowercase().starts_with("https://")
        {
            return json!({
                "ok": false,
                "reachable": false,
                "id": upstream.id,
                "name": upstream.name,
                "protocol": upstream.protocol,
                "status": 0,
                "latencyMs": 0,
                "modelCount": 0,
                "error": "Base URL 必须以 http:// 或 https:// 开头",
            });
        }

        let resolved_key = {
            let plain = upstream.api_key.trim();
            if !plain.is_empty() && plain != "••••••••" {
                plain.to_string()
            } else {
                let saved_enc = self
                    .config
                    .lock()
                    .ok()
                    .and_then(|g| {
                        g.upstreams
                            .iter()
                            .find(|u| !upstream.id.is_empty() && u.id == upstream.id)
                            .map(|u| u.api_key_enc.clone())
                    })
                    .unwrap_or_else(|| upstream.api_key_enc.clone());
                if !saved_enc.is_empty() {
                    unprotect_secret(&saved_enc).unwrap_or_default()
                } else {
                    String::new()
                }
            }
        };

        let proto = upstream.protocol.trim().to_ascii_lowercase();
        let probe_path = if proto == "gemini" {
            "/v1beta/models"
        } else {
            "/v1/models"
        };
        let target_url = build_upstream_url(&base, probe_path);
        let is_local = is_local_url(&target_url);
        let agent = build_gateway_agent(is_local, 8);
        let mut req = agent.get(&target_url);
        if !resolved_key.is_empty() {
            if proto == "anthropic" {
                req = req
                    .set("x-api-key", &resolved_key)
                    .set("anthropic-version", "2023-06-01");
            } else if proto == "gemini" {
                req = req.set("x-goog-api-key", &resolved_key);
            } else {
                req = req.set("authorization", &format!("Bearer {resolved_key}"));
            }
        } else if proto == "anthropic" {
            req = req.set("anthropic-version", "2023-06-01");
        }

        let t0 = Instant::now();
        match req.call() {
            Ok(resp) => {
                let status = resp.status();
                let latency_ms = t0.elapsed().as_millis() as u64;
                let body_val = resp.into_json::<Value>().unwrap_or(Value::Null);
                let model_count = body_val
                    .get("data")
                    .and_then(|x| x.as_array())
                    .map(|a| a.len())
                    .or_else(|| {
                        body_val
                            .get("models")
                            .and_then(|x| x.as_array())
                            .map(|a| a.len())
                    })
                    .unwrap_or(0);
                json!({
                    "ok": true,
                    "reachable": true,
                    "id": upstream.id,
                    "name": upstream.name,
                    "protocol": upstream.protocol,
                    "status": status,
                    "latencyMs": latency_ms,
                    "modelCount": model_count,
                    "probeUrl": target_url,
                })
            }
            Err(ureq::Error::Status(code, _resp)) => {
                let latency_ms = t0.elapsed().as_millis() as u64;
                if code == 401 || code == 403 {
                    json!({
                        "ok": false,
                        "reachable": true,
                        "authError": true,
                        "id": upstream.id,
                        "name": upstream.name,
                        "protocol": upstream.protocol,
                        "status": code,
                        "latencyMs": latency_ms,
                        "modelCount": 0,
                        "probeUrl": target_url,
                        "error": format!("鉴权失败 (HTTP {code})，请检查 API Key"),
                    })
                } else if code == 404 || code == 405 {
                    json!({
                        "ok": true,
                        "reachable": true,
                        "id": upstream.id,
                        "name": upstream.name,
                        "protocol": upstream.protocol,
                        "status": code,
                        "latencyMs": latency_ms,
                        "modelCount": 0,
                        "probeUrl": target_url,
                        "note": "服务可达（上游未开放 /models 接口）",
                    })
                } else {
                    json!({
                        "ok": false,
                        "reachable": false,
                        "id": upstream.id,
                        "name": upstream.name,
                        "protocol": upstream.protocol,
                        "status": code,
                        "latencyMs": latency_ms,
                        "modelCount": 0,
                        "probeUrl": target_url,
                        "error": format!("上游返回 HTTP {code}"),
                    })
                }
            }
            Err(ureq::Error::Transport(t)) => {
                let latency_ms = t0.elapsed().as_millis() as u64;
                json!({
                    "ok": false,
                    "reachable": false,
                    "id": upstream.id,
                    "name": upstream.name,
                    "protocol": upstream.protocol,
                    "status": 0,
                    "latencyMs": latency_ms,
                    "modelCount": 0,
                    "probeUrl": target_url,
                    "error": format!("连接失败: {t}"),
                })
            }
        }
    }

    pub fn probe_all_enabled(&self) -> Vec<Value> {
        let ups: Vec<GatewayUpstream> = self
            .config
            .lock()
            .map(|g| {
                g.upstreams
                    .iter()
                    .filter(|u| u.enabled && !u.base_url.trim().is_empty())
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        ups.into_iter().map(|u| self.probe_upstream(u)).collect()
    }

    pub fn status_json(&self) -> Value {
        let running = self.running.load(Ordering::SeqCst);
        let addr = self.bound_addr.lock().map(|g| g.clone()).unwrap_or_default();
        let cfg = self.config.lock().map(|g| g.clone()).unwrap_or_default();
        let display_addr = if addr.is_empty() {
            format!("{}:{}", cfg.host, cfg.port)
        } else {
            addr
        };
        if let Ok(st) = self.state.lock() {
            build_status_json(running, &display_addr, &cfg, &st)
        } else {
            build_status_json(running, &display_addr, &cfg, &GatewayRuntimeState::default())
        }
    }

    pub fn query_live_or_offline_status(&self) -> Value {
        if self.is_running() {
            let mut v = self.status_json();
            if let Some(obj) = v.as_object_mut() {
                obj.insert("source".into(), json!("in-process"));
            }
            return v;
        }
        let cfg = self.config.lock().map(|g| g.clone()).unwrap_or_default();
        let connect_host = match cfg.host.trim() {
            "" | "0.0.0.0" | "::" => "127.0.0.1".to_string(),
            other => other.to_string(),
        };
        let port = cfg.port;
        let display_addr = format!("{}:{port}", cfg.host);
        let agent = build_gateway_agent(true, 2);

        let mut live_healthy = false;
        let mut live_has_status = false;
        let health_url = format!("http://{connect_host}:{port}/_tm/health");
        if let Ok(resp) = agent.get(&health_url).call() {
            if resp.status() == 200 {
                if let Ok(hj) = resp.into_json::<Value>() {
                    if hj.get("ok").and_then(|x| x.as_bool()) == Some(true) {
                        live_healthy = true;
                        live_has_status = hj.get("hasStatus").and_then(|x| x.as_bool()) == Some(true);
                    }
                }
            }
        }

        if live_healthy && live_has_status {
            let status_url = format!("http://{connect_host}:{port}/_tm/status");
            if let Ok(resp) = agent.get(&status_url).call() {
                if resp.status() == 200 {
                    if let Ok(mut sj) = resp.into_json::<Value>() {
                        if sj.get("metrics").and_then(|x| x.as_object()).is_some() {
                            if let Some(obj) = sj.as_object_mut() {
                                obj.insert("source".into(), json!("live-gateway"));
                            }
                            return sj;
                        }
                    }
                }
            }
        }

        // Offline fallback (or older running gateway without /_tm/status): hydrate from gateway-events.jsonl
        let mut st = GatewayRuntimeState::default();
        let log_path = self.app_dir.join("data").join("gateway-events.jsonl");
        let fallback_day = Local::now().format("%Y-%m-%d").to_string();
        if let Ok(content) = fs::read_to_string(&log_path) {
            for line in content.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(ev) = serde_json::from_str::<GatewayEvent>(trimmed) {
                    let ev_day = Local
                        .timestamp_millis_opt(ev.timestamp_ms)
                        .single()
                        .map(|dt| dt.format("%Y-%m-%d").to_string())
                        .unwrap_or_else(|| fallback_day.clone());
                    apply_event_to_state(&mut st, &ev, &ev_day);
                }
            }
        }
        let mut v = build_status_json(live_healthy, &display_addr, &cfg, &st);
        if let Some(obj) = v.as_object_mut() {
            obj.insert(
                "source".into(),
                json!(if live_healthy {
                    "live-jsonl-fallback"
                } else {
                    "offline-jsonl"
                }),
            );
        }
        v
    }
}

fn build_status_json(
    running: bool,
    display_addr: &str,
    cfg: &GatewayConfig,
    st: &GatewayRuntimeState,
) -> Value {
    let mut ttfts: Vec<u64> = st.ttft_samples.iter().copied().collect();
    ttfts.sort_unstable();
    let median_ttft = if ttfts.is_empty() {
        0
    } else {
        ttfts[ttfts.len() / 2]
    };
    let avg_tps = if st.tps_samples.is_empty() {
        0.0
    } else {
        let sum: f64 = st.tps_samples.iter().sum();
        (sum / st.tps_samples.len() as f64 * 10.0).round() / 10.0
    };
    let events: Vec<GatewayEvent> = st.recent_events.iter().rev().take(60).cloned().collect();
    let mut leaderboard: Vec<Value> = st
        .channel_model_stats
        .iter()
        .map(|((up, mdl), s)| {
            let mut st_ttfts: Vec<u64> = s.ttft_samples.iter().copied().collect();
            st_ttfts.sort_unstable();
            let med = if st_ttfts.is_empty() {
                0
            } else {
                st_ttfts[st_ttfts.len() / 2]
            };
            let p95 = if st_ttfts.is_empty() {
                0
            } else {
                let idx = ((st_ttfts.len() as f64 - 1.0) * 0.95).round() as usize;
                st_ttfts[idx.min(st_ttfts.len() - 1)]
            };
            let atps = if s.tps_samples.is_empty() {
                0.0
            } else {
                let sum: f64 = s.tps_samples.iter().sum();
                (sum / s.tps_samples.len() as f64 * 10.0).round() / 10.0
            };
            let reqs = s.requests.max(1) as f64;
            let succ_rate = ((s.success_count as f64 / reqs) * 1000.0).round() / 10.0;
            let err_rate = ((s.error_429_5xx_count as f64 / reqs) * 1000.0).round() / 10.0;
            json!({
                "upstream": up,
                "model": mdl,
                "requests": s.requests,
                "successRate": succ_rate,
                "error4295xxRate": err_rate,
                "medianTtftMs": med,
                "p95TtftMs": p95,
                "avgTps": atps,
                "totalTokens": s.total_tokens,
                "totalCostCny": round2(s.total_cost_cny),
            })
        })
        .collect();
    leaderboard.sort_by(|a, b| {
        let ra = a.get("requests").and_then(|x| x.as_u64()).unwrap_or(0);
        let rb = b.get("requests").and_then(|x| x.as_u64()).unwrap_or(0);
        rb.cmp(&ra)
    });

    let est_savings = round2(st.estimated_savings_cny);
    let offload_sav = round2(st.offload_savings_cny);
    let offload_fresh_sav = round2(st.offload_fresh_savings_cny);
    let offload_replay_sav = round2(st.offload_replay_savings_cny);
    let combined_savings = round2(est_savings + offload_sav);
    let reread_rate_pct = if st.offload_count > 0 {
        ((st.offload_reread_count as f64 / st.offload_count as f64) * 1000.0).round() / 10.0
    } else {
        0.0
    };

    json!({
        "running": running,
        "address": display_addr,
        "endpoints": {
            "openai": format!("http://{display_addr}/v1"),
            "anthropic": format!("http://{display_addr}"),
            "gemini": format!("http://{display_addr}/v1beta"),
            "health": format!("http://{display_addr}/_tm/health"),
        },
        "metrics": {
            "totalRequests": st.total_requests,
            "blockedRequests": st.blocked_requests,
            "failoverCount": st.failover_count,
            "autoRoutedCount": st.auto_routed_count,
            "budgetDowngradedCount": st.budget_downgraded_count,
            "auxRoutedCount": st.aux_routed_count,
            "estimatedSavingsCny": est_savings,
            "offloadCount": st.offload_count,
            "offloadReplayedCount": st.offload_replayed_count,
            "offloadReReadCount": st.offload_reread_count,
            "offloadReReadRatePct": reread_rate_pct,
            "offloadTokensSaved": st.offload_tokens_saved,
            "offloadFreshTokensSaved": st.offload_fresh_tokens_saved,
            "offloadReplayTokensSaved": st.offload_replay_tokens_saved,
            "offloadSavingsCny": offload_sav,
            "offloadFreshSavingsCny": offload_fresh_sav,
            "offloadReplaySavingsCny": offload_replay_sav,
            "cacheStabilizedCount": st.cache_stabilized_count,
            "toolsCheckedCount": st.tools_checked_count,
            "toolsStabilizedCount": st.tools_stabilized_count,
            "anthropicBreakpointsCount": st.anthropic_breakpoints_count,
            "cacheDriftCount": st.cache_drift_count,
            "driftSystemCount": st.drift_system_count,
            "driftToolsCount": st.drift_tools_count,
            "driftHistoryCount": st.drift_history_count,
            "totalCombinedSavingsCny": combined_savings,
            "error4295xxCount": st.error_429_5xx_count,
            "totalCostCny": round2(st.total_cost_cny),
            "medianTtftMs": median_ttft,
            "avgTps": avg_tps,
        },
        "config": sanitize_gateway_config(cfg),
        "leaderboard": leaderboard,
        "recentEvents": events,
    })
}

pub fn gateway_config_path(app_dir: &Path) -> PathBuf {
    app_dir.join("data").join("gateway-config.json")
}

pub fn load_gateway_config(app_dir: &Path) -> GatewayConfig {
    let p = gateway_config_path(app_dir);
    fs::read_to_string(&p)
        .ok()
        .and_then(|s| serde_json::from_str::<GatewayConfig>(s.trim_start_matches('\u{feff}')).ok())
        .unwrap_or_default()
}

fn save_gateway_config_file(app_dir: &Path, cfg: &GatewayConfig) -> Result<(), String> {
    let p = gateway_config_path(app_dir);
    if let Some(parent) = p.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let val = serde_json::to_value(cfg).map_err(|e| e.to_string())?;
    write_json_atomic(&p, &val)
}

fn sanitize_gateway_config(cfg: &GatewayConfig) -> Value {
    let ups: Vec<Value> = cfg
        .upstreams
        .iter()
        .map(|u| {
            json!({
                "id": u.id,
                "name": u.name,
                "protocol": u.protocol,
                "baseUrl": u.base_url,
                "hasApiKey": !u.api_key_enc.is_empty() || !u.api_key.is_empty(),
                "modelMatch": u.model_match,
                "priority": u.priority,
                "enabled": u.enabled,
            })
        })
        .collect();
    json!({
        "autoStart": cfg.auto_start,
        "host": cfg.host,
        "port": cfg.port,
        "upstreams": ups,
        "circuitBreaker": cfg.circuit_breaker,
        "autoRouting": cfg.auto_routing,
        "shield": cfg.shield,
    })
}

struct HttpRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

fn read_http_request(stream: &mut TcpStream) -> Result<HttpRequest, String> {
    let mut reader = BufReader::new(&mut *stream);
    let mut request_line = String::new();
    let n = reader.read_line(&mut request_line).map_err(|e| e.to_string())?;
    if n == 0 {
        return Err("EOF".into());
    }
    let parts: Vec<&str> = request_line.trim().split_whitespace().collect();
    if parts.len() < 2 {
        return Err("Invalid HTTP request line".into());
    }
    let method = parts[0].to_uppercase();
    let path = parts[1].to_string();

    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line).map_err(|e| e.to_string())?;
        if read == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_lowercase(), v.trim().to_string());
        }
    }

    if headers
        .get("expect")
        .map(|v| v.to_ascii_lowercase().contains("100-continue"))
        .unwrap_or(false)
    {
        let _ = reader.get_mut().write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
        let _ = reader.get_mut().flush();
    }

    let mut body = Vec::new();
    let is_chunked = headers
        .get("transfer-encoding")
        .map(|v| v.to_lowercase().contains("chunked"))
        .unwrap_or(false);
    if is_chunked {
        loop {
            let mut size_line = String::new();
            if reader.read_line(&mut size_line).unwrap_or(0) == 0 {
                break;
            }
            let hex_sz = size_line.split(';').next().unwrap_or("").trim();
            let sz = usize::from_str_radix(hex_sz, 16).unwrap_or(0);
            if sz == 0 {
                let mut trailer = String::new();
                let _ = reader.read_line(&mut trailer);
                break;
            }
            let mut chunk = vec![0u8; sz];
            reader.read_exact(&mut chunk).map_err(|e| e.to_string())?;
            body.extend_from_slice(&chunk);
            let mut crlf = [0u8; 2];
            let _ = reader.read_exact(&mut crlf);
        }
    } else if let Some(cl) = headers.get("content-length").and_then(|s| s.parse::<usize>().ok()) {
        let cap = cl.min(32 * 1024 * 1024);
        body.resize(cap, 0);
        reader.read_exact(&mut body).map_err(|e| e.to_string())?;
    }

    Ok(HttpRequest {
        method,
        path,
        headers,
        body,
    })
}

fn graceful_finish(stream: &mut TcpStream) {
    let _ = stream.flush();
    let deadline = Instant::now() + Duration::from_millis(300);
    let mut drain = [0u8; 64];
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let _ = stream.set_read_timeout(Some(deadline.saturating_duration_since(now)));
        match stream.read(&mut drain) {
            Ok(0) | Err(_) => break,
            Ok(_) => continue,
        }
    }
}

fn write_json_response(stream: &mut TcpStream, status: u16, reason: &str, body: &Value) {
    let payload = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    let mut out = Vec::with_capacity(head.len() + payload.len());
    out.extend_from_slice(head.as_bytes());
    out.extend_from_slice(&payload);
    let _ = stream.write_all(&out);
    let _ = stream.flush();
    graceful_finish(stream);
}

fn detect_protocol(path: &str) -> &'static str {
    if path.starts_with("/v1/messages") {
        "anthropic"
    } else if path.contains("/v1beta/") || path.contains(":generateContent") || path.contains(":streamGenerateContent") {
        "gemini"
    } else {
        "openai"
    }
}

fn extract_prompt_chars_and_tools(body: &Value) -> (usize, bool) {
    let has_tools = body
        .get("tools")
        .and_then(|x| x.as_array())
        .map(|a| !a.is_empty())
        .unwrap_or(false);
    let mut total_chars = 0usize;
    if let Some(sys) = body.get("system").and_then(|x| x.as_str()) {
        total_chars += sys.chars().count();
    }
    if let Some(msgs) = body.get("messages").and_then(|x| x.as_array()) {
        for m in msgs {
            if let Some(s) = m.get("content").and_then(|x| x.as_str()) {
                total_chars += s.chars().count();
            } else if let Some(arr) = m.get("content").and_then(|x| x.as_array()) {
                for item in arr {
                    if let Some(t) = item.get("text").and_then(|x| x.as_str()) {
                        total_chars += t.chars().count();
                    }
                }
            }
        }
    } else if let Some(contents) = body.get("contents").and_then(|x| x.as_array()) {
        for c in contents {
            if let Some(parts) = c.get("parts").and_then(|x| x.as_array()) {
                for p in parts {
                    if let Some(t) = p.get("text").and_then(|x| x.as_str()) {
                        total_chars += t.chars().count();
                    }
                }
            }
        }
    } else if let Some(input_str) = body.get("input").and_then(|x| x.as_str()) {
        total_chars += input_str.chars().count();
    } else if let Some(items) = body.get("input").and_then(|x| x.as_array()) {
        for it in items {
            if let Some(s) = it.get("content").and_then(|x| x.as_str()) {
                total_chars += s.chars().count();
            } else if let Some(arr) = it.get("content").and_then(|x| x.as_array()) {
                for sub in arr {
                    if let Some(t) = sub.get("text").and_then(|x| x.as_str()) {
                        total_chars += t.chars().count();
                    }
                }
            } else if let Some(s) = it.get("output").and_then(|x| x.as_str()) {
                total_chars += s.chars().count();
            }
        }
    }
    (total_chars, has_tools)
}

fn extract_usage_from_json(v: &Value) -> (i64, i64, i64, i64, i64) {
    // OpenAI & Anthropic `usage`
    if let Some(u) = v.get("usage") {
        let mut inp = u
            .get("prompt_tokens")
            .or_else(|| u.get("input_tokens"))
            .and_then(|x| x.as_i64())
            .unwrap_or(0);
        let outp = u
            .get("completion_tokens")
            .or_else(|| u.get("output_tokens"))
            .and_then(|x| x.as_i64())
            .unwrap_or(0);
        let cr = u
            .pointer("/prompt_tokens_details/cached_tokens")
            .or_else(|| u.get("cache_read_input_tokens"))
            .or_else(|| u.get("cached_tokens"))
            .and_then(|x| x.as_i64())
            .unwrap_or(0);
        let cw = u
            .get("cache_creation_input_tokens")
            .and_then(|x| x.as_i64())
            .unwrap_or(0);
        let rsn = u
            .pointer("/completion_tokens_details/reasoning_tokens")
            .or_else(|| u.get("reasoning_tokens"))
            .and_then(|x| x.as_i64())
            .unwrap_or(0);
        // OpenAI prompt_tokens includes cached_tokens
        if u.get("prompt_tokens").is_some() && cr > 0 && inp >= cr {
            inp -= cr;
        }
        if inp > 0 || outp > 0 || cr > 0 || cw > 0 {
            return (inp, outp, cr, cw, rsn);
        }
    }
    // Anthropic message_start nested usage
    if let Some(u) = v.pointer("/message/usage") {
        let inp = u.get("input_tokens").and_then(|x| x.as_i64()).unwrap_or(0);
        let outp = u.get("output_tokens").and_then(|x| x.as_i64()).unwrap_or(0);
        let cr = u.get("cache_read_input_tokens").and_then(|x| x.as_i64()).unwrap_or(0);
        let cw = u.get("cache_creation_input_tokens").and_then(|x| x.as_i64()).unwrap_or(0);
        if inp > 0 || outp > 0 || cr > 0 || cw > 0 {
            return (inp, outp, cr, cw, 0);
        }
    }
    // Gemini `usageMetadata`
    if let Some(u) = v.get("usageMetadata") {
        let mut inp = u.get("promptTokenCount").and_then(|x| x.as_i64()).unwrap_or(0);
        let outp = u.get("candidatesTokenCount").and_then(|x| x.as_i64()).unwrap_or(0);
        let cr = u.get("cachedContentTokenCount").and_then(|x| x.as_i64()).unwrap_or(0);
        let rsn = u.get("thoughtsTokenCount").and_then(|x| x.as_i64()).unwrap_or(0);
        if cr > 0 && inp >= cr {
            inp -= cr;
        }
        if inp > 0 || outp > 0 || cr > 0 {
            return (inp, outp, cr, 0, rsn);
        }
    }
    (0, 0, 0, 0, 0)
}

fn estimate_cost_cny(
    mon_cfg: &Option<MonitorConfig>,
    model: &str,
    inp: i64,
    outp: i64,
    cr: i64,
    cw: i64,
    ts_ms: i64,
) -> f64 {
    let Some(cfg) = mon_cfg.as_ref() else {
        return 0.0;
    };
    let g = get_record_group(cfg, model);
    calculate_pricing(cfg, g, model, ts_ms, inp, outp, cr, cw).cny
}

fn apply_event_to_state(st: &mut GatewayRuntimeState, ev: &GatewayEvent, day: &str) {
    st.total_requests += 1;
    if ev.blocked {
        st.blocked_requests += 1;
    }
    if ev.failover_used {
        st.failover_count += 1;
    }
    if !ev.routed_from.is_empty() {
        st.auto_routed_count += 1;
        if ev.route_reason == "budget_downgrade" {
            st.budget_downgraded_count += 1;
        } else if ev.route_reason == "aux_intent" {
            st.aux_routed_count += 1;
        }
        st.estimated_savings_cny += ev.saved_cost_cny;
    }
    if ev.offload_replayed_count > 0 {
        st.offload_replayed_count += ev.offload_replayed_count as u64;
    }
    if ev.offload_reread_count > 0 {
        st.offload_reread_count += ev.offload_reread_count as u64;
    }
    if ev.tokens_saved_offload > 0 {
        let has_split = ev.offload_fresh_tokens_saved > 0
            || ev.offload_replay_tokens_saved > 0
            || ev.offload_fresh_savings_cny > 0.0
            || ev.offload_replay_savings_cny > 0.0;
        let (f_tok, r_tok, f_cny, r_cny) = if has_split {
            (
                ev.offload_fresh_tokens_saved,
                ev.offload_replay_tokens_saved,
                ev.offload_fresh_savings_cny,
                ev.offload_replay_savings_cny,
            )
        } else if ev.offload_replayed_count == 0 {
            (ev.tokens_saved_offload, 0, ev.offload_savings_cny, 0.0)
        } else {
            (0, ev.tokens_saved_offload, 0.0, ev.offload_savings_cny)
        };
        if f_tok > 0 || ev.offload_replayed_count == 0 {
            st.offload_count += 1;
        }
        st.offload_tokens_saved += ev.tokens_saved_offload;
        st.offload_fresh_tokens_saved += f_tok;
        st.offload_replay_tokens_saved += r_tok;
        st.offload_fresh_savings_cny += f_cny;
        st.offload_replay_savings_cny += r_cny;
        st.offload_savings_cny += ev.offload_savings_cny;
    }
    if ev.tools_checked {
        st.tools_checked_count += 1;
    }
    if ev.tools_stabilized {
        st.tools_stabilized_count += 1;
    }
    if ev.cache_breakpoints_injected > 0 {
        st.cache_stabilized_count += 1;
        if ev.protocol.eq_ignore_ascii_case("anthropic") {
            st.anthropic_breakpoints_count += ev.cache_breakpoints_injected as u64;
        }
    }
    if ev.cache_drift_detected {
        st.cache_drift_count += 1;
        if ev.cache_drift_reason.contains("system_prompt_changed") {
            st.drift_system_count += 1;
        }
        if ev.cache_drift_reason.contains("tools_schema_changed") {
            st.drift_tools_count += 1;
        }
        if ev.cache_drift_reason.contains("history_mutated") {
            st.drift_history_count += 1;
        }
    }
    if ev.status == 429 || ev.status >= 500 {
        st.error_429_5xx_count += 1;
    }
    st.total_cost_cny += ev.cost_cny;
    if st.session_cost_cny.len() >= SESSION_TRACK_MAX && !st.session_cost_cny.contains_key(&ev.session) {
        if let Some(k) = st.session_cost_cny.keys().next().cloned() {
            st.session_cost_cny.remove(&k);
        }
    }
    *st.session_cost_cny.entry(ev.session.clone()).or_insert(0.0) += ev.cost_cny;
    if st.daily_cost_cny.len() >= 90 && !st.daily_cost_cny.contains_key(day) {
        if let Some(oldest_day) = st.daily_cost_cny.keys().min().cloned() {
            st.daily_cost_cny.remove(&oldest_day);
        }
    }
    *st.daily_cost_cny.entry(day.to_string()).or_insert(0.0) += ev.cost_cny;
    if ev.ttft_ms > 0 && !ev.blocked {
        st.ttft_samples.push_back(ev.ttft_ms);
        if st.ttft_samples.len() > 200 {
            st.ttft_samples.pop_front();
        }
    }
    if ev.tps > 0.0 && !ev.blocked {
        st.tps_samples.push_back(ev.tps);
        if st.tps_samples.len() > 200 {
            st.tps_samples.pop_front();
        }
    }
    if !ev.blocked && ev.upstream != "circuit-breaker" {
        let key = (ev.upstream.clone(), ev.model.clone());
        let entry = st.channel_model_stats.entry(key).or_default();
        entry.requests += 1;
        if (200..300).contains(&ev.status) {
            entry.success_count += 1;
        }
        if ev.status == 429 || ev.status >= 500 {
            entry.error_429_5xx_count += 1;
        }
        if ev.ttft_ms > 0 {
            entry.ttft_samples.push_back(ev.ttft_ms);
            if entry.ttft_samples.len() > 100 {
                entry.ttft_samples.pop_front();
            }
        }
        if ev.tps > 0.0 {
            entry.tps_samples.push_back(ev.tps);
            if entry.tps_samples.len() > 100 {
                entry.tps_samples.pop_front();
            }
        }
        entry.total_tokens += ev.input_tokens + ev.output_tokens + ev.cache_read_tokens + ev.cache_write_tokens;
        entry.total_cost_cny += ev.cost_cny;
    }
    st.recent_events.push_back(ev.clone());
    if st.recent_events.len() > 120 {
        st.recent_events.pop_front();
    }
}

fn record_event_and_persist(
    state: &Arc<Mutex<GatewayRuntimeState>>,
    log_path: &Path,
    ev: GatewayEvent,
) {
    let day = Local::now().format("%Y-%m-%d").to_string();
    if let Ok(mut st) = state.lock() {
        apply_event_to_state(&mut st, &ev, &day);
    }
    if !ev.blocked && (ev.input_tokens > 0 || ev.output_tokens > 0 || ev.cache_read_tokens > 0) {
        if let Some(parent) = log_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(meta) = fs::metadata(log_path) {
            if meta.len() >= GATEWAY_LOG_MAX_BYTES {
                let rotated = log_path.with_file_name("gateway-events.1.jsonl");
                let _ = fs::remove_file(&rotated);
                let _ = fs::rename(log_path, &rotated);
            }
        }
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(log_path) {
            if let Ok(line) = serde_json::to_string(&ev) {
                let _ = writeln!(f, "{line}");
            }
        }
    }
}

fn build_gateway_agent(is_local: bool, timeout_secs: u64) -> ureq::Agent {
    let mut builder = ureq::AgentBuilder::new()
        .try_proxy_from_env(!is_local)
        .timeout(Duration::from_secs(timeout_secs));
    if let Ok(tls) = native_tls::TlsConnector::new() {
        builder = builder.tls_connector(Arc::new(tls));
    }
    builder.build()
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

fn matches_model_pattern(pattern_csv: &str, model: &str) -> bool {
    let m = model.to_lowercase();
    pattern_csv
        .split(',')
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .any(|tok| m.contains(&tok))
}

fn select_candidate_upstreams(
    upstreams: &[GatewayUpstream],
    protocol: &str,
    model: &str,
) -> Vec<GatewayUpstream> {
    let enabled_same_proto: Vec<GatewayUpstream> = upstreams
        .iter()
        .filter(|u| u.enabled && !u.base_url.trim().is_empty() && u.protocol.eq_ignore_ascii_case(protocol))
        .cloned()
        .collect();
    let mut matched: Vec<GatewayUpstream> = enabled_same_proto
        .iter()
        .filter(|u| !u.model_match.trim().is_empty() && matches_model_pattern(&u.model_match, model))
        .cloned()
        .collect();
    let mut wildcards: Vec<GatewayUpstream> = enabled_same_proto
        .iter()
        .filter(|u| u.model_match.trim().is_empty())
        .cloned()
        .collect();
    matched.sort_by_key(|u| u.priority);
    wildcards.sort_by_key(|u| u.priority);
    if matched.is_empty() && wildcards.is_empty() {
        let mut fallback = enabled_same_proto;
        fallback.sort_by_key(|u| u.priority);
        fallback
    } else {
        matched.extend(wildcards);
        matched
    }
}

fn handle_connection(
    mut stream: TcpStream,
    cfg_arc: Arc<Mutex<GatewayConfig>>,
    mon_arc: Arc<Mutex<Option<MonitorConfig>>>,
    alerts_arc: Arc<Mutex<Option<Arc<AlertDispatcher>>>>,
    replay_arc: Arc<Mutex<OffloadReplayStore>>,
    state: Arc<Mutex<GatewayRuntimeState>>,
    bound_addr_arc: Arc<Mutex<String>>,
    app_dir: PathBuf,
    log_path: PathBuf,
) {
    let Ok(req) = read_http_request(&mut stream) else {
        return;
    };

    // Handle CORS preflight
    if req.method == "OPTIONS" {
        let resp = "HTTP/1.1 204 No Content\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: *\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(resp.as_bytes());
        return;
    }

    // Built-in health / metrics / status endpoints
    if req.path == "/_tm/health" {
        write_json_response(
            &mut stream,
            200,
            "OK",
            &json!({ "ok": true, "hasStatus": true, "service": "token-monitor-finops-gateway", "version": crate::APP_VERSION }),
        );
        return;
    }
    if req.path == "/_tm/metrics" {
        let payload = state
            .lock()
            .map(|s| {
                let est_sav = round2(s.estimated_savings_cny);
                let off_sav = round2(s.offload_savings_cny);
                json!({
                    "totalRequests": s.total_requests,
                    "blockedRequests": s.blocked_requests,
                    "failoverCount": s.failover_count,
                    "autoRoutedCount": s.auto_routed_count,
                    "budgetDowngradedCount": s.budget_downgraded_count,
                    "auxRoutedCount": s.aux_routed_count,
                    "estimatedSavingsCny": est_sav,
                    "offloadCount": s.offload_count,
                    "offloadReplayedCount": s.offload_replayed_count,
                    "offloadReReadCount": s.offload_reread_count,
                    "offloadReReadRatePct": if s.offload_count > 0 { ((s.offload_reread_count as f64 / s.offload_count as f64) * 1000.0).round() / 10.0 } else { 0.0 },
                    "offloadTokensSaved": s.offload_tokens_saved,
                    "offloadFreshTokensSaved": s.offload_fresh_tokens_saved,
                    "offloadReplayTokensSaved": s.offload_replay_tokens_saved,
                    "offloadSavingsCny": off_sav,
                    "offloadFreshSavingsCny": round2(s.offload_fresh_savings_cny),
                    "offloadReplaySavingsCny": round2(s.offload_replay_savings_cny),
                    "cacheStabilizedCount": s.cache_stabilized_count,
                    "toolsCheckedCount": s.tools_checked_count,
                    "toolsStabilizedCount": s.tools_stabilized_count,
                    "anthropicBreakpointsCount": s.anthropic_breakpoints_count,
                    "cacheDriftCount": s.cache_drift_count,
                    "driftSystemCount": s.drift_system_count,
                    "driftToolsCount": s.drift_tools_count,
                    "driftHistoryCount": s.drift_history_count,
                    "totalCombinedSavingsCny": round2(est_sav + off_sav),
                    "totalCostCny": round2(s.total_cost_cny),
                })
            })
            .unwrap_or_else(|_| json!({}));
        write_json_response(&mut stream, 200, "OK", &payload);
        return;
    }
    if req.path == "/_tm/status" {
        let cfg = cfg_arc.lock().map(|g| g.clone()).unwrap_or_default();
        let addr = bound_addr_arc.lock().map(|g| g.clone()).unwrap_or_default();
        let display_addr = if addr.is_empty() {
            format!("{}:{}", cfg.host, cfg.port)
        } else {
            addr
        };
        let payload = if let Ok(st) = state.lock() {
            build_status_json(true, &display_addr, &cfg, &st)
        } else {
            build_status_json(true, &display_addr, &cfg, &GatewayRuntimeState::default())
        };
        write_json_response(&mut stream, 200, "OK", &payload);
        return;
    }

    let gw_cfg = cfg_arc.lock().map(|g| g.clone()).unwrap_or_default();
    let protocol = detect_protocol(&req.path).to_string();
    let mut body_json: Option<Value> = if !req.body.is_empty() {
        serde_json::from_slice::<Value>(&req.body).ok()
    } else {
        None
    };
    let explicit_sess = req
        .headers
        .get("x-tm-session")
        .or_else(|| req.headers.get("x-session-id"))
        .map(|s| s.as_str());
    let session = derive_session_id(explicit_sess, body_json.as_ref(), &protocol);
    let project = req
        .headers
        .get("x-tm-project")
        .cloned()
        .unwrap_or_default();
    let tool = req
        .headers
        .get("x-tm-tool")
        .cloned()
        .unwrap_or_else(|| "FinOps Gateway".into());

    let mut model = body_json
        .as_ref()
        .and_then(|v| v.get("model"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    if model.is_empty() && protocol == "gemini" {
        // Extract from /v1beta/models/<model>:generateContent
        if let Some(after) = req.path.split("/models/").nth(1) {
            model = after.split(':').next().unwrap_or("").to_string();
        }
    }

    let now_ms = Local::now().timestamp_millis();
    let req_id = format!("{}-{}", now_ms, &hex::encode(Sha256::digest(&req.body))[..8]);

    // 1. Circuit Breaker checks
    if gw_cfg.circuit_breaker.enabled && req.method == "POST" {
        let cb = &gw_cfg.circuit_breaker;
        let today = Local::now().format("%Y-%m-%d").to_string();
        let fp = hex::encode(Sha256::digest(&req.body));
        let mut block_reason = String::new();

        if let Ok(mut st) = state.lock() {
            if cb.max_session_cost_cny > 0.0 {
                let sc = *st.session_cost_cny.get(&session).unwrap_or(&0.0);
                if sc >= cb.max_session_cost_cny {
                    block_reason = format!(
                        "单会话费用已达上限 (¥{:.2} / ¥{:.2})",
                        sc, cb.max_session_cost_cny
                    );
                }
            }
            if block_reason.is_empty() && cb.max_daily_cost_cny > 0.0 {
                let dc = *st.daily_cost_cny.get(&today).unwrap_or(&0.0);
                if dc >= cb.max_daily_cost_cny {
                    block_reason = format!(
                        "今日网关总预算已耗尽 (¥{:.2} / ¥{:.2})",
                        dc, cb.max_daily_cost_cny
                    );
                }
            }
            if block_reason.is_empty() && cb.max_repeat_requests > 0 {
                if st.recent_fingerprints.len() >= SESSION_TRACK_MAX
                    && !st.recent_fingerprints.contains_key(&session)
                {
                    st.recent_fingerprints.retain(|_, v| {
                        v.back().map(|(ts, _)| now_ms - *ts <= 60_000).unwrap_or(false)
                    });
                    if st.recent_fingerprints.len() >= SESSION_TRACK_MAX {
                        if let Some(k) = st.recent_fingerprints.keys().next().cloned() {
                            st.recent_fingerprints.remove(&k);
                        }
                    }
                }
                let q = st.recent_fingerprints.entry(session.clone()).or_default();
                while let Some((ts, _)) = q.front() {
                    if now_ms - *ts > 60_000 {
                        q.pop_front();
                    } else {
                        break;
                    }
                }
                q.push_back((now_ms, fp.clone()));
                let same_cnt = q.iter().filter(|(_, h)| h == &fp).count();
                if same_cnt >= cb.max_repeat_requests {
                    block_reason = format!(
                        "检测到 Agent 死循环：60 秒内重复发送相同请求 {} 次（阈值 {}）",
                        same_cnt, cb.max_repeat_requests
                    );
                }
            }
        }
        if block_reason.is_empty() && cb.max_context_tokens > 0 {
            if let Some(ref bj) = body_json {
                let (chars, _) = extract_prompt_chars_and_tools(bj);
                let est_tok = (chars as f64 / 3.2).ceil() as i64;
                if est_tok > cb.max_context_tokens {
                    block_reason = format!(
                        "上下文估算 {} tokens 超过熔断上限 {}，请先 /compact",
                        est_tok, cb.max_context_tokens
                    );
                }
            }
        }

        if !block_reason.is_empty() {
            let model_label = if model.is_empty() { "(unknown)".into() } else { model.clone() };
            let ev = GatewayEvent {
                id: req_id,
                timestamp_ms: now_ms,
                tool,
                protocol,
                upstream: "circuit-breaker".into(),
                model: model_label.clone(),
                routed_from: String::new(),
                session: session.clone(),
                project,
                status: 429,
                ttft_ms: 0,
                latency_ms: 0,
                tps: 0.0,
                input_tokens: 0,
                output_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
                cost_cny: 0.0,
                failover_used: false,
                blocked: true,
                block_reason: block_reason.clone(),
                route_reason: String::new(),
                saved_cost_cny: 0.0,
                tokens_saved_offload: 0,
                offload_fresh_tokens_saved: 0,
                offload_replay_tokens_saved: 0,
                offload_savings_cny: 0.0,
                offload_fresh_savings_cny: 0.0,
                offload_replay_savings_cny: 0.0,
                offload_replayed_count: 0,
                offload_reread_count: 0,
                tools_checked: false,
                tools_stabilized: false,
                offload_details: Vec::new(),
                cache_drift_detected: false,
                cache_drift_reason: String::new(),
                cache_breakpoints_injected: 0,
            };
            record_event_and_persist(&state, &log_path, ev);
            if let Some(dispatcher) = alerts_arc.lock().ok().and_then(|g| g.clone()) {
                dispatcher.dispatch_async(
                    "gateway_breaker",
                    &format!("gw-cb|{session}|{block_reason}"),
                    "本地网关触发主动熔断".into(),
                    format!("会话 {session} | 模型 {model_label} | {block_reason}"),
                    "critical",
                    json!({ "session": session, "model": model_label, "reason": block_reason }),
                );
            }
            write_json_response(
                &mut stream,
                429,
                "Too Many Requests",
                &json!({
                    "error": {
                        "type": "token_monitor_circuit_breaker",
                        "message": format!("[Token Monitor 主动熔断] {block_reason}"),
                    }
                }),
            );
            return;
        }
    }

    // 2. Three-Layer Zero-Degradation Shield (Cache Guard + Local Offloading) & Smart Auto-Routing
    let mut routed_from = String::new();
    let mut route_reason = String::new();
    let mut forward_path = req.path.clone();
    let mut forward_body = req.body.clone();
    let mut body_dirty = false;
    let mut offload_tokens_saved = 0i64;
    let mut offload_fresh_tokens_saved = 0i64;
    let mut offload_replay_tokens_saved = 0i64;
    let mut offload_replayed_count = 0u32;
    let mut offload_reread_count = 0u32;
    let mut offload_details: Vec<String> = Vec::new();
    let mut tools_checked = false;
    let mut tools_stabilized = false;
    let mut cache_drift_detected = false;
    let mut cache_drift_reason = String::new();
    let mut cache_breakpoints_injected = 0u32;
    let mon_opt = mon_arc.lock().ok().and_then(|g| g.clone());

    if req.method == "POST" {
        if let Some(ref mut bj) = body_json {
            // Re-read detection: count unique assistant tool_calls referencing `data/offload/offload-*.txt`
            let reread_ids = detect_offload_reread_call_ids(bj, &protocol);
            if !reread_ids.is_empty() {
                if let Ok(mut st) = state.lock() {
                    for cid in reread_ids {
                        let key = format!("{session}|{cid}");
                        if st.seen_reread_call_ids.insert(key.clone()) {
                            offload_reread_count += 1;
                            st.seen_reread_order.push_back(key);
                            while st.seen_reread_order.len() > SEEN_REREAD_MAX {
                                if let Some(old) = st.seen_reread_order.pop_front() {
                                    st.seen_reread_call_ids.remove(&old);
                                }
                            }
                        }
                    }
                }
            }

            // Layer 2 FIRST: Deterministic Multi-Turn Local Offloading (replays prior summaries identically
            // so history prefix stays byte-stable; compresses trailing non-code tool outputs).
            let off_dir = offload_dir(&app_dir);
            let off_res = if let Ok(mut replay) = replay_arc.lock() {
                apply_local_offload(bj, &protocol, &gw_cfg.shield.offload, &off_dir, &mut replay)
            } else {
                Default::default()
            };
            offload_details = off_res.details;
            if off_res.offloaded_count > 0 || off_res.replayed_count > 0 {
                body_dirty = true;
                offload_tokens_saved = off_res.est_tokens_saved;
                offload_fresh_tokens_saved = off_res.fresh_tokens_saved;
                offload_replay_tokens_saved = off_res.replay_tokens_saved;
                offload_replayed_count = off_res.replayed_count;
            }

            // Layer 1 SECOND: Cache Guard runs on the exact post-offload wire payload sent upstream.
            let cg_res = if let Ok(mut st) = state.lock() {
                apply_cache_guard(bj, &protocol, &session, &gw_cfg.shield.cache_guard, &mut st.prefix_tracker)
            } else {
                Default::default()
            };
            if cg_res.body_modified {
                body_dirty = true;
            }
            tools_checked = cg_res.tools_checked;
            tools_stabilized = cg_res.tools_stabilized;
            if cg_res.tools_stabilized && cg_res.breakpoints_injected == 0 {
                cache_breakpoints_injected = 1;
            } else {
                cache_breakpoints_injected = cg_res.breakpoints_injected;
            }
            cache_drift_detected = cg_res.drift_detected;
            cache_drift_reason = cg_res.drift_reason;
        }

        let ar = &gw_cfg.auto_routing;
        let budget_target = ar.budget_downgrade_target_model.trim().to_string();
        let mut downgraded = false;

        if ar.budget_downgrade_enabled && !budget_target.is_empty() && !model.is_empty() && model != budget_target {
            let eff_daily_budget = if gw_cfg.circuit_breaker.max_daily_cost_cny > 0.0 {
                gw_cfg.circuit_breaker.max_daily_cost_cny
            } else {
                mon_opt.as_ref().map(|m| m.anomaly.daily_budget_cny).unwrap_or(0.0)
            };
            let pct = ar.budget_downgrade_threshold_pct.clamp(1.0, 100.0);
            let today = Local::now().format("%Y-%m-%d").to_string();
            let today_cost = state
                .lock()
                .ok()
                .and_then(|st| st.daily_cost_cny.get(&today).copied())
                .unwrap_or(0.0);
            let match_ok = ar.budget_downgrade_source_match.trim().is_empty()
                || matches_model_pattern(&ar.budget_downgrade_source_match, &model);
            if eff_daily_budget > 0.0 && match_ok && today_cost >= eff_daily_budget * (pct / 100.0) {
                routed_from = model.clone();
                route_reason = "budget_downgrade".into();
                if protocol == "gemini" {
                    let from_seg = format!("/models/{}:", model);
                    let to_seg = format!("/models/{}:", budget_target);
                    if forward_path.contains(&from_seg) {
                        forward_path = forward_path.replace(&from_seg, &to_seg);
                    }
                }
                model = budget_target.clone();
                if let Some(ref mut bj) = body_json {
                    if let Some(obj) = bj.as_object_mut() {
                        obj.insert("model".into(), Value::String(budget_target.clone()));
                    }
                    body_dirty = true;
                }
                downgraded = true;
            }
        }

        // Layer 3: Auxiliary Intent Routing (locks flagship whenever tools are present)
        if !downgraded && gw_cfg.shield.aux_routing.enabled && !gw_cfg.shield.aux_routing.target_model.trim().is_empty() {
            if let Some(ref mut bj) = body_json {
                let (chars, has_tools) = extract_prompt_chars_and_tools(bj);
                let target = gw_cfg.shield.aux_routing.target_model.trim().to_string();
                if !model.is_empty()
                    && model != target
                    && matches_aux_intent(bj, &gw_cfg.shield.aux_routing, chars, has_tools)
                {
                    routed_from = model.clone();
                    route_reason = "aux_intent".into();
                    if protocol == "gemini" {
                        let from_seg = format!("/models/{}:", model);
                        let to_seg = format!("/models/{}:", target);
                        if forward_path.contains(&from_seg) {
                            forward_path = forward_path.replace(&from_seg, &to_seg);
                        }
                    }
                    model = target.clone();
                    if let Some(obj) = bj.as_object_mut() {
                        obj.insert("model".into(), Value::String(target));
                    }
                    body_dirty = true;
                    downgraded = true;
                }
            }
        }

        if !downgraded && ar.enabled && !ar.short_prompt_target_model.trim().is_empty() {
            if let Some(ref mut bj) = body_json {
                let (chars, has_tools) = extract_prompt_chars_and_tools(bj);
                let target = ar.short_prompt_target_model.trim().to_string();
                if !has_tools
                    && chars > 0
                    && chars <= ar.short_prompt_max_chars
                    && !model.is_empty()
                    && model != target
                {
                    routed_from = model.clone();
                    route_reason = "short_prompt".into();
                    if protocol == "gemini" {
                        let from_seg = format!("/models/{}:", model);
                        let to_seg = format!("/models/{}:", target);
                        if forward_path.contains(&from_seg) {
                            forward_path = forward_path.replace(&from_seg, &to_seg);
                        }
                    }
                    model = target.clone();
                    if let Some(obj) = bj.as_object_mut() {
                        obj.insert("model".into(), Value::String(target));
                    }
                    body_dirty = true;
                }
            }
        }

        if body_dirty {
            if let Some(ref bj) = body_json {
                if let Ok(bytes) = serde_json::to_vec(bj) {
                    forward_body = bytes;
                }
            }
        }
    }

    // 3. Select candidate upstreams (optional Headroom bridge first, then matched model_match, then wildcards)
    let mut candidates = select_candidate_upstreams(&gw_cfg.upstreams, &protocol, &model);
    let headroom_prepended = gw_cfg.shield.headroom.enabled
        && !gw_cfg.shield.headroom.base_url.trim().is_empty();
    if headroom_prepended {
        let hr_up = GatewayUpstream {
            id: "headroom-bridge".into(),
            name: "Headroom Proxy".into(),
            protocol: protocol.clone(),
            base_url: gw_cfg.shield.headroom.base_url.trim().trim_end_matches('/').to_string(),
            api_key: String::new(),
            api_key_enc: String::new(),
            model_match: String::new(),
            priority: -100,
            enabled: true,
        };
        if gw_cfg.shield.headroom.fail_open {
            candidates.insert(0, hr_up);
        } else {
            candidates = vec![hr_up];
        }
    }

    if candidates.is_empty() {
        write_json_response(
            &mut stream,
            502,
            "Bad Gateway",
            &json!({
                "error": {
                    "type": "no_upstream_configured",
                    "message": format!("Token Monitor 网关未配置协议 `{protocol}` 的上游渠道，请在「本地网关」页面添加上游地址。")
                }
            }),
        );
        return;
    }

    // 4. Forward with optional 429/5xx failover
    let t_start = Instant::now();
    let mut chosen_upstream = candidates[0].name.clone();
    let mut failover_used = false;
    let mut final_resp: Option<ureq::Response> = None;
    let mut last_err_status: u16 = 502;
    let mut last_err_body = String::new();

    for (idx, up) in candidates.iter().enumerate() {
        if idx > 0 {
            failover_used = true;
        }
        chosen_upstream = up.name.clone();
        let target_url = build_upstream_url(&up.base_url, &forward_path);
        let is_local = is_local_url(&target_url);
        let agent = build_gateway_agent(is_local, 180);
        let mut ureq_req = match req.method.as_str() {
            "GET" => agent.get(&target_url),
            "POST" => agent.post(&target_url),
            "PUT" => agent.put(&target_url),
            "DELETE" => agent.delete(&target_url),
            _ => agent.post(&target_url),
        };

        // Copy safe request headers
        for (k, v) in &req.headers {
            if matches!(
                k.as_str(),
                "host"
                    | "content-length"
                    | "transfer-encoding"
                    | "connection"
                    | "expect"
                    | "accept-encoding"
                    | "x-tm-session"
                    | "x-tm-project"
                    | "x-tm-tool"
            ) {
                continue;
            }
            ureq_req = ureq_req.set(k, v);
        }

        // Inject stored upstream API key if configured
        let resolved_key = if !up.api_key_enc.is_empty() {
            unprotect_secret(&up.api_key_enc).unwrap_or_default()
        } else {
            up.api_key.clone()
        };
        if !resolved_key.is_empty() {
            if protocol == "anthropic" {
                ureq_req = ureq_req.set("x-api-key", &resolved_key);
            } else if protocol == "gemini" {
                ureq_req = ureq_req.set("x-goog-api-key", &resolved_key);
            } else {
                ureq_req = ureq_req.set("authorization", &format!("Bearer {resolved_key}"));
            }
        }

        let res = if forward_body.is_empty() {
            ureq_req.call()
        } else {
            ureq_req.send_bytes(&forward_body)
        };

        match res {
            Ok(resp) => {
                final_resp = Some(resp);
                break;
            }
            Err(ureq::Error::Status(code, resp)) => {
                last_err_status = code;
                last_err_body = resp.into_string().unwrap_or_default();
                let hr_fail_open = headroom_prepended && idx == 0 && gw_cfg.shield.headroom.fail_open;
                let should_failover = (gw_cfg.auto_routing.failover_on_429_5xx || hr_fail_open)
                    && (code == 429 || code >= 500)
                    && idx + 1 < candidates.len();
                if should_failover {
                    continue;
                }
                break;
            }
            Err(ureq::Error::Transport(t)) => {
                last_err_status = 502;
                last_err_body = json!({ "error": { "message": format!("上游连接失败: {t}") } }).to_string();
                let hr_fail_open = headroom_prepended && idx == 0 && gw_cfg.shield.headroom.fail_open;
                if (gw_cfg.auto_routing.failover_on_429_5xx || hr_fail_open) && idx + 1 < candidates.len() {
                    continue;
                }
                break;
            }
        }
    }

    let Some(resp) = final_resp else {
        let latency_ms = t_start.elapsed().as_millis() as u64;
        let ev = GatewayEvent {
            id: req_id,
            timestamp_ms: now_ms,
            tool,
            protocol,
            upstream: chosen_upstream,
            model: if model.is_empty() { "(unknown)".into() } else { model },
            routed_from,
            session,
            project,
            status: last_err_status,
            ttft_ms: latency_ms,
            latency_ms,
            tps: 0.0,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
            cost_cny: 0.0,
            failover_used,
            blocked: false,
            block_reason: String::new(),
            route_reason,
            saved_cost_cny: 0.0,
            tokens_saved_offload: 0,
            offload_fresh_tokens_saved: 0,
            offload_replay_tokens_saved: 0,
            offload_savings_cny: 0.0,
            offload_fresh_savings_cny: 0.0,
            offload_replay_savings_cny: 0.0,
            offload_replayed_count: 0,
            offload_reread_count,
            tools_checked,
            tools_stabilized,
            offload_details,
            cache_drift_detected,
            cache_drift_reason,
            cache_breakpoints_injected,
        };
        record_event_and_persist(&state, &log_path, ev);
    let body_bytes = last_err_body.as_bytes();
    let head = format!(
        "HTTP/1.1 {} Error\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\n\r\n",
        last_err_status,
        body_bytes.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body_bytes);
    graceful_finish(&mut stream);
        return;
    };

    let status = resp.status();
    let content_type = resp
        .header("content-type")
        .unwrap_or("application/json")
        .to_string();
    let is_sse = content_type.to_lowercase().contains("text/event-stream");

    let mut inp = 0i64;
    let mut outp = 0i64;
    let mut cr = 0i64;
    let mut cw = 0i64;
    let mut rsn = 0i64;
    let mut ttft_ms = 0u64;

    if is_sse {
        let head = format!(
            "HTTP/1.1 {status} OK\r\nContent-Type: {content_type}\r\nTransfer-Encoding: chunked\r\nCache-Control: no-cache\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\n\r\n"
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.flush();

        let mut reader = BufReader::new(resp.into_reader());
        let mut line = String::new();
        while let Ok(n) = reader.read_line(&mut line) {
            if n == 0 {
                break;
            }
            if ttft_ms == 0 {
                ttft_ms = t_start.elapsed().as_millis() as u64;
            }
            let chunk_head = format!("{:x}\r\n", line.len());
            let _ = stream.write_all(chunk_head.as_bytes());
            let _ = stream.write_all(line.as_bytes());
            let _ = stream.write_all(b"\r\n");
            let _ = stream.flush();

            let trimmed = line.trim();
            if let Some(data) = trimmed.strip_prefix("data:") {
                let d = data.trim();
                if !d.is_empty() && d != "[DONE]" && d.starts_with('{') {
                    if let Ok(v) = serde_json::from_str::<Value>(d) {
                        let (i, o, r, w, rs) = extract_usage_from_json(&v);
                        if i > 0 {
                            inp = i;
                        }
                        if o > 0 {
                            outp = o;
                        }
                        if r > 0 {
                            cr = r;
                        }
                        if w > 0 {
                            cw = w;
                        }
                        if rs > 0 {
                            rsn = rs;
                        }
                        if model.is_empty() {
                            if let Some(m) = v.get("model").and_then(|x| x.as_str()) {
                                model = m.to_string();
                            }
                        }
                    }
                }
            }
            line.clear();
        }
        let _ = stream.write_all(b"0\r\n\r\n");
        let _ = stream.flush();
    } else {
        let mut resp_bytes = Vec::new();
        let _ = resp.into_reader().read_to_end(&mut resp_bytes);
        ttft_ms = t_start.elapsed().as_millis() as u64;
        if let Ok(v) = serde_json::from_slice::<Value>(&resp_bytes) {
            let (i, o, r, w, rs) = extract_usage_from_json(&v);
            inp = i;
            outp = o;
            cr = r;
            cw = w;
            rsn = rs;
            if model.is_empty() {
                if let Some(m) = v.get("model").and_then(|x| x.as_str()) {
                    model = m.to_string();
                }
            }
        }
        let head = format!(
            "HTTP/1.1 {status} OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\n\r\n",
            resp_bytes.len()
        );
        let mut out = Vec::with_capacity(head.len() + resp_bytes.len());
        out.extend_from_slice(head.as_bytes());
        out.extend_from_slice(&resp_bytes);
        let _ = stream.write_all(&out);
        let _ = stream.flush();
    }

    let latency_ms = t_start.elapsed().as_millis() as u64;
    let tps = if outp > 0 {
        let gen_ms = if is_sse {
            let delta = latency_ms.saturating_sub(ttft_ms);
            if delta >= 20 { delta } else { latency_ms.max(1) }
        } else {
            latency_ms.max(1)
        };
        ((outp as f64 / (gen_ms as f64 / 1000.0)) * 10.0).round() / 10.0
    } else {
        0.0
    };
    let final_model = if model.is_empty() { "(unknown)".into() } else { model };
    let round4 = |v: f64| (v * 10_000.0).round() / 10_000.0;
    let cost_cny = round2(estimate_cost_cny(&mon_opt, &final_model, inp, outp, cr, cw, now_ms));
    let saved_cost_cny = if !routed_from.is_empty() {
        let orig_cost = estimate_cost_cny(&mon_opt, &routed_from, inp, outp, cr, cw, now_ms);
        round4((orig_cost - cost_cny).max(0.0))
    } else {
        0.0
    };

    let offload_fresh_savings_cny = if offload_fresh_tokens_saved > 0 {
        round4(estimate_cost_cny(&mon_opt, &final_model, offload_fresh_tokens_saved, 0, 0, 0, now_ms))
    } else {
        0.0
    };
    let offload_replay_savings_cny = if offload_replay_tokens_saved > 0 {
        round4(estimate_cost_cny(&mon_opt, &final_model, 0, 0, offload_replay_tokens_saved, 0, now_ms))
    } else {
        0.0
    };
    let offload_savings_cny = round4(offload_fresh_savings_cny + offload_replay_savings_cny);

    let ev = GatewayEvent {
        id: req_id,
        timestamp_ms: now_ms,
        tool,
        protocol,
        upstream: chosen_upstream,
        model: final_model,
        routed_from,
        session,
        project,
        status,
        ttft_ms,
        latency_ms,
        tps,
        input_tokens: inp,
        output_tokens: outp,
        cache_read_tokens: cr,
        cache_write_tokens: cw,
        reasoning_tokens: rsn,
        cost_cny,
        failover_used,
        blocked: false,
        block_reason: String::new(),
        route_reason,
        saved_cost_cny,
        tokens_saved_offload: offload_tokens_saved,
        offload_fresh_tokens_saved,
        offload_replay_tokens_saved,
        offload_savings_cny,
        offload_fresh_savings_cny,
        offload_replay_savings_cny,
        offload_replayed_count,
        offload_reread_count,
        tools_checked,
        tools_stabilized,
        offload_details,
        cache_drift_detected,
        cache_drift_reason,
        cache_breakpoints_injected,
    };
    record_event_and_persist(&state, &log_path, ev);
    graceful_finish(&mut stream);
}

fn build_upstream_url(base_url: &str, req_path: &str) -> String {
    let base = base_url.trim_end_matches('/');
    // Avoid double `/v1/v1/...` when base_url already ends with `/v1` and path starts with `/v1/`
    if base.ends_with("/v1") && req_path.starts_with("/v1/") {
        format!("{}{}", base, &req_path[3..])
    } else if base.ends_with("/v1beta") && req_path.starts_with("/v1beta/") {
        format!("{}{}", base, &req_path[7..])
    } else {
        format!("{base}{req_path}")
    }
}
