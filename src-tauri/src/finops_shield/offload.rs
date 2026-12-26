use crate::config::write_json_atomic;
use crate::finops_shield::cache_guard::sha256_full;
use crate::finops_shield::compactor::{
    build_tool_call_hints, est_saved_tokens, looks_like_git_diff, looks_like_source_code,
    redact_sensitive_text, strip_ansi, summarize_git_diff, summarize_json_array,
    summarize_source_code_skeleton, summarize_verbose_text, ToolCallHint, ToolOutputKind,
};
use crate::finops_shield::config::{effective_retention_hours, OffloadConfig, OffloadResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const REPLAY_INDEX_FILE: &str = "replay-index.json";
const SUMMARY_FILE_SUFFIX: &str = ".summary.txt";
const REPLAY_MAX_ENTRIES: usize = 4096;
const DUP_DEDUP_MIN_BYTES: usize = 2048;

const EXCLUDED_REREAD_TOOLS: &[&str] = &[
    "ls",
    "dir",
    "glob",
    "list",
    "list_dir",
    "list_files",
    "list_directory",
    "find",
    "find_files",
    "find_by_name",
    "get-childitem",
    "get_childitem",
    "gci",
    "rm",
    "del",
    "erase",
    "remove",
    "remove_file",
    "remove-item",
    "unlink",
    "stat",
    "wc",
    "du",
    "clean",
    "cleanup",
    "clear",
    "clear_offload_files",
    "write",
    "write_file",
    "edit",
    "edit_file",
    "create_file",
];

const READ_SEARCH_TOOLS: &[&str] = &[
    "read",
    "read_file",
    "view_file",
    "view_code_item",
    "open_file",
    "get_file",
    "cat",
    "grep",
    "grep_search",
    "rg",
    "ripgrep",
    "search",
    "search_files",
    "find_in_files",
    "select_string",
    "select-string",
    "findstr",
    "text_search",
];

const SHELL_TOOLS: &[&str] = &[
    "bash",
    "sh",
    "zsh",
    "shell",
    "terminal",
    "exec",
    "run_command",
    "execute_command",
    "cmd",
    "powershell",
    "pwsh",
    "command",
];

const SHELL_READ_CMDS: &[&str] = &[
    "cat",
    "head",
    "tail",
    "sed",
    "awk",
    "grep",
    "egrep",
    "fgrep",
    "rg",
    "ripgrep",
    "get-content",
    "gc",
    "select-string",
    "sls",
    "findstr",
    "type",
    "more",
    "less",
    "nl",
    "bat",
];

const SHELL_LISTING_CMDS: &[&str] = &["ls", "dir", "find", "get-childitem", "gci"];

const SHELL_EXCLUDED_CMDS: &[&str] = &[
    "ls",
    "dir",
    "glob",
    "list",
    "find",
    "get-childitem",
    "gci",
    "rm",
    "del",
    "erase",
    "remove-item",
    "ri",
    "rd",
    "rmdir",
    "stat",
    "wc",
    "du",
    "clean",
    "clear",
    "echo",
    "printf",
    "touch",
    "mkdir",
    "mv",
    "move-item",
    "cp",
    "copy-item",
    "test",
    "file",
    "basename",
    "dirname",
];

fn is_internal_offload_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name == REPLAY_INDEX_FILE
        || name.ends_with(SUMMARY_FILE_SUFFIX)
        || name.ends_with(".tmp")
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

/// Returns true iff `text` references a concrete `offload-<8+ hex chars>.txt` file
/// (explicitly excluding `*.summary.txt`).
pub(crate) fn contains_concrete_offload_txt(text: &str) -> bool {
    let low = text.to_ascii_lowercase();
    let bytes = low.as_bytes();
    const PREFIX: &str = "offload-";
    const TXT: &[u8] = b".txt";
    let mut i = 0usize;
    while let Some(rel) = low[i..].find(PREFIX) {
        let start = i + rel;
        let prev_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let hex_start = start + PREFIX.len();
        let mut hex_end = hex_start;
        while hex_end < bytes.len() && bytes[hex_end].is_ascii_hexdigit() {
            hex_end += 1;
        }
        if prev_ok && hex_end - hex_start >= 8 && bytes[hex_end..].starts_with(TXT) {
            let after_txt = hex_end + TXT.len();
            let end_ok = after_txt == bytes.len()
                || (!bytes[after_txt].is_ascii_alphanumeric() && bytes[after_txt] != b'_');
            if end_ok {
                return true;
            }
        }
        i = hex_start;
    }
    false
}

fn normalize_tool_name(name: &str) -> String {
    let low = name.trim().to_ascii_lowercase();
    let stripped = low.rsplit("__").next().unwrap_or(&low);
    stripped.to_string()
}

fn collect_target_strings(val: &Value, out: &mut Vec<String>) {
    const TARGET_KEYS: &[&str] = &[
        "file_path",
        "path",
        "target_file",
        "filePath",
        "Path",
        "file",
        "filename",
        "files",
        "paths",
        "target",
        "uri",
        "SearchPath",
        "search_path",
        "DirectoryPath",
        "include",
    ];
    match val {
        Value::Object(map) => {
            let mut found_target = false;
            for k in TARGET_KEYS {
                if let Some(v) = map.get(*k) {
                    found_target = true;
                    collect_all_strings(v, out);
                }
            }
            if !found_target {
                for (k, v) in map {
                    let kl = k.to_ascii_lowercase();
                    if matches!(kl.as_str(), "pattern" | "query" | "glob" | "regex") {
                        continue;
                    }
                    collect_all_strings(v, out);
                }
            }
        }
        Value::String(s) => out.push(s.clone()),
        Value::Array(arr) => {
            for item in arr {
                collect_target_strings(item, out);
            }
        }
        _ => {}
    }
}

fn collect_all_strings(val: &Value, out: &mut Vec<String>) {
    match val {
        Value::String(s) => out.push(s.clone()),
        Value::Array(arr) => {
            for item in arr {
                collect_all_strings(item, out);
            }
        }
        Value::Object(map) => {
            for v in map.values() {
                collect_all_strings(v, out);
            }
        }
        _ => {}
    }
}

fn split_shell_segments(cmd: &str) -> Vec<(String, bool)> {
    let mut segments = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut prev_was_pipe = false;
    let chars: Vec<char> = cmd.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c == '\'' && !in_double {
            in_single = !in_single;
            cur.push(c);
            i += 1;
            continue;
        }
        if c == '"' && !in_single {
            in_double = !in_double;
            cur.push(c);
            i += 1;
            continue;
        }
        if !in_single && !in_double {
            if c == '&' && i + 1 < chars.len() && chars[i + 1] == '&' {
                let s = cur.trim().to_string();
                if !s.is_empty() {
                    segments.push((s, prev_was_pipe));
                }
                cur.clear();
                prev_was_pipe = false;
                i += 2;
                continue;
            }
            if c == '|' && i + 1 < chars.len() && chars[i + 1] == '|' {
                let s = cur.trim().to_string();
                if !s.is_empty() {
                    segments.push((s, prev_was_pipe));
                }
                cur.clear();
                prev_was_pipe = false;
                i += 2;
                continue;
            }
            if c == '|' {
                let s = cur.trim().to_string();
                if !s.is_empty() {
                    segments.push((s, prev_was_pipe));
                }
                cur.clear();
                prev_was_pipe = true;
                i += 1;
                continue;
            }
            if c == ';' || c == '\n' || c == '\r' {
                let s = cur.trim().to_string();
                if !s.is_empty() {
                    segments.push((s, prev_was_pipe));
                }
                cur.clear();
                prev_was_pipe = false;
                i += 1;
                continue;
            }
        }
        cur.push(c);
        i += 1;
    }
    let s = cur.trim().to_string();
    if !s.is_empty() {
        segments.push((s, prev_was_pipe));
    }
    segments
}

