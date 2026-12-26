use crate::finops_shield::config::{CacheGuardConfig, CacheGuardResult, SessionPrefixState};
use chrono::Local;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;

pub(crate) fn sha256_full(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn sha256_short(bytes: &[u8]) -> String {
    sha256_full(bytes)[..16].to_string()
}

fn hash_json_opt(v: Option<&Value>) -> String {
    match v {
        Some(val) => {
            let bytes = serde_json::to_vec(val).unwrap_or_default();
            sha256_short(&bytes)
        }
        None => String::new(),
    }
}

/// Strips `cache_control` markers and collapses a single pure-text block array
/// back to a plain string so proxy-injected breakpoints never cause false drift.
fn canonicalize_for_drift_hash(v: &Value) -> Value {
    match v {
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, val) in map {
                if k == "cache_control" {
                    continue;
                }
                if k == "content" {
                    out.insert(k.clone(), canonicalize_text_or_blocks(val));
                } else {
                    out.insert(k.clone(), canonicalize_for_drift_hash(val));
                }
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(canonicalize_for_drift_hash).collect()),
        _ => v.clone(),
    }
}

fn canonicalize_text_or_blocks(v: &Value) -> Value {
    if let Value::Array(arr) = v {
        if arr.len() == 1 {
            if let Some(obj) = arr[0].as_object() {
                let is_pure_text = obj.get("type").and_then(|x| x.as_str()) == Some("text")
                    && obj.keys().all(|k| matches!(k.as_str(), "type" | "text" | "cache_control"));
                if is_pure_text {
                    if let Some(text) = obj.get("text") {
                        return text.clone();
                    }
                }
            }
        }
    }
    canonicalize_for_drift_hash(v)
}

fn hash_drift_field(v: Option<&Value>) -> String {
    match v {
        Some(val) => {
            let norm = canonicalize_text_or_blocks(val);
            let bytes = serde_json::to_vec(&norm).unwrap_or_default();
            sha256_short(&bytes)
        }
        None => String::new(),
    }
}

/// Derives a stable per-conversation session ID when clients omit `x-tm-session` / `x-session-id`.
pub fn derive_session_id(
    explicit_header: Option<&str>,
    body: Option<&Value>,
    protocol: &str,
) -> String {
    if let Some(h) = explicit_header.map(|s| s.trim()).filter(|s| !s.is_empty()) {
        return h.to_string();
    }
    let Some(bj) = body else {
        return "gateway-default".into();
    };
    let mut seed = String::new();
    if let Some(msgs) = bj.get("messages").and_then(|x| x.as_array()) {
        for m in msgs {
            if m.get("role").and_then(|x| x.as_str()) == Some("user") {
                if let Some(s) = m.get("content").and_then(|x| x.as_str()) {
                    seed = s.chars().take(512).collect();
                    break;
                } else if let Some(arr) = m.get("content").and_then(|x| x.as_array()) {
                    let text: String = arr
                        .iter()
                        .filter_map(|i| i.get("text").and_then(|x| x.as_str()))
                        .collect::<Vec<_>>()
                        .join("\n");
                    if !text.is_empty() {
                        seed = text.chars().take(512).collect();
                        break;
                    }
                }
            }
        }
    } else if let Some(contents) = bj.get("contents").and_then(|x| x.as_array()) {
        for c in contents {
            if c.get("role").and_then(|x| x.as_str()).unwrap_or("user") == "user" {
                if let Some(parts) = c.get("parts").and_then(|x| x.as_array()) {
                    let text: String = parts
                        .iter()
                        .filter_map(|p| p.get("text").and_then(|x| x.as_str()))
                        .collect::<Vec<_>>()
                        .join("\n");
                    if !text.is_empty() {
                        seed = text.chars().take(512).collect();
                        break;
                    }
                }
            }
        }
    }
    if seed.is_empty() {
        if let Some(sys) = bj.get("system") {
            let sys_bytes = serde_json::to_vec(sys).unwrap_or_default();
            if !sys_bytes.is_empty() {
                let h = sha256_full(&sys_bytes);
                return format!("auto-sys-{}", &h[..12]);
            }
        }
        return "gateway-default".into();
    }
    let material = format!("{protocol}|{seed}");
    let h = sha256_full(material.as_bytes());
    format!("auto-{}", &h[..12])
}

