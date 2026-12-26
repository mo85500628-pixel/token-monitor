use crate::balance::build_http_agent;
use crate::config::{write_json_atomic, ContextTier, MonitorConfig, PriceRate};
use crate::pricing::{get_record_group, round4};
use chrono::Local;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::Path;

pub const OPENROUTER_MODELS_URL: &str = "https://openrouter.ai/api/v1/models";
pub const LITELLM_PRICES_URL: &str =
    "https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteModelPrice {
    pub raw_id: String,
    pub match_key: String,
    pub group_id: String,
    pub group_label: String,
    pub currency: String,
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    #[serde(default)]
    pub cache_write_5m: f64,
    #[serde(default)]
    pub cache_write_1h: f64,
    #[serde(default)]
    pub reasoning: f64,
    #[serde(default)]
    pub tiers: Vec<ContextTier>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PricingDiffItem {
    pub group_id: String,
    pub group_label: String,
    pub match_key: String,
    pub action: String, // "add" | "update" | "skip_pinned"
    pub old_input: Option<f64>,
    pub old_output: Option<f64>,
    pub old_cache_read: Option<f64>,
    pub new_input: f64,
    pub new_output: f64,
    pub new_cache_read: f64,
    pub new_cache_write: f64,
    #[serde(default)]
    pub new_cache_write_5m: f64,
    #[serde(default)]
    pub new_cache_write_1h: f64,
    #[serde(default)]
    pub new_reasoning: f64,
    #[serde(default)]
    pub new_tiers: Vec<ContextTier>,
    pub currency: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PricingSyncPreview {
    pub ok: bool,
    pub source: String,
    pub source_url: String,
    pub fetched_count: usize,
    pub added_count: usize,
    pub updated_count: usize,
    pub skipped_pinned_count: usize,
    pub items: Vec<PricingDiffItem>,
    pub error: String,
}

fn parse_f64_any(v: Option<&Value>) -> f64 {
    let Some(val) = v else { return 0.0 };
    let n = if let Some(f) = val.as_f64() {
        f
    } else if let Some(s) = val.as_str() {
        s.trim().parse::<f64>().unwrap_or(0.0)
    } else {
        0.0
    };
    if n.is_finite() && n >= 0.0 {
        n
    } else {
        0.0
    }
}

fn normalize_match_key(raw_id: &str) -> String {
    let trimmed = raw_id.trim();
    if let Some((_, tail)) = trimmed.rsplit_once('/') {
        let cleaned = tail.split(':').next().unwrap_or(tail).trim();
        if !cleaned.is_empty() {
            return cleaned.to_lowercase();
        }
    }
    trimmed.split(':').next().unwrap_or(trimmed).trim().to_lowercase()
}

fn convert_usd_to_group_currency(val_usd: f64, group_currency: &str, usd_to_cny: f64) -> f64 {
    if group_currency.eq_ignore_ascii_case("CNY") {
        round4(val_usd * usd_to_cny)
    } else {
        round4(val_usd)
    }
}

/// Parses OpenRouter `/api/v1/models`, LiteLLM `model_prices_and_context_window.json`,
/// or native Token Monitor pricing JSON into normalized `RemoteModelPrice` entries.
pub fn parse_remote_pricing_payload(cfg: &MonitorConfig, raw: &Value) -> Vec<RemoteModelPrice> {
    let mut out = Vec::new();

    // Format 1: OpenRouter { "data": [ { "id": "anthropic/claude-sonnet-4", "pricing": { "prompt": "0.000003", ... } } ] }
    if let Some(arr) = raw.get("data").and_then(|x| x.as_array()) {
        for item in arr {
            let Some(raw_id) = item.get("id").and_then(|x| x.as_str()) else {
                continue;
            };
            let Some(p) = item.get("pricing") else {
                continue;
            };
            let in_usd = parse_f64_any(p.get("prompt")) * 1e6;
            let out_usd = parse_f64_any(p.get("completion")) * 1e6;
            if in_usd <= 0.0 && out_usd <= 0.0 {
                continue;
            }
            let cr_usd = parse_f64_any(p.get("input_cache_read")) * 1e6;
            let cw_usd = parse_f64_any(p.get("input_cache_write")) * 1e6;
            let reason_usd = parse_f64_any(p.get("internal_reasoning")) * 1e6;

            let grp = get_record_group(cfg, raw_id);
            if grp.id == cfg.fallback_group.id {
                continue;
            }
            let match_key = normalize_match_key(raw_id);
            if match_key.is_empty() {
                continue;
            }
            out.push(RemoteModelPrice {
                raw_id: raw_id.to_string(),
                match_key,
                group_id: grp.id.clone(),
                group_label: grp.label.clone(),
                currency: grp.currency.clone(),
                input: convert_usd_to_group_currency(in_usd, &grp.currency, cfg.usd_to_cny),
                output: convert_usd_to_group_currency(out_usd, &grp.currency, cfg.usd_to_cny),
                cache_read: convert_usd_to_group_currency(cr_usd, &grp.currency, cfg.usd_to_cny),
                cache_write: convert_usd_to_group_currency(cw_usd, &grp.currency, cfg.usd_to_cny),
                cache_write_5m: 0.0,
                cache_write_1h: 0.0,
                reasoning: convert_usd_to_group_currency(reason_usd, &grp.currency, cfg.usd_to_cny),
                tiers: Vec::new(),
            });
        }
        return out;
    }

    // Format 2: Native Token Monitor exported pricing JSON { "groups": [...] }
    if let Some(groups) = raw.get("groups").and_then(|x| x.as_array()) {
        for g in groups {
            let gid = g.get("id").and_then(|x| x.as_str()).unwrap_or("");
            let target_grp = cfg.groups.iter().find(|x| x.id == gid);
            let src_cur = g.get("currency").and_then(|x| x.as_str()).unwrap_or("USD");
            let Some(models) = g.pointer("/pricing/models").and_then(|x| x.as_array()) else {
                continue;
            };
            for m in models {
                let mkey = m.get("match").and_then(|x| x.as_str()).unwrap_or("").trim();
                if mkey.is_empty() {
                    continue;
                }
                let grp = target_grp.unwrap_or_else(|| get_record_group(cfg, mkey));
                if grp.id == cfg.fallback_group.id {
                    continue;
                }
                let convert = |val: f64| -> f64 {
                    if src_cur.eq_ignore_ascii_case(&grp.currency) {
                        round4(val)
                    } else if src_cur.eq_ignore_ascii_case("USD") && grp.currency.eq_ignore_ascii_case("CNY") {
                        round4(val * cfg.usd_to_cny)
                    } else if src_cur.eq_ignore_ascii_case("CNY") && grp.currency.eq_ignore_ascii_case("USD") && cfg.usd_to_cny > 0.0 {
                        round4(val / cfg.usd_to_cny)
                    } else {
                        round4(val)
                    }
                };
                let tiers: Vec<ContextTier> = m
                    .get("tiers")
                    .and_then(|x| x.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|t| serde_json::from_value::<ContextTier>(t.clone()).ok())
                            .collect()
                    })
                    .unwrap_or_default();
                out.push(RemoteModelPrice {
                    raw_id: mkey.to_string(),
                    match_key: mkey.to_lowercase(),
                    group_id: grp.id.clone(),
                    group_label: grp.label.clone(),
                    currency: grp.currency.clone(),
                    input: convert(parse_f64_any(m.get("input"))),
                    output: convert(parse_f64_any(m.get("output"))),
                    cache_read: convert(parse_f64_any(m.get("cacheRead"))),
                    cache_write: convert(parse_f64_any(m.get("cacheWrite"))),
                    cache_write_5m: convert(parse_f64_any(m.get("cacheWrite5m"))),
                    cache_write_1h: convert(parse_f64_any(m.get("cacheWrite1h"))),
                    reasoning: convert(parse_f64_any(m.get("reasoning"))),
                    tiers,
                });
            }
        }
        return out;
    }

    // Format 3: LiteLLM map { "claude-sonnet-4": { "input_cost_per_token": 3e-6, ... } }
    if let Some(map) = raw.as_object() {
        for (raw_id, val) in map {
            if raw_id == "sample_spec" || !val.is_object() {
                continue;
            }
            if let Some(mode) = val.get("mode").and_then(|x| x.as_str()) {
                if mode != "chat" && mode != "completion" && mode != "responses" {
                    continue;
                }
            }
            let in_usd = parse_f64_any(val.get("input_cost_per_token")) * 1e6;
            let out_usd = parse_f64_any(val.get("output_cost_per_token")) * 1e6;
            if in_usd <= 0.0 && out_usd <= 0.0 {
                continue;
            }
            let grp = get_record_group(cfg, raw_id);
            if grp.id == cfg.fallback_group.id {
                continue;
            }
            let match_key = normalize_match_key(raw_id);
            if match_key.is_empty() {
                continue;
            }
            let cr_usd = parse_f64_any(val.get("cache_read_input_token_cost")) * 1e6;
            let cw_usd = parse_f64_any(val.get("cache_creation_input_token_cost")) * 1e6;
            let cw1h_usd = parse_f64_any(val.get("cache_creation_input_token_cost_above_1hr")) * 1e6;

            let mut tiers = Vec::new();
            let in_200k = parse_f64_any(val.get("input_cost_per_token_above_200k_tokens")) * 1e6;
            let out_200k = parse_f64_any(val.get("output_cost_per_token_above_200k_tokens")) * 1e6;
            if in_200k > 0.0 || out_200k > 0.0 {
                let cr_200k = parse_f64_any(val.get("cache_read_input_token_cost_above_200k_tokens")) * 1e6;
                let cw_200k = parse_f64_any(val.get("cache_creation_input_token_cost_above_200k_tokens")) * 1e6;
                tiers.push(ContextTier {
                    min_context_tokens: 200_000,
                    mode: "whole_turn".into(),
                    input: convert_usd_to_group_currency(if in_200k > 0.0 { in_200k } else { in_usd }, &grp.currency, cfg.usd_to_cny),
                    output: convert_usd_to_group_currency(if out_200k > 0.0 { out_200k } else { out_usd }, &grp.currency, cfg.usd_to_cny),
                    cache_read: convert_usd_to_group_currency(if cr_200k > 0.0 { cr_200k } else { cr_usd }, &grp.currency, cfg.usd_to_cny),
                    cache_write: convert_usd_to_group_currency(if cw_200k > 0.0 { cw_200k } else { cw_usd }, &grp.currency, cfg.usd_to_cny),
                    cache_write_5m: 0.0,
                    cache_write_1h: 0.0,
                    reasoning: 0.0,
                });
            }
            let in_128k = parse_f64_any(val.get("input_cost_per_token_above_128k_tokens")) * 1e6;
            let out_128k = parse_f64_any(val.get("output_cost_per_token_above_128k_tokens")) * 1e6;
            if in_128k > 0.0 || out_128k > 0.0 {
                tiers.push(ContextTier {
                    min_context_tokens: 128_000,
                    mode: "whole_turn".into(),
                    input: convert_usd_to_group_currency(if in_128k > 0.0 { in_128k } else { in_usd }, &grp.currency, cfg.usd_to_cny),
                    output: convert_usd_to_group_currency(if out_128k > 0.0 { out_128k } else { out_usd }, &grp.currency, cfg.usd_to_cny),
                    cache_read: convert_usd_to_group_currency(cr_usd, &grp.currency, cfg.usd_to_cny),
                    cache_write: convert_usd_to_group_currency(cw_usd, &grp.currency, cfg.usd_to_cny),
                    cache_write_5m: 0.0,
                    cache_write_1h: 0.0,
                    reasoning: 0.0,
                });
            }

            out.push(RemoteModelPrice {
                raw_id: raw_id.to_string(),
                match_key,
                group_id: grp.id.clone(),
                group_label: grp.label.clone(),
                currency: grp.currency.clone(),
                input: convert_usd_to_group_currency(in_usd, &grp.currency, cfg.usd_to_cny),
                output: convert_usd_to_group_currency(out_usd, &grp.currency, cfg.usd_to_cny),
                cache_read: convert_usd_to_group_currency(cr_usd, &grp.currency, cfg.usd_to_cny),
                cache_write: convert_usd_to_group_currency(cw_usd, &grp.currency, cfg.usd_to_cny),
                cache_write_5m: 0.0,
                cache_write_1h: convert_usd_to_group_currency(cw1h_usd, &grp.currency, cfg.usd_to_cny),
                reasoning: 0.0,
                tiers,
            });
        }
    }

    out
}