fn tokenize_shell_segment(seg: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    for c in seg.chars() {
        if c == '\'' && !in_double {
            in_single = !in_single;
            continue;
        }
        if c == '"' && !in_single {
            in_double = !in_double;
            continue;
        }
        if !in_single && !in_double && c.is_whitespace() {
            if !cur.is_empty() {
                tokens.push(std::mem::take(&mut cur));
            }
            continue;
        }
        cur.push(c);
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn cmd_basename(tok: &str) -> String {
    let low = tok.trim().to_ascii_lowercase();
    let base = low.rsplit(['/', '\\']).next().unwrap_or(&low);
    base.strip_suffix(".exe").unwrap_or(base).to_string()
}

fn shell_command_reads_offload(cmd: &str) -> bool {
    let mut prev_was_listing = false;
    for (seg, from_pipe) in split_shell_segments(cmd) {
        let tokens = tokenize_shell_segment(&seg);
        let mut idx = 0usize;
        // Skip leading env assignments (e.g. `LC_ALL=C grep ...`) and wrapper words
        while idx < tokens.len() {
            let t = &tokens[idx];
            if t.contains('=') && !t.starts_with('-') && !t.starts_with('/') && !t.starts_with('\\') {
                idx += 1;
                continue;
            }
            let base = cmd_basename(t);
            if matches!(base.as_str(), "sudo" | "command" | "env") {
                idx += 1;
                continue;
            }
            break;
        }
        if idx >= tokens.len() {
            prev_was_listing = false;
            continue;
        }
        let mut base = cmd_basename(&tokens[idx]);
        let mut arg_start = idx + 1;

        // Unwrap nested shell invocation like `bash -c "cat offload-..."` or `cmd /c "type ..."`
        if matches!(base.as_str(), "bash" | "sh" | "zsh" | "powershell" | "pwsh" | "cmd") {
            let rest_flags = &tokens[arg_start..];
            if let Some(pos) = rest_flags.iter().position(|t| {
                let tl = t.to_ascii_lowercase();
                matches!(tl.as_str(), "-c" | "/c" | "-command" | "-lc")
            }) {
                let inner_tokens = &rest_flags[pos + 1..];
                if !inner_tokens.is_empty() {
                    let inner_cmd = inner_tokens.join(" ");
                    if shell_command_reads_offload(&inner_cmd) {
                        return true;
                    }
                    prev_was_listing = false;
                    continue;
                }
            }
        }

        // Handle `git grep ...`
        if base == "git" && arg_start < tokens.len() && cmd_basename(&tokens[arg_start]) == "grep" {
            base = "grep".into();
            arg_start += 1;
        }

        let from_listing_pipe = from_pipe && prev_was_listing;
        if SHELL_EXCLUDED_CMDS.contains(&base.as_str()) {
            prev_was_listing = SHELL_LISTING_CMDS.contains(&base.as_str());
            continue;
        }
        prev_was_listing = false;

        if SHELL_READ_CMDS.contains(&base.as_str()) {
            let args = &tokens[arg_start..];
            if from_listing_pipe
                && matches!(
                    base.as_str(),
                    "grep" | "egrep" | "fgrep" | "rg" | "ripgrep" | "findstr" | "select-string" | "sls"
                )
            {
                let positional_count = args.iter().filter(|a| !a.starts_with('-')).count();
                if positional_count <= 1 {
                    continue;
                }
            }
            let arg_text = args.join(" ");
            if contains_concrete_offload_txt(&arg_text) {
                return true;
            }
        }
    }
    false
}

fn is_offload_reread_call(tool_name: &str, args: &Value) -> bool {
    let norm = normalize_tool_name(tool_name);
    if norm.is_empty() || EXCLUDED_REREAD_TOOLS.contains(&norm.as_str()) {
        return false;
    }

    let parsed = if let Some(s) = args.as_str() {
        serde_json::from_str::<Value>(s).unwrap_or_else(|_| Value::String(s.to_string()))
    } else {
        args.clone()
    };

    if READ_SEARCH_TOOLS.contains(&norm.as_str()) {
        let mut targets = Vec::new();
        collect_target_strings(&parsed, &mut targets);
        return targets.iter().any(|t| contains_concrete_offload_txt(t));
    }

    if SHELL_TOOLS.contains(&norm.as_str()) {
        let cmd = match &parsed {
            Value::String(s) => s.as_str(),
            Value::Object(map) => map
                .get("command")
                .or_else(|| map.get("cmd"))
                .or_else(|| map.get("CommandLine"))
                .or_else(|| map.get("script"))
                .and_then(|x| x.as_str())
                .unwrap_or(""),
            _ => "",
        };
        if cmd.is_empty() {
            return false;
        }
        return shell_command_reads_offload(cmd);
    }

    false
}

/// Detects assistant tool_call IDs that genuinely re-read or search concrete
/// `offload-<8+ hex chars>.txt` files (excluding `.summary.txt` and directory/management ops).
pub fn detect_offload_reread_call_ids(body: &Value, protocol: &str) -> Vec<String> {
    let mut ids = Vec::new();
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
                            if !id.is_empty() && is_offload_reread_call(name, input) {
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
                let name = it.get("name").and_then(|x| x.as_str()).unwrap_or("");
                let args = it.get("arguments").unwrap_or(&Value::Null);
                if !id.is_empty() && is_offload_reread_call(name, args) {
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
                    let name = tc
                        .pointer("/function/name")
                        .and_then(|x| x.as_str())
                        .unwrap_or("");
                    let args = tc.pointer("/function/arguments").unwrap_or(&Value::Null);
                    if !id.is_empty() && is_offload_reread_call(name, args) {
                        ids.push(id.to_string());
                    }
                }
            }
        }
    }
    ids
}