fn tool_sort_key(item: &Value) -> String {
    item.pointer("/function/name")
        .or_else(|| item.get("name"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

fn has_cache_control(v: &Value) -> bool {
    if v.get("cache_control").is_some() {
        return true;
    }
    if let Some(arr) = v.as_array() {
        return arr.iter().any(|item| item.get("cache_control").is_some());
    }
    if let Some(content) = v.get("content") {
        return has_cache_control(content);
    }
    false
}

/// Layer 1: Deterministic tool ordering, Anthropic `cache_control` breakpoint injection,
/// and per-session KV prefix drift detection. Never alters prompt semantics.
pub fn apply_cache_guard(
    body: &mut Value,
    protocol: &str,
    session: &str,
    cfg: &CacheGuardConfig,
    tracker: &mut HashMap<String, SessionPrefixState>,
) -> CacheGuardResult {
    let mut res = CacheGuardResult::default();
    if !cfg.enabled {
        return res;
    }
    let Some(obj) = body.as_object_mut() else {
        return res;
    };

    // 1. Stabilize `tools` array ordering deterministically
    if cfg.stabilize_tools {
        if let Some(Value::Array(tools)) = obj.get_mut("tools") {
            if !tools.is_empty() {
                res.tools_checked = true;
            }
            if tools.len() > 1 {
                let before: Vec<String> = tools.iter().map(tool_sort_key).collect();
                let mut after = before.clone();
                after.sort();
                if before != after {
                    tools.sort_by(|a, b| tool_sort_key(a).cmp(&tool_sort_key(b)));
                    res.tools_stabilized = true;
                    res.body_modified = true;
                }
            }
        }
    }

    // 2. Inject Anthropic ephemeral `cache_control` breakpoints when absent
    if cfg.inject_anthropic_cache_control && protocol.eq_ignore_ascii_case("anthropic") {
        if let Some(sys) = obj.get_mut("system") {
            match sys {
                Value::String(s) if s.len() >= 256 => {
                    let text = s.clone();
                    *sys = json!([
                        {
                            "type": "text",
                            "text": text,
                            "cache_control": { "type": "ephemeral" }
                        }
                    ]);
                    res.breakpoints_injected += 1;
                    res.body_modified = true;
                }
                Value::Array(arr)
                    if !arr.is_empty() && !arr.iter().any(|x| x.get("cache_control").is_some()) =>
                {
                    if let Some(last) = arr.last_mut().and_then(|x| x.as_object_mut()) {
                        last.insert("cache_control".into(), json!({ "type": "ephemeral" }));
                        res.breakpoints_injected += 1;
                        res.body_modified = true;
                    }
                }
                _ => {}
            }
        }
        if let Some(Value::Array(msgs)) = obj.get_mut("messages") {
            let already_marked = msgs.iter().any(has_cache_control);
            if !already_marked && msgs.len() >= 4 {
                let target_idx = msgs.len() - 3;
                if let Some(msg_obj) = msgs[target_idx].as_object_mut() {
                    if let Some(content) = msg_obj.get_mut("content") {
                        match content {
                            Value::String(s) if !s.is_empty() => {
                                let text = s.clone();
                                *content = json!([
                                    {
                                        "type": "text",
                                        "text": text,
                                        "cache_control": { "type": "ephemeral" }
                                    }
                                ]);
                                res.breakpoints_injected += 1;
                                res.body_modified = true;
                            }
                            Value::Array(arr) if !arr.is_empty() => {
                                if let Some(last) = arr.last_mut().and_then(|x| x.as_object_mut()) {
                                    last.insert(
                                        "cache_control".into(),
                                        json!({ "type": "ephemeral" }),
                                    );
                                    res.breakpoints_injected += 1;
                                    res.body_modified = true;
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    // 3. Detect prefix drift against previous request in same session.
    // Canonicalize `cache_control` and single-text block wrappers so proxy-injected
    // breakpoints never trigger false `history_mutated` or `system_prompt_changed` drift.
    if cfg.detect_prefix_drift && !session.is_empty() {
        let sys_h = hash_drift_field(obj.get("system"));
        let tools_h = hash_json_opt(obj.get("tools"));
        let msg_entries: Vec<(String, usize)> = obj
            .get("messages")
            .and_then(|x| x.as_array())
            .map(|arr| {
                arr.iter()
                    .map(|m| {
                        let norm = canonicalize_for_drift_hash(m);
                        let bytes = serde_json::to_vec(&norm).map(|b| b.len()).unwrap_or(0);
                        (sha256_short(&serde_json::to_vec(&norm).unwrap_or_default()), bytes)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let msg_hashes: Vec<String> = msg_entries.iter().map(|(h, _)| h.clone()).collect();
        let msg_lens: Vec<usize> = msg_entries.iter().map(|(_, l)| *l).collect();
        let full_msg_h = hash_drift_field(obj.get("messages"));
        let msg_len = msg_hashes.len();

        let mut reasons: Vec<String> = Vec::new();
        if let Some(prev) = tracker.get(session) {
            if !prev.system_hash.is_empty() && !sys_h.is_empty() && prev.system_hash != sys_h {
                reasons.push("system_prompt_changed".into());
            }
            if !prev.tools_hash.is_empty() && !tools_h.is_empty() && prev.tools_hash != tools_h {
                reasons.push("tools_schema_changed".into());
            }
            if prev.messages_len >= 2 && msg_len >= prev.messages_len {
                if let Some(diff_idx) = prev
                    .prefix_hashes
                    .iter()
                    .zip(msg_hashes.iter())
                    .position(|(a, b)| a != b)
                {
                    let old_b = prev.prefix_lens.get(diff_idx).copied().unwrap_or(0);
                    let new_b = msg_lens.get(diff_idx).copied().unwrap_or(0);
                    reasons.push(format!("history_mutated(msg#{diff_idx},{old_b}B->{new_b}B)"));
                }
            }
        }

        if !reasons.is_empty() {
            res.drift_detected = true;
            res.drift_reason = reasons.join(",");
        }

        // True LRU bound by oldest `last_seen_ms` to prevent unbounded growth
        if tracker.len() >= 256 && !tracker.contains_key(session) {
            if let Some(oldest_key) = tracker
                .iter()
                .min_by_key(|(_, st)| st.last_seen_ms)
                .map(|(k, _)| k.clone())
            {
                tracker.remove(&oldest_key);
            }
        }
        tracker.insert(
            session.to_string(),
            SessionPrefixState {
                system_hash: sys_h,
                tools_hash: tools_h,
                full_messages_hash: full_msg_h,
                messages_len: msg_len,
                prefix_hashes: msg_hashes,
                prefix_lens: msg_lens,
                last_seen_ms: Local::now().timestamp_millis(),
            },
        );
    }

    res
}
