use crate::config::write_json_atomic;
use chrono::Local;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

fn default_true() -> bool {
    true
}

fn default_offload_mode() -> String {
    "balanced".into()
}

fn default_min_bytes() -> usize {
    3072
}

fn default_large_code_bytes() -> usize {
    24_576
}

fn default_retention_hours() -> u64 {
    48
}

fn default_aux_max_chars() -> usize {
    2400
}

fn default_aux_keywords() -> String {
    "commit message,git commit,translate,翻译,润色,总结,summarize,解释一下,explain,format,格式化,起个标题,title".into()
}

fn default_headroom_url() -> String {
    "http://127.0.0.1:8787".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheGuardConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub stabilize_tools: bool,
    #[serde(default = "default_true")]
    pub inject_anthropic_cache_control: bool,
    #[serde(default = "default_true")]
    pub detect_prefix_drift: bool,
}

impl Default for CacheGuardConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            stabilize_tools: true,
            inject_anthropic_cache_control: true,
            detect_prefix_drift: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OffloadConfig {
    /// "off" | "conservative" | "balanced" | "aggressive"
    #[serde(default = "default_offload_mode")]
    pub mode: String,
    #[serde(default = "default_min_bytes")]
    pub min_bytes: usize,
    #[serde(default = "default_true")]
    pub save_original_file: bool,
    #[serde(default = "default_retention_hours")]
    pub retention_hours: u64,
    #[serde(default = "default_true")]
    pub skip_source_code: bool,
    /// When >= this size (bytes), summarize huge source files into line-numbered skeletons + saved original.
    /// Set 0 to never offload source code when `skip_source_code` is true.
    #[serde(default = "default_large_code_bytes")]
    pub large_code_min_bytes: usize,
}