fn prune_offload_storage(dir: &Path, retention_hours: u64, max_storage_mb: u64) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let max_age = Duration::from_secs(effective_retention_hours(retention_hours).saturating_mul(3600));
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
        if name == REPLAY_INDEX_FILE || name.ends_with(".tmp") {
            continue;
        }
        let Ok(meta) = p.metadata() else {
            continue;
        };
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let sz = meta.len();
        if let Ok(age) = now.duration_since(mtime) {
            if age > max_age {
                let _ = fs::remove_file(&p);
                continue;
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
    if is_code
        && cfg.skip_source_code
        && (cfg.large_code_min_bytes == 0 || raw.len() < cfg.large_code_min_bytes)
    {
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
            summarize_json_array(&arr, &cfg.mode)
                .unwrap_or_else(|| summarize_verbose_text(&clean, &cfg.mode)),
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

    let ret_hours = effective_retention_hours(cfg.retention_hours);
    let saved_path = if cfg.save_original_file {
        save_offload_original(dir, raw_hash, &safe_raw, ret_hours, cfg.max_storage_mb)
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
            ret_hours,
            est_saved.max(0)
        )
    } else {
        format!(
            "\n\n[Token Monitor Offload: original {} bytes summarized in memory (~{} tokens saved; original not saved to disk).]",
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
    if p.is_empty() {
        None
    } else {
        Some(p)
    }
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
    const OLD_TAIL_2: &str =
        "). If still present, read/grep that file when exact omitted lines are needed.]";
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

#[allow(clippy::too_many_arguments)]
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
                push_detail(
                    res,
                    format!(
                        "{label}: {:.1}KB->{:.1}KB [dedup=#{first_idx}]",
                        before as f64 / 1024.0,
                        after as f64 / 1024.0
                    ),
                );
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
                            let _ = save_offload_original(
                                dir,
                                &raw_hash,
                                &content_to_write,
                                cfg.retention_hours,
                                cfg.max_storage_mb,
                            );
                        } else {
                            out_summary.clear();
                        }
                    } else {
                        let sanitized = sanitize_stale_offload_path(&out_summary, dir, &raw_hash);
                        if sanitized != out_summary {
                            // Never write `.summary.txt` or `replay-index.json` when `save_original_file == false`.
                            replay.insert(raw_hash.clone(), sanitized.clone());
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
                push_detail(
                    res,
                    format!(
                        "{label}: {:.1}KB->{:.1}KB [replay]",
                        before as f64 / 1024.0,
                        after as f64 / 1024.0
                    ),
                );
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
                push_detail(
                    res,
                    format!(
                        "{label}: {:.1}KB->{:.1}KB [disk_recover]",
                        before as f64 / 1024.0,
                        after as f64 / 1024.0
                    ),
                );
                replay.insert(raw_hash, cached.clone());
                if cfg.save_original_file {
                    *dirty_replay = true;
                }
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
            // In no-disk-originals mode (`save_original_file == false`), keep summaries
            // strictly in memory and never write `.summary.txt` or `replay-index.json`.
            if cfg.save_original_file {
                let _ = fs::create_dir_all(dir);
                let sum_path = content_addressed_summary_path(dir, &raw_hash);
                let _ = fs::write(&sum_path, new_s.as_bytes());
                *dirty_replay = true;
            }
            replay.insert(raw_hash, new_s.clone());
            push_detail(
                res,
                format!(
                    "{label}: {:.1}KB->{:.1}KB [{kind_tag}]",
                    before as f64 / 1024.0,
                    after as f64 / 1024.0
                ),
            );
            *s = new_s;
        }
        OffloadOutcome::Skipped(reason) => {
            if s.len() >= 1024 && reason != "below_min_bytes" {
                push_detail(
                    res,
                    format!(
                        "{label}: {:.1}KB [skip:{reason}]",
                        s.len() as f64 / 1024.0
                    ),
                );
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
            let call_id = item
                .get("call_id")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let hint = tool_hints.get(&call_id);
            let is_new_turn = idx >= new_turn_start;
            if let Some(Value::String(s)) = item.get_mut("output") {
                process_tool_string(
                    s,
                    idx,
                    is_new_turn,
                    cfg,
                    dir,
                    hint,
                    replay,
                    &mut seen_tool_hashes,
                    &mut res,
                    &mut dirty_replay,
                );
            }
        }
        if dirty_replay && cfg.save_original_file {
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
                        if let Some(Value::Object(resp_obj)) =
                            p.pointer_mut("/functionResponse/response")
                        {
                            for (_k, v) in resp_obj.iter_mut() {
                                if let Value::String(s) = v {
                                    process_tool_string(
                                        s,
                                        idx,
                                        is_new_turn,
                                        cfg,
                                        dir,
                                        None,
                                        replay,
                                        &mut seen_tool_hashes,
                                        &mut res,
                                        &mut dirty_replay,
                                    );
                                }
                            }
                        }
                    }
                }
            }
            if dirty_replay && cfg.save_original_file {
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
                    let tuid = b
                        .get("tool_use_id")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string();
                    let hint = tool_hints.get(&tuid);
                    if let Some(Value::String(s)) = b.get_mut("content") {
                        process_tool_string(
                            s,
                            idx,
                            is_new_turn,
                            cfg,
                            dir,
                            hint,
                            replay,
                            &mut seen_tool_hashes,
                            &mut res,
                            &mut dirty_replay,
                        );
                    } else if let Some(Value::Array(inner)) = b.get_mut("content") {
                        for sub in inner.iter_mut() {
                            if sub.get("type").and_then(|x| x.as_str()) == Some("text") {
                                if let Some(Value::String(s)) = sub.get_mut("text") {
                                    process_tool_string(
                                        s,
                                        idx,
                                        is_new_turn,
                                        cfg,
                                        dir,
                                        hint,
                                        replay,
                                        &mut seen_tool_hashes,
                                        &mut res,
                                        &mut dirty_replay,
                                    );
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
            let tcid = msg
                .get("tool_call_id")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let hint = tool_hints.get(&tcid);
            let is_new_turn = idx >= new_turn_start;
            if let Some(Value::String(s)) = msg.get_mut("content") {
                process_tool_string(
                    s,
                    idx,
                    is_new_turn,
                    cfg,
                    dir,
                    hint,
                    replay,
                    &mut seen_tool_hashes,
                    &mut res,
                    &mut dirty_replay,
                );
            }
        }
    }

    if dirty_replay && cfg.save_original_file {
        replay.save(dir);
    }
    res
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

/// Removes raw `offload-*.txt` files while safely preserving internal replay metadata
/// (`replay-index.json`, `*.summary.txt`, and any in-flight `*.tmp`) so active history
/// turns never suffer KV prefix drift.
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
