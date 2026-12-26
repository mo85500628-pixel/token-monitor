use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ContextTier {
    #[serde(default)]
    pub min_context_tokens: i64,
    #[serde(default)]
    pub mode: String, // "whole_turn" (default) | "marginal"
    #[serde(default)]
    pub input: f64,
    #[serde(default)]
    pub output: f64,
    #[serde(default)]
    pub cache_read: f64,
    #[serde(default)]
    pub cache_write: f64,
    #[serde(default)]
    pub cache_write_5m: f64,
    #[serde(default)]
    pub cache_write_1h: f64,
    #[serde(default)]
    pub reasoning: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct PriceRate {
    #[serde(default)]
    pub match_key: String,
    #[serde(default)]
    pub input: f64,
    #[serde(default)]
    pub output: f64,
    #[serde(default)]
    pub cache_read: f64,
    #[serde(default)]
    pub cache_write: f64,
    #[serde(default)]
    pub cache_write_5m: f64,
    #[serde(default)]
    pub cache_write_1h: f64,
    #[serde(default)]
    pub reasoning: f64,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub tiers: Vec<ContextTier>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaWindowDef {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub kind: String, // "rolling_hours" | "rolling_days" | "calendar_month"
    #[serde(default)]
    pub window_value: i64,
    #[serde(default)]
    pub metric: String, // "tokens" | "requests" | "cost_cny" | "cost_usd"
    #[serde(default)]
    pub limit: f64,
    #[serde(default)]
    pub warn_fraction: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupPricing {
    pub models: Vec<PriceRate>,
    pub default_rate: Option<PriceRate>,
    pub peak: Option<PriceRate>,
    pub offpeak: Option<PriceRate>,
    pub peak_hours_utc: Vec<(u32, u32)>,
    pub weekdays_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorGroup {
    pub id: String,
    pub provider_id: String,
    pub label: String,
    pub plan: String,
    pub enabled: bool,
    #[serde(rename = "match")]
    pub match_patterns: Vec<String>,
    pub quota_monthly_tokens: i64,
    pub quota_kind: String,
    pub warn_fraction: f64,
    pub track_cache: bool,
    pub currency: String,
    pub member_fee_cny: f64,
    pub notify: bool,
    pub pricing: GroupPricing,
    /// Optional balance API provider kind: "deepseek" | "openrouter" | "siliconflow" | "moonshot" | "newapi" | ""
    #[serde(default)]
    pub balance_provider: String,
    #[serde(default)]
    pub balance_base_url: String,
    #[serde(default)]
    pub quota_windows: Vec<QuotaWindowDef>,
    #[serde(default)]
    pub calibration_factor: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceDef {
    pub id: String,
    pub tool: String,
    pub root_template: String,
    pub root: PathBuf,
    pub filter: String,
    pub parser: String,
    pub enabled: bool,
    pub optional: bool,
    pub use_project_index: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnomalySettings {
    pub enabled: bool,
    pub window_days: usize,
    pub warn_ratio: f64,
    pub critical_ratio: f64,
    pub burst_tokens: i64,
    pub daily_budget_cny: f64,
    pub notify: bool,
    pub context_warn_tokens: i64,
    #[serde(default)]
    pub project_budget_cny: f64,
    #[serde(default)]
    pub session_token_limit: i64,
}

#[derive(Debug, Clone)]
pub struct MonitorConfig {
    pub app_dir: PathBuf,
    pub raw: Value,
    pub usd_to_cny: f64,
    pub primary_group_id: String,
    pub price_updated_at: String,
    pub price_effective_from: String,
    pub pricing_version: String,
    pub pricing_fingerprint: String,
    pub pricing_history_mode: String,
    pub source_watch_enabled: bool,
    pub device_id: String,
    pub device_name: String,
    pub pricing_sync_source: String,
    pub pricing_sync_custom_url: String,
    pub anomaly: AnomalySettings,
    pub sources: Vec<SourceDef>,
    pub provider_plugins: Value,
    pub groups: Vec<MonitorGroup>,
    pub fallback_group: MonitorGroup,
}

pub fn ensure_device_identity(data_dir: &Path) -> (String, String) {
    let dev_file = data_dir.join("device.json");
    if let Ok(txt) = fs::read_to_string(&dev_file) {
        if let Ok(v) = serde_json::from_str::<Value>(txt.trim_start_matches('\u{feff}')) {
            let id = v.get("deviceId").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            let name = v.get("deviceName").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            if !id.is_empty() {
                let fallback_name = if name.is_empty() { default_hostname() } else { name };
                return (id, fallback_name);
            }
        }
    }
    let name = default_hostname();
    let mut h = Sha256::new();
    h.update(name.as_bytes());
    h.update(home_dir().to_string_lossy().as_bytes());
    let now_ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    h.update(now_ns.to_le_bytes());
    let id = format!("dev-{}", &hex::encode(h.finalize())[..12]);
    let _ = write_json_atomic(&dev_file, &json!({ "deviceId": id, "deviceName": name }));
    (id, name)
}

fn default_hostname() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "Local-PC".into())
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn resolve_source_root(template: &str, app_dir: &Path) -> PathBuf {
    let home = home_dir().to_string_lossy().to_string();
    let app = app_dir.to_string_lossy().to_string();
    let mut expanded = template.replace("{home}", &home).replace("{app}", &app);
    // Expand %VAR%
    while let Some(start) = expanded.find('%') {
        if let Some(end_rel) = expanded[start + 1..].find('%') {
            let end = start + 1 + end_rel;
            let var_name = &expanded[start + 1..end];
            let replacement = std::env::var(var_name).unwrap_or_default();
            expanded.replace_range(start..=end, &replacement);
        } else {
            break;
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        expanded = expanded.replace('\\', "/");
    }
    let p = PathBuf::from(&expanded);
    if p.is_absolute() {
        p
    } else {
        app_dir.join(p)
    }
}

pub fn default_config_json() -> Value {
    let sep = if cfg!(target_os = "windows") { "\\" } else { "/" };
    #[cfg(target_os = "macos")]
    let vscode_global_storage = "{home}/Library/Application Support/Code/User/globalStorage";
    #[cfg(target_os = "windows")]
    let vscode_global_storage = "{home}\\AppData\\Roaming\\Code\\User\\globalStorage";
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    let vscode_global_storage = "{home}/.config/Code/User/globalStorage";

    let p = |parts: &[&str]| parts.join(sep);

    json!({
        "version": 1,
        "usdToCny": 7.1,
        "runtime": {
            "sourceChangeWatchEnabled": true,
            "pricingHistoryMode": "preserve-first",
            "anomalyDetection": {
                "enabled": true,
                "windowDays": 14,
                "warnRatio": 2.5,
                "criticalRatio": 4.0,
                "burstTokens": 0,
                "dailyBudgetCny": 0,
                "contextWarnTokens": 250000,
                "projectBudgetCny": 0,
                "sessionTokenLimit": 0,
                "notify": true
            }
        },
        "priceEffectiveFrom": "2026-10-31",
        "priceUpdatedAt": "2026-10-31",
        "pricingVersion": "v4.0 默认阶梯基线费率",
        "primaryGroupId": "kimi",
        "sources": [
            { "id": "kimi-code", "tool": "Kimi Code", "root": p(&["{home}", ".kimi-code", "sessions"]), "filter": "wire.jsonl", "parser": "kimi-code", "enabled": true, "optional": true, "useProjectIndex": true },
            { "id": "claude-code", "tool": "Claude Code", "root": p(&["{home}", ".claude", "projects"]), "filter": "*.jsonl", "parser": "claude-jsonl", "enabled": true, "optional": true, "useProjectIndex": false },
            { "id": "codex", "tool": "Codex", "root": p(&["{home}", ".codex", "sessions"]), "filter": "*.jsonl", "parser": "codex-jsonl", "enabled": true, "optional": true, "useProjectIndex": false },
            { "id": "antigravity", "tool": "Antigravity", "root": p(&["{home}", ".gemini", "antigravity", "brain"]), "filter": "transcript.jsonl", "parser": "antigravity-jsonl", "enabled": true, "optional": true, "useProjectIndex": false },
            { "id": "opencode", "tool": "OpenCode", "root": p(&["{home}", ".local", "share", "opencode", "storage", "message"]), "filter": "*.json", "parser": "generic-json", "enabled": true, "optional": true, "useProjectIndex": false },
            { "id": "gemini-cli", "tool": "Gemini CLI", "root": p(&["{home}", ".gemini", "tmp"]), "filter": "*.json", "parser": "generic-json", "enabled": true, "optional": true, "useProjectIndex": false },
            { "id": "cline", "tool": "Cline", "root": p(&[vscode_global_storage, "saoudrizwan.claude-dev", "tasks"]), "filter": "ui_messages.json", "parser": "cline-json", "enabled": true, "optional": true, "useProjectIndex": false },
            { "id": "roo-code", "tool": "Roo Code", "root": p(&[vscode_global_storage, "rooveterinaryinc.roo-cline", "tasks"]), "filter": "ui_messages.json", "parser": "cline-json", "enabled": true, "optional": true, "useProjectIndex": false }
        ],
        "groups": [
            {
                "id": "kimi",
                "label": "Kimi",
                "plan": "Kimi 会员 199 档",
                "match": ["kimi-for-coding/", "kimi-code/", "kimi-", "moonshot-", "9router/kimi-", "9router/k3", "9router/k2"],
                "quotaMonthlyTokens": 300000000,
                "quotaKind": "subscription",
                "warnFraction": 0.3333333333,
                "trackCache": true,
                "currency": "CNY",
                "memberFeeCny": 199,
                "notify": true,
                "balanceProvider": "moonshot",
                "pricing": {
                    "models": [
                        { "match": "k3.1-pro-highspeed", "input": 26.0, "output": 136.0, "cacheRead": 0.1944 },
                        { "match": "kimi-for-coding-highspeed", "input": 26.0, "output": 136.0, "cacheRead": 0.0 },
                        { "match": "k3.1-pro", "input": 1.9437, "output": 10.1671, "cacheRead": 0.1944 },
                        { "match": "k2.7-code-highspeed", "input": 1.9421, "output": 8.0673, "cacheRead": 0.3884 },
                        { "match": "k2.7-code", "input": 0.9711, "output": 4.0337, "cacheRead": 0.1942 },
                        { "match": "kimi-k2", "input": 0.9711, "output": 4.0337, "cacheRead": 0.1942 },
                        { "match": "k2.6", "input": 0.9711, "output": 4.0337, "cacheRead": 0.1643 },
                        { "match": "k3", "input": 2.9879, "output": 14.9395, "cacheRead": 0.2988 },
                        { "match": "moonshot-v1-128k", "input": 8.0, "output": 8.0 },
                        { "match": "moonshot-v1-32k", "input": 3.0, "output": 3.0 },
                        { "match": "moonshot-v1-8k", "input": 1.5, "output": 1.5 }
                    ],
                    "default": { "input": 1.94, "output": 10.16, "cacheRead": 0.194 }
                }
            },
            {
                "id": "antigravity",
                "label": "Antigravity（Gemini）",
                "plan": "Google Gemini API 按量估算",
                "match": ["gemini-", "antigravity/", "google/"],
                "quotaMonthlyTokens": 0,
                "quotaKind": "payg",
                "trackCache": true,
                "currency": "USD",
                "pricing": {
                    "models": [
                        { "match": "flash-lite", "input": 0.10, "output": 0.40, "cacheRead": 0.025 },
                        { "match": "gemini-2.5-flash", "input": 0.30, "output": 2.50, "cacheRead": 0.075 },
                        { "match": "flash", "input": 0.30, "output": 2.50, "cacheRead": 0.075 },
                        { "match": "gemini-4-neon", "input": 1.25, "output": 10.0, "cacheRead": 0.3125, "tiers": [{ "minContextTokens": 200000, "mode": "whole_turn", "input": 2.50, "output": 15.0, "cacheRead": 0.625 }] },
                        { "match": "gemini-4-hydrogen", "input": 1.25, "output": 10.0, "cacheRead": 0.3125, "tiers": [{ "minContextTokens": 200000, "mode": "whole_turn", "input": 2.50, "output": 15.0, "cacheRead": 0.625 }] },
                        { "match": "gemini-4-carbon", "input": 1.25, "output": 10.0, "cacheRead": 0.3125, "tiers": [{ "minContextTokens": 200000, "mode": "whole_turn", "input": 2.50, "output": 15.0, "cacheRead": 0.625 }] },
                        { "match": "gemini-2.5-pro", "input": 1.25, "output": 10.0, "cacheRead": 0.3125, "tiers": [{ "minContextTokens": 200000, "mode": "whole_turn", "input": 2.50, "output": 15.0, "cacheRead": 0.625 }] },
                        { "match": "pro", "input": 1.25, "output": 10.0, "cacheRead": 0.3125, "tiers": [{ "minContextTokens": 200000, "mode": "whole_turn", "input": 2.50, "output": 15.0, "cacheRead": 0.625 }] }
                    ],
                    "default": { "input": 1.25, "output": 10.0, "cacheRead": 0.3125 }
                }
            },
            {
                "id": "gpt",
                "label": "GPT（OpenAI）",
                "plan": "GPT 按量估算",
                "match": ["gpt-6.1-terra", "gpt-", "openai/", "chatgpt-", "codex-", "o1-", "/o1", "o3-", "/o3", "o4-", "/o4"],
                "quotaMonthlyTokens": 0,
                "quotaKind": "payg",
                "trackCache": true,
                "currency": "USD",
                "pricing": {
                    "models": [
                        { "match": "gpt-6.1-terra", "input": 1.0, "output": 5.0, "cacheRead": 0.05, "cacheWrite": 1.25 },
                        { "match": "gpt-6-luna", "input": 0.10, "output": 0.50 },
                        { "match": "gpt-5-mini", "input": 0.25, "output": 2.0, "cacheRead": 0.025 },
                        { "match": "gpt-5-nano", "input": 0.05, "output": 0.40, "cacheRead": 0.005 },
                        { "match": "gpt-5", "input": 1.25, "output": 10.0, "cacheRead": 0.125 },
                        { "match": "gpt-4.1-mini", "input": 0.40, "output": 1.60, "cacheRead": 0.10 },
                        { "match": "gpt-4.1-nano", "input": 0.10, "output": 0.40, "cacheRead": 0.025 },
                        { "match": "gpt-4.1", "input": 2.0, "output": 8.0, "cacheRead": 0.50 },
                        { "match": "gpt-4o-mini", "input": 0.15, "output": 0.60, "cacheRead": 0.075 },
                        { "match": "gpt-4o", "input": 2.50, "output": 10.0, "cacheRead": 1.25 },
                        { "match": "o4-mini", "input": 1.10, "output": 4.40, "cacheRead": 0.275 },
                        { "match": "o3-mini", "input": 1.10, "output": 4.40, "cacheRead": 0.55 },
                        { "match": "o3-pro", "input": 20.0, "output": 80.0 },
                        { "match": "o3", "input": 2.0, "output": 8.0, "cacheRead": 0.50 },
                        { "match": "o1-mini", "input": 1.10, "output": 4.40, "cacheRead": 0.55 },
                        { "match": "o1", "input": 15.0, "output": 60.0, "cacheRead": 7.50 }
                    ],
                    "default": { "input": 1.25, "output": 10.0, "cacheRead": 0.125 }
                }
            },
            {
                "id": "anthropic",
                "label": "Anthropic（Claude）",
                "plan": "Claude API 按量费率",
                "match": ["claude-haiku-5.5", "claude-", "anthropic/"],
                "quotaMonthlyTokens": 0,
                "quotaKind": "payg",
                "trackCache": true,
                "currency": "USD",
                "pricing": {
                    "models": [
                        { "match": "claude-haiku-5.5", "input": 0.10, "cacheRead": 0.01, "cacheWrite": 0.125, "cacheWrite5m": 0.125, "cacheWrite1h": 0.20, "output": 0.50, "tiers": [{ "minContextTokens": 100000, "mode": "whole_turn", "input": 0.20, "output": 1.0, "cacheRead": 0.02, "cacheWrite": 0.25 }] },
                        { "match": "opus-4.5", "input": 5.0, "cacheRead": 0.50, "cacheWrite": 6.25, "cacheWrite5m": 6.25, "cacheWrite1h": 10.0, "output": 25.0 },
                        { "match": "opus-4-5", "input": 5.0, "cacheRead": 0.50, "cacheWrite": 6.25, "cacheWrite5m": 6.25, "cacheWrite1h": 10.0, "output": 25.0 },
                        { "match": "opus", "input": 15.0, "cacheRead": 1.50, "cacheWrite": 18.75, "cacheWrite5m": 18.75, "cacheWrite1h": 30.0, "output": 75.0 },
                        { "match": "sonnet", "input": 3.0, "cacheRead": 0.30, "cacheWrite": 3.75, "cacheWrite5m": 3.75, "cacheWrite1h": 6.0, "output": 15.0, "tiers": [{ "minContextTokens": 200000, "mode": "whole_turn", "input": 6.0, "output": 22.5, "cacheRead": 0.60, "cacheWrite": 7.50, "cacheWrite5m": 7.50, "cacheWrite1h": 12.0 }] },
                        { "match": "haiku", "input": 0.80, "cacheRead": 0.08, "cacheWrite": 1.0, "output": 4.0 }
                    ],
                    "default": { "input": 3.0, "cacheRead": 0.30, "cacheWrite": 3.75, "output": 15.0 }
                }
            },
            {
                "id": "zhipu",
                "label": "智谱 GLM（Z.ai）",
                "plan": "Z.ai 官方标准价按量费率",
                "match": ["glm-5.3-flash", "glm-", "chatglm", "zhipu/"],
                "quotaMonthlyTokens": 0,
                "quotaKind": "payg",
                "trackCache": true,
                "currency": "USD",
                "pricing": {
                    "models": [
                        { "match": "glm-5.3-flash", "input": 0.15, "cacheRead": 0.03, "output": 0.50 },
                        { "match": "glm-4.5-air", "input": 0.20, "cacheRead": 0.04, "output": 1.10 },
                        { "match": "glm-4.5", "input": 0.60, "cacheRead": 0.12, "output": 2.20 },
                        { "match": "glm-4-plus", "input": 0.70, "cacheRead": 0.14, "output": 0.70 },
                        { "match": "glm-4-air", "input": 0.10, "cacheRead": 0.02, "output": 0.10 },
                        { "match": "glm-4-flash", "input": 0.01, "output": 0.01 },
                        { "match": "glm-z1", "input": 0.50, "cacheRead": 0.10, "output": 2.0 },
                        { "match": "glm-5", "input": 0.60, "cacheRead": 0.12, "output": 2.20 }
                    ],
                    "default": { "input": 0.50, "cacheRead": 0.10, "output": 2.0 }
                }
            },
            {
                "id": "deepseek",
                "label": "DeepSeek",
                "plan": "DeepSeek 按量分时计费",
                "match": ["deepseek"],
                "quotaMonthlyTokens": 0,
                "quotaKind": "payg",
                "trackCache": false,
                "currency": "USD",
                "balanceProvider": "deepseek",
                "pricing": {
                    "peakHoursUtc": [[1, 4], [6, 10]],
                    "weekdaysOnly": true,
                    "peak": { "input": 0.30, "output": 1.20, "cacheRead": 0.006, "cacheWrite": 0.30 },
                    "offpeak": { "input": 0.15, "output": 0.60, "cacheRead": 0.003, "cacheWrite": 0.15 }
                }
            },
            {
                "id": "qwen",
                "label": "通义千问（Qwen）",
                "plan": "阿里云百炼 Qwen 按量估算",
                "match": ["qwen", "qwq-", "tongyi/", "dashscope/"],
                "quotaMonthlyTokens": 0,
                "quotaKind": "payg",
                "trackCache": true,
                "currency": "CNY",
                "pricing": {
                    "models": [
                        { "match": "qwen3-coder", "input": 4.0, "output": 16.0, "cacheRead": 0.80 },
                        { "match": "qwen3-max", "input": 6.0, "output": 24.0, "cacheRead": 1.20 },
                        { "match": "qwen-max", "input": 2.40, "output": 9.60, "cacheRead": 0.48 },
                        { "match": "qwen-plus", "input": 0.80, "output": 2.0, "cacheRead": 0.16 },
                        { "match": "qwen-turbo", "input": 0.30, "output": 0.60, "cacheRead": 0.06 },
                        { "match": "qwen2.5-coder", "input": 2.0, "output": 6.0, "cacheRead": 0.40 },
                        { "match": "qwq-32b", "input": 2.0, "output": 6.0 }
                    ],
                    "default": { "input": 1.20, "output": 4.0, "cacheRead": 0.24 }
                }
            },
            {
                "id": "minimax",
                "label": "MiniMax",
                "plan": "MiniMax 开放平台按量估算",
                "match": ["minimax", "abab"],
                "quotaMonthlyTokens": 0,
                "quotaKind": "payg",
                "trackCache": true,
                "currency": "CNY",
                "pricing": {
                    "models": [
                        { "match": "minimax-m2", "input": 2.10, "output": 8.40, "cacheRead": 0.21 },
                        { "match": "minimax-m1", "input": 2.0, "output": 8.0, "cacheRead": 0.20 }
                    ],
                    "default": { "input": 2.0, "output": 8.0, "cacheRead": 0.20 }
                }
            },
            {
                "id": "doubao",
                "label": "豆包（Doubao / Seed）",
                "plan": "火山方舟按量估算",
                "match": ["doubao-", "seed-", "bytedance/"],
                "quotaMonthlyTokens": 0,
                "quotaKind": "payg",
                "trackCache": true,
                "currency": "CNY",
                "pricing": {
                    "models": [
                        { "match": "doubao-seed-code", "input": 1.20, "output": 8.0, "cacheRead": 0.24 },
                        { "match": "doubao-1.5-pro", "input": 0.80, "output": 2.0, "cacheRead": 0.16 },
                        { "match": "doubao-lite", "input": 0.30, "output": 0.60, "cacheRead": 0.06 }
                    ],
                    "default": { "input": 0.80, "output": 2.0, "cacheRead": 0.16 }
                }
            },
            {
                "id": "grok",
                "label": "xAI（Grok）",
                "plan": "xAI API 按量估算",
                "match": ["grok-", "xai/"],
                "quotaMonthlyTokens": 0,
                "quotaKind": "payg",
                "trackCache": true,
                "currency": "USD",
                "pricing": {
                    "models": [
                        { "match": "grok-4", "input": 3.0, "output": 15.0, "cacheRead": 0.75 },
                        { "match": "grok-3-mini", "input": 0.30, "output": 0.50, "cacheRead": 0.075 },
                        { "match": "grok-3", "input": 3.0, "output": 15.0, "cacheRead": 0.75 },
                        { "match": "grok-code", "input": 0.20, "output": 1.50, "cacheRead": 0.02 }
                    ],
                    "default": { "input": 3.0, "output": 15.0, "cacheRead": 0.75 }
                }
            },
            {
                "id": "mistral",
                "label": "Mistral / Codestral",
                "plan": "Mistral API 按量估算",
                "match": ["mistral", "codestral", "devstral"],
                "quotaMonthlyTokens": 0,
                "quotaKind": "payg",
                "trackCache": false,
                "currency": "USD",
                "pricing": {
                    "models": [
                        { "match": "codestral", "input": 0.30, "output": 0.90 },
                        { "match": "devstral", "input": 0.40, "output": 2.0 },
                        { "match": "mistral-large", "input": 2.0, "output": 6.0 },
                        { "match": "mistral-small", "input": 0.10, "output": 0.30 }
                    ],
                    "default": { "input": 0.40, "output": 2.0 }
                }
            },
            {
                "id": "llama",
                "label": "Meta Llama",
                "plan": "Llama 托管 API 按量估算",
                "match": ["llama-", "meta-llama/"],
                "quotaMonthlyTokens": 0,
                "quotaKind": "payg",
                "trackCache": false,
                "currency": "USD",
                "pricing": {
                    "models": [
                        { "match": "llama-4-maverick", "input": 0.20, "output": 0.60 },
                        { "match": "llama-4-scout", "input": 0.10, "output": 0.30 },
                        { "match": "llama-3.3-70b", "input": 0.40, "output": 0.80 },
                        { "match": "llama-3.1-405b", "input": 2.0, "output": 2.0 }
                    ],
                    "default": { "input": 0.40, "output": 0.80 }
                }
            }
        ],
        "fallbackGroup": {
            "id": "unknown",
            "label": "未分类模型",
            "plan": "未配置",
            "quotaMonthlyTokens": 0,
            "quotaKind": "unknown",
            "trackCache": false,
            "currency": "CNY",
            "pricing": { "models": [], "default": null }
        }
    })
}

fn parse_tier(v: &Value) -> Option<ContextTier> {
    if !v.is_object() {
        return None;
    }
    let min_ctx = v.get("minContextTokens").and_then(|x| x.as_i64()).unwrap_or(0);
    if min_ctx <= 0 {
        return None;
    }
    Some(ContextTier {
        min_context_tokens: min_ctx,
        mode: v
            .get("mode")
            .and_then(|x| x.as_str())
            .unwrap_or("whole_turn")
            .to_string(),
        input: v.get("input").and_then(|x| x.as_f64()).unwrap_or(0.0),
        output: v.get("output").and_then(|x| x.as_f64()).unwrap_or(0.0),
        cache_read: v.get("cacheRead").and_then(|x| x.as_f64()).unwrap_or(0.0),
        cache_write: v.get("cacheWrite").and_then(|x| x.as_f64()).unwrap_or(0.0),
        cache_write_5m: v.get("cacheWrite5m").and_then(|x| x.as_f64()).unwrap_or(0.0),
        cache_write_1h: v.get("cacheWrite1h").and_then(|x| x.as_f64()).unwrap_or(0.0),
        reasoning: v.get("reasoning").and_then(|x| x.as_f64()).unwrap_or(0.0),
    })
}

fn parse_rate(v: &Value) -> Option<PriceRate> {
    if !v.is_object() {
        return None;
    }
    let tiers = v
        .get("tiers")
        .and_then(|x| x.as_array())
        .map(|arr| arr.iter().filter_map(parse_tier).collect())
        .unwrap_or_default();
    Some(PriceRate {
        match_key: v.get("match").and_then(|x| x.as_str()).unwrap_or("").to_string(),
        input: v.get("input").and_then(|x| x.as_f64()).unwrap_or(0.0),
        output: v.get("output").and_then(|x| x.as_f64()).unwrap_or(0.0),
        cache_read: v.get("cacheRead").and_then(|x| x.as_f64()).unwrap_or(0.0),
        cache_write: v.get("cacheWrite").and_then(|x| x.as_f64()).unwrap_or(0.0),
        cache_write_5m: v.get("cacheWrite5m").and_then(|x| x.as_f64()).unwrap_or(0.0),
        cache_write_1h: v.get("cacheWrite1h").and_then(|x| x.as_f64()).unwrap_or(0.0),
        reasoning: v.get("reasoning").and_then(|x| x.as_f64()).unwrap_or(0.0),
        pinned: v.get("pinned").and_then(|x| x.as_bool()).unwrap_or(false),
        tiers,
    })
}

fn parse_quota_window(v: &Value, idx: usize) -> Option<QuotaWindowDef> {
    if !v.is_object() {
        return None;
    }
    let limit = v.get("limit").and_then(|x| x.as_f64()).unwrap_or(0.0);
    if limit <= 0.0 {
        return None;
    }
    let kind = v
        .get("kind")
        .and_then(|x| x.as_str())
        .unwrap_or("rolling_hours")
        .to_string();
    let window_value = v
        .get("windowValue")
        .and_then(|x| x.as_i64())
        .unwrap_or(if kind == "rolling_days" { 7 } else if kind == "calendar_month" { 1 } else { 5 });
    Some(QuotaWindowDef {
        id: v
            .get("id")
            .and_then(|x| x.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("win-{idx}")),
        label: v.get("label").and_then(|x| x.as_str()).unwrap_or("").to_string(),
        kind,
        window_value,
        metric: v
            .get("metric")
            .and_then(|x| x.as_str())
            .unwrap_or("tokens")
            .to_string(),
        limit,
        warn_fraction: v.get("warnFraction").and_then(|x| x.as_f64()).unwrap_or(0.8),
    })
}

fn parse_group(v: &Value, is_fallback: bool) -> MonitorGroup {
    let id = v
        .get("id")
        .and_then(|x| x.as_str())
        .unwrap_or(if is_fallback { "unknown" } else { "" })
        .to_string();
    let provider_id = v
        .get("providerId")
        .and_then(|x| x.as_str())
        .unwrap_or(&id)
        .to_string();
    let label = v
        .get("label")
        .and_then(|x| x.as_str())
        .unwrap_or(if is_fallback { "未分类模型" } else { &id })
        .to_string();
    let plan = v
        .get("plan")
        .and_then(|x| x.as_str())
        .unwrap_or(if is_fallback { "未配置" } else { "" })
        .to_string();
    let enabled = v.get("enabled").and_then(|x| x.as_bool()).unwrap_or(true);
    let match_patterns = v
        .get("match")
        .and_then(|x| x.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|i| i.as_str().map(|s| s.to_string()))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let quota_monthly_tokens = v.get("quotaMonthlyTokens").and_then(|x| x.as_i64()).unwrap_or(0);
    let quota_kind = v
        .get("quotaKind")
        .and_then(|x| x.as_str())
        .unwrap_or(if is_fallback { "unknown" } else { "payg" })
        .to_string();
    let warn_fraction = v.get("warnFraction").and_then(|x| x.as_f64()).unwrap_or(1.0 / 3.0);
    let track_cache = v.get("trackCache").and_then(|x| x.as_bool()).unwrap_or(!is_fallback);
    let currency = v
        .get("currency")
        .and_then(|x| x.as_str())
        .unwrap_or("CNY")
        .to_uppercase();
    let member_fee_cny = v.get("memberFeeCny").and_then(|x| x.as_f64()).unwrap_or(0.0);
    let notify = v.get("notify").and_then(|x| x.as_bool()).unwrap_or(false);
    let default_bp = match id.as_str() {
        "deepseek" => "deepseek",
        "openrouter" => "openrouter",
        "siliconflow" => "siliconflow",
        "kimi" => "moonshot",
        _ => "",
    };
    let balance_provider = v
        .get("balanceProvider")
        .and_then(|x| x.as_str())
        .unwrap_or(default_bp)
        .to_string();
    let balance_base_url = v
        .get("balanceBaseUrl")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let quota_windows: Vec<QuotaWindowDef> = v
        .get("quotaWindows")
        .and_then(|x| x.as_array())
        .map(|arr| {
            arr.iter()
                .enumerate()
                .filter_map(|(i, w)| parse_quota_window(w, i))
                .collect()
        })
        .unwrap_or_default();
    let calibration_factor = v
        .get("calibrationFactor")
        .and_then(|x| x.as_f64())
        .filter(|f| f.is_finite() && *f > 0.0)
        .unwrap_or(1.0);

    let p = v.get("pricing").cloned().unwrap_or(Value::Null);
    let models = p
        .get("models")
        .and_then(|x| x.as_array())
        .map(|arr| arr.iter().filter_map(parse_rate).collect())
        .unwrap_or_default();
    let default_rate = p.get("default").and_then(parse_rate);
    let peak = p.get("peak").and_then(parse_rate);
    let offpeak = p.get("offpeak").and_then(parse_rate);
    let weekdays_only = p.get("weekdaysOnly").and_then(|x| x.as_bool()).unwrap_or(true);
    let peak_hours_utc = p
        .get("peakHoursUtc")
        .and_then(|x| x.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|pair| {
                    let a = pair.as_array()?;
                    Some((a.first()?.as_u64()? as u32, a.get(1)?.as_u64()? as u32))
                })
                .collect()
        })
        .unwrap_or_default();

    MonitorGroup {
        id,
        provider_id,
        label,
        plan,
        enabled,
        match_patterns,
        quota_monthly_tokens,
        quota_kind,
        warn_fraction,
        track_cache,
        currency,
        member_fee_cny,
        notify,
        pricing: GroupPricing {
            models,
            default_rate,
            peak,
            offpeak,
            peak_hours_utc,
            weekdays_only,
        },
        balance_provider,
        balance_base_url,
        quota_windows,
        calibration_factor,
    }
}

pub fn write_json_atomic(path: &Path, val: &Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let text = serde_json::to_string_pretty(val).map_err(|e| e.to_string())?;
    fs::write(&tmp, text).map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        e.to_string()
    })
}

pub fn load_monitor_config(config_path: &Path, app_dir: &Path) -> Result<MonitorConfig, String> {
    if !config_path.exists() {
        let def = default_config_json();
        write_json_atomic(config_path, &def)?;
    }
    let raw_text = fs::read_to_string(config_path).map_err(|e| e.to_string())?;
    let trimmed = raw_text.trim_start_matches('\u{feff}');
    let raw: Value = serde_json::from_str(trimmed).map_err(|e| format!("配置 JSON 解析失败: {e}"))?;

    let mut fp_clone = raw.clone();
    if let Some(obj) = fp_clone.as_object_mut() {
        for k in ["runtime", "sources", "priceUpdatedAt", "priceEffectiveFrom", "pricingVersion"] {
            obj.remove(k);
        }
    }
    let mut hasher = Sha256::new();
    hasher.update(serde_json::to_string(&fp_clone).unwrap_or_default().as_bytes());
    let pricing_fingerprint = hex::encode_upper(hasher.finalize());

    let runtime = raw.get("runtime").cloned().unwrap_or(Value::Null);
    let anom = runtime.get("anomalyDetection").cloned().unwrap_or(Value::Null);

    let groups: Vec<MonitorGroup> = raw
        .get("groups")
        .and_then(|x| x.as_array())
        .map(|arr| arr.iter().map(|g| parse_group(g, false)).collect())
        .unwrap_or_default();
    let fallback_group = parse_group(raw.get("fallbackGroup").unwrap_or(&Value::Null), true);

    let sources: Vec<SourceDef> = raw
        .get("sources")
        .and_then(|x| x.as_array())
        .map(|arr| {
            arr.iter()
                .map(|s| {
                    let root_tpl = s.get("root").and_then(|x| x.as_str()).unwrap_or("").to_string();
                    SourceDef {
                        id: s.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                        tool: s.get("tool").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                        root: resolve_source_root(&root_tpl, app_dir),
                        root_template: root_tpl,
                        filter: s.get("filter").and_then(|x| x.as_str()).unwrap_or("*").to_string(),
                        parser: s.get("parser").and_then(|x| x.as_str()).unwrap_or("generic-jsonl").to_string(),
                        enabled: s.get("enabled").and_then(|x| x.as_bool()).unwrap_or(true),
                        optional: s.get("optional").and_then(|x| x.as_bool()).unwrap_or(false),
                        use_project_index: s.get("useProjectIndex").and_then(|x| x.as_bool()).unwrap_or(false),
                    }
                })
                .collect()
        })
        .unwrap_or_default();

    let primary_group_id = raw
        .get("primaryGroupId")
        .and_then(|x| x.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| groups.first().map(|g| g.id.clone()).unwrap_or_else(|| "unknown".into()));

    let price_updated_at = raw.get("priceUpdatedAt").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let price_effective_from = raw
        .get("priceEffectiveFrom")
        .and_then(|x| x.as_str())
        .unwrap_or(&price_updated_at)
        .to_string();

    let provider_plugins = raw.get("providerPlugins").cloned().unwrap_or_else(|| json!([]));
    let data_dir = app_dir.join("data");
    let (default_dev_id, default_dev_name) = ensure_device_identity(&data_dir);
    let device_id = runtime
        .get("deviceId")
        .and_then(|x| x.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().to_string())
        .unwrap_or(default_dev_id);
    let device_name = runtime
        .get("deviceName")
        .and_then(|x| x.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().to_string())
        .unwrap_or(default_dev_name);
    let pricing_sync_source = runtime
        .get("pricingSyncSource")
        .and_then(|x| x.as_str())
        .unwrap_or("openrouter")
        .to_string();
    let pricing_sync_custom_url = runtime
        .get("pricingSyncCustomUrl")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();

    Ok(MonitorConfig {
        app_dir: app_dir.to_path_buf(),
        usd_to_cny: raw.get("usdToCny").and_then(|x| x.as_f64()).unwrap_or(7.1),
        primary_group_id,
        price_updated_at,
        price_effective_from,
        pricing_version: raw.get("pricingVersion").and_then(|x| x.as_str()).unwrap_or("").to_string(),
        pricing_fingerprint,
        pricing_history_mode: runtime
            .get("pricingHistoryMode")
            .and_then(|x| x.as_str())
            .unwrap_or("preserve-first")
            .to_string(),
        source_watch_enabled: runtime
            .get("sourceChangeWatchEnabled")
            .and_then(|x| x.as_bool())
            .unwrap_or(true),
        device_id,
        device_name,
        pricing_sync_source,
        pricing_sync_custom_url,
        anomaly: AnomalySettings {
            enabled: anom.get("enabled").and_then(|x| x.as_bool()).unwrap_or(true),
            window_days: anom.get("windowDays").and_then(|x| x.as_u64()).unwrap_or(14) as usize,
            warn_ratio: anom.get("warnRatio").and_then(|x| x.as_f64()).unwrap_or(2.5),
            critical_ratio: anom.get("criticalRatio").and_then(|x| x.as_f64()).unwrap_or(4.0),
            burst_tokens: anom.get("burstTokens").and_then(|x| x.as_i64()).unwrap_or(0),
            daily_budget_cny: anom.get("dailyBudgetCny").and_then(|x| x.as_f64()).unwrap_or(0.0),
            notify: anom.get("notify").and_then(|x| x.as_bool()).unwrap_or(true),
            context_warn_tokens: anom.get("contextWarnTokens").and_then(|x| x.as_i64()).unwrap_or(250_000),
            project_budget_cny: anom.get("projectBudgetCny").and_then(|x| x.as_f64()).unwrap_or(0.0),
            session_token_limit: anom.get("sessionTokenLimit").and_then(|x| x.as_i64()).unwrap_or(0),
        },
        sources,
        provider_plugins,
        groups,
        fallback_group,
        raw,
    })
}