impl Default for OffloadConfig {
    fn default() -> Self {
        Self {
            mode: default_offload_mode(),
            min_bytes: default_min_bytes(),
            save_original_file: true,
            retention_hours: default_retention_hours(),
            skip_source_code: true,
            large_code_min_bytes: default_large_code_bytes(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuxRoutingConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub target_model: String,
    #[serde(default = "default_aux_max_chars")]
    pub max_prompt_chars: usize,
    #[serde(default = "default_true")]
    pub lock_flagship_when_tools_present: bool,
    #[serde(default = "default_aux_keywords")]
    pub intent_keywords: String,
}

impl Default for AuxRoutingConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            target_model: String::new(),
            max_prompt_chars: default_aux_max_chars(),
            lock_flagship_when_tools_present: true,
            intent_keywords: default_aux_keywords(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeadroomBridgeConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_headroom_url")]
    pub base_url: String,
    #[serde(default = "default_true")]
    pub fail_open: bool,
}

impl Default for HeadroomBridgeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            base_url: default_headroom_url(),
            fail_open: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct FinOpsShieldConfig {
    #[serde(default)]
    pub cache_guard: CacheGuardConfig,
    #[serde(default)]
    pub offload: OffloadConfig,
    #[serde(default)]
    pub aux_routing: AuxRoutingConfig,
    #[serde(default)]
    pub headroom: HeadroomBridgeConfig,
}

#[derive(Debug, Clone, Default)]
pub struct SessionPrefixState {
    pub system_hash: String,
    pub tools_hash: String,
    pub full_messages_hash: String,
    pub messages_len: usize,
    pub prefix_hashes: Vec<String>,
    pub last_seen_ms: i64,
}

#[derive(Debug, Clone, Default)]
pub struct CacheGuardResult {
    pub body_modified: bool,
    pub tools_stabilized: bool,
    pub breakpoints_injected: u32,
    pub drift_detected: bool,
    pub drift_reason: String,
}

#[derive(Debug, Clone, Default)]
pub struct OffloadResult {
    pub offloaded_count: u32,
    pub replayed_count: u32,
    pub bytes_before: usize,
    pub bytes_after: usize,
    pub est_tokens_saved: i64,
    pub fresh_tokens_saved: i64,
    pub replay_tokens_saved: i64,
    pub saved_files: Vec<String>,
}

const REPLAY_INDEX_FILE: &str = "replay-index.json";
const SUMMARY_FILE_SUFFIX: &str = ".summary.txt";
const REPLAY_MAX_ENTRIES: usize = 4096;
const DUP_DEDUP_MIN_BYTES: usize = 2048;

fn is_internal_offload_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name == REPLAY_INDEX_FILE || name.ends_with(SUMMARY_FILE_SUFFIX)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OffloadReplayStore {
    #[serde(default)]
    entries: HashMap<String, String>,
    #[serde(default)]
    order: VecDeque<String>,
}

impl OffloadReplayStore {
    pub fn load(dir: &Path) -> Self {
        let p = dir.join(REPLAY_INDEX_FILE);
        fs::read_to_string(&p)
            .ok()
            .and_then(|s| serde_json::from_str::<Self>(s.trim_start_matches('\u{feff}')).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, dir: &Path) {
        let _ = fs::create_dir_all(dir);
        let p = dir.join(REPLAY_INDEX_FILE);
        if let Ok(val) = serde_json::to_value(self) {
            let _ = write_json_atomic(&p, &val);
        }
    }

    pub fn get(&self, raw_hash: &str) -> Option<&str> {
        self.entries.get(raw_hash).map(|s| s.as_str())
    }

    /// True LRU lookup: promotes hit entry to the back of `order`.
    pub fn get_touch(&mut self, raw_hash: &str) -> Option<String> {
        let val = self.entries.get(raw_hash)?.clone();
        if let Some(pos) = self.order.iter().position(|k| k == raw_hash) {
            self.order.remove(pos);
        }
        self.order.push_back(raw_hash.to_string());
        Some(val)
    }

    pub fn insert(&mut self, raw_hash: String, compacted: String) {
        if self.entries.contains_key(&raw_hash) {
            if let Some(pos) = self.order.iter().position(|k| k == &raw_hash) {
                self.order.remove(pos);
            }
        }
        self.order.push_back(raw_hash.clone());
        self.entries.insert(raw_hash, compacted);
        while self.order.len() > REPLAY_MAX_ENTRIES {
            if let Some(old) = self.order.pop_front() {
                self.entries.remove(&old);
            }
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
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

fn sha256_full(bytes: &[u8]) -> String {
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
                Value::Array(arr) if !arr.is_empty() && !arr.iter().any(|x| x.get("cache_control").is_some()) => {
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
                                    last.insert("cache_control".into(), json!({ "type": "ephemeral" }));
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

    // 3. Detect prefix drift against previous request in same session
    if cfg.detect_prefix_drift && !session.is_empty() {
        let sys_h = hash_json_opt(obj.get("system"));
        let tools_h = hash_json_opt(obj.get("tools"));
        let msg_hashes: Vec<String> = obj
            .get("messages")
            .and_then(|x| x.as_array())
            .map(|arr| arr.iter().map(|m| hash_json_opt(Some(m))).collect())
            .unwrap_or_default();
        let full_msg_h = hash_json_opt(obj.get("messages"));
        let msg_len = msg_hashes.len();

        let mut reasons: Vec<&str> = Vec::new();
        if let Some(prev) = tracker.get(session) {
            if !prev.system_hash.is_empty() && !sys_h.is_empty() && prev.system_hash != sys_h {
                reasons.push("system_prompt_changed");
            }
            if !prev.tools_hash.is_empty() && !tools_h.is_empty() && prev.tools_hash != tools_h {
                reasons.push("tools_schema_changed");
            }
            if prev.messages_len >= 2 && msg_len >= prev.messages_len {
                let prefix_ok = prev
                    .prefix_hashes
                    .iter()
                    .zip(msg_hashes.iter())
                    .all(|(a, b)| a == b);
                if !prefix_ok {
                    reasons.push("history_mutated");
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
                last_seen_ms: Local::now().timestamp_millis(),
            },
        );
    }

    res
}

fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            let _ = chars.next();
            while let Some(nc) = chars.next() {
                if ('@'..='~').contains(&nc) {
                    break;
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// Heuristic detector that avoids compressing actual source-code file reads.
pub fn looks_like_source_code(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    // Valid JSON payloads (arrays/objects) are structured tool outputs, not source code.
    if (trimmed.starts_with('[') || trimmed.starts_with('{'))
        && serde_json::from_str::<Value>(trimmed).is_ok()
    {
        return false;
    }
    let mut code_markers = 0usize;
    let mut numbered_lines = 0usize;
    for line in trimmed.lines().take(120) {
        let l = line.trim_start();
        if l.starts_with("fn ")
            || l.starts_with("pub fn ")
            || l.starts_with("pub async fn ")
            || l.starts_with("async fn ")
            || l.starts_with("impl ")
            || l.starts_with("struct ")
            || l.starts_with("pub struct ")
            || l.starts_with("enum ")
            || l.starts_with("function ")
            || l.starts_with("export ")
            || l.starts_with("import ")
            || l.starts_with("class ")
            || l.starts_with("def ")
            || l.starts_with("interface ")
            || l.starts_with("#include ")
            || l.starts_with("use std::")
            || l.starts_with("const ")
            || l.starts_with("let ")
        {
            code_markers += 1;
        }
        // Line-numbered code read format like `   42 | fn main()` or `42\tfn main()`
        let num_prefix: String = l.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !num_prefix.is_empty() && num_prefix.len() <= 6 {
            let rest = &l[num_prefix.len()..];
            if rest.starts_with('|') || rest.starts_with('\t') || rest.starts_with(": ") || rest.starts_with("->") {
                numbered_lines += 1;
            }
        }
    }
    code_markers >= 3 || numbered_lines >= 6
}

fn is_important_log_line(line: &str) -> bool {
    let low = line.to_ascii_lowercase();
    low.contains("error")
        || low.contains("warn")
        || low.contains("fail")
        || low.contains("panic")
        || low.contains("exception")
        || low.contains("traceback")
        || low.contains("fatal")
        || low.contains("errno")
}

fn summarize_json_array(arr: &[Value], mode: &str) -> Option<String> {
    if arr.len() < 12 {
        return None;
    }
    let (head_n, tail_n, max_anomalies) = match mode {
        "conservative" => (5, 3, 12),
        "aggressive" => (2, 1, 6),
        _ => (3, 2, 8),
    };
    let mut keys: Vec<String> = Vec::new();
    if let Some(Value::Object(map)) = arr.first() {
        keys = map.keys().take(16).cloned().collect();
    }
    let mut picked: Vec<Value> = Vec::new();
    let mut anomaly_indices = Vec::new();
    for (idx, item) in arr.iter().enumerate() {
        if idx < head_n || idx >= arr.len().saturating_sub(tail_n) {
            picked.push(item.clone());
            continue;
        }
        if anomaly_indices.len() < max_anomalies {
            let s = item.to_string();
            if is_important_log_line(&s) {
                anomaly_indices.push(idx);
                picked.push(item.clone());
            }
        }
    }
    let omitted = arr.len().saturating_sub(picked.len());
    let summary = json!({
        "summary": format!("JSON array compacted: {} total items, {} kept ({} anomalies), {} omitted", arr.len(), picked.len(), anomaly_indices.len(), omitted),
        "schemaKeys": keys,
        "sampleItems": picked,
    });
    serde_json::to_string_pretty(&summary).ok()
}

fn summarize_verbose_text(clean_text: &str, mode: &str) -> String {
    let lines: Vec<&str> = clean_text.lines().collect();
    let (head_n, tail_n, ctx_n, max_lines) = match mode {
        "conservative" => (30, 20, 5, 160),
        "aggressive" => (10, 8, 2, 65),
        _ => (20, 14, 3, 110),
    };
    if lines.len() <= head_n + tail_n {
        return clean_text.to_string();
    }

    let mut keep = vec![false; lines.len()];
    for i in 0..head_n.min(lines.len()) {
        keep[i] = true;
    }
    for i in lines.len().saturating_sub(tail_n)..lines.len() {
        keep[i] = true;
    }
    let mut err_hits = 0usize;
    for (idx, line) in lines.iter().enumerate() {
        if is_important_log_line(line) {
            err_hits += 1;
            let start = idx.saturating_sub(ctx_n);
            let end = (idx + ctx_n + 1).min(lines.len());
            for j in start..end {
                keep[j] = true;
            }
        }
    }

    let mut out_lines: Vec<String> = Vec::new();
    let mut omitted_run = 0usize;
    let mut prev_emitted = String::new();
    let mut dup_run = 0usize;

    for (idx, line) in lines.iter().enumerate() {
        if out_lines.len() >= max_lines {
            let rem = lines.len().saturating_sub(idx);
            out_lines.push(format!("... [{rem} more lines omitted] ..."));
            break;
        }
        if !keep[idx] {
            omitted_run += 1;
            continue;
        }
        if omitted_run > 0 {
            out_lines.push(format!("... [{omitted_run} non-error lines omitted] ..."));
            omitted_run = 0;
        }
        let norm = line.trim();
        if !norm.is_empty() && norm == prev_emitted {
            dup_run += 1;
            continue;
        }
        if dup_run > 0 {
            out_lines.push(format!("... [repeated {dup_run} identical lines] ..."));
            dup_run = 0;
        }
        prev_emitted = norm.to_string();
        let truncated: String = if line.chars().count() > 280 {
            format!("{}…", line.chars().take(280).collect::<String>())
        } else {
            (*line).to_string()
        };
        out_lines.push(truncated);
    }
    if dup_run > 0 {
        out_lines.push(format!("... [repeated {dup_run} identical lines] ..."));
    }
    if omitted_run > 0 && out_lines.len() < max_lines {
        out_lines.push(format!("... [{omitted_run} non-error lines omitted] ..."));
    }
    format!(
        "[Summary: {} total lines, {} error/warn lines flagged]\n{}",
        lines.len(),
        err_hits,
        out_lines.join("\n")
    )
}

fn prune_expired_offloads(dir: &Path, retention_hours: u64) {
    if retention_hours == 0 {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let max_age = Duration::from_secs(retention_hours.saturating_mul(3600));
    let now = SystemTime::now();
    for entry in rd.flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        if p.file_name().and_then(|n| n.to_str()) == Some(REPLAY_INDEX_FILE) {
            continue;
        }
        if let Ok(meta) = p.metadata() {
            if let Ok(mtime) = meta.modified() {
                if let Ok(age) = now.duration_since(mtime) {
                    if age > max_age {
                        let _ = fs::remove_file(&p);
                    }
                }
            }
        }
    }
}

fn content_addressed_offload_path(dir: &Path, raw_hash: &str) -> PathBuf {
    dir.join(format!("offload-{}.txt", &raw_hash[..16.min(raw_hash.len())]))
}

fn content_addressed_summary_path(dir: &Path, raw_hash: &str) -> PathBuf {
    dir.join(format!(
        "offload-{}{}",
        &raw_hash[..16.min(raw_hash.len())],
        SUMMARY_FILE_SUFFIX
    ))
}

fn save_offload_original(dir: &Path, content: &str, retention_hours: u64) -> Option<PathBuf> {
    fs::create_dir_all(dir).ok()?;
    let raw_hash = sha256_full(content.as_bytes());
    let path = content_addressed_offload_path(dir, &raw_hash);
    if !path.is_file() {
        prune_expired_offloads(dir, retention_hours);
        fs::write(&path, content.as_bytes()).ok()?;
    }
    Some(path)
}

fn offload_threshold(cfg: &OffloadConfig) -> usize {
    let min_b = cfg.min_bytes;
    match cfg.mode.trim().to_ascii_lowercase().as_str() {
        "conservative" => min_b.max(8_192),
        "aggressive" => min_b.max(1_536),
        _ => min_b.max(2_048),
    }
}

fn is_code_declaration_line(line: &str) -> bool {
    let l = line.trim_start();
    l.starts_with("fn ")
        || l.starts_with("pub fn ")
        || l.starts_with("pub async fn ")
        || l.starts_with("async fn ")
        || l.starts_with("impl ")
        || l.starts_with("struct ")
        || l.starts_with("pub struct ")
        || l.starts_with("enum ")
        || l.starts_with("pub enum ")
        || l.starts_with("trait ")
        || l.starts_with("pub trait ")
        || l.starts_with("mod ")
        || l.starts_with("pub mod ")
        || l.starts_with("function ")
        || l.starts_with("export ")
        || l.starts_with("class ")
        || l.starts_with("def ")
        || l.starts_with("async def ")
        || l.starts_with("interface ")
        || l.starts_with("type ")
        || l.starts_with("pub type ")
}

fn summarize_source_code_skeleton(clean_text: &str, mode: &str) -> String {
    let lines: Vec<&str> = clean_text.lines().collect();
    let (head_n, tail_n) = match mode {
        "conservative" => (50, 30),
        "aggressive" => (20, 12),
        _ => (35, 20),
    };
    if lines.len() <= head_n + tail_n {
        return clean_text.to_string();
    }
    let mut out = Vec::new();
    for (idx, line) in lines.iter().take(head_n).enumerate() {
        out.push(format!("L{}: {line}", idx + 1));
    }
    let mid_end = lines.len().saturating_sub(tail_n);
    let mut omitted = 0usize;
    let mut kept_decls = 0usize;
    for (idx, line) in lines.iter().enumerate().take(mid_end).skip(head_n) {
        if is_code_declaration_line(line) {
            if omitted > 0 {
                out.push(format!("... [{omitted} lines omitted] ..."));
                omitted = 0;
            }
            kept_decls += 1;
            let trimmed: String = if line.chars().count() > 220 {
                format!("{}…", line.chars().take(220).collect::<String>())
            } else {
                (*line).to_string()
            };
            out.push(format!("L{}: {trimmed}", idx + 1));
        } else {
            omitted += 1;
        }
    }
    if omitted > 0 {
        out.push(format!("... [{omitted} lines omitted] ..."));
    }
    for (idx, line) in lines.iter().enumerate().skip(mid_end) {
        out.push(format!("L{}: {line}", idx + 1));
    }
    format!(
        "[Source Skeleton: {} total lines, {} declarations indexed]\n{}",
        lines.len(),
        kept_decls,
        out.join("\n")
    )
}

fn try_offload_text(
    raw: &str,
    cfg: &OffloadConfig,
    dir: &Path,
) -> Option<(String, usize, usize, Option<String>)> {
    let threshold = offload_threshold(cfg);
    if raw.len() < threshold || raw.contains("[Token Monitor Offload:") {
        return None;
    }
    let is_code = looks_like_source_code(raw);
    if is_code && cfg.skip_source_code && (cfg.large_code_min_bytes == 0 || raw.len() < cfg.large_code_min_bytes) {
        return None;
    }
    let clean = strip_ansi(raw);
    let compacted = if is_code {
        summarize_source_code_skeleton(&clean, &cfg.mode)
    } else if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(clean.trim()) {
        summarize_json_array(&arr, &cfg.mode).unwrap_or_else(|| summarize_verbose_text(&clean, &cfg.mode))
    } else if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(clean.trim()) {
        // Compact largest nested array if present
        let mut best: Option<String> = None;
        for (k, v) in &map {
            if let Value::Array(arr) = v {
                if arr.len() >= 12 {
                    if let Some(sub) = summarize_json_array(arr, &cfg.mode) {
                        best = Some(format!("[JSON field `{k}` compacted]\n{sub}"));
                        break;
                    }
                }
            }
        }
        best.unwrap_or_else(|| summarize_verbose_text(&clean, &cfg.mode))
    } else {
        summarize_verbose_text(&clean, &cfg.mode)
    };

    let saved_path = if cfg.save_original_file {
        save_offload_original(dir, raw, cfg.retention_hours)
    } else {
        None
    };
    let saved_str = saved_path
        .as_ref()
        .map(|p| p.to_string_lossy().to_string());
    let est_saved = ((raw.len().saturating_sub(compacted.len())) as f64 / 3.5).round() as i64;
    let footer = if let Some(ref p) = saved_str {
        format!(
            "\n\n[Token Monitor Offload: original {} bytes temporarily saved at `{p}` (auto-pruned after {}h; ~{} tokens saved). If still present, read/grep that file when exact omitted lines are needed.]",
            raw.len(),
            cfg.retention_hours,
            est_saved.max(0)
        )
    } else {
        format!(
            "\n\n[Token Monitor Offload: original {} bytes summarized (~{} tokens saved).]",
            raw.len(),
            est_saved.max(0)
        )
    };
    let final_text = format!("{compacted}{footer}");
    // Only apply when reduction is at least 25%
    if final_text.len() * 4 > raw.len() * 3 {
        if let Some(p) = saved_path {
            let _ = fs::remove_file(p);
        }
        return None;
    }
    Some((final_text, raw.len(), compacted.len(), saved_str))
}

fn extract_saved_path_from_summary(summary: &str) -> Option<&str> {
    const SAVED_TAG: &str = " saved at `";
    let pos = summary.rfind(SAVED_TAG)?;
    let rest = &summary[pos + SAVED_TAG.len()..];
    let end = rest.find('`')?;
    let p = &rest[..end];
    if p.is_empty() { None } else { Some(p) }
}

fn sanitize_stale_offload_path(summary: &str, dir: &Path, raw_hash: &str) -> String {
    let exists = extract_saved_path_from_summary(summary)
        .map(|p| Path::new(p).is_file())
        .unwrap_or_else(|| content_addressed_offload_path(dir, raw_hash).is_file());
    if exists {
        return summary.to_string();
    }
    const MARKER: &str = "\n\n[Token Monitor Offload: original ";
    const TEMP_TAG: &str = " temporarily saved at `";
    const SAVED_TAG: &str = " saved at `";
    const OLD_TAIL_1: &str = "). Read/grep that file if exact omitted lines are needed.]";
    const OLD_TAIL_2: &str = "). If still present, read/grep that file when exact omitted lines are needed.]";
    const NEW_TAIL: &str = "; cached original file cleared/expired).]";
    let Some(m_pos) = summary.rfind(MARKER) else {
        return summary.to_string();
    };
    let tail = &summary[m_pos..];
    let (s_rel, tag_len) = if let Some(p) = tail.find(TEMP_TAG) {
        (p, TEMP_TAG.len())
    } else if let Some(p) = tail.find(SAVED_TAG) {
        (p, SAVED_TAG.len())
    } else {
        return summary.to_string();
    };
    let after_saved = &tail[s_rel + tag_len..];
    let Some(end_bt) = after_saved.find("` (") else {
        return summary.to_string();
    };
    let mut fixed_tail = format!(
        "{} summarized ({}",
        &tail[..s_rel],
        &after_saved[end_bt + 3..]
    );
    if fixed_tail.ends_with(OLD_TAIL_1) {
        fixed_tail.truncate(fixed_tail.len() - OLD_TAIL_1.len());
        fixed_tail.push_str(NEW_TAIL);
    } else if fixed_tail.ends_with(OLD_TAIL_2) {
        fixed_tail.truncate(fixed_tail.len() - OLD_TAIL_2.len());
        fixed_tail.push_str(NEW_TAIL);
    }
    format!("{}{}", &summary[..m_pos], fixed_tail)
}

fn process_tool_string(
    s: &mut String,
    msg_idx: usize,
    is_new_turn: bool,
    cfg: &OffloadConfig,
    dir: &Path,
    replay: &mut OffloadReplayStore,
    seen_tool_hashes: &mut HashMap<String, usize>,
    res: &mut OffloadResult,
    dirty_replay: &mut bool,
) {
    if s.contains("[Token Monitor Offload:") {
        return;
    }
    let raw_hash = sha256_full(s.as_bytes());

    // 1. Zero-loss deterministic dedup for duplicate tool/code outputs (>= 2KB) within same request.
    // The FIRST occurrence stays untouched (or uses normal offload); subsequent identical copies point back to it.
    if s.len() >= DUP_DEDUP_MIN_BYTES {
        if let Some(&first_idx) = seen_tool_hashes.get(&raw_hash) {
            let before = s.len();
            let marker = format!(
                "[Token Monitor Offload: identical duplicate of earlier tool output at message #{first_idx} ({before} bytes, 100% unchanged). Refer to message #{first_idx} above.]"
            );
            let after = marker.len();
            if after < before {
                let saved_tok = ((before.saturating_sub(after)) as f64 / 3.5).round() as i64;
                res.replayed_count += 1;
                res.bytes_before += before;
                res.bytes_after += after;
                res.est_tokens_saved += saved_tok;
                if is_new_turn {
                    res.fresh_tokens_saved += saved_tok;
                } else {
                    res.replay_tokens_saved += saved_tok;
                }
                *s = marker;
                return;
            }
        } else {
            seen_tool_hashes.insert(raw_hash.clone(), msg_idx);
        }
    }

    // 2. True LRU replay hit
    // - History (`!is_new_turn`): NEVER mutate cached summary, preserving byte-exact KV prefix cache even if raw file was cleared.
    // - Fresh new turn (`is_new_turn`): ensure referenced file exists (or sanitize / regenerate), and bill savings at uncached rate.
    if let Some(cached) = replay.get_touch(&raw_hash) {
        let mut out_summary = cached;
        if is_new_turn {
            if let Some(path_str) = extract_saved_path_from_summary(&out_summary) {
                let p = Path::new(path_str);
                if !p.is_file() {
                    if cfg.save_original_file {
                        if p == content_addressed_offload_path(dir, &raw_hash) {
                            let _ = save_offload_original(dir, s, cfg.retention_hours);
                        } else {
                            // Legacy timestamped missing path on a brand-new turn -> fall through to Step 4
                            // so a valid content-addressed file & sidecar are written cleanly.
                            out_summary.clear();
                        }
                    } else {
                        let sanitized = sanitize_stale_offload_path(&out_summary, dir, &raw_hash);
                        if sanitized != out_summary {
                            let _ = fs::create_dir_all(dir);
                            let _ = fs::write(content_addressed_summary_path(dir, &raw_hash), sanitized.as_bytes());
                            replay.insert(raw_hash.clone(), sanitized.clone());
                            *dirty_replay = true;
                            out_summary = sanitized;
                        }
                    }
                }
            }
        }
        if !out_summary.is_empty() {
            let before = s.len();
            let after = out_summary.len();
            if after < before {
                let saved_tok = ((before.saturating_sub(after)) as f64 / 3.5).round() as i64;
                res.replayed_count += 1;
                res.bytes_before += before;
                res.bytes_after += after;
                res.est_tokens_saved += saved_tok;
                if is_new_turn {
                    res.fresh_tokens_saved += saved_tok;
                } else {
                    res.replay_tokens_saved += saved_tok;
                }
                *s = out_summary;
            }
            return;
        }
    }

    // 3. Zero-rebound verbatim disk recovery if replay-index.json was evicted/cleared/corrupted.
    // History MUST NEVER be mutated; emit `.summary.txt` byte-for-byte verbatim.
    if !is_new_turn {
        let sum_path = content_addressed_summary_path(dir, &raw_hash);
        if let Ok(cached) = fs::read_to_string(&sum_path) {
            let before = s.len();
            let after = cached.len();
            if !cached.is_empty() && after < before {
                let saved_tok = ((before.saturating_sub(after)) as f64 / 3.5).round() as i64;
                res.replayed_count += 1;
                res.bytes_before += before;
                res.bytes_after += after;
                res.est_tokens_saved += saved_tok;
                res.replay_tokens_saved += saved_tok;
                replay.insert(raw_hash, cached.clone());
                *dirty_replay = true;
                *s = cached;
            }
        }
        return;
    }

    // 4. Fresh new-turn tool output offload
    if let Some((new_s, before, _after, path_opt)) = try_offload_text(s, cfg, dir) {
        let after = new_s.len();
        let saved_tok = ((before.saturating_sub(after)) as f64 / 3.5).round() as i64;
        res.offloaded_count += 1;
        res.bytes_before += before;
        res.bytes_after += after;
        res.est_tokens_saved += saved_tok;
        res.fresh_tokens_saved += saved_tok;
        if let Some(p) = path_opt {
            res.saved_files.push(p);
        }
        let _ = fs::create_dir_all(dir);
        let sum_path = content_addressed_summary_path(dir, &raw_hash);
        let _ = fs::write(&sum_path, new_s.as_bytes());
        replay.insert(raw_hash, new_s.clone());
        *dirty_replay = true;
        *s = new_s;
    }
}

/// Layer 2: Hardened deterministic multi-turn Local Offloading.
/// - New-turn boundary: ALL tool outputs AFTER the last `assistant` message (catches `[assistant, tool, user]`).
/// - Duplicate tool/code outputs (>=2KB): deterministically deduplicated against the first copy.
/// - Replay cache: 4096-entry true LRU + content-addressed `offload-{hash16}.txt` deterministic disk recovery
///   so evicted/corrupt replay indexes NEVER rebound raw history or invalidate KV Cache.
pub fn apply_local_offload(
    body: &mut Value,
    protocol: &str,
    cfg: &OffloadConfig,
    dir: &Path,
    replay: &mut OffloadReplayStore,
) -> OffloadResult {
    let mut res = OffloadResult::default();
    if cfg.mode.trim().eq_ignore_ascii_case("off") {
        return res;
    }
    let Some(msgs) = body.get_mut("messages").and_then(|x| x.as_array_mut()) else {
        return res;
    };
    if msgs.is_empty() {
        return res;
    }

    let mut dirty_replay = false;
    let mut seen_tool_hashes: HashMap<String, usize> = HashMap::new();
    let new_turn_start = msgs
        .iter()
        .rposition(|m| m.get("role").and_then(|x| x.as_str()) == Some("assistant"))
        .map(|idx| idx + 1)
        .unwrap_or(0);

    if protocol.eq_ignore_ascii_case("anthropic") {
        for (idx, msg) in msgs.iter_mut().enumerate() {
            if msg.get("role").and_then(|x| x.as_str()) != Some("user") {
                continue;
            }
            let is_new_turn = idx >= new_turn_start;
            if let Some(Value::Array(blocks)) = msg.get_mut("content") {
                for b in blocks.iter_mut() {
                    if b.get("type").and_then(|x| x.as_str()) != Some("tool_result") {
                        continue;
                    }
                    if let Some(Value::String(s)) = b.get_mut("content") {
                        process_tool_string(s, idx, is_new_turn, cfg, dir, replay, &mut seen_tool_hashes, &mut res, &mut dirty_replay);
                    } else if let Some(Value::Array(inner)) = b.get_mut("content") {
                        for sub in inner.iter_mut() {
                            if sub.get("type").and_then(|x| x.as_str()) == Some("text") {
                                if let Some(Value::String(s)) = sub.get_mut("text") {
                                    process_tool_string(s, idx, is_new_turn, cfg, dir, replay, &mut seen_tool_hashes, &mut res, &mut dirty_replay);
                                }
                            }
                        }
                    }
                }
            }
        }
    } else {
        for (idx, msg) in msgs.iter_mut().enumerate() {
            let role = msg.get("role").and_then(|x| x.as_str()).unwrap_or("");
            if role != "tool" && role != "function" {
                continue;
            }
            let is_new_turn = idx >= new_turn_start;
            if let Some(Value::String(s)) = msg.get_mut("content") {
                process_tool_string(s, idx, is_new_turn, cfg, dir, replay, &mut seen_tool_hashes, &mut res, &mut dirty_replay);
            }
        }
    }

    if dirty_replay {
        replay.save(dir);
    }
    res
}

fn extract_last_user_text(body: &Value) -> String {
    if let Some(msgs) = body.get("messages").and_then(|x| x.as_array()) {
        for m in msgs.iter().rev() {
            if m.get("role").and_then(|x| x.as_str()) == Some("user") {
                if let Some(s) = m.get("content").and_then(|x| x.as_str()) {
                    return s.to_string();
                }
                if let Some(arr) = m.get("content").and_then(|x| x.as_array()) {
                    let parts: Vec<&str> = arr
                        .iter()
                        .filter_map(|i| i.get("text").and_then(|x| x.as_str()))
                        .collect();
                    if !parts.is_empty() {
                        return parts.join("\n");
                    }
                }
            }
        }
    }
    if let Some(contents) = body.get("contents").and_then(|x| x.as_array()) {
        for c in contents.iter().rev() {
            if c.get("role").and_then(|x| x.as_str()).unwrap_or("user") == "user" {
                if let Some(parts) = c.get("parts").and_then(|x| x.as_array()) {
                    let texts: Vec<&str> = parts
                        .iter()
                        .filter_map(|p| p.get("text").and_then(|x| x.as_str()))
                        .collect();
                    if !texts.is_empty() {
                        return texts.join("\n");
                    }
                }
            }
        }
    }
    String::new()
}

/// Layer 3: Matches non-tool auxiliary turns (summary, translate, commit msg, explain, etc.)
/// while locking flagship models whenever `tools` are present.
pub fn matches_aux_intent(
    body: &Value,
    cfg: &AuxRoutingConfig,
    total_chars: usize,
    has_tools: bool,
) -> bool {
    if !cfg.enabled || cfg.target_model.trim().is_empty() {
        return false;
    }
    if cfg.lock_flagship_when_tools_present && has_tools {
        return false;
    }
    if total_chars == 0 || (cfg.max_prompt_chars > 0 && total_chars > cfg.max_prompt_chars) {
        return false;
    }
    let last_user = extract_last_user_text(body).to_lowercase();
    if last_user.trim().is_empty() {
        return false;
    }
    if !cfg.lock_flagship_when_tools_present && has_tools {
        const CODING_VERBS: &[&str] = &[
            "修改", "改一下", "重构", "修复", "debug", "实现", "编译", "运行", "测试", "删除", "写入",
            "edit", "fix", "refactor", "implement", "build", "run", "write", "delete",
        ];
        if CODING_VERBS.iter().any(|v| last_user.contains(v)) {
            return false;
        }
    }
    cfg.intent_keywords
        .split(',')
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .any(|kw| last_user.contains(&kw))
}

pub fn offload_dir(app_dir: &Path) -> PathBuf {
    app_dir.join("data").join("offload")
}

pub fn get_offload_stats(app_dir: &Path) -> Value {
    let dir = offload_dir(app_dir);
    let mut file_count = 0u64;
    let mut total_bytes = 0u64;
    if let Ok(rd) = fs::read_dir(&dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_file() && !is_internal_offload_file(&p) {
                file_count += 1;
                total_bytes += p.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
    }
    json!({
        "ok": true,
        "dir": dir.to_string_lossy(),
        "fileCount": file_count,
        "totalBytes": total_bytes,
    })
}

pub fn clear_offload_files(app_dir: &Path) -> Result<Value, String> {
    let dir = offload_dir(app_dir);
    let mut deleted = 0u64;
    let mut freed = 0u64;
    if let Ok(rd) = fs::read_dir(&dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if !p.is_file() || is_internal_offload_file(&p) {
                continue;
            }
            let sz = p.metadata().map(|m| m.len()).unwrap_or(0);
            if fs::remove_file(&p).is_ok() {
                deleted += 1;
                freed += sz;
            }
        }
    }
    Ok(json!({
        "ok": true,
        "deletedFiles": deleted,
        "freedBytes": freed,
    }))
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

/// Optional Headroom Proxy bridge probe (`GET <base_url>/stats`).
pub fn probe_headroom_stats(base_url: &str) -> Value {
    let base = base_url.trim().trim_end_matches('/');
    let url = format!("{base}/stats");
    if !base.to_ascii_lowercase().starts_with("http://")
        && !base.to_ascii_lowercase().starts_with("https://")
    {
        return json!({
            "ok": false,
            "reachable": false,
            "baseUrl": base,
            "latencyMs": 0,
            "error": "Headroom 地址必须以 http:// 或 https:// 开头",
        });
    }
    let mut builder = ureq::AgentBuilder::new()
        .try_proxy_from_env(!is_local_url(&url))
        .timeout(Duration::from_secs(4));
    if let Ok(tls) = native_tls::TlsConnector::new() {
        builder = builder.tls_connector(Arc::new(tls));
    }
    let agent = builder.build();
    let t0 = Instant::now();
    match agent.get(&url).call() {
        Ok(resp) => {
            let latency_ms = t0.elapsed().as_millis() as u64;
            let status = resp.status();
            let stats = resp.into_json::<Value>().unwrap_or(Value::Null);
            json!({
                "ok": true,
                "reachable": true,
                "status": status,
                "baseUrl": base,
                "latencyMs": latency_ms,
                "stats": stats,
            })
        }
        Err(ureq::Error::Status(code, _)) => json!({
            "ok": false,
            "reachable": true,
            "status": code,
            "baseUrl": base,
            "latencyMs": t0.elapsed().as_millis() as u64,
            "error": format!("Headroom /stats 返回 HTTP {code}"),
        }),
        Err(ureq::Error::Transport(t)) => json!({
            "ok": false,
            "reachable": false,
            "status": 0,
            "baseUrl": base,
            "latencyMs": t0.elapsed().as_millis() as u64,
            "error": format!("未检测到本地 Headroom 服务: {t}"),
        }),
    }
}