fn rate_changed(old: &PriceRate, new_p: &RemoteModelPrice) -> bool {
    let diff = |a: f64, b: f64| -> bool {
        if a == 0.0 && b == 0.0 {
            return false;
        }
        let base = a.abs().max(b.abs()).max(0.0001);
        (a - b).abs() / base > 0.005
    };
    diff(old.input, new_p.input)
        || diff(old.output, new_p.output)
        || (new_p.cache_read > 0.0 && diff(old.cache_read, new_p.cache_read))
        || (new_p.cache_write > 0.0 && diff(old.cache_write, new_p.cache_write))
        || (!new_p.tiers.is_empty() && old.tiers.is_empty())
}

pub fn build_pricing_diff(
    cfg: &MonitorConfig,
    source: &str,
    source_url: &str,
    remote_items: Vec<RemoteModelPrice>,
    only_existing_and_popular: bool,
) -> PricingSyncPreview {
    // Deduplicate remote items by (group_id, match_key), preferring items that carry tiers or cache_read
    let mut dedup: HashMap<(String, String), RemoteModelPrice> = HashMap::new();
    for item in remote_items {
        let key = (item.group_id.clone(), item.match_key.clone());
        let replace = match dedup.get(&key) {
            None => true,
            Some(prev) => {
                (item.tiers.len() > prev.tiers.len())
                    || (item.tiers.len() == prev.tiers.len() && item.cache_read > prev.cache_read)
            }
        };
        if replace {
            dedup.insert(key, item);
        }
    }

    let fetched_count = dedup.len();
    let mut items = Vec::new();
    let mut added_count = 0usize;
    let mut updated_count = 0usize;
    let mut skipped_pinned_count = 0usize;

    for g in &cfg.groups {
        let existing_map: HashMap<String, &PriceRate> = g
            .pricing
            .models
            .iter()
            .map(|m| (m.match_key.to_lowercase(), m))
            .collect();

        let mut group_remote: Vec<&RemoteModelPrice> = dedup
            .values()
            .filter(|r| r.group_id == g.id)
            .collect();
        group_remote.sort_by(|a, b| a.match_key.cmp(&b.match_key));

        for r in group_remote {
            if let Some(&old) = existing_map.get(&r.match_key) {
                if old.pinned {
                    skipped_pinned_count += 1;
                    items.push(PricingDiffItem {
                        group_id: g.id.clone(),
                        group_label: g.label.clone(),
                        match_key: old.match_key.clone(),
                        action: "skip_pinned".into(),
                        old_input: Some(old.input),
                        old_output: Some(old.output),
                        old_cache_read: Some(old.cache_read),
                        new_input: r.input,
                        new_output: r.output,
                        new_cache_read: r.cache_read,
                        new_cache_write: r.cache_write,
                        new_cache_write_5m: r.cache_write_5m,
                        new_cache_write_1h: r.cache_write_1h,
                        new_reasoning: r.reasoning,
                        new_tiers: r.tiers.clone(),
                        currency: g.currency.clone(),
                    });
                } else if rate_changed(old, r) {
                    updated_count += 1;
                    items.push(PricingDiffItem {
                        group_id: g.id.clone(),
                        group_label: g.label.clone(),
                        match_key: old.match_key.clone(),
                        action: "update".into(),
                        old_input: Some(old.input),
                        old_output: Some(old.output),
                        old_cache_read: Some(old.cache_read),
                        new_input: r.input,
                        new_output: r.output,
                        new_cache_read: if r.cache_read > 0.0 { r.cache_read } else { old.cache_read },
                        new_cache_write: if r.cache_write > 0.0 { r.cache_write } else { old.cache_write },
                        new_cache_write_5m: if r.cache_write_5m > 0.0 { r.cache_write_5m } else { old.cache_write_5m },
                        new_cache_write_1h: if r.cache_write_1h > 0.0 { r.cache_write_1h } else { old.cache_write_1h },
                        new_reasoning: if r.reasoning > 0.0 { r.reasoning } else { old.reasoning },
                        new_tiers: if !r.tiers.is_empty() { r.tiers.clone() } else { old.tiers.clone() },
                        currency: g.currency.clone(),
                    });
                }
            } else if !only_existing_and_popular || is_notable_coding_model(&r.match_key) {
                added_count += 1;
                items.push(PricingDiffItem {
                    group_id: g.id.clone(),
                    group_label: g.label.clone(),
                    match_key: r.match_key.clone(),
                    action: "add".into(),
                    old_input: None,
                    old_output: None,
                    old_cache_read: None,
                    new_input: r.input,
                    new_output: r.output,
                    new_cache_read: r.cache_read,
                    new_cache_write: r.cache_write,
                    new_cache_write_5m: r.cache_write_5m,
                    new_cache_write_1h: r.cache_write_1h,
                    new_reasoning: r.reasoning,
                    new_tiers: r.tiers.clone(),
                    currency: g.currency.clone(),
                });
            }
        }
    }

    PricingSyncPreview {
        ok: true,
        source: source.to_string(),
        source_url: source_url.to_string(),
        fetched_count,
        added_count,
        updated_count,
        skipped_pinned_count,
        items,
        error: String::new(),
    }
}

