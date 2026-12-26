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

fn default_max_storage_mb() -> u64 {
    200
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
    /// Redact common API keys / Bearer tokens / passwords / PEM keys before writing offload files & summaries.
    #[serde(default = "default_true")]
    pub redact_secrets: bool,
    /// Total storage quota (MB) for `data/offload/`. `0` = unlimited. Oldest raw files are evicted first.
    #[serde(default = "default_max_storage_mb")]
    pub max_storage_mb: u64,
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
            redact_secrets: true,
            max_storage_mb: default_max_storage_mb(),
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
    pub prefix_lens: Vec<usize>,
    pub last_seen_ms: i64,
}

#[derive(Debug, Clone, Default)]
pub struct CacheGuardResult {
    pub body_modified: bool,
    pub tools_checked: bool,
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
    pub details: Vec<String>,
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
        let msg_entries: Vec<(String, usize)> = obj
            .get("messages")
            .and_then(|x| x.as_array())
            .map(|arr| {
                arr.iter()
                    .map(|m| {
                        let bytes = serde_json::to_vec(m).map(|b| b.len()).unwrap_or(0);
                        (hash_json_opt(Some(m)), bytes)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let msg_hashes: Vec<String> = msg_entries.iter().map(|(h, _)| h.clone()).collect();
        let msg_lens: Vec<usize> = msg_entries.iter().map(|(_, l)| *l).collect();
        let full_msg_h = hash_json_opt(obj.get("messages"));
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

/// Weighted token estimator: ASCII bytes ≈ 3.8 B/tok, non-ASCII (CJK) bytes ≈ 2.0 B/tok.
pub fn estimate_tokens_weighted(text: &str) -> i64 {
    let mut ascii_bytes = 0usize;
    let mut non_ascii_bytes = 0usize;
    for b in text.as_bytes() {
        if b.is_ascii() {
            ascii_bytes += 1;
        } else {
            non_ascii_bytes += 1;
        }
    }
    ((ascii_bytes as f64 / 3.8) + (non_ascii_bytes as f64 / 2.0)).round() as i64
}

fn est_saved_tokens(before: &str, after: &str) -> i64 {
    (estimate_tokens_weighted(before) - estimate_tokens_weighted(after)).max(0)
}

fn is_tok_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.'
}

fn redact_prefixed_tokens(input: &str, prefix: &str, min_rest: usize, replacement: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let bytes = input.as_bytes();
    while let Some(rel) = input[i..].find(prefix) {
        let start = i + rel;
        let boundary_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let rest_start = start + prefix.len();
        let mut end = rest_start;
        while end < bytes.len() && is_tok_char(bytes[end]) {
            end += 1;
        }
        if boundary_ok && end - rest_start >= min_rest {
            out.push_str(&input[i..start]);
            out.push_str(replacement);
            i = end;
        } else {
            out.push_str(&input[i..rest_start]);
            i = rest_start;
        }
    }
    out.push_str(&input[i..]);
    out
}

fn redact_kv_secrets(line: &str) -> String {
    const KEYS: &[&str] = &[
        "password",
        "passwd",
        "secret",
        "api_key",
        "apikey",
        "access_token",
        "auth_token",
        "cookie",
        "authorization",
    ];
    let low = line.to_ascii_lowercase();
    for key in KEYS {
        if let Some(pos) = low.find(key) {
            let after_key = pos + key.len();
            let boundary_ok = pos == 0 || !low.as_bytes()[pos - 1].is_ascii_alphanumeric();
            if !boundary_ok || after_key >= line.len() {
                continue;
            }
            let rest = &line[after_key..];
            let trimmed = rest.trim_start_matches(|c: char| c == ' ' || c == '\t' || c == '"' || c == '\'');
            if !(trimmed.starts_with('=') || trimmed.starts_with(':')) {
                continue;
            }
            let sep_off = line.len() - trimmed.len() + 1;
            let val_raw = &line[sep_off..];
            let val_trim = val_raw.trim_start_matches(|c: char| c == ' ' || c == '\t');
            let val_prefix_len = val_raw.len() - val_trim.len();
            let val_start = sep_off + val_prefix_len;
            let quote = val_trim.chars().next().filter(|c| *c == '"' || *c == '\'');
            let inner_start = if quote.is_some() { val_start + 1 } else { val_start };
            if inner_start >= line.len() {
                continue;
            }
            let inner = &line[inner_start..];
            let val_len = if let Some(q) = quote {
                inner.find(q).unwrap_or(inner.len())
            } else {
                inner
                    .find(|c: char| c.is_whitespace() || c == '&' || c == ';' || c == ',' || c == ')')
                    .unwrap_or(inner.len())
            };
            let val = &inner[..val_len];
            if val.len() >= 6 && !val.contains("[REDACTED") {
                return format!(
                    "{}[REDACTED]{}",
                    &line[..inner_start],
                    &line[inner_start + val_len..]
                );
            }
        }
    }
    line.to_string()
}

/// Zero-dependency secret redactor for offload files and summaries.
pub fn redact_sensitive_text(text: &str) -> String {
    let mut s = text.to_string();
    // 1. PEM private key blocks
    while let Some(b_pos) = s.find("-----BEGIN ") {
        if !s[b_pos..].starts_with("-----BEGIN ") {
            break;
        }
        let Some(nl) = s[b_pos..].find("PRIVATE KEY-----") else {
            break;
        };
        let end_marker = "-----END ";
        let search_from = b_pos + nl + "PRIVATE KEY-----".len();
        let end_pos = s[search_from..]
            .find(end_marker)
            .and_then(|rel| {
                let ep = search_from + rel;
                s[ep..].find("KEY-----").map(|k| ep + k + "KEY-----".len())
            })
            .unwrap_or(s.len());
        s.replace_range(b_pos..end_pos, "[REDACTED:private_key]");
    }
    // 2. Known API key / token prefixes
    for (pref, min_len) in [
        ("sk-", 16),
        ("ghp_", 16),
        ("github_pat_", 16),
        ("AIza", 20),
        ("AKIA", 16),
        ("xoxb-", 16),
        ("xoxp-", 16),
        ("xoxa-", 16),
    ] {
        if s.contains(pref) {
            s = redact_prefixed_tokens(&s, pref, min_len, "[REDACTED:api_key]");
        }
    }
    // 3. Bearer tokens (case-insensitive check for common casings)
    for bearer in ["Bearer ", "bearer ", "BEARER "] {
        if s.contains(bearer) {
            s = redact_prefixed_tokens(&s, bearer, 16, "Bearer [REDACTED:token]");
        }
    }
    // 4. Key-value secrets line-by-line
    let has_kv = {
        let low = s.to_ascii_lowercase();
        ["password", "passwd", "secret", "api_key", "apikey", "access_token", "auth_token", "cookie", "authorization"]
            .iter()
            .any(|k| low.contains(k))
    };
    if has_kv {
        s = s
            .split('\n')
            .map(redact_kv_secrets)
            .collect::<Vec<_>>()
            .join("\n");
    }
    s
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ToolOutputKind {
    Unknown,
    SourceCode(String),
    CommandLog,
    GitDiff,
}

#[derive(Debug, Clone)]
struct ToolCallHint {
    tool_name: String,
    kind: ToolOutputKind,
}

fn code_ext_from_path(path: &str) -> Option<String> {
    const EXTS: &[&str] = &[
        ".rs", ".go", ".java", ".kt", ".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ".py",
        ".c", ".cc", ".cpp", ".cxx", ".h", ".hpp", ".cs", ".rb", ".php", ".swift", ".scala",
        ".vue", ".svelte", ".lua", ".zig", ".sql", ".css", ".scss", ".html",
    ];
    let clean = path.trim().trim_matches('"').trim_matches('\'').to_ascii_lowercase();
    EXTS.iter().find(|e| clean.ends_with(*e)).map(|e| (*e).to_string())
}

fn classify_tool_call(tool_name: &str, args: &Value) -> ToolCallHint {
    let low_name = tool_name.trim().to_ascii_lowercase();
    let is_read = matches!(
        low_name.as_str(),
        "read" | "read_file" | "view_file" | "view_code_item" | "cat" | "open_file" | "get_file"
    );
    let is_shell = matches!(
        low_name.as_str(),
        "bash" | "run_command" | "execute_command" | "shell" | "terminal" | "exec" | "powershell" | "grep" | "rg"
    );
    let parsed_args = if let Some(s) = args.as_str() {
        serde_json::from_str::<Value>(s).unwrap_or(Value::Null)
    } else {
        args.clone()
    };
    let path_str = parsed_args
        .get("file_path")
        .or_else(|| parsed_args.get("path"))
        .or_else(|| parsed_args.get("target_file"))
        .or_else(|| parsed_args.get("filePath"))
        .or_else(|| parsed_args.get("Path"))
        .and_then(|x| x.as_str())
        .unwrap_or("");
    let cmd_str = parsed_args
        .get("command")
        .or_else(|| parsed_args.get("cmd"))
        .or_else(|| parsed_args.get("CommandLine"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    let kind = if is_read {
        if let Some(ext) = code_ext_from_path(path_str) {
            ToolOutputKind::SourceCode(ext)
        } else {
            ToolOutputKind::Unknown
        }
    } else if is_shell {
        if cmd_str.contains("git diff") || cmd_str.contains("git show") {
            ToolOutputKind::GitDiff
        } else {
            ToolOutputKind::CommandLog
        }
    } else if let Some(ext) = code_ext_from_path(path_str) {
        ToolOutputKind::SourceCode(ext)
    } else {
        ToolOutputKind::Unknown
    };
    ToolCallHint {
        tool_name: tool_name.to_string(),
        kind,
    }
}

fn build_tool_call_hints(body: &Value, protocol: &str) -> HashMap<String, ToolCallHint> {
    let mut map = HashMap::new();
    if protocol.eq_ignore_ascii_case("anthropic") {
        if let Some(msgs) = body.get("messages").and_then(|x| x.as_array()) {
            for m in msgs {
                if m.get("role").and_then(|x| x.as_str()) != Some("assistant") {
                    continue;
                }
                if let Some(arr) = m.get("content").and_then(|x| x.as_array()) {
                    for b in arr {
                        if b.get("type").and_then(|x| x.as_str()) == Some("tool_use") {
                            let id = b.get("id").and_then(|x| x.as_str()).unwrap_or("");
                            let name = b.get("name").and_then(|x| x.as_str()).unwrap_or("");
                            let input = b.get("input").unwrap_or(&Value::Null);
                            if !id.is_empty() {
                                map.insert(id.to_string(), classify_tool_call(name, input));
                            }
                        }
                    }
                }
            }
        }
    } else if let Some(items) = body.get("input").and_then(|x| x.as_array()) {
        for it in items {
            if it.get("type").and_then(|x| x.as_str()) == Some("function_call") {
                let id = it
                    .get("call_id")
                    .or_else(|| it.get("id"))
                    .and_then(|x| x.as_str())
                    .unwrap_or("");
                let name = it.get("name").and_then(|x| x.as_str()).unwrap_or("");
                let args = it.get("arguments").unwrap_or(&Value::Null);
                if !id.is_empty() {
                    map.insert(id.to_string(), classify_tool_call(name, args));
                }
            }
        }
    } else if let Some(msgs) = body.get("messages").and_then(|x| x.as_array()) {
        for m in msgs {
            if m.get("role").and_then(|x| x.as_str()) != Some("assistant") {
                continue;
            }
            if let Some(tcs) = m.get("tool_calls").and_then(|x| x.as_array()) {
                for tc in tcs {
                    let id = tc.get("id").and_then(|x| x.as_str()).unwrap_or("");
                    let name = tc.pointer("/function/name").and_then(|x| x.as_str()).unwrap_or("");
                    let args = tc.pointer("/function/arguments").unwrap_or(&Value::Null);
                    if !id.is_empty() {
                        map.insert(id.to_string(), classify_tool_call(name, args));
                    }
                }
            }
        }
    }
    map
}

fn looks_like_git_diff(text: &str) -> bool {
    text.contains("diff --git ")
        || (text.contains("--- a/") && text.contains("+++ b/") && text.contains("@@ "))
}

fn summarize_git_diff(clean_text: &str, mode: &str) -> String {
    let max_changes_per_file = match mode {
        "conservative" => 120,
        "aggressive" => 40,
        _ => 70,
    };
    let mut out = Vec::new();
    let mut file_changes = 0usize;
    let mut file_omitted = 0usize;
    let mut file_count = 0usize;
    let mut total_omitted = 0usize;
    let flush_omitted = |out: &mut Vec<String>, count: &mut usize, total: &mut usize| {
        if *count > 0 {
            out.push(format!("... [{count} diff lines omitted in this file] ..."));
            *total += *count;
            *count = 0;
        }
    };
    for line in clean_text.lines() {
        if line.starts_with("diff --git ") {
            flush_omitted(&mut out, &mut file_omitted, &mut total_omitted);
            file_count += 1;
            file_changes = 0;
            out.push(line.to_string());
        } else if line.starts_with("index ")
            || line.starts_with("--- ")
            || line.starts_with("+++ ")
            || line.starts_with("@@ ")
            || line.starts_with("new file mode")
            || line.starts_with("deleted file mode")
            || line.starts_with("rename ")
        {
            flush_omitted(&mut out, &mut file_omitted, &mut total_omitted);
            out.push(line.to_string());
        } else if file_changes < max_changes_per_file {
            file_changes += 1;
            let trimmed: String = if line.chars().count() > 240 {
                format!("{}…", line.chars().take(240).collect::<String>())
            } else {
                line.to_string()
            };
            out.push(trimmed);
        } else {
            file_omitted += 1;
        }
    }
    flush_omitted(&mut out, &mut file_omitted, &mut total_omitted);
    format!(
        "[Git Diff Summary: {file_count} files, {total_omitted} lines folded]\n{}",
        out.join("\n")
    )
}

/// Detects assistant tool_call IDs that re-read or grep `data/offload/offload-*.txt` files.
pub fn detect_offload_reread_call_ids(body: &Value, protocol: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let mentions_offload = |s: &str| {
        let low = s.to_ascii_lowercase();
        low.contains("offload-")
            && (low.contains(".txt") || low.contains("data/offload") || low.contains("data\\offload"))
    };
    if protocol.eq_ignore_ascii_case("anthropic") {
        if let Some(msgs) = body.get("messages").and_then(|x| x.as_array()) {
            for m in msgs {
                if m.get("role").and_then(|x| x.as_str()) != Some("assistant") {
                    continue;
                }
                if let Some(arr) = m.get("content").and_then(|x| x.as_array()) {
                    for b in arr {
                        if b.get("type").and_then(|x| x.as_str()) == Some("tool_use") {
                            let id = b.get("id").and_then(|x| x.as_str()).unwrap_or("");
                            let raw_in = b.get("input").map(|v| v.to_string()).unwrap_or_default();
                            if !id.is_empty() && mentions_offload(&raw_in) {
                                ids.push(id.to_string());
                            }
                        }
                    }
                }
            }
        }
    } else if let Some(items) = body.get("input").and_then(|x| x.as_array()) {
        for it in items {
            if it.get("type").and_then(|x| x.as_str()) == Some("function_call") {
                let id = it
                    .get("call_id")
                    .or_else(|| it.get("id"))
                    .and_then(|x| x.as_str())
                    .unwrap_or("");
                let raw_in = it.get("arguments").map(|v| v.to_string()).unwrap_or_default();
                if !id.is_empty() && mentions_offload(&raw_in) {
                    ids.push(id.to_string());
                }
            }
        }
    } else if let Some(msgs) = body.get("messages").and_then(|x| x.as_array()) {
        for m in msgs {
            if m.get("role").and_then(|x| x.as_str()) != Some("assistant") {
                continue;
            }
            if let Some(tcs) = m.get("tool_calls").and_then(|x| x.as_array()) {
                for tc in tcs {
                    let id = tc.get("id").and_then(|x| x.as_str()).unwrap_or("");
                    let raw_in = tc
                        .pointer("/function/arguments")
                        .map(|v| v.to_string())
                        .unwrap_or_default();
                    if !id.is_empty() && mentions_offload(&raw_in) {
                        ids.push(id.to_string());
                    }
                }
            }
        }
    }
    ids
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
            || l.starts_with("pub enum ")
            || l.starts_with("func ")
            || l.starts_with("package ")
            || l.starts_with("public class ")
            || l.starts_with("private class ")
            || l.starts_with("public interface ")
            || l.starts_with("protected ")
            || l.starts_with("int main(")
            || l.starts_with("void ")
            || l.starts_with("static inline ")
            || l.starts_with("#pragma ")
            || l.starts_with("function ")
            || l.starts_with("export ")
            || l.starts_with("import ")
            || l.starts_with("class ")
            || l.starts_with("def ")
            || l.starts_with("async def ")
            || l.starts_with("interface ")
            || l.starts_with("#include ")
            || l.starts_with("use std::")
            || (l.starts_with("const ") && l.contains('='))
            || (l.starts_with("let ") && l.contains('='))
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

fn prune_offload_storage(dir: &Path, retention_hours: u64, max_storage_mb: u64) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let max_age = if retention_hours > 0 {
        Some(Duration::from_secs(retention_hours.saturating_mul(3600)))
    } else {
        None
    };
    let now = SystemTime::now();
    let mut raw_files: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
    let mut summary_files: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
    let mut total_bytes = 0u64;

    for entry in rd.flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name == REPLAY_INDEX_FILE {
            continue;
        }
        let Ok(meta) = p.metadata() else {
            continue;
        };
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let sz = meta.len();
        if let Some(age_limit) = max_age {
            if let Ok(age) = now.duration_since(mtime) {
                if age > age_limit {
                    let _ = fs::remove_file(&p);
                    continue;
                }
            }
        }
        total_bytes += sz;
        if name.ends_with(SUMMARY_FILE_SUFFIX) {
            summary_files.push((p, sz, mtime));
        } else {
            raw_files.push((p, sz, mtime));
        }
    }

    if max_storage_mb == 0 {
        return;
    }
    let max_bytes = max_storage_mb.saturating_mul(1024 * 1024);
    if total_bytes <= max_bytes {
        return;
    }
    raw_files.sort_by_key(|(_, _, mt)| *mt);
    for (p, sz, _) in raw_files {
        if total_bytes <= max_bytes {
            break;
        }
        if fs::remove_file(&p).is_ok() {
            total_bytes = total_bytes.saturating_sub(sz);
        }
    }
    if total_bytes > max_bytes {
        summary_files.sort_by_key(|(_, _, mt)| *mt);
        for (p, sz, _) in summary_files {
            if total_bytes <= max_bytes {
                break;
            }
            if fs::remove_file(&p).is_ok() {
                total_bytes = total_bytes.saturating_sub(sz);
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

fn save_offload_original(
    dir: &Path,
    raw_hash: &str,
    content_to_write: &str,
    retention_hours: u64,
    max_storage_mb: u64,
) -> Option<PathBuf> {
    fs::create_dir_all(dir).ok()?;
    let path = content_addressed_offload_path(dir, raw_hash);
    if !path.is_file() {
        prune_offload_storage(dir, retention_hours, max_storage_mb);
        fs::write(&path, content_to_write.as_bytes()).ok()?;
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
        || l.starts_with("func ")
        || l.starts_with("public class ")
        || l.starts_with("private class ")
        || l.starts_with("public interface ")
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

enum OffloadOutcome {
    Applied {
        text: String,
        before: usize,
        saved_path: Option<String>,
        kind_tag: &'static str,
    },
    Skipped(&'static str),
}

fn try_offload_text(
    raw: &str,
    raw_hash: &str,
    cfg: &OffloadConfig,
    dir: &Path,
    hint: Option<&ToolCallHint>,
) -> OffloadOutcome {
    let threshold = offload_threshold(cfg);
    if raw.len() < threshold {
        return OffloadOutcome::Skipped("below_min_bytes");
    }
    if raw.contains("[Token Monitor Offload:") {
        return OffloadOutcome::Skipped("already_offloaded");
    }
    let is_code = match hint.map(|h| &h.kind) {
        Some(ToolOutputKind::SourceCode(_)) => true,
        Some(ToolOutputKind::CommandLog) | Some(ToolOutputKind::GitDiff) => false,
        _ => looks_like_source_code(raw),
    };
    if is_code && cfg.skip_source_code && (cfg.large_code_min_bytes == 0 || raw.len() < cfg.large_code_min_bytes) {
        return OffloadOutcome::Skipped("source_code");
    }
    let safe_raw: std::borrow::Cow<str> = if cfg.redact_secrets {
        std::borrow::Cow::Owned(redact_sensitive_text(raw))
    } else {
        std::borrow::Cow::Borrowed(raw)
    };
    let clean = strip_ansi(&safe_raw);
    let is_diff = matches!(hint.map(|h| &h.kind), Some(ToolOutputKind::GitDiff))
        || (!is_code && looks_like_git_diff(&clean));

    let (compacted, kind_tag) = if is_code {
        (summarize_source_code_skeleton(&clean, &cfg.mode), "code_skeleton")
    } else if is_diff {
        (summarize_git_diff(&clean, &cfg.mode), "git_diff")
    } else if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(clean.trim()) {
        (
            summarize_json_array(&arr, &cfg.mode).unwrap_or_else(|| summarize_verbose_text(&clean, &cfg.mode)),
            "json_array",
        )
    } else if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(clean.trim()) {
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
        (
            best.unwrap_or_else(|| summarize_verbose_text(&clean, &cfg.mode)),
            "json_obj",
        )
    } else {
        (summarize_verbose_text(&clean, &cfg.mode), "log")
    };

    let saved_path = if cfg.save_original_file {
        save_offload_original(dir, raw_hash, &safe_raw, cfg.retention_hours, cfg.max_storage_mb)
    } else {
        None
    };
    let saved_str = saved_path
        .as_ref()
        .map(|p| p.to_string_lossy().to_string());
    let est_saved = est_saved_tokens(raw, &compacted);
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
        return OffloadOutcome::Skipped("low_reduction");
    }
    OffloadOutcome::Applied {
        text: final_text,
        before: raw.len(),
        saved_path: saved_str,
        kind_tag,
    }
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

fn push_detail(res: &mut OffloadResult, entry: String) {
    if res.details.len() < 6 {
        res.details.push(entry);
    }
}

fn format_hint_label(msg_idx: usize, hint: Option<&ToolCallHint>) -> String {
    match hint {
        Some(h) => match &h.kind {
            ToolOutputKind::SourceCode(ext) => format!("msg#{msg_idx}({} {ext})", h.tool_name),
            ToolOutputKind::GitDiff => format!("msg#{msg_idx}({} diff)", h.tool_name),
            ToolOutputKind::CommandLog => format!("msg#{msg_idx}({})", h.tool_name),
            ToolOutputKind::Unknown => format!("msg#{msg_idx}({})", h.tool_name),
        },
        None => format!("msg#{msg_idx}"),
    }
}

fn process_tool_string(
    s: &mut String,
    msg_idx: usize,
    is_new_turn: bool,
    cfg: &OffloadConfig,
    dir: &Path,
    hint: Option<&ToolCallHint>,
    replay: &mut OffloadReplayStore,
    seen_tool_hashes: &mut HashMap<String, usize>,
    res: &mut OffloadResult,
    dirty_replay: &mut bool,
) {
    if s.contains("[Token Monitor Offload:") {
        return;
    }
    let raw_hash = sha256_full(s.as_bytes());
    let label = format_hint_label(msg_idx, hint);

    // 1. Zero-loss deterministic dedup for duplicate tool/code outputs (>= 2KB) within same request.
    if s.len() >= DUP_DEDUP_MIN_BYTES {
        if let Some(&first_idx) = seen_tool_hashes.get(&raw_hash) {
            let before = s.len();
            let marker = format!(
                "[Token Monitor Offload: identical duplicate of earlier tool output at message #{first_idx} ({before} bytes, 100% unchanged). Refer to message #{first_idx} above.]"
            );
            let after = marker.len();
            if after < before {
                let saved_tok = est_saved_tokens(s, &marker);
                res.replayed_count += 1;
                res.bytes_before += before;
                res.bytes_after += after;
                res.est_tokens_saved += saved_tok;
                if is_new_turn {
                    res.fresh_tokens_saved += saved_tok;
                } else {
                    res.replay_tokens_saved += saved_tok;
                }
                push_detail(res, format!("{label}: {:.1}KB->{:.1}KB [dedup=#{first_idx}]", before as f64 / 1024.0, after as f64 / 1024.0));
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
                            let content_to_write = if cfg.redact_secrets {
                                std::borrow::Cow::Owned(redact_sensitive_text(s))
                            } else {
                                std::borrow::Cow::Borrowed(s.as_str())
                            };
                            let _ = save_offload_original(dir, &raw_hash, &content_to_write, cfg.retention_hours, cfg.max_storage_mb);
                        } else {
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
                let saved_tok = est_saved_tokens(s, &out_summary);
                res.replayed_count += 1;
                res.bytes_before += before;
                res.bytes_after += after;
                res.est_tokens_saved += saved_tok;
                if is_new_turn {
                    res.fresh_tokens_saved += saved_tok;
                } else {
                    res.replay_tokens_saved += saved_tok;
                }
                push_detail(res, format!("{label}: {:.1}KB->{:.1}KB [replay]", before as f64 / 1024.0, after as f64 / 1024.0));
                *s = out_summary;
            }
            return;
        }
    }

    // 3. Zero-rebound verbatim disk recovery if replay-index.json was evicted/cleared/corrupted.
    if !is_new_turn {
        let sum_path = content_addressed_summary_path(dir, &raw_hash);
        if let Ok(cached) = fs::read_to_string(&sum_path) {
            let before = s.len();
            let after = cached.len();
            if !cached.is_empty() && after < before {
                let saved_tok = est_saved_tokens(s, &cached);
                res.replayed_count += 1;
                res.bytes_before += before;
                res.bytes_after += after;
                res.est_tokens_saved += saved_tok;
                res.replay_tokens_saved += saved_tok;
                push_detail(res, format!("{label}: {:.1}KB->{:.1}KB [disk_recover]", before as f64 / 1024.0, after as f64 / 1024.0));
                replay.insert(raw_hash, cached.clone());
                *dirty_replay = true;
                *s = cached;
            }
        }
        return;
    }

    // 4. Fresh new-turn tool output offload
    match try_offload_text(s, &raw_hash, cfg, dir, hint) {
        OffloadOutcome::Applied {
            text: new_s,
            before,
            saved_path,
            kind_tag,
        } => {
            let after = new_s.len();
            let saved_tok = est_saved_tokens(s, &new_s);
            res.offloaded_count += 1;
            res.bytes_before += before;
            res.bytes_after += after;
            res.est_tokens_saved += saved_tok;
            res.fresh_tokens_saved += saved_tok;
            if let Some(p) = saved_path {
                res.saved_files.push(p);
            }
            let _ = fs::create_dir_all(dir);
            let sum_path = content_addressed_summary_path(dir, &raw_hash);
            let _ = fs::write(&sum_path, new_s.as_bytes());
            replay.insert(raw_hash, new_s.clone());
            *dirty_replay = true;
            push_detail(res, format!("{label}: {:.1}KB->{:.1}KB [{kind_tag}]", before as f64 / 1024.0, after as f64 / 1024.0));
            *s = new_s;
        }
        OffloadOutcome::Skipped(reason) => {
            if s.len() >= 1024 && reason != "below_min_bytes" {
                push_detail(res, format!("{label}: {:.1}KB [skip:{reason}]", s.len() as f64 / 1024.0));
            }
        }
    }
}

/// Layer 2: Hardened deterministic multi-turn Local Offloading.
/// Supports OpenAI Chat (`messages[]`), Anthropic Messages (`tool_result`),
/// Codex Responses API (`input[].function_call_output`), and Gemini (`contents[].parts[].functionResponse`).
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

    let tool_hints = build_tool_call_hints(body, protocol);
    let mut dirty_replay = false;
    let mut seen_tool_hashes: HashMap<String, usize> = HashMap::new();

    // Codex / OpenAI Responses API: `input[]`
    if let Some(items) = body.get_mut("input").and_then(|x| x.as_array_mut()) {
        let new_turn_start = items
            .iter()
            .rposition(|it| {
                let t = it.get("type").and_then(|x| x.as_str()).unwrap_or("");
                let r = it.get("role").and_then(|x| x.as_str()).unwrap_or("");
                t == "function_call" || r == "assistant"
            })
            .map(|idx| idx + 1)
            .unwrap_or(0);
        for (idx, item) in items.iter_mut().enumerate() {
            if item.get("type").and_then(|x| x.as_str()) != Some("function_call_output") {
                continue;
            }
            let call_id = item.get("call_id").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let hint = tool_hints.get(&call_id);
            let is_new_turn = idx >= new_turn_start;
            if let Some(Value::String(s)) = item.get_mut("output") {
                process_tool_string(s, idx, is_new_turn, cfg, dir, hint, replay, &mut seen_tool_hashes, &mut res, &mut dirty_replay);
            }
        }
        if dirty_replay {
            replay.save(dir);
        }
        return res;
    }

    // Gemini `contents[]`
    if protocol.eq_ignore_ascii_case("gemini") {
        if let Some(contents) = body.get_mut("contents").and_then(|x| x.as_array_mut()) {
            let new_turn_start = contents
                .iter()
                .rposition(|c| c.get("role").and_then(|x| x.as_str()) == Some("model"))
                .map(|idx| idx + 1)
                .unwrap_or(0);
            for (idx, c) in contents.iter_mut().enumerate() {
                let is_new_turn = idx >= new_turn_start;
                if let Some(Value::Array(parts)) = c.get_mut("parts") {
                    for p in parts.iter_mut() {
                        if let Some(Value::Object(resp_obj)) = p.pointer_mut("/functionResponse/response") {
                            for (_k, v) in resp_obj.iter_mut() {
                                if let Value::String(s) = v {
                                    process_tool_string(s, idx, is_new_turn, cfg, dir, None, replay, &mut seen_tool_hashes, &mut res, &mut dirty_replay);
                                }
                            }
                        }
                    }
                }
            }
            if dirty_replay {
                replay.save(dir);
            }
            return res;
        }
    }

    let Some(msgs) = body.get_mut("messages").and_then(|x| x.as_array_mut()) else {
        return res;
    };
    if msgs.is_empty() {
        return res;
    }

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
                    let tuid = b.get("tool_use_id").and_then(|x| x.as_str()).unwrap_or("").to_string();
                    let hint = tool_hints.get(&tuid);
                    if let Some(Value::String(s)) = b.get_mut("content") {
                        process_tool_string(s, idx, is_new_turn, cfg, dir, hint, replay, &mut seen_tool_hashes, &mut res, &mut dirty_replay);
                    } else if let Some(Value::Array(inner)) = b.get_mut("content") {
                        for sub in inner.iter_mut() {
                            if sub.get("type").and_then(|x| x.as_str()) == Some("text") {
                                if let Some(Value::String(s)) = sub.get_mut("text") {
                                    process_tool_string(s, idx, is_new_turn, cfg, dir, hint, replay, &mut seen_tool_hashes, &mut res, &mut dirty_replay);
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
            let tcid = msg.get("tool_call_id").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let hint = tool_hints.get(&tcid);
            let is_new_turn = idx >= new_turn_start;
            if let Some(Value::String(s)) = msg.get_mut("content") {
                process_tool_string(s, idx, is_new_turn, cfg, dir, hint, replay, &mut seen_tool_hashes, &mut res, &mut dirty_replay);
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

/// Layer 3: Matches non-tool auxiliary turns (summary, translate, commit msg, etc.)
/// with strict technical-question exclusions and sentence-start instruction matching.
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
    let last_user_raw = extract_last_user_text(body).to_lowercase();
    let last_user = last_user_raw.trim();
    if last_user.is_empty() {
        return false;
    }

    // High-precision standalone non-coding tasks (commit message / title / explicit translation)
    // take precedence when no tools are attached, even if the quoted subject mentions words like "fix ".
    const HIGH_PRECISION_PHRASES: &[&str] = &[
        "commit message", "git commit", "起个标题", "生成标题", "翻译成", "translate to", "translate into",
    ];
    if !has_tools && HIGH_PRECISION_PHRASES.iter().any(|ph| last_user.contains(ph)) {
        return true;
    }

    // Hard technical-question exclusion guard so critical debugging questions never downgrade
    const TECH_EXCLUSION_KEYWORDS: &[&str] = &[
        "为什么", "死锁", "报错", "异常", "堆栈", "崩溃", "竞态", "内存泄漏", "泄漏",
        "原理", "排查", "调试", "架构", "重构", "性能瓶颈", "修复",
        "bug", "deadlock", "stack trace", "traceback", "segfault", "panic",
        "race condition", "memory leak", "root cause", "why does", "debug", "refactor", "fix ",
    ];
    if TECH_EXCLUSION_KEYWORDS.iter().any(|ex| last_user.contains(ex)) {
        return false;
    }

    if !cfg.lock_flagship_when_tools_present && has_tools {
        const CODING_VERBS: &[&str] = &[
            "修改", "改一下", "重构", "修复", "实现", "编译", "运行", "测试", "删除", "写入",
            "edit", "implement", "build", "run", "write", "delete",
        ];
        if CODING_VERBS.iter().any(|v| last_user.contains(v)) {
            return false;
        }
    }

    // Strip common polite lead-in phrases before checking instruction prefix
    let mut core = last_user;
    for _ in 0..3 {
        let mut stripped = false;
        for p in [
            "请", "帮我", "帮忙", "麻烦", "给我", "能不能", "可以",
            "please ", "can you ", "could you ", "help me ",
        ] {
            if let Some(rest) = core.strip_prefix(p) {
                core = rest.trim_start();
                stripped = true;
                break;
            }
        }
        if !stripped {
            break;
        }
    }

    cfg.intent_keywords
        .split(',')
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .any(|kw| core.starts_with(&kw))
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
