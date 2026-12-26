use crate::config::write_json_atomic;
use crate::finops_shield::FinOpsShieldConfig;
use crate::platform::unprotect_secret;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

pub(crate) const MASKED_SECRET: &str = "••••••••";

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
    pub require_local_auth: bool,
    /// Plaintext when coming from UI save; cleared once encrypted into `local_auth_token_enc`
    #[serde(default)]
    pub local_auth_token: String,
    #[serde(default)]
    pub local_auth_token_enc: String,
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
            require_local_auth: false,
            local_auth_token: String::new(),
            local_auth_token_enc: String::new(),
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

pub(crate) fn save_gateway_config_file(app_dir: &Path, cfg: &GatewayConfig) -> Result<(), String> {
    let p = gateway_config_path(app_dir);
    if let Some(parent) = p.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let val = serde_json::to_value(cfg).map_err(|e| e.to_string())?;
    write_json_atomic(&p, &val)
}

pub(crate) fn mask_secret_token(tok: &str) -> String {
    let chars: Vec<char> = tok.chars().collect();
    if chars.is_empty() {
        String::new()
    } else if chars.len() >= 12 {
        let head: String = chars[..4].iter().collect();
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("{head}••••{tail}")
    } else {
        MASKED_SECRET.into()
    }
}

pub(crate) fn resolve_local_auth_token(cfg: &GatewayConfig) -> Option<String> {
    if !cfg.require_local_auth {
        return None;
    }
    let tok = if !cfg.local_auth_token_enc.is_empty() {
        unprotect_secret(&cfg.local_auth_token_enc).unwrap_or_default()
    } else {
        cfg.local_auth_token.clone()
    };
    let trimmed = tok.trim().to_string();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

pub(crate) fn local_auth_token_masked(cfg: &GatewayConfig) -> (bool, String) {
    if !cfg.local_auth_token_enc.is_empty() {
        let masked = unprotect_secret(&cfg.local_auth_token_enc)
            .ok()
            .map(|t| mask_secret_token(t.trim()))
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| MASKED_SECRET.into());
        (true, masked)
    } else if !cfg.local_auth_token.trim().is_empty() {
        (true, mask_secret_token(cfg.local_auth_token.trim()))
    } else {
        (false, String::new())
    }
}

pub(crate) fn sanitize_gateway_config(cfg: &GatewayConfig) -> Value {
    let (has_local_auth_token, local_auth_token_masked) = local_auth_token_masked(cfg);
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
        "requireLocalAuth": cfg.require_local_auth,
        "hasLocalAuthToken": has_local_auth_token,
        "localAuthTokenMasked": local_auth_token_masked,
        "upstreams": ups,
        "circuitBreaker": cfg.circuit_breaker,
        "autoRouting": cfg.auto_routing,
        "shield": cfg.shield,
    })
}