fn is_notable_coding_model(key: &str) -> bool {
    let k = key.to_lowercase();
    if k.contains("free") || k.contains("extended") || k.contains("beta") || k.contains("preview") && k.len() > 38 {
        return false;
    }
    let patterns = [
        "claude-sonnet", "claude-opus", "claude-haiku",
        "gpt-5", "gpt-4.1", "gpt-4o", "o3", "o4-mini", "codex",
        "gemini-2.5", "gemini-3", "gemini-4",
        "deepseek-chat", "deepseek-reasoner", "deepseek-v3", "deepseek-r1",
        "kimi-k2", "kimi-k3", "qwen3-coder", "qwen3-max", "qwen-2.5-coder",
        "glm-4.5", "glm-5", "grok-4", "grok-3", "grok-code", "devstral", "codestral",
        "minimax-m", "doubao-seed",
    ];
    patterns.iter().any(|p| k.contains(p))
}

pub fn resolve_pricing_source_url(source: &str, custom_url: &str) -> Result<(String, String), String> {
    let trimmed_custom = custom_url.trim();
    match source.trim().to_lowercase().as_str() {
        "openrouter" => Ok(("openrouter".into(), OPENROUTER_MODELS_URL.into())),
        "litellm" => Ok(("litellm".into(), LITELLM_PRICES_URL.into())),
        "custom" | "" if !trimmed_custom.is_empty() => {
            if !trimmed_custom.starts_with("http://") && !trimmed_custom.starts_with("https://") {
                return Err("自定义费率源 URL 必须以 http:// 或 https:// 开头".into());
            }
            Ok(("custom".into(), trimmed_custom.to_string()))
        }
        other if other.starts_with("http://") || other.starts_with("https://") => {
            Ok(("custom".into(), other.to_string()))
        }
        _ => Ok(("openrouter".into(), OPENROUTER_MODELS_URL.into())),
    }
}

pub fn fetch_and_preview_online_pricing(
    cfg: &MonitorConfig,
    source: &str,
    custom_url: &str,
    include_all_models: bool,
) -> PricingSyncPreview {
    let (src_name, url) = match resolve_pricing_source_url(source, custom_url) {
        Ok(pair) => pair,
        Err(e) => {
            return PricingSyncPreview {
                ok: false,
                source: source.to_string(),
                source_url: custom_url.to_string(),
                fetched_count: 0,
                added_count: 0,
                updated_count: 0,
                skipped_pinned_count: 0,
                items: Vec::new(),
                error: e,
            };
        }
    };
    let agent = match build_http_agent() {
        Ok(a) => a,
        Err(e) => {
            return PricingSyncPreview {
                ok: false,
                source: src_name,
                source_url: url,
                fetched_count: 0,
                added_count: 0,
                updated_count: 0,
                skipped_pinned_count: 0,
                items: Vec::new(),
                error: e,
            };
        }
    };
    let resp = match agent.get(&url).set("Accept", "application/json").call() {
        Ok(r) => r,
        Err(e) => {
            return PricingSyncPreview {
                ok: false,
                source: src_name,
                source_url: url,
                fetched_count: 0,
                added_count: 0,
                updated_count: 0,
                skipped_pinned_count: 0,
                items: Vec::new(),
                error: format!("拉取在线费率失败: {e}"),
            };
        }
    };
    let raw: Value = match resp.into_json() {
        Ok(v) => v,
        Err(e) => {
            return PricingSyncPreview {
                ok: false,
                source: src_name,
                source_url: url,
                fetched_count: 0,
                added_count: 0,
                updated_count: 0,
                skipped_pinned_count: 0,
                items: Vec::new(),
                error: format!("解析费率 JSON 失败: {e}"),
            };
        }
    };
    let parsed = parse_remote_pricing_payload(cfg, &raw);
    build_pricing_diff(cfg, &src_name, &url, parsed, !include_all_models)
}

pub fn apply_pricing_diff(
    config_path: &Path,
    backup_path: &Path,
    items: &[PricingDiffItem],
    source_label: &str,
) -> Result<Value, String> {
    let raw_text = fs::read_to_string(config_path).map_err(|e| format!("读取配置失败: {e}"))?;
    let mut current: Value =
        serde_json::from_str(raw_text.trim_start_matches('\u{feff}')).map_err(|e| e.to_string())?;

    // Save rollback snapshot before mutating
    let backup_payload = json!({
        "savedAt": Local::now().to_rfc3339(),
        "priceUpdatedAt": current.get("priceUpdatedAt").cloned().unwrap_or(Value::Null),
        "pricingVersion": current.get("pricingVersion").cloned().unwrap_or(Value::Null),
        "groups": current.get("groups").cloned().unwrap_or_else(|| json!([]))
    });
    write_json_atomic(backup_path, &backup_payload)?;

    let mut applied_added = 0usize;
    let mut applied_updated = 0usize;
    let mut skipped_pinned = 0usize;

    if let Some(groups) = current.get_mut("groups").and_then(|x| x.as_array_mut()) {
        for item in items {
            if item.action == "skip_pinned" {
                skipped_pinned += 1;
                continue;
            }
            let Some(grp) = groups
                .iter_mut()
                .find(|g| g.get("id").and_then(|x| x.as_str()) == Some(item.group_id.as_str()))
            else {
                continue;
            };
            if !grp["pricing"].is_object() {
                grp["pricing"] = json!({ "models": [] });
            }
            if !grp["pricing"]["models"].is_array() {
                grp["pricing"]["models"] = json!([]);
            }
            let Some(models) = grp.pointer_mut("/pricing/models").and_then(|x| x.as_array_mut()) else {
                continue;
            };
            let existing = models.iter_mut().find(|m| {
                m.get("match")
                    .and_then(|x| x.as_str())
                    .map(|s| s.eq_ignore_ascii_case(&item.match_key))
                    .unwrap_or(false)
            });
            if let Some(tm) = existing {
                if tm.get("pinned").and_then(|x| x.as_bool()) == Some(true) {
                    skipped_pinned += 1;
                    continue;
                }
                tm["input"] = json!(round4(item.new_input));
                tm["output"] = json!(round4(item.new_output));
                if item.new_cache_read > 0.0 {
                    tm["cacheRead"] = json!(round4(item.new_cache_read));
                }
                if item.new_cache_write > 0.0 {
                    tm["cacheWrite"] = json!(round4(item.new_cache_write));
                }
                if item.new_cache_write_5m > 0.0 {
                    tm["cacheWrite5m"] = json!(round4(item.new_cache_write_5m));
                }
                if item.new_cache_write_1h > 0.0 {
                    tm["cacheWrite1h"] = json!(round4(item.new_cache_write_1h));
                }
                if item.new_reasoning > 0.0 {
                    tm["reasoning"] = json!(round4(item.new_reasoning));
                }
                if !item.new_tiers.is_empty() {
                    tm["tiers"] = serde_json::to_value(&item.new_tiers).unwrap_or_else(|_| json!([]));
                }
                applied_updated += 1;
            } else if item.action == "add" {
                let mut obj = json!({
                    "match": item.match_key,
                    "input": round4(item.new_input),
                    "output": round4(item.new_output),
                    "cacheRead": round4(item.new_cache_read),
                });
                if item.new_cache_write > 0.0 {
                    obj["cacheWrite"] = json!(round4(item.new_cache_write));
                }
                if item.new_cache_write_5m > 0.0 {
                    obj["cacheWrite5m"] = json!(round4(item.new_cache_write_5m));
                }
                if item.new_cache_write_1h > 0.0 {
                    obj["cacheWrite1h"] = json!(round4(item.new_cache_write_1h));
                }
                if item.new_reasoning > 0.0 {
                    obj["reasoning"] = json!(round4(item.new_reasoning));
                }
                if !item.new_tiers.is_empty() {
                    obj["tiers"] = serde_json::to_value(&item.new_tiers).unwrap_or_else(|_| json!([]));
                }
                models.push(obj);
                applied_added += 1;
            }
        }
    }

    let today = Local::now().format("%Y-%m-%d").to_string();
    current["priceUpdatedAt"] = json!(today);
    current["pricingVersion"] = json!(format!("同步自 {source_label} ({})", Local::now().format("%Y-%m-%d %H:%M")));
    write_json_atomic(config_path, &current)?;

    Ok(json!({
        "ok": true,
        "added": applied_added,
        "updated": applied_updated,
        "skippedPinned": skipped_pinned,
        "backupAvailable": backup_path.exists()
    }))
}

pub fn rollback_pricing_backup(config_path: &Path, backup_path: &Path) -> Result<Value, String> {
    if !backup_path.exists() {
        return Err("尚无可供回滚的历史费率备份".into());
    }
    let bk_txt = fs::read_to_string(backup_path).map_err(|e| format!("读取备份失败: {e}"))?;
    let bk: Value = serde_json::from_str(&bk_txt).map_err(|e| e.to_string())?;
    let cur_txt = fs::read_to_string(config_path).map_err(|e| format!("读取配置失败: {e}"))?;
    let mut current: Value =
        serde_json::from_str(cur_txt.trim_start_matches('\u{feff}')).map_err(|e| e.to_string())?;

    if let Some(groups) = bk.get("groups") {
        current["groups"] = groups.clone();
    }
    if let Some(u) = bk.get("priceUpdatedAt") {
        current["priceUpdatedAt"] = u.clone();
    }
    if let Some(v) = bk.get("pricingVersion") {
        current["pricingVersion"] = v.clone();
    }
    write_json_atomic(config_path, &current)?;
    Ok(json!({
        "ok": true,
        "restoredFrom": bk.get("savedAt").and_then(|x| x.as_str()).unwrap_or("")
    }))
}
