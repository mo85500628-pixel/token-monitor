use crate::config::{home_dir, MonitorConfig};
use chrono::{DateTime, Local, TimeZone};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Instant, UNIX_EPOCH};

const MAX_INDEXED_MSG_BYTES: usize = 32_768;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageRecord {
    pub event_id: String,
    pub tool: String,
    pub source_file: String,
    pub model: String,
    pub day: String,
    pub hour: String,
    pub ts: i64,
    pub session: String,
    pub project: String,
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    #[serde(default)]
    pub reasoning: i64,
    #[serde(default)]
    pub cache_write_5m: i64,
    #[serde(default)]
    pub cache_write_1h: i64,
    #[serde(default)]
    pub parent_session: String,
    #[serde(default)]
    pub duration_ms: i64,
    #[serde(default)]
    pub cwd: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallRecord {
    pub call_key: String,
    pub source_file: String,
    pub session: String,
    pub project: String,
    pub tool: String,
    pub tool_name: String,
    pub mcp_server: String,
    pub args_bytes: i64,
    pub result_bytes: i64,
    pub est_tokens: i64,
    pub is_error: bool,
    pub error_kind: String,
    pub target_path: String,
    pub ts: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionMessageRecord {
    pub msg_key: String,
    pub source_file: String,
    pub session: String,
    pub tool: String,
    pub project: String,
    pub model: String,
    pub role: String,
    pub content: String,
    pub has_error: bool,
    pub ts: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionMetaEntry {
    pub title: String,
    pub project: String,
    #[serde(default)]
    pub tool: String,
    #[serde(default)]
    pub last_active: String,
}

#[derive(Debug, Clone, Default)]
pub struct CodexIncrementalState {
    pub current_model: String,
    pub project: String,
    pub cwd: String,
    pub prev_in: i64,
    pub prev_out: i64,
    pub prev_cached: i64,
    pub prev_reasoning: i64,
    pub seg_order: Vec<String>,
    pub segments: HashMap<String, (i64, i64, i64, i64, i64)>, // (inp, out, cr, reasoning, ts)
}

#[derive(Debug, Clone)]
pub struct CachedFileEntry {
    pub parser: String,
    pub size: u64,
    pub mtime_ms: i64,
    pub ctime_ms: i64,
    pub recs: Vec<UsageRecord>,
    pub tool_calls: Vec<ToolCallRecord>,
    pub messages: Vec<SessionMessageRecord>,
    pub invalid_records: usize,
    pub project: String,
    pub cwd: String,
    pub session_meta: HashMap<String, SessionMetaEntry>,
    pub archived: bool,
    pub parsed_offset: u64,
    pub parsed_lines: usize,
    pub new_recs_start: usize,
    pub new_tools_start: usize,
    pub new_msgs_start: usize,
    pub head_prefix: Vec<u8>,
    pub codex_state: Option<CodexIncrementalState>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceDiagnostic {
    pub id: String,
    pub tool: String,
    pub optional: bool,
    pub root_present: bool,
    pub status: String,
    pub files: usize,
    pub inventory_mode: String,
    pub cached_files: usize,
    pub records: usize,
    pub invalid_records: usize,
    pub failed_files: usize,
    pub elapsed_ms: u64,
    pub error: String,
    pub issue_files: Vec<String>,
}

pub struct ScanOutput {
    pub records: Vec<UsageRecord>,
    pub diagnostics: Vec<SourceDiagnostic>,
    pub session_meta: HashMap<String, SessionMetaEntry>,
    pub project_roots: HashMap<String, String>,
    pub files_seen_count: usize,
    pub reused_files: usize,
    pub rebuilt_files: usize,
    pub changed_files: Vec<String>,
    pub removed_files: Vec<String>,
}

pub fn estimate_tokens_from_bytes(bytes: i64) -> i64 {
    if bytes <= 0 {
        0
    } else {
        ((bytes as f64) / 3.5).ceil() as i64
    }
}

/// Strips base64 data blobs / long encoded payloads and truncates safely on UTF-8 char boundary.
pub fn sanitize_index_text(raw: &str, max_bytes: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut cleaned = String::with_capacity(trimmed.len().min(max_bytes));
    let mut base64_run = 0usize;
    let mut skipping_b64 = false;
    let limit = max_bytes.max(128);

    // Quick guard for inline data:image/...;base64,...
    let source = if trimmed.contains(";base64,") {
        let mut s = String::with_capacity(trimmed.len().min(limit));
        let mut rest = trimmed;
        while let Some(pos) = rest.find(";base64,") {
            s.push_str(&rest[..pos]);
            s.push_str(";base64,[omitted]");
            let after = &rest[pos + 8..];
            let end = after
                .find(|c: char| c.is_whitespace() || c == '"' || c == '\'' || c == ')' || c == '>')
                .unwrap_or(after.len());
            rest = &after[end..];
            if s.len() >= limit {
                break;
            }
        }
        if s.len() < limit {
            s.push_str(rest);
        }
        s
    } else {
        String::new()
    };
    let iter_str = if source.is_empty() { trimmed } else { source.as_str() };

    for ch in iter_str.chars() {
        if cleaned.len() + ch.len_utf8() > limit {
            break;
        }
        let is_b64_char = ch.is_ascii_alphanumeric() || ch == '+' || ch == '/' || ch == '=';
        if is_b64_char {
            base64_run += 1;
            if base64_run > 512 {
                if !skipping_b64 {
                    skipping_b64 = true;
                    cleaned.push_str("...[binary]");
                }
                continue;
            }
        } else {
            base64_run = 0;
            skipping_b64 = false;
        }
        if ch == '\0' {
            continue;
        }
        cleaned.push(ch);
    }
    cleaned.trim().to_string()
}

pub fn parse_mcp_server(tool_name: &str, args: Option<&Value>) -> String {
    let low = tool_name.trim().to_lowercase();
    if low == "call_mcp_tool" || low.ends_with(":call_mcp_tool") {
        if let Some(srv) = args
            .and_then(|a| a.get("ServerName").or_else(|| a.get("serverName")).or_else(|| a.get("server")))
            .and_then(|x| x.as_str())
        {
            return srv.trim().to_string();
        }
    }
    if let Some(rest) = tool_name.strip_prefix("mcp__") {
        if let Some((srv, _)) = rest.split_once("__") {
            return srv.to_string();
        }
    }
    if let Some(rest) = tool_name.strip_prefix("mcp:") {
        if let Some((srv, _)) = rest.split_once(':') {
            return srv.to_string();
        }
    }
    if let Some(rest) = tool_name.strip_prefix("mcp_") {
        if let Some((srv, _)) = rest.split_once('_') {
            return srv.to_string();
        }
    }
    String::new()
}

fn normalize_target_path_str(raw: &str) -> String {
    let decoded = decode_antigravity_arg_str(raw);
    let trimmed = decoded.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let bytes = trimmed.as_bytes();
    let is_win_drive = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'/' || bytes[2] == b'\\');
    let norm = if is_win_drive {
        let mut s = trimmed.replace('/', "\\");
        // Normalize drive letter uppercase for dedup (c:\Users vs C:\Users)
        if let Some(first) = s.get_mut(0..1) {
            first.make_ascii_uppercase();
        }
        s.trim_end_matches('\\').to_string()
    } else {
        trimmed.trim_end_matches(['/', '\\']).to_string()
    };
    norm.chars().take(240).collect()
}

pub fn extract_target_path(args: Option<&Value>) -> String {
    let Some(obj) = args.and_then(|a| a.as_object()) else {
        return String::new();
    };
    for key in [
        "Path",
        "path",
        "file_path",
        "filePath",
        "AbsolutePath",
        "TargetFile",
        "DirectoryPath",
        "SearchPath",
        "cwd",
        "Cwd",
    ] {
        if let Some(s) = obj.get(key).and_then(|x| x.as_str()) {
            let clean = normalize_target_path_str(s);
            if !clean.is_empty() {
                return clean;
            }
        }
    }
    for key in ["CommandLine", "command", "cmd"] {
        if let Some(s) = obj.get(key).and_then(|x| x.as_str()) {
            let clean = decode_antigravity_arg_str(s);
            let clean = clean.trim();
            if !clean.is_empty() {
                return format!("cmd: {}", clean.chars().take(120).collect::<String>());
            }
        }
    }
    String::new()
}

pub fn classify_error_kind(text: &str) -> String {
    let low = text.to_lowercase();
    if low.contains("permission denied") || low.contains("eperm") || low.contains("access is denied") || low.contains("unauthorized") {
        "permission".into()
    } else if low.contains("not found") || low.contains("enoent") || low.contains("no such file") {
        "not_found".into()
    } else if low.contains("timeout") || low.contains("timed out") {
        "timeout".into()
    } else if low.contains("429") || low.contains("rate limit") {
        "rate_limit".into()
    } else if low.contains("syntaxerror") || low.contains("error[e") || low.contains("cannot find") || low.contains("compile") {
        "compile_or_syntax".into()
    } else if low.contains("exit code") || low.contains("exited with code") {
        "exit_code".into()
    } else {
        "tool_error".into()
    }
}

fn value_text_preview(v: &Value) -> String {
    if let Some(s) = v.as_str() {
        return s.to_string();
    }
    if let Some(arr) = v.as_array() {
        let mut parts = Vec::new();
        for item in arr {
            if let Some(t) = item.get("text").and_then(|x| x.as_str()) {
                parts.push(t.to_string());
            } else if let Some(s) = item.as_str() {
                parts.push(s.to_string());
            }
        }
        if !parts.is_empty() {
            return parts.join("\n");
        }
    }
    serde_json::to_string(v).unwrap_or_default()
}

fn looks_like_error_text(s: &str) -> bool {
    let low = s.to_lowercase();
    low.contains("exited with code 1")
        || low.contains("exited with code 2")
        || low.contains("error[e")
        || low.contains("traceback (most recent call last)")
        || low.contains("permission denied")
        || low.contains("command failed")
        || low.contains("is_error\":true")
}

fn is_transient_network_retry(s: &str) -> bool {
    let low = s.to_lowercase();
    low.contains("api error (attempt")
        || low.contains("proxyconnect")
        || low.contains("wsarecv")
        || low.contains("forcibly closed")
        || low.contains("unspecified provider reason")
        || low.contains("connection reset")
        || low.contains("503 service unavailable")
        || low.contains("429 too many requests")
        || low.contains("overloaded")
        || low.contains("tls handshake timeout")
        || low.contains("unexpected eof")
}

fn is_system_injected_prompt(s: &str) -> bool {
    let t = s.trim_start();
    t.starts_with("<system-reminder")
        || t.starts_with("<hook_result")
        || t.starts_with("<task-notification")
        || t.starts_with("<context_summary")
        || t.starts_with("<environment_details")
}

/// Strips XML prompt envelopes (`<USER_REQUEST>`, `<ADDITIONAL_METADATA>`, `<CONTEXT_SUMMARY>`, etc.)
/// so session titles and blackbox search snippets show clean human-readable user text.
pub fn clean_user_prompt_text(raw: &str) -> String {
    let mut s = raw.trim().to_string();
    if let Some(start) = s.find("<USER_REQUEST>") {
        let after = &s[start + "<USER_REQUEST>".len()..];
        if let Some(end) = after.find("</USER_REQUEST>") {
            s = after[..end].trim().to_string();
        } else {
            s = after.trim().to_string();
        }
    }
    for marker in ["<ADDITIONAL_METADATA>", "<CONTEXT_SUMMARY>", "<SYSTEM_MESSAGE>", "<system-reminder>", "<hook_result"] {
        if let Some(pos) = s.find(marker) {
            s = s[..pos].trim().to_string();
        }
    }
    s.trim().to_string()
}

pub fn make_session_title(raw: &str, max_chars: usize) -> String {
    let cleaned = clean_user_prompt_text(raw);
    if cleaned.is_empty() || is_system_injected_prompt(&cleaned) {
        return String::new();
    }
    let mut one_line = String::with_capacity(cleaned.len().min(max_chars * 4));
    let mut last_sp = true;
    for ch in cleaned.chars() {
        if ch.is_whitespace() {
            if !last_sp {
                one_line.push(' ');
                last_sp = true;
            }
        } else {
            one_line.push(ch);
            last_sp = false;
        }
    }
    let trimmed = one_line
        .trim()
        .trim_start_matches(|c: char| matches!(c, '#' | '>' | '*' | '-' | ' '));
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= max_chars {
        trimmed.to_string()
    } else {
        let prefix: String = chars[..max_chars].iter().collect();
        format!("{}…", prefix.trim_end())
    }
}

fn format_short_local_time(ts_ms: i64) -> String {
    if ts_ms <= 0 {
        return String::new();
    }
    Local
        .timestamp_millis_opt(ts_ms)
        .single()
        .map(|dt| dt.format("%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

fn merge_session_meta_entry(target: &mut HashMap<String, SessionMetaEntry>, session: &str, incoming: SessionMetaEntry) {
    if session.is_empty() {
        return;
    }
    let entry = target.entry(session.to_string()).or_default();
    if entry.title.is_empty() && !incoming.title.is_empty() {
        entry.title = incoming.title;
    }
    if (entry.project.is_empty() || is_umbrella_project(&entry.project)) && !incoming.project.is_empty() {
        entry.project = incoming.project;
    }
    if entry.tool.is_empty() && !incoming.tool.is_empty() {
        entry.tool = incoming.tool;
    }
    if incoming.last_active > entry.last_active {
        entry.last_active = incoming.last_active;
    }
}

fn populate_session_meta_from_parsed(
    recs: &[UsageRecord],
    messages: &[SessionMessageRecord],
    local_meta: &mut HashMap<String, SessionMetaEntry>,
    fallback_tool: &str,
) {
    let mut sess_info: HashMap<&str, (String, String, i64)> = HashMap::new(); // session -> (project, tool, max_ts)
    for r in recs {
        if r.session.is_empty() {
            continue;
        }
        let e = sess_info
            .entry(r.session.as_str())
            .or_insert_with(|| (r.project.clone(), r.tool.clone(), r.ts));
        if e.0.is_empty() && !r.project.is_empty() {
            e.0 = r.project.clone();
        }
        if e.1.is_empty() && !r.tool.is_empty() {
            e.1 = r.tool.clone();
        }
        if r.ts > e.2 {
            e.2 = r.ts;
        }
    }
    let mut first_user_title: HashMap<&str, String> = HashMap::new();
    let mut first_asst_title: HashMap<&str, String> = HashMap::new();
    for m in messages {
        if m.session.is_empty() {
            continue;
        }
        let e = sess_info
            .entry(m.session.as_str())
            .or_insert_with(|| (m.project.clone(), m.tool.clone(), m.ts));
        if e.0.is_empty() && !m.project.is_empty() {
            e.0 = m.project.clone();
        }
        if e.1.is_empty() && !m.tool.is_empty() {
            e.1 = m.tool.clone();
        }
        if m.ts > e.2 {
            e.2 = m.ts;
        }
        if m.role == "user" && !first_user_title.contains_key(m.session.as_str()) {
            let t = make_session_title(&m.content, 54);
            if !t.is_empty() {
                first_user_title.insert(m.session.as_str(), t);
            }
        } else if m.role == "assistant" && !first_asst_title.contains_key(m.session.as_str()) {
            let t = make_session_title(&m.content, 54);
            if !t.is_empty() {
                first_asst_title.insert(m.session.as_str(), t);
            }
        }
    }
    for (sess, (proj, tool, max_ts)) in sess_info {
        let auto_title = first_user_title
            .get(sess)
            .or_else(|| first_asst_title.get(sess))
            .cloned()
            .unwrap_or_default();
        merge_session_meta_entry(
            local_meta,
            sess,
            SessionMetaEntry {
                title: auto_title,
                project: proj,
                tool: if tool.is_empty() { fallback_tool.to_string() } else { tool },
                last_active: format_short_local_time(max_ts),
            },
        );
    }
}

pub fn format_local_day_hour(ts_ms: i64) -> (String, String) {
    if let Some(dt) = Local.timestamp_millis_opt(ts_ms).single() {
        (dt.format("%Y-%m-%d").to_string(), dt.format("%H").to_string())
    } else {
        let now = Local::now();
        (now.format("%Y-%m-%d").to_string(), now.format("%H").to_string())
    }
}

pub fn parse_iso_to_ms(s: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(s).ok().map(|dt| dt.timestamp_millis())
}

fn file_times_ms(meta: &fs::Metadata) -> (i64, i64) {
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let ctime = meta
        .created()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(mtime);
    (mtime, ctime)
}

fn matches_filter(file_name: &str, filter: &str) -> bool {
    if filter == "*" || filter.is_empty() {
        return true;
    }
    let f_low = file_name.to_lowercase();
    filter.split(',').any(|part| {
        let p_low = part.trim().to_lowercase();
        if p_low.is_empty() {
            false
        } else if let Some(ext) = p_low.strip_prefix("*.") {
            f_low.ends_with(&format!(".{ext}"))
        } else {
            f_low == p_low
        }
    })
}

fn collect_files(root: &Path, filter: &str, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if let Ok(ft) = entry.file_type() {
            if ft.is_dir() {
                collect_files(&path, filter, out);
            } else if ft.is_file() {
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    if matches_filter(name, filter) {
                        out.push(path);
                    }
                }
            }
        }
    }
}

pub fn load_kimi_projects_with_roots(idx: &Path) -> (HashMap<String, String>, HashMap<String, String>) {
    let mut names = HashMap::new();
    let mut roots = HashMap::new();
    let Ok(text) = fs::read_to_string(idx) else {
        return (names, roots);
    };
    let Ok(val) = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) else {
        return (names, roots);
    };
    let source_obj = val.get("projects").and_then(|x| x.as_object()).or_else(|| val.as_object());
    if let Some(obj) = source_obj {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                names.insert(k.clone(), s.to_string());
            } else {
                let root_str = v.get("root").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
                let name = v
                    .get("name")
                    .or_else(|| v.get("project"))
                    .and_then(|x| x.as_str())
                    .map(|s| s.to_string())
                    .or_else(|| {
                        if !root_str.is_empty() {
                            Path::new(&root_str)
                                .file_name()
                                .and_then(|x| x.to_str())
                                .map(|s| s.to_string())
                        } else {
                            None
                        }
                    });
                if let Some(n) = name {
                    if !root_str.is_empty() {
                        roots.insert(n.clone(), root_str);
                    }
                    names.insert(k.clone(), n);
                }
            }
        }
    }
    (names, roots)
}

pub fn load_kimi_projects_from(idx: &Path) -> HashMap<String, String> {
    load_kimi_projects_with_roots(idx).0
}

fn load_kimi_projects() -> (HashMap<String, String>, HashMap<String, String>) {
    load_kimi_projects_with_roots(&home_dir().join(".kimi-code").join("projects.json"))
}

pub fn load_kimi_projects_from_test(idx: &Path) -> HashMap<String, String> {
    load_kimi_projects_from(idx)
}

fn read_head_prefix(path: &Path) -> Vec<u8> {
    let Ok(mut f) = File::open(path) else {
        return Vec::new();
    };
    let mut buf = vec![0u8; 256];
    match f.read(&mut buf) {
        Ok(n) => {
            buf.truncate(n);
            buf
        }
        Err(_) => Vec::new(),
    }
}

fn read_complete_bytes_from(path: &Path, start_offset: u64) -> Result<(Vec<u8>, u64), String> {
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    if start_offset > 0 {
        f.seek(SeekFrom::Start(start_offset)).map_err(|e| e.to_string())?;
    }
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).map_err(|e| e.to_string())?;
    if buf.is_empty() {
        return Ok((buf, start_offset));
    }
    if let Some(last_nl) = buf.iter().rposition(|&b| b == b'\n') {
        let complete_len = last_nl + 1;
        buf.truncate(complete_len);
        Ok((buf, start_offset + complete_len as u64))
    } else {
        Ok((Vec::new(), start_offset))
    }
}

struct ParsedRichOutput {
    recs: Vec<UsageRecord>,
    tool_calls: Vec<ToolCallRecord>,
    messages: Vec<SessionMessageRecord>,
    invalid: usize,
    project: String,
    cwd: String,
    new_offset: u64,
    line_count: usize,
}

fn parse_kimi_file(
    path: &Path,
    projects: &HashMap<String, String>,
    project_roots: &HashMap<String, String>,
    meta_out: &mut HashMap<String, SessionMetaEntry>,
    start_offset: u64,
    start_ordinal: usize,
    start_line_idx: usize,
) -> Result<ParsedRichOutput, String> {
    let dir = path.parent().unwrap_or(path);
    let mut session_dir = dir.parent().unwrap_or(dir);
    let mut parent_session = String::new();
    let is_agent_sub = session_dir.file_name().and_then(|x| x.to_str()) == Some("agents");
    if is_agent_sub {
        let agent_id = dir.file_name().and_then(|x| x.to_str()).unwrap_or("sub");
        session_dir = session_dir.parent().unwrap_or(session_dir);
        parent_session = session_dir
            .file_name()
            .and_then(|x| x.to_str())
            .unwrap_or("")
            .to_string();
        let _ = agent_id;
    }
    let session = session_dir
        .file_name()
        .and_then(|x| x.to_str())
        .unwrap_or("unknown")
        .to_string();
    let workspace_id = session_dir
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|x| x.to_str())
        .unwrap_or("");
    let project = projects
        .get(workspace_id)
        .or_else(|| projects.get(&session))
        .cloned()
        .unwrap_or_else(|| {
            if let Some(rest) = workspace_id.strip_prefix("wd_") {
                if let Some((name, _hash)) = rest.rsplit_once('_') {
                    return name.to_string();
                }
            }
            String::new()
        });
    let cwd = project_roots.get(&project).cloned().unwrap_or_default();

    let mut title = String::new();
    let state_json = session_dir.join("state.json");
    if let Ok(st_txt) = fs::read_to_string(state_json) {
        if let Ok(st_val) = serde_json::from_str::<Value>(st_txt.trim_start_matches('\u{feff}')) {
            if let Some(t) = st_val.get("title").and_then(|x| x.as_str()) {
                title = t.to_string();
            }
        }
    }
    meta_out.insert(
        session.clone(),
        SessionMetaEntry {
            title,
            project: project.clone(),
            tool: "Kimi Code".into(),
            last_active: String::new(),
        },
    );

    let (bytes, new_offset) = read_complete_bytes_from(path, start_offset)?;
    let text = String::from_utf8_lossy(&bytes);
    let mut records = Vec::new();
    let mut tool_calls = Vec::new();
    let mut messages = Vec::new();
    let mut invalid = 0usize;
    let mut ordinal = start_ordinal;
    let mut line_count = 0usize;
    let path_str = path.to_string_lossy().to_string();
    let mut last_model = String::new();
    let mut pending_tool_idx: HashMap<String, usize> = HashMap::new();
    let mut mcp_tool_map: HashMap<String, String> = HashMap::new();
    let mut kimi_step_msg_idx: HashMap<String, usize> = HashMap::new();

    for (idx, raw_line) in text.split_terminator('\n').enumerate() {
        line_count += 1;
        let line_no = start_line_idx + idx + 1;
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        let is_usage = line.contains("\"type\":\"usage.record\"") || line.contains("\"type\": \"usage.record\"");
        let is_rich = !is_usage
            && (line.contains("context.append_message")
                || line.contains("context.append_loop_event")
                || line.contains("mcp.tools_discovered")
                || line.contains("tool_call")
                || line.contains("tool.call")
                || line.contains("tool_result")
                || line.contains("tool.result")
                || line.contains("\"role\":\"user\"")
                || line.contains("\"role\": \"user\"")
                || line.contains("\"role\":\"assistant\"")
                || line.contains("\"role\": \"assistant\""));
        if !is_usage && !is_rich {
            continue;
        }
        let Ok(j) = serde_json::from_str::<Value>(line) else {
            if is_usage {
                invalid += 1;
            }
            continue;
        };
        let ev_type = j.get("type").and_then(|x| x.as_str()).unwrap_or("");
        let ts = j.get("time").or_else(|| j.get("ts")).and_then(|x| x.as_i64()).unwrap_or(0);

        if ev_type == "usage.record" {
            let Some(u) = j.get("usage") else {
                invalid += 1;
                continue;
            };
            let model = j.get("model").and_then(|x| x.as_str()).unwrap_or("").to_string();
            if !model.is_empty() {
                last_model = model.clone();
            }
            let (day, hour) = format_local_day_hour(ts);
            records.push(UsageRecord {
                event_id: format!("record:{ordinal}"),
                tool: "Kimi Code".into(),
                source_file: path_str.clone(),
                model,
                day,
                hour,
                ts,
                session: session.clone(),
                project: project.clone(),
                input: u.get("inputOther").and_then(|x| x.as_i64()).unwrap_or(0),
                output: u.get("output").and_then(|x| x.as_i64()).unwrap_or(0),
                cache_read: u.get("inputCacheRead").and_then(|x| x.as_i64()).unwrap_or(0),
                cache_write: u.get("inputCacheCreation").and_then(|x| x.as_i64()).unwrap_or(0),
                reasoning: u.get("reasoning").or_else(|| u.get("thinking")).and_then(|x| x.as_i64()).unwrap_or(0),
                cache_write_5m: 0,
                cache_write_1h: 0,
                parent_session: parent_session.clone(),
                duration_ms: j.get("durationMs").and_then(|x| x.as_i64()).unwrap_or(0),
                cwd: cwd.clone(),
            });
            ordinal += 1;
            continue;
        }

        // Kimi Code v2 wire events
        if ev_type == "mcp.tools_discovered" {
            let srv = j.get("serverName").and_then(|x| x.as_str()).unwrap_or("").trim();
            if !srv.is_empty() {
                if let Some(arr) = j.get("tools").and_then(|x| x.as_array()) {
                    for t in arr {
                        let name = t.as_str().or_else(|| t.get("name").and_then(|x| x.as_str())).unwrap_or("");
                        if !name.is_empty() {
                            mcp_tool_map.insert(name.to_string(), srv.to_string());
                        }
                    }
                }
                if let Some(arr) = j.get("enabledNames").and_then(|x| x.as_array()) {
                    for t in arr {
                        if let Some(name) = t.as_str() {
                            mcp_tool_map.insert(name.to_string(), srv.to_string());
                        }
                    }
                }
            }
            continue;
        }

        if ev_type == "context.append_message" {
            if let Some(msg) = j.get("message") {
                let origin_kind = msg.pointer("/origin/kind").and_then(|x| x.as_str()).unwrap_or("");
                if origin_kind == "task" {
                    continue;
                }
                let role = msg.get("role").and_then(|x| x.as_str()).unwrap_or("");
                if role == "user" || role == "assistant" {
                    if let Some(c) = msg.get("content").or_else(|| msg.get("text")) {
                        let raw_preview = value_text_preview(c);
                        if is_system_injected_prompt(&raw_preview) {
                            continue;
                        }
                        let sanitized = sanitize_index_text(&raw_preview, MAX_INDEXED_MSG_BYTES);
                        if !sanitized.is_empty() {
                            messages.push(SessionMessageRecord {
                                msg_key: format!("line:{line_no}:{role}"),
                                source_file: path_str.clone(),
                                session: session.clone(),
                                tool: "Kimi Code".into(),
                                project: project.clone(),
                                model: last_model.clone(),
                                role: role.to_string(),
                                content: sanitized,
                                has_error: false,
                                ts,
                            });
                        }
                    }
                }
            }
            continue;
        }

        if ev_type == "context.append_loop_event" {
            if let Some(ev) = j.get("event") {
                let sub_type = ev.get("type").and_then(|x| x.as_str()).unwrap_or("");
                match sub_type {
                    "content.part" => {
                        if let Some(part) = ev.get("part") {
                            let ptype = part.get("type").and_then(|x| x.as_str()).unwrap_or("");
                            if ptype == "text" {
                                if let Some(txt) = part.get("text").and_then(|x| x.as_str()) {
                                    let sanitized = sanitize_index_text(txt, MAX_INDEXED_MSG_BYTES);
                                    if !sanitized.is_empty() {
                                        let step_key = ev
                                            .get("stepUuid")
                                            .or_else(|| ev.get("turnId"))
                                            .and_then(|x| x.as_str())
                                            .unwrap_or("")
                                            .to_string();
                                        if !step_key.is_empty() {
                                            if let Some(&existing_idx) = kimi_step_msg_idx.get(&step_key) {
                                                if let Some(existing) = messages.get_mut(existing_idx) {
                                                    if existing.content.len() < MAX_INDEXED_MSG_BYTES {
                                                        existing.content.push('\n');
                                                        existing.content.push_str(&sanitized);
                                                        if existing.content.len() > MAX_INDEXED_MSG_BYTES {
                                                            existing.content = sanitize_index_text(&existing.content, MAX_INDEXED_MSG_BYTES);
                                                        }
                                                    }
                                                    continue;
                                                }
                                            }
                                            kimi_step_msg_idx.insert(step_key, messages.len());
                                        }
                                        messages.push(SessionMessageRecord {
                                            msg_key: format!("line:{line_no}:assistant"),
                                            source_file: path_str.clone(),
                                            session: session.clone(),
                                            tool: "Kimi Code".into(),
                                            project: project.clone(),
                                            model: last_model.clone(),
                                            role: "assistant".into(),
                                            content: sanitized,
                                            has_error: false,
                                            ts,
                                        });
                                    }
                                }
                            }
                        }
                    }
                    "tool.call" => {
                        let tname = ev.get("name").and_then(|x| x.as_str()).unwrap_or("tool");
                        let args = ev.get("args");
                        let args_b = ev
                            .get("argsRaw")
                            .and_then(|x| x.as_str())
                            .map(|s| s.len() as i64)
                            .unwrap_or_else(|| {
                                args.map(|v| serde_json::to_string(v).map(|s| s.len()).unwrap_or(0)).unwrap_or(0) as i64
                            });
                        let mut mcp_srv = parse_mcp_server(tname, args);
                        if mcp_srv.is_empty() {
                            if let Some(mapped) = mcp_tool_map.get(tname) {
                                mcp_srv = mapped.clone();
                            }
                        }
                        let tc_idx = tool_calls.len();
                        tool_calls.push(ToolCallRecord {
                            call_key: format!("line:{line_no}"),
                            source_file: path_str.clone(),
                            session: session.clone(),
                            project: project.clone(),
                            tool: "Kimi Code".into(),
                            tool_name: tname.to_string(),
                            mcp_server: mcp_srv,
                            args_bytes: args_b,
                            result_bytes: 0,
                            est_tokens: estimate_tokens_from_bytes(args_b),
                            is_error: false,
                            error_kind: String::new(),
                            target_path: extract_target_path(args),
                            ts,
                        });
                        if let Some(cid) = ev.get("toolCallId").and_then(|x| x.as_str()) {
                            pending_tool_idx.insert(cid.to_string(), tc_idx);
                        }
                    }
                    "tool.result" => {
                        let res = ev.get("result").unwrap_or(ev);
                        let res_txt = res.get("output").map(value_text_preview).unwrap_or_default();
                        let res_b = res_txt.len() as i64;
                        let explicit_err = res.get("isError").or_else(|| res.get("is_error")).and_then(|x| x.as_bool());
                        let is_err = match explicit_err {
                            Some(b) => b,
                            None => res.get("error").is_some(),
                        };
                        let err_kind = if is_err { classify_error_kind(&res_txt) } else { String::new() };
                        if let Some(cid) = ev.get("toolCallId").and_then(|x| x.as_str()) {
                            if let Some(&tc_idx) = pending_tool_idx.get(cid) {
                                if let Some(tc) = tool_calls.get_mut(tc_idx) {
                                    tc.result_bytes = res_b;
                                    tc.est_tokens = estimate_tokens_from_bytes(tc.args_bytes + res_b);
                                    tc.is_error = is_err;
                                    tc.error_kind = err_kind;
                                }
                            }
                        }
                        if is_err && !res_txt.is_empty() {
                            let sanitized = sanitize_index_text(&res_txt, MAX_INDEXED_MSG_BYTES);
                            if !sanitized.is_empty() {
                                let role = if is_transient_network_retry(&sanitized) { "retry" } else { "error" };
                                messages.push(SessionMessageRecord {
                                    msg_key: format!("line:{line_no}:err"),
                                    source_file: path_str.clone(),
                                    session: session.clone(),
                                    tool: "Kimi Code".into(),
                                    project: project.clone(),
                                    model: last_model.clone(),
                                    role: role.into(),
                                    content: sanitized,
                                    has_error: true,
                                    ts,
                                });
                            }
                        }
                    }
                    _ => {}
                }
            }
            continue;
        }

        // Legacy Kimi wire events (tool calls / results / user & assistant turns)
        let payload = j.get("payload").unwrap_or(&j);
        if ev_type.contains("tool") {
            let tname = payload
                .get("name")
                .or_else(|| payload.get("toolName"))
                .or_else(|| payload.get("tool"))
                .and_then(|x| x.as_str())
                .unwrap_or("tool");
            let args = payload.get("arguments").or_else(|| payload.get("args")).or_else(|| payload.get("input"));
            let res_val = payload.get("result").or_else(|| payload.get("output")).or_else(|| payload.get("content"));
            let args_b = args.map(|v| serde_json::to_string(v).map(|s| s.len()).unwrap_or(0)).unwrap_or(0) as i64;
            let res_txt = res_val.map(value_text_preview).unwrap_or_default();
            let res_b = res_txt.len() as i64;
            let is_err = payload.get("isError").or_else(|| payload.get("is_error")).and_then(|x| x.as_bool()).unwrap_or(false)
                || payload.get("error").is_some()
                || looks_like_error_text(&res_txt);
            let err_kind = if is_err { classify_error_kind(&res_txt) } else { String::new() };
            tool_calls.push(ToolCallRecord {
                call_key: format!("line:{line_no}"),
                source_file: path_str.clone(),
                session: session.clone(),
                project: project.clone(),
                tool: "Kimi Code".into(),
                tool_name: tname.to_string(),
                mcp_server: parse_mcp_server(tname, args),
                args_bytes: args_b,
                result_bytes: res_b,
                est_tokens: estimate_tokens_from_bytes(args_b + res_b),
                is_error: is_err,
                error_kind: err_kind,
                target_path: extract_target_path(args),
                ts,
            });
            if is_err && !res_txt.is_empty() {
                let sanitized = sanitize_index_text(&res_txt, MAX_INDEXED_MSG_BYTES);
                if !sanitized.is_empty() {
                    let role = if is_transient_network_retry(&sanitized) { "retry" } else { "error" };
                    messages.push(SessionMessageRecord {
                        msg_key: format!("line:{line_no}:err"),
                        source_file: path_str.clone(),
                        session: session.clone(),
                        tool: "Kimi Code".into(),
                        project: project.clone(),
                        model: last_model.clone(),
                        role: role.into(),
                        content: sanitized,
                        has_error: true,
                        ts,
                    });
                }
            }
        } else if let Some(role) = payload.get("role").and_then(|x| x.as_str()) {
            if role == "user" || role == "assistant" {
                if let Some(c) = payload.get("content").or_else(|| payload.get("text")) {
                    let sanitized = sanitize_index_text(&value_text_preview(c), MAX_INDEXED_MSG_BYTES);
                    if !sanitized.is_empty() {
                        messages.push(SessionMessageRecord {
                            msg_key: format!("line:{line_no}:{role}"),
                            source_file: path_str.clone(),
                            session: session.clone(),
                            tool: "Kimi Code".into(),
                            project: project.clone(),
                            model: last_model.clone(),
                            role: role.to_string(),
                            content: sanitized,
                            has_error: false,
                            ts,
                        });
                    }
                }
            }
        }
    }

    Ok(ParsedRichOutput {
        recs: records,
        tool_calls,
        messages,
        invalid,
        project,
        cwd,
        new_offset,
        line_count,
    })
}

fn parse_claude_file(
    path: &Path,
    start_offset: u64,
    start_line_idx: usize,
    prev_cwd: &str,
) -> Result<ParsedRichOutput, String> {
    let session = path
        .file_stem()
        .and_then(|x| x.to_str())
        .unwrap_or("unknown")
        .to_string();
    let project = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|x| x.to_str())
        .unwrap_or("")
        .to_string();
    let (bytes, new_offset) = read_complete_bytes_from(path, start_offset)?;
    let text = String::from_utf8_lossy(&bytes);
    let path_str = path.to_string_lossy().to_string();
    let mut records = Vec::new();
    let mut tool_calls = Vec::new();
    let mut messages = Vec::new();
    let mut invalid = 0usize;
    let mut line_count = 0usize;
    let mut cwd = prev_cwd.to_string();
    let mut last_model = String::new();
    // Map tool_use_id -> index in `tool_calls` to stitch tool_result bytes back to its tool_use
    let mut pending_tool_idx: HashMap<String, usize> = HashMap::new();

    for (idx, raw_line) in text.split_terminator('\n').enumerate() {
        line_count += 1;
        let line_no = start_line_idx + idx + 1;
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        let has_usage = line.contains("\"usage\"");
        let has_msg = line.contains("\"message\"") || line.contains("\"cwd\"");
        if !has_usage && !has_msg {
            continue;
        }
        let Ok(j) = serde_json::from_str::<Value>(line) else {
            if has_usage {
                invalid += 1;
            }
            continue;
        };
        if cwd.is_empty() {
            if let Some(c) = j.get("cwd").and_then(|x| x.as_str()) {
                if !c.trim().is_empty() {
                    cwd = c.trim().to_string();
                }
            }
        }
        let ts = j
            .get("timestamp")
            .and_then(|x| x.as_str())
            .and_then(parse_iso_to_ms)
            .unwrap_or(0);
        let parent_sess = if j.get("isSidechain").and_then(|x| x.as_bool()) == Some(true) {
            j.get("parentSessionId")
                .or_else(|| j.get("parentUuid"))
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string()
        } else {
            String::new()
        };

        let Some(msg) = j.get("message") else { continue };
        let model = msg
            .get("model")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if !model.is_empty() && model != "<synthetic>" {
            last_model = model.clone();
        }
        let role = msg.get("role").and_then(|x| x.as_str()).unwrap_or("");

        // 1. Extract usage
        if let Some(u) = msg.get("usage") {
            let inp = u.get("input_tokens").and_then(|x| x.as_i64()).unwrap_or(0);
            let outp = u.get("output_tokens").and_then(|x| x.as_i64()).unwrap_or(0);
            let cr = u.get("cache_read_input_tokens").and_then(|x| x.as_i64()).unwrap_or(0);
            let cw = u.get("cache_creation_input_tokens").and_then(|x| x.as_i64()).unwrap_or(0);
            let cw5 = u
                .pointer("/cache_creation/ephemeral_5m_input_tokens")
                .and_then(|x| x.as_i64())
                .unwrap_or(0);
            let cw1 = u
                .pointer("/cache_creation/ephemeral_1h_input_tokens")
                .and_then(|x| x.as_i64())
                .unwrap_or(0);
            let rsn = u
                .pointer("/output_tokens_details/reasoning_tokens")
                .or_else(|| u.get("thinking_tokens"))
                .and_then(|x| x.as_i64())
                .unwrap_or(0);

            if model != "<synthetic>" && (inp > 0 || outp > 0 || cr > 0 || cw > 0) {
                let (day, hour) = if ts > 0 {
                    format_local_day_hour(ts)
                } else {
                    (String::new(), String::new())
                };
                records.push(UsageRecord {
                    event_id: format!("line:{line_no}"),
                    tool: "Claude Code".into(),
                    source_file: path_str.clone(),
                    model: model.clone(),
                    day,
                    hour,
                    ts,
                    session: session.clone(),
                    project: project.clone(),
                    input: inp,
                    output: outp,
                    cache_read: cr,
                    cache_write: cw,
                    reasoning: rsn,
                    cache_write_5m: cw5,
                    cache_write_1h: cw1,
                    parent_session: parent_sess,
                    duration_ms: j.get("durationMs").and_then(|x| x.as_i64()).unwrap_or(0),
                    cwd: cwd.clone(),
                });
            }
        }

        // 2. Extract rich content: text, thinking, tool_use, tool_result
        if let Some(content) = msg.get("content") {
            if let Some(s) = content.as_str() {
                let sanitized = sanitize_index_text(s, MAX_INDEXED_MSG_BYTES);
                if !sanitized.is_empty() && (role == "user" || role == "assistant") {
                    messages.push(SessionMessageRecord {
                        msg_key: format!("line:{line_no}:0"),
                        source_file: path_str.clone(),
                        session: session.clone(),
                        tool: "Claude Code".into(),
                        project: project.clone(),
                        model: last_model.clone(),
                        role: role.to_string(),
                        content: sanitized,
                        has_error: false,
                        ts,
                    });
                }
            } else if let Some(arr) = content.as_array() {
                for (bidx, block) in arr.iter().enumerate() {
                    let btype = block.get("type").and_then(|x| x.as_str()).unwrap_or("");
                    match btype {
                        "text" => {
                            if let Some(t) = block.get("text").and_then(|x| x.as_str()) {
                                let sanitized = sanitize_index_text(t, MAX_INDEXED_MSG_BYTES);
                                if !sanitized.is_empty() {
                                    messages.push(SessionMessageRecord {
                                        msg_key: format!("line:{line_no}:{bidx}"),
                                        source_file: path_str.clone(),
                                        session: session.clone(),
                                        tool: "Claude Code".into(),
                                        project: project.clone(),
                                        model: last_model.clone(),
                                        role: if role.is_empty() { "assistant".into() } else { role.to_string() },
                                        content: sanitized,
                                        has_error: false,
                                        ts,
                                    });
                                }
                            }
                        }
                        "thinking" => {
                            if let Some(t) = block.get("thinking").and_then(|x| x.as_str()) {
                                let sanitized = sanitize_index_text(t, 16_384);
                                if !sanitized.is_empty() {
                                    messages.push(SessionMessageRecord {
                                        msg_key: format!("line:{line_no}:{bidx}:think"),
                                        source_file: path_str.clone(),
                                        session: session.clone(),
                                        tool: "Claude Code".into(),
                                        project: project.clone(),
                                        model: last_model.clone(),
                                        role: "thinking".into(),
                                        content: sanitized,
                                        has_error: false,
                                        ts,
                                    });
                                }
                            }
                        }
                        "tool_use" => {
                            let tname = block.get("name").and_then(|x| x.as_str()).unwrap_or("tool");
                            let args = block.get("input");
                            let args_b = args.map(|v| serde_json::to_string(v).map(|s| s.len()).unwrap_or(0)).unwrap_or(0) as i64;
                            let tc_idx = tool_calls.len();
                            tool_calls.push(ToolCallRecord {
                                call_key: format!("line:{line_no}:{bidx}"),
                                source_file: path_str.clone(),
                                session: session.clone(),
                                project: project.clone(),
                                tool: "Claude Code".into(),
                                tool_name: tname.to_string(),
                                mcp_server: parse_mcp_server(tname, args),
                                args_bytes: args_b,
                                result_bytes: 0,
                                est_tokens: estimate_tokens_from_bytes(args_b),
                                is_error: false,
                                error_kind: String::new(),
                                target_path: extract_target_path(args),
                                ts,
                            });
                            if let Some(tu_id) = block.get("id").and_then(|x| x.as_str()) {
                                pending_tool_idx.insert(tu_id.to_string(), tc_idx);
                            }
                        }
                        "tool_result" => {
                            let res_txt = block.get("content").map(value_text_preview).unwrap_or_default();
                            let res_b = res_txt.len() as i64;
                            let is_err = block.get("is_error").and_then(|x| x.as_bool()).unwrap_or(false)
                                || looks_like_error_text(&res_txt);
                            let err_kind = if is_err { classify_error_kind(&res_txt) } else { String::new() };
                            if let Some(tu_id) = block.get("tool_use_id").and_then(|x| x.as_str()) {
                                if let Some(&tc_idx) = pending_tool_idx.get(tu_id) {
                                    if let Some(tc) = tool_calls.get_mut(tc_idx) {
                                        tc.result_bytes += res_b;
                                        tc.est_tokens = estimate_tokens_from_bytes(tc.args_bytes + tc.result_bytes);
                                        if is_err {
                                            tc.is_error = true;
                                            tc.error_kind = err_kind.clone();
                                        }
                                    }
                                } else {
                                    tool_calls.push(ToolCallRecord {
                                        call_key: format!("line:{line_no}:{bidx}:res"),
                                        source_file: path_str.clone(),
                                        session: session.clone(),
                                        project: project.clone(),
                                        tool: "Claude Code".into(),
                                        tool_name: "tool_result".into(),
                                        mcp_server: String::new(),
                                        args_bytes: 0,
                                        result_bytes: res_b,
                                        est_tokens: estimate_tokens_from_bytes(res_b),
                                        is_error: is_err,
                                        error_kind: err_kind.clone(),
                                        target_path: String::new(),
                                        ts,
                                    });
                                }
                            }
                            if !res_txt.is_empty() && (is_err || res_b <= 12_000) {
                                let sanitized = sanitize_index_text(&res_txt, 12_000);
                                if !sanitized.is_empty() {
                                    messages.push(SessionMessageRecord {
                                        msg_key: format!("line:{line_no}:{bidx}:tr"),
                                        source_file: path_str.clone(),
                                        session: session.clone(),
                                        tool: "Claude Code".into(),
                                        project: project.clone(),
                                        model: last_model.clone(),
                                        role: if is_err { "error".into() } else { "tool_result".into() },
                                        content: sanitized,
                                        has_error: is_err,
                                        ts,
                                    });
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    Ok(ParsedRichOutput {
        recs: records,
        tool_calls,
        messages,
        invalid,
        project,
        cwd,
        new_offset,
        line_count,
    })
}

fn parse_codex_file_incremental(
    path: &Path,
    mtime_ms: i64,
    start_offset: u64,
    start_line_idx: usize,
    prev_state: Option<&CodexIncrementalState>,
) -> Result<(ParsedRichOutput, CodexIncrementalState), String> {
    let (bytes, new_offset) = read_complete_bytes_from(path, start_offset)?;
    let text = String::from_utf8_lossy(&bytes);
    let mut invalid = 0usize;
    let mut marks: Vec<(String, String)> = Vec::new();
    let mut state = match prev_state {
        Some(s) => s.clone(),
        None => CodexIncrementalState {
            current_model: "(unknown)".to_string(),
            ..Default::default()
        },
    };
    let mut pending_usage: Option<String> = None;
    let session = path
        .file_stem()
        .and_then(|x| x.to_str())
        .unwrap_or("unknown")
        .to_string();
    let path_str = path.to_string_lossy().to_string();
    let mut tool_calls = Vec::new();
    let mut messages = Vec::new();
    let mut line_count = 0usize;
    let mut pending_call_idx: HashMap<String, usize> = HashMap::new();

    for (idx, line) in text.lines().enumerate() {
        line_count = idx + 1;
        let line_no = start_line_idx + idx + 1;
        if line.is_empty() {
            continue;
        }
        if line.contains("turn_context") {
            let mut next_model = String::new();
            match serde_json::from_str::<Value>(line) {
                Ok(v) => {
                    if v.get("type").and_then(|x| x.as_str()) == Some("turn_context") {
                        if let Some(m) = v.pointer("/payload/model").and_then(|x| x.as_str()) {
                            next_model = m.to_string();
                        }
                        if let Some(cwd_val) = v.pointer("/payload/cwd").and_then(|x| x.as_str()) {
                            if state.cwd.is_empty() && !cwd_val.trim().is_empty() {
                                state.cwd = cwd_val.trim().to_string();
                            }
                            if state.project.is_empty() {
                                let parts: Vec<String> = cwd_val
                                    .split(|c| c == '\\' || c == '/')
                                    .map(|s| s.trim().to_string())
                                    .filter(|s| !s.is_empty())
                                    .collect();
                                if let Some(found) = parts.iter().rev().find(|s| !is_generic_or_file_segment(s)) {
                                    state.project = found.clone();
                                } else if let Some(last) = parts.last() {
                                    state.project = last.clone();
                                }
                            }
                        }
                    }
                }
                Err(_) => invalid += 1,
            }
            if !next_model.is_empty() && next_model != state.current_model {
                if let Some(pu) = pending_usage.take() {
                    marks.push((state.current_model.clone(), pu));
                }
                state.current_model = next_model;
            }
            continue;
        }
        if line.contains("total_token_usage") {
            pending_usage = Some(line.to_string());
            continue;
        }
        // Rich Codex response_item / function_call / message events
        if line.contains("response_item") || line.contains("function_call") || line.contains("user_message") {
            if let Ok(v) = serde_json::from_str::<Value>(line) {
                let ts = v
                    .get("timestamp")
                    .and_then(|x| x.as_str())
                    .and_then(parse_iso_to_ms)
                    .unwrap_or(mtime_ms);
                let payload = v.get("payload").unwrap_or(&v);
                let ptype = payload.get("type").and_then(|x| x.as_str()).unwrap_or("");
                match ptype {
                    "function_call" | "custom_tool_call" => {
                        let tname = payload.get("name").and_then(|x| x.as_str()).unwrap_or("tool");
                        let args_str = payload.get("arguments").or_else(|| payload.get("input")).and_then(|x| x.as_str()).unwrap_or("");
                        let args_val: Option<Value> = serde_json::from_str(args_str).ok();
                        let args_b = args_str.len() as i64;
                        let tc_idx = tool_calls.len();
                        tool_calls.push(ToolCallRecord {
                            call_key: format!("line:{line_no}"),
                            source_file: path_str.clone(),
                            session: session.clone(),
                            project: state.project.clone(),
                            tool: "Codex".into(),
                            tool_name: tname.to_string(),
                            mcp_server: parse_mcp_server(tname, args_val.as_ref()),
                            args_bytes: args_b,
                            result_bytes: 0,
                            est_tokens: estimate_tokens_from_bytes(args_b),
                            is_error: false,
                            error_kind: String::new(),
                            target_path: extract_target_path(args_val.as_ref()),
                            ts,
                        });
                        if let Some(cid) = payload.get("call_id").and_then(|x| x.as_str()) {
                            pending_call_idx.insert(cid.to_string(), tc_idx);
                        }
                    }
                    "function_call_output" | "custom_tool_call_output" => {
                        let out_txt = payload.get("output").map(value_text_preview).unwrap_or_default();
                        let out_b = out_txt.len() as i64;
                        let is_err = looks_like_error_text(&out_txt);
                        let err_kind = if is_err { classify_error_kind(&out_txt) } else { String::new() };
                        if let Some(cid) = payload.get("call_id").and_then(|x| x.as_str()) {
                            if let Some(&tc_idx) = pending_call_idx.get(cid) {
                                if let Some(tc) = tool_calls.get_mut(tc_idx) {
                                    tc.result_bytes += out_b;
                                    tc.est_tokens = estimate_tokens_from_bytes(tc.args_bytes + tc.result_bytes);
                                    if is_err {
                                        tc.is_error = true;
                                        tc.error_kind = err_kind;
                                    }
                                }
                            }
                        }
                        if is_err && !out_txt.is_empty() {
                            let sanitized = sanitize_index_text(&out_txt, 12_000);
                            if !sanitized.is_empty() {
                                messages.push(SessionMessageRecord {
                                    msg_key: format!("line:{line_no}:err"),
                                    source_file: path_str.clone(),
                                    session: session.clone(),
                                    tool: "Codex".into(),
                                    project: state.project.clone(),
                                    model: state.current_model.clone(),
                                    role: "error".into(),
                                    content: sanitized,
                                    has_error: true,
                                    ts,
                                });
                            }
                        }
                    }
                    "message" | "user_message" => {
                        let role = payload.get("role").and_then(|x| x.as_str()).unwrap_or(if ptype == "user_message" { "user" } else { "assistant" });
                        let raw_txt = payload
                            .get("content")
                            .or_else(|| payload.get("message"))
                            .map(value_text_preview)
                            .unwrap_or_default();
                        let sanitized = sanitize_index_text(&raw_txt, MAX_INDEXED_MSG_BYTES);
                        if !sanitized.is_empty() {
                            messages.push(SessionMessageRecord {
                                msg_key: format!("line:{line_no}:{role}"),
                                source_file: path_str.clone(),
                                session: session.clone(),
                                tool: "Codex".into(),
                                project: state.project.clone(),
                                model: state.current_model.clone(),
                                role: role.to_string(),
                                content: sanitized,
                                has_error: false,
                                ts,
                            });
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    if let Some(pu) = pending_usage {
        marks.push((state.current_model.clone(), pu));
    }

    for (model_key, line) in marks {
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            invalid += 1;
            continue;
        };
        let Some(u) = v.pointer("/payload/info/total_token_usage") else {
            continue;
        };
        let line_ts = v
            .get("timestamp")
            .and_then(|x| x.as_str())
            .and_then(parse_iso_to_ms)
            .unwrap_or(mtime_ms);
        let tot_in = u.get("input_tokens").and_then(|x| x.as_i64()).unwrap_or(0);
        let tot_out = u.get("output_tokens").and_then(|x| x.as_i64()).unwrap_or(0);
        let tot_cached = u.get("cached_input_tokens").and_then(|x| x.as_i64()).unwrap_or(0);
        let tot_reason = u.get("reasoning_output_tokens").and_then(|x| x.as_i64()).unwrap_or(0);
        let (mut d_in, mut d_out, mut d_cached, mut d_reason) = (
            tot_in - state.prev_in,
            tot_out - state.prev_out,
            tot_cached - state.prev_cached,
            tot_reason - state.prev_reasoning,
        );
        if d_in < 0 || d_out < 0 || d_cached < 0 {
            d_in = tot_in;
            d_out = tot_out;
            d_cached = tot_cached;
            d_reason = tot_reason;
        }
        state.prev_in = tot_in;
        state.prev_out = tot_out;
        state.prev_cached = tot_cached;
        state.prev_reasoning = tot_reason;

        if !state.segments.contains_key(&model_key) {
            state.seg_order.push(model_key.clone());
            state.segments.insert(model_key.clone(), (0, 0, 0, 0, line_ts));
        }
        if let Some(entry) = state.segments.get_mut(&model_key) {
            entry.0 += (d_in - d_cached).max(0);
            entry.1 += d_out;
            entry.2 += d_cached;
            entry.3 += d_reason.max(0);
            if line_ts > 0 {
                entry.4 = line_ts;
            }
        }
    }

    let mut records = Vec::new();
    for key in &state.seg_order {
        if let Some(&(inp, outp, cr, rsn, seg_ts)) = state.segments.get(key) {
            if inp == 0 && outp == 0 && cr == 0 {
                continue;
            }
            let (day, hour) = format_local_day_hour(seg_ts);
            records.push(UsageRecord {
                event_id: format!("token-count:{key}"),
                tool: "Codex".into(),
                source_file: path_str.clone(),
                model: key.clone(),
                day,
                hour,
                ts: seg_ts,
                session: session.clone(),
                project: state.project.clone(),
                input: inp,
                output: outp,
                cache_read: cr,
                cache_write: 0,
                reasoning: rsn,
                cache_write_5m: 0,
                cache_write_1h: 0,
                parent_session: String::new(),
                duration_ms: 0,
                cwd: state.cwd.clone(),
            });
        }
    }
    let proj = state.project.clone();
    let cwd = state.cwd.clone();
    Ok((
        ParsedRichOutput {
            recs: records,
            tool_calls,
            messages,
            invalid,
            project: proj,
            cwd,
            new_offset,
            line_count,
        },
        state,
    ))
}

fn is_generic_or_file_segment(seg: &str) -> bool {
    if seg.is_empty() || seg.starts_with('.') || seg.starts_with('-') || seg.len() > 80 {
        return true;
    }
    let looks_like_file = seg
        .rsplit_once('.')
        .map(|(_, ext)| !ext.is_empty() && ext.len() <= 6 && ext.chars().all(|c| c.is_ascii_alphanumeric()))
        .unwrap_or(false);
    if looks_like_file {
        return true;
    }
    matches!(
        seg.to_ascii_lowercase().as_str(),
        "projects" | "src" | "workspace" | "workspaces" | "repos" | "docs" | "data"
            | "tests" | "test" | "app" | "lib" | "dist" | "build" | "release"
            | "scripts" | "assets" | "images" | "tmp" | "temp" | "node_modules" | "target"
    )
}

fn is_container_segment(seg: &str) -> bool {
    matches!(
        seg.to_ascii_lowercase().as_str(),
        "github项目" | "projects" | "repos" | "workspace" | "workspaces"
    )
}

fn is_umbrella_project(proj: &str) -> bool {
    let p = proj.trim();
    p.is_empty() || p.eq_ignore_ascii_case("my-code") || p.eq_ignore_ascii_case("github项目")
}

fn is_valid_project_segment(seg: &str) -> bool {
    let s = seg.trim();
    if is_generic_or_file_segment(s) {
        return false;
    }
    if s.chars().count() == 1 && s.is_ascii() {
        return false;
    }
    if s.chars().any(|c| {
        matches!(
            c,
            '\'' | '"' | '|' | ';' | '&' | '<' | '>' | '*' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '=' | '$' | '`' | ':' | '\r' | '\n' | '\t' | ',' | '!' | '\\' | '/'
        )
    }) {
        return false;
    }
    true
}

fn decode_antigravity_arg_str(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        if let Ok(decoded) = serde_json::from_str::<String>(trimmed) {
            return decoded;
        }
    }
    trimmed.trim_matches(|c| c == '"' || c == '\'').replace("\\\\", "\\")
}

fn find_last_drive_root(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.len() < 3 {
        return None;
    }
    let mut found = None;
    for i in 0..=bytes.len() - 3 {
        if bytes[i].is_ascii_alphabetic()
            && bytes[i + 1] == b':'
            && (bytes[i + 2] == b'\\' || bytes[i + 2] == b'/')
        {
            let boundary_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            if boundary_ok {
                found = Some(i);
            }
        }
    }
    found
}

fn extract_path_prefix(before: &str, is_path_arg: bool) -> (String, Option<char>) {
    let mut boundary_idx = 0usize;
    let mut open_quote: Option<char> = None;
    for (idx, ch) in before.char_indices().rev() {
        if matches!(
            ch,
            '\r' | '\n' | '\t' | '|' | ';' | '&' | '<' | '>' | '(' | ')' | '[' | ']' | '{' | '}' | '=' | ',' | '`' | '\'' | '"'
        ) {
            boundary_idx = idx + ch.len_utf8();
            if ch == '\'' || ch == '"' {
                open_quote = Some(ch);
            }
            break;
        }
    }
    let chunk = before.get(boundary_idx..).unwrap_or("").trim_start();
    if let Some(drive_idx) = find_last_drive_root(chunk) {
        return (chunk.get(drive_idx..).unwrap_or("").to_string(), open_quote);
    }
    if let Some(unc_idx) = chunk.rfind("\\\\") {
        return (chunk.get(unc_idx..).unwrap_or("").to_string(), open_quote);
    }
    if !is_path_arg && open_quote.is_none() {
        if let Some(sp) = chunk.rfind(char::is_whitespace) {
            return (chunk.get(sp + 1..).unwrap_or("").to_string(), open_quote);
        }
    }
    (chunk.to_string(), open_quote)
}

fn slice_rest_path_token(rest: &str, open_quote: Option<char>, is_path_arg: bool) -> &str {
    let Some(first_ch) = rest.chars().next() else {
        return "";
    };
    if first_ch.is_whitespace()
        || matches!(
            first_ch,
            '\'' | '"' | '|' | ';' | '&' | '<' | '>' | '(' | ')' | '[' | ']' | '{' | '}' | '*' | '?' | '$' | '`' | '=' | ',' | '-'
        )
    {
        return "";
    }
    let mut end_idx = rest.len();
    for (idx, ch) in rest.char_indices() {
        if matches!(
            ch,
            '\r' | '\n' | '\t' | '\'' | '"' | '|' | ';' | '&' | '<' | '>' | '(' | ')' | '[' | ']' | '{' | '}' | '*' | '?' | '$' | '`' | '=' | ','
        ) {
            end_idx = idx;
            break;
        }
        if !is_path_arg && open_quote.is_none() && ch.is_whitespace() {
            end_idx = idx;
            break;
        }
    }
    rest.get(..end_idx).unwrap_or("").trim_end()
}

fn extract_project_and_root_from_text(raw: &str, is_path_arg: bool) -> Option<(String, String)> {
    let cleaned = decode_antigravity_arg_str(raw);
    if cleaned.is_empty() {
        return None;
    }
    let cleaned_low = cleaned.to_ascii_lowercase();
    let mut umbrella_fallback: Option<(String, String)> = None;

    for marker in [
        "Desktop\\my-code\\",
        "Desktop/my-code/",
        "\\projects\\",
        "/projects/",
        "\\workspace\\",
        "/workspace/",
        "\\repos\\",
        "/repos/",
    ] {
        let marker_low = marker.to_ascii_lowercase();
        let mut search_from = 0usize;
        while let Some(rel_pos) = cleaned_low.get(search_from..).and_then(|s| s.find(&marker_low)) {
            let pos = search_from + rel_pos;
            search_from = pos + marker.len();

            let before = cleaned.get(..pos).unwrap_or("");
            let (prefix, open_quote) = extract_path_prefix(before, is_path_arg);
            let prefix_low = prefix.to_ascii_lowercase();
            if prefix_low.contains("\\.gemini\\") || prefix_low.contains("/.gemini/") {
                continue;
            }
            let raw_marker = cleaned.get(pos..pos + marker.len()).unwrap_or(marker);
            let prefix_with_marker = format!("{prefix}{raw_marker}");
            let rest = cleaned.get(pos + marker.len()..).unwrap_or("");
            let token = slice_rest_path_token(rest, open_quote, is_path_arg);
            let sep = if raw_marker.contains('/') && !raw_marker.contains('\\') { '/' } else { '\\' };

            if token.is_empty() {
                if marker_low.contains("my-code") && umbrella_fallback.is_none() {
                    let root = prefix_with_marker.trim_end_matches(['\\', '/']).to_string();
                    umbrella_fallback = Some(("my-code".to_string(), root));
                }
                continue;
            }

            let parts: Vec<String> = token
                .split(|c| c == '\\' || c == '/')
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .collect();

            if let Some(first) = parts.first() {
                if is_container_segment(first) {
                    if let Some(second) = parts.get(1) {
                        if is_valid_project_segment(second) {
                            let root = format!("{prefix_with_marker}{first}{sep}{second}");
                            return Some((second.clone(), root));
                        }
                    }
                    if first.eq_ignore_ascii_case("GitHub项目") && umbrella_fallback.is_none() {
                        let root = format!("{prefix_with_marker}{first}");
                        umbrella_fallback = Some((first.clone(), root));
                    }
                } else if is_valid_project_segment(first) {
                    let root = format!("{prefix_with_marker}{first}");
                    return Some((first.clone(), root));
                } else if let Some(second) = parts.get(1) {
                    if is_valid_project_segment(second) {
                        let root = format!("{prefix_with_marker}{first}{sep}{second}");
                        return Some((second.clone(), root));
                    }
                }
                if marker_low.contains("my-code") && umbrella_fallback.is_none() {
                    let root = prefix_with_marker.trim_end_matches(['\\', '/']).to_string();
                    umbrella_fallback = Some(("my-code".to_string(), root));
                }
            }
        }
    }

    if umbrella_fallback.is_none() {
        for bare in ["Desktop\\my-code", "Desktop/my-code"] {
            let bare_low = bare.to_ascii_lowercase();
            if let Some(pos) = cleaned_low.find(&bare_low) {
                let after = cleaned.get(pos + bare.len()..).unwrap_or("");
                let at_end = after
                    .chars()
                    .next()
                    .map(|c| c.is_whitespace() || matches!(c, '\'' | '"' | '|' | ';' | '&' | ')' | ',' | '\r' | '\n'))
                    .unwrap_or(true);
                if at_end {
                    let before = cleaned.get(..pos).unwrap_or("");
                    let (prefix, _) = extract_path_prefix(before, is_path_arg);
                    let raw_bare = cleaned.get(pos..pos + bare.len()).unwrap_or(bare);
                    umbrella_fallback = Some(("my-code".to_string(), format!("{prefix}{raw_bare}")));
                    break;
                }
            }
        }
    }

    umbrella_fallback
}

fn classify_antigravity_arg_key(key: &str) -> Option<(bool, usize)> {
    match key.to_ascii_lowercase().as_str() {
        "path" | "targetfile" | "absolutepath" | "directorypath" | "searchpath" | "cwd"
        | "file_path" | "filepath" | "scriptpath" | "workspace" | "root" | "dir" | "folder" => {
            Some((true, 3))
        }
        "commandline" | "command" | "cmd" => Some((false, 1)),
        _ => None,
    }
}

pub fn infer_antigravity_project_and_root(tool_calls: &Value) -> Option<(String, String)> {
    let arr = tool_calls.as_array()?;
    let mut best_umbrella: Option<(String, String)> = None;
    let mut cmd_concrete: Option<(String, String)> = None;

    for tc in arr {
        let Some(args) = tc.get("args").and_then(|x| x.as_object()) else {
            continue;
        };
        for (key, val) in args {
            let Some((is_path_arg, _weight)) = classify_antigravity_arg_key(key) else {
                continue;
            };
            let Some(s) = val.as_str() else { continue };
            if let Some((proj, root)) = extract_project_and_root_from_text(s, is_path_arg) {
                if !is_umbrella_project(&proj) {
                    if is_path_arg {
                        return Some((proj, root));
                    }
                    if cmd_concrete.is_none() {
                        cmd_concrete = Some((proj, root));
                    }
                } else if best_umbrella.is_none() {
                    best_umbrella = Some((proj, root));
                }
            }
        }
    }
    cmd_concrete.or(best_umbrella)
}

fn collect_antigravity_project_votes(
    tool_calls: &Value,
    concrete_votes: &mut HashMap<String, (usize, String)>,
    umbrella_fallback: &mut Option<(String, String)>,
) {
    let Some(arr) = tool_calls.as_array() else {
        return;
    };
    for tc in arr {
        let Some(args) = tc.get("args").and_then(|x| x.as_object()) else {
            continue;
        };
        for (key, val) in args {
            let Some((is_path_arg, weight)) = classify_antigravity_arg_key(key) else {
                continue;
            };
            let Some(s) = val.as_str() else { continue };
            if let Some((proj, root)) = extract_project_and_root_from_text(s, is_path_arg) {
                if !is_umbrella_project(&proj) {
                    let entry = concrete_votes.entry(proj).or_insert((0, root.clone()));
                    entry.0 += weight;
                    if is_path_arg && !root.is_empty() {
                        entry.1 = root;
                    }
                } else if umbrella_fallback.is_none() {
                    *umbrella_fallback = Some((proj, root));
                }
            }
        }
    }
}

fn parse_antigravity_file(
    path: &Path,
    mtime_ms: i64,
    start_offset: u64,
    start_line_idx: usize,
    prev_project: &str,
    prev_cwd: &str,
    prev_model: &str,
) -> Result<ParsedRichOutput, String> {
    let dir = path.parent().unwrap_or(path);
    let mut session = dir
        .file_name()
        .and_then(|x| x.to_str())
        .unwrap_or("unknown")
        .to_string();
    if session == "logs" {
        if let Some(p1) = dir.parent() {
            if p1.file_name().and_then(|x| x.to_str()) == Some(".system_generated") {
                if let Some(conv) = p1.parent().and_then(|p2| p2.file_name()).and_then(|x| x.to_str()) {
                    session = conv.to_string();
                }
            }
        }
    }

    let (bytes, new_offset) = read_complete_bytes_from(path, start_offset)?;
    let text = String::from_utf8_lossy(&bytes);
    let path_str = path.to_string_lossy().to_string();
    let mut records = Vec::new();
    let mut tool_calls = Vec::new();
    let mut messages = Vec::new();
    let mut invalid = 0usize;
    let mut line_count = 0usize;
    let mut inferred_project = prev_project.to_string();
    let mut inferred_cwd = prev_cwd.to_string();
    let mut concrete_votes: HashMap<String, (usize, String)> = HashMap::new();
    let mut umbrella_fallback: Option<(String, String)> = None;
    let mut last_model = prev_model.to_string();
    let mut pending_tc_queue: std::collections::VecDeque<usize> = std::collections::VecDeque::new();

    for (idx, raw_line) in text.split_terminator('\n').enumerate() {
        line_count += 1;
        let line_no = start_line_idx + idx + 1;
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        let has_tokens = line.contains("\"input_tokens\"") || line.contains("\"output_tokens\"");
        let has_rich = line.contains("\"tool_calls\"")
            || line.contains("\"tool_result\"")
            || line.contains("\"content\"")
            || line.contains("\"thinking\"")
            || line.contains("\"response\"")
            || line.contains("\"user_message\"")
            || line.contains("\"text\"")
            || line.contains("\"thought\"")
            || line.contains("\"error\"");
        if !has_tokens && !has_rich {
            continue;
        }
        let Ok(j) = serde_json::from_str::<Value>(line) else {
            if has_tokens {
                invalid += 1;
            }
            continue;
        };
        if is_umbrella_project(&inferred_project) || inferred_cwd.is_empty() {
            if let Some(tc) = j.get("tool_calls") {
                collect_antigravity_project_votes(tc, &mut concrete_votes, &mut umbrella_fallback);
            }
        }
        let ts = j
            .get("created_at")
            .and_then(|x| x.as_str())
            .and_then(parse_iso_to_ms)
            .unwrap_or(mtime_ms);
        let model = j
            .get("model")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        if !model.is_empty() {
            last_model = model.clone();
        }

        // 1. Usage record
        let inp = j.get("input_tokens").and_then(|x| x.as_i64()).unwrap_or(0);
        let outp = j.get("output_tokens").and_then(|x| x.as_i64()).unwrap_or(0);
        let cr = j.get("cache_read_tokens").and_then(|x| x.as_i64()).unwrap_or(0);
        let cw = j.get("cache_write_tokens").and_then(|x| x.as_i64()).unwrap_or(0);
        let rsn = j.get("thinking_tokens").or_else(|| j.get("reasoning_tokens")).and_then(|x| x.as_i64()).unwrap_or(0);
        if inp > 0 || outp > 0 || cr > 0 || cw > 0 {
            let (day, hour) = format_local_day_hour(ts);
            let event_id = if let Some(step) = j.get("step_index").and_then(|x| x.as_i64()) {
                format!("step:{step}")
            } else {
                format!("line:{line_no}")
            };
            records.push(UsageRecord {
                event_id,
                tool: "Antigravity".into(),
                source_file: path_str.clone(),
                model: if !model.is_empty() {
                    model.clone()
                } else if !last_model.is_empty() {
                    last_model.clone()
                } else {
                    "(unknown)".into()
                },
                day,
                hour,
                ts,
                session: session.clone(),
                project: String::new(),
                input: inp,
                output: outp,
                cache_read: cr,
                cache_write: cw,
                reasoning: rsn,
                cache_write_5m: 0,
                cache_write_1h: 0,
                parent_session: j.get("parent_conversation_id").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                duration_ms: j.get("duration_ms").and_then(|x| x.as_i64()).unwrap_or(0),
                cwd: String::new(),
            });
        }

        // 2. Tool calls extraction
        let step_type = j.get("type").and_then(|x| x.as_str()).unwrap_or("");
        if step_type == "USER_INPUT" || step_type == "PLANNER_RESPONSE" {
            pending_tc_queue.clear();
        }
        if let Some(arr) = j.get("tool_calls").and_then(|x| x.as_array()) {
            for (tidx, tc) in arr.iter().enumerate() {
                let tname = tc
                    .get("name")
                    .or_else(|| tc.get("tool"))
                    .and_then(|x| x.as_str())
                    .unwrap_or("tool");
                let args = tc.get("args").or_else(|| tc.get("arguments"));
                let res_val = tc.get("result").or_else(|| tc.get("output")).or_else(|| tc.get("response"));
                let args_b = args.map(|v| serde_json::to_string(v).map(|s| s.len()).unwrap_or(0)).unwrap_or(0) as i64;
                let res_txt = res_val.map(value_text_preview).unwrap_or_default();
                let res_b = res_txt.len() as i64;
                let is_err = tc.get("is_error").or_else(|| tc.get("error")).map(|v| v.as_bool().unwrap_or(!v.is_null())).unwrap_or(false)
                    || looks_like_error_text(&res_txt);
                let err_kind = if is_err { classify_error_kind(&res_txt) } else { String::new() };
                let tc_idx = tool_calls.len();
                tool_calls.push(ToolCallRecord {
                    call_key: format!("line:{line_no}:{tidx}"),
                    source_file: path_str.clone(),
                    session: session.clone(),
                    project: String::new(),
                    tool: "Antigravity".into(),
                    tool_name: tname.to_string(),
                    mcp_server: parse_mcp_server(tname, args),
                    args_bytes: args_b,
                    result_bytes: res_b,
                    est_tokens: estimate_tokens_from_bytes(args_b + res_b),
                    is_error: is_err,
                    error_kind: err_kind,
                    target_path: extract_target_path(args),
                    ts,
                });
                if res_b == 0 {
                    pending_tc_queue.push_back(tc_idx);
                }
            }
        }

        // 3. Rich messages extraction (USER_INPUT / PLANNER_RESPONSE / GENERIC non-zero / explicit error)
        let role_hint = j.get("source").or_else(|| j.get("role")).and_then(|x| x.as_str()).unwrap_or("");
        if step_type == "GENERIC" {
            let content_txt = j.get("content").map(value_text_preview).unwrap_or_default();
            let exit_code = j.get("exit_code").and_then(|x| x.as_i64());
            let err_field = j.get("error").map(value_text_preview).unwrap_or_default();
            let is_cmd_err = exit_code.map(|c| c != 0).unwrap_or(false) || !err_field.is_empty();
            if let Some(tc_idx) = pending_tc_queue.pop_front() {
                if let Some(tc) = tool_calls.get_mut(tc_idx) {
                    let rb = content_txt.len().max(err_field.len()) as i64;
                    if rb > 0 {
                        tc.result_bytes = rb;
                        tc.est_tokens = estimate_tokens_from_bytes(tc.args_bytes + rb);
                    }
                    if is_cmd_err {
                        tc.is_error = true;
                        let sample = if !err_field.is_empty() { &err_field } else { &content_txt };
                        tc.error_kind = classify_error_kind(sample);
                    }
                }
            }
            if is_cmd_err {
                let raw_err = if !err_field.is_empty() { err_field } else { content_txt };
                let sanitized = sanitize_index_text(&raw_err, MAX_INDEXED_MSG_BYTES);
                if !sanitized.is_empty() {
                    let rname = if is_transient_network_retry(&sanitized) { "retry" } else { "error" };
                    messages.push(SessionMessageRecord {
                        msg_key: format!("line:{line_no}:generic_err"),
                        source_file: path_str.clone(),
                        session: session.clone(),
                        tool: "Antigravity".into(),
                        project: String::new(),
                        model: last_model.clone(),
                        role: rname.to_string(),
                        content: sanitized,
                        has_error: true,
                        ts,
                    });
                }
            }
            continue;
        }
        if step_type == "CHECKPOINT" || role_hint.eq_ignore_ascii_case("SYSTEM") {
            continue;
        }

        if step_type == "USER_INPUT" {
            if let Some(val) = j.get("content") {
                let raw_user = clean_user_prompt_text(&value_text_preview(val));
                let sanitized = sanitize_index_text(&raw_user, MAX_INDEXED_MSG_BYTES);
                if !sanitized.is_empty() {
                    messages.push(SessionMessageRecord {
                        msg_key: format!("line:{line_no}:content"),
                        source_file: path_str.clone(),
                        session: session.clone(),
                        tool: "Antigravity".into(),
                        project: String::new(),
                        model: last_model.clone(),
                        role: "user".into(),
                        content: sanitized,
                        has_error: false,
                        ts,
                    });
                }
            }
        } else if step_type == "PLANNER_RESPONSE" {
            if let Some(val) = j.get("content") {
                let sanitized = sanitize_index_text(&value_text_preview(val), MAX_INDEXED_MSG_BYTES);
                if !sanitized.is_empty() {
                    messages.push(SessionMessageRecord {
                        msg_key: format!("line:{line_no}:content"),
                        source_file: path_str.clone(),
                        session: session.clone(),
                        tool: "Antigravity".into(),
                        project: String::new(),
                        model: last_model.clone(),
                        role: "assistant".into(),
                        content: sanitized,
                        has_error: false,
                        ts,
                    });
                }
            }
        }

        // Legacy / fallback message fields + explicit `error` field on any step
        for (field, role_name) in [
            ("user_message", "user"),
            ("prompt", "user"),
            ("response", "assistant"),
            ("text", if role_hint.eq_ignore_ascii_case("USER") { "user" } else { "assistant" }),
            ("thought", "thinking"),
            ("error", "error"),
        ] {
            if let Some(val) = j.get(field) {
                let raw_t = value_text_preview(val);
                let cap = if role_name == "thinking" { 2048 } else { MAX_INDEXED_MSG_BYTES };
                let sanitized = sanitize_index_text(&raw_t, cap);
                if !sanitized.is_empty() {
                    let is_err = role_name == "error";
                    let final_role = if is_err && is_transient_network_retry(&sanitized) {
                        "retry"
                    } else {
                        role_name
                    };
                    messages.push(SessionMessageRecord {
                        msg_key: format!("line:{line_no}:{field}"),
                        source_file: path_str.clone(),
                        session: session.clone(),
                        tool: "Antigravity".into(),
                        project: String::new(),
                        model: last_model.clone(),
                        role: final_role.to_string(),
                        content: sanitized,
                        has_error: is_err,
                        ts,
                    });
                }
            }
        }
    }

    if is_umbrella_project(&inferred_project) {
        if let Some((best_proj, (_w, best_root))) = concrete_votes
            .into_iter()
            .max_by(|(p1, (w1, _)), (p2, (w2, _))| w1.cmp(w2).then_with(|| p2.cmp(p1)))
        {
            inferred_project = best_proj;
            if !best_root.is_empty() {
                inferred_cwd = best_root;
            }
        } else if let Some((umb_proj, umb_root)) = umbrella_fallback {
            if inferred_project.is_empty() {
                inferred_project = umb_proj;
            }
            if inferred_cwd.is_empty() {
                inferred_cwd = umb_root;
            }
        }
    } else if inferred_cwd.is_empty() {
        if let Some((_, best_root)) = concrete_votes.get(&inferred_project) {
            inferred_cwd = best_root.clone();
        }
    }

    if !last_model.is_empty() {
        for r in &mut records {
            if r.model == "(unknown)" || r.model.is_empty() {
                r.model = last_model.clone();
            }
        }
    }
    if !inferred_project.is_empty() {
        for r in &mut records {
            r.project = inferred_project.clone();
            r.cwd = inferred_cwd.clone();
        }
        for tc in &mut tool_calls {
            tc.project = inferred_project.clone();
        }
        for m in &mut messages {
            m.project = inferred_project.clone();
        }
    }
    Ok(ParsedRichOutput {
        recs: records,
        tool_calls,
        messages,
        invalid,
        project: inferred_project,
        cwd: inferred_cwd,
        new_offset,
        line_count,
    })
}

fn pick_i64(u: &Value, keys: &[&str]) -> i64 {
    for k in keys {
        if let Some(n) = u.get(*k).and_then(|x| x.as_i64()) {
            return n;
        }
    }
    0
}

fn extract_record_from_value(
    j: &Value,
    event_id: String,
    mtime_ms: i64,
    tool_name: &str,
    path_str: &str,
    session: &str,
    project: &str,
) -> Option<UsageRecord> {
    if j.get("say").and_then(|x| x.as_str()) == Some("api_req_started") {
        if let Some(txt) = j.get("text").and_then(|x| x.as_str()) {
            if let Ok(inner) = serde_json::from_str::<Value>(txt) {
                let inp = pick_i64(&inner, &["tokensIn", "input_tokens", "input"]);
                let outp = pick_i64(&inner, &["tokensOut", "output_tokens", "output"]);
                let cr = pick_i64(&inner, &["cacheReads", "cache_read_input_tokens", "cacheRead"]);
                let cw = pick_i64(&inner, &["cacheWrites", "cache_creation_input_tokens", "cacheWrite"]);
                if inp > 0 || outp > 0 || cr > 0 || cw > 0 {
                    let model = inner
                        .get("model")
                        .or_else(|| inner.get("modelId"))
                        .and_then(|x| x.as_str())
                        .unwrap_or("(unknown)")
                        .to_string();
                    let ts = j
                        .get("ts")
                        .and_then(|x| x.as_i64())
                        .map(|n| if n > 1_000_000_000_000 { n } else { n * 1000 })
                        .unwrap_or(mtime_ms);
                    let (day, hour) = format_local_day_hour(ts);
                    return Some(UsageRecord {
                        event_id,
                        tool: tool_name.to_string(),
                        source_file: path_str.to_string(),
                        model,
                        day,
                        hour,
                        ts,
                        session: session.to_string(),
                        project: project.to_string(),
                        input: inp,
                        output: outp,
                        cache_read: cr,
                        cache_write: cw,
                        ..Default::default()
                    });
                }
            }
        }
        return None;
    }

    let u = j
        .get("usage")
        .or_else(|| j.get("tokens"))
        .or_else(|| j.pointer("/message/usage"))
        .or_else(|| j.pointer("/response/usage"))
        .unwrap_or(j);
    let has_prompt_tokens = u.get("prompt_tokens").and_then(|x| x.as_i64()).is_some();
    let raw_inp = pick_i64(u, &["input_tokens", "prompt_tokens", "inputOther", "input"]);
    let outp = pick_i64(u, &["output_tokens", "completion_tokens", "output"]);
    let detail_cached = u
        .pointer("/prompt_tokens_details/cached_tokens")
        .or_else(|| u.pointer("/input_tokens_details/cached_tokens"))
        .and_then(|x| x.as_i64())
        .unwrap_or(0);
    let cr = pick_i64(u, &["cache_read_input_tokens", "cache_read_tokens", "cached_tokens", "cached", "inputCacheRead", "cacheRead"])
        + detail_cached
        + u.pointer("/cache/read").and_then(|x| x.as_i64()).unwrap_or(0);
    let openai_inclusive = has_prompt_tokens || detail_cached > 0 || u.get("cached_tokens").is_some();
    let inp = if openai_inclusive && cr > 0 && raw_inp >= cr {
        raw_inp - cr
    } else {
        raw_inp
    };
    let cw = pick_i64(u, &["cache_creation_input_tokens", "cache_write_tokens", "inputCacheCreation", "cacheWrite"])
        + u.pointer("/cache/write").and_then(|x| x.as_i64()).unwrap_or(0);
    let rsn = pick_i64(u, &["reasoning_tokens", "thinking_tokens"])
        + u.pointer("/completion_tokens_details/reasoning_tokens").and_then(|x| x.as_i64()).unwrap_or(0);
    if inp == 0 && outp == 0 && cr == 0 && cw == 0 {
        return None;
    }
    let model = j
        .get("model")
        .or_else(|| j.get("modelID"))
        .or_else(|| j.pointer("/message/model"))
        .or_else(|| j.pointer("/payload/model"))
        .and_then(|x| x.as_str())
        .unwrap_or("(unknown)")
        .to_string();
    let ts = j
        .get("timestamp")
        .or_else(|| j.get("created_at"))
        .and_then(|x| x.as_str())
        .and_then(parse_iso_to_ms)
        .or_else(|| {
            j.get("time")
                .or_else(|| j.pointer("/time/created"))
                .or_else(|| j.get("ts"))
                .and_then(|x| x.as_i64())
                .map(|n| if n > 1_000_000_000_000 { n } else { n * 1000 })
        })
        .unwrap_or(mtime_ms);
    let (day, hour) = format_local_day_hour(ts);
    Some(UsageRecord {
        event_id,
        tool: tool_name.to_string(),
        source_file: path_str.to_string(),
        model,
        day,
        hour,
        ts,
        session: session.to_string(),
        project: project.to_string(),
        input: inp,
        output: outp,
        cache_read: cr,
        cache_write: cw,
        reasoning: rsn,
        ..Default::default()
    })
}

fn parse_generic_file(
    path: &Path,
    mtime_ms: i64,
    tool_name: &str,
    start_offset: u64,
    start_line_idx: usize,
) -> Result<ParsedRichOutput, String> {
    let session = path
        .file_stem()
        .and_then(|x| x.to_str())
        .unwrap_or("unknown")
        .to_string();
    let project = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|x| x.to_str())
        .unwrap_or("")
        .to_string();
    let path_str = path.to_string_lossy().to_string();
    let mut records = Vec::new();
    let mut invalid = 0usize;

    let is_json_ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("json"))
        .unwrap_or(false);

    if start_offset == 0 && is_json_ext {
        let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
        let trimmed = text.trim_start_matches('\u{feff}').trim();
        if trimmed.starts_with('[') || trimmed.starts_with('{') {
            if let Ok(root_val) = serde_json::from_str::<Value>(trimmed) {
                if let Some(arr) = root_val.as_array() {
                    for (idx, item) in arr.iter().enumerate() {
                        if let Some(rec) = extract_record_from_value(item, format!("json:{idx}"), mtime_ms, tool_name, &path_str, &session, &project) {
                            records.push(rec);
                        }
                    }
                    return Ok(ParsedRichOutput {
                        recs: records, tool_calls: Vec::new(), messages: Vec::new(),
                        invalid, project, cwd: String::new(), new_offset: 0, line_count: 0,
                    });
                }
                if let Some(msgs) = root_val.get("messages").and_then(|x| x.as_array()) {
                    let sess_id = root_val.get("sessionId").and_then(|x| x.as_str()).unwrap_or(&session);
                    for (idx, item) in msgs.iter().enumerate() {
                        if let Some(rec) = extract_record_from_value(item, format!("msg:{idx}"), mtime_ms, tool_name, &path_str, sess_id, &project) {
                            records.push(rec);
                        }
                    }
                    return Ok(ParsedRichOutput {
                        recs: records, tool_calls: Vec::new(), messages: Vec::new(),
                        invalid, project, cwd: String::new(), new_offset: 0, line_count: 0,
                    });
                }
                if let Some(rec) = extract_record_from_value(&root_val, "json:0".into(), mtime_ms, tool_name, &path_str, &session, &project) {
                    records.push(rec);
                }
                return Ok(ParsedRichOutput {
                    recs: records, tool_calls: Vec::new(), messages: Vec::new(),
                    invalid, project, cwd: String::new(), new_offset: 0, line_count: 0,
                });
            }
        }
    }

    let (bytes, new_offset) = read_complete_bytes_from(path, start_offset)?;
    let text = String::from_utf8_lossy(&bytes);
    if start_offset == 0 {
        let trimmed = text.trim_start_matches('\u{feff}').trim();
        if trimmed.starts_with('[') || (trimmed.starts_with('{') && !trimmed.contains('\n')) {
            if let Ok(root_val) = serde_json::from_str::<Value>(trimmed) {
                if let Some(arr) = root_val.as_array() {
                    for (idx, item) in arr.iter().enumerate() {
                        if let Some(rec) = extract_record_from_value(item, format!("json:{idx}"), mtime_ms, tool_name, &path_str, &session, &project) {
                            records.push(rec);
                        }
                    }
                    return Ok(ParsedRichOutput {
                        recs: records, tool_calls: Vec::new(), messages: Vec::new(),
                        invalid, project, cwd: String::new(), new_offset: 0, line_count: 0,
                    });
                }
                if let Some(msgs) = root_val.get("messages").and_then(|x| x.as_array()) {
                    let sess_id = root_val.get("sessionId").and_then(|x| x.as_str()).unwrap_or(&session);
                    for (idx, item) in msgs.iter().enumerate() {
                        if let Some(rec) = extract_record_from_value(item, format!("msg:{idx}"), mtime_ms, tool_name, &path_str, sess_id, &project) {
                            records.push(rec);
                        }
                    }
                    return Ok(ParsedRichOutput {
                        recs: records, tool_calls: Vec::new(), messages: Vec::new(),
                        invalid, project, cwd: String::new(), new_offset: 0, line_count: 0,
                    });
                }
                if let Some(rec) = extract_record_from_value(&root_val, "json:0".into(), mtime_ms, tool_name, &path_str, &session, &project) {
                    records.push(rec);
                }
                return Ok(ParsedRichOutput {
                    recs: records, tool_calls: Vec::new(), messages: Vec::new(),
                    invalid, project, cwd: String::new(), new_offset: 0, line_count: 0,
                });
            }
        }
    }

    let mut line_count = 0usize;
    for (idx, line) in text.lines().enumerate() {
        line_count = idx + 1;
        if line.is_empty() || !line.contains('{') {
            continue;
        }
        let Ok(j) = serde_json::from_str::<Value>(line) else {
            invalid += 1;
            continue;
        };
        if let Some(rec) = extract_record_from_value(
            &j,
            format!("line:{}", start_line_idx + idx + 1),
            mtime_ms,
            tool_name,
            &path_str,
            &session,
            &project,
        ) {
            records.push(rec);
        }
    }
    Ok(ParsedRichOutput {
        recs: records,
        tool_calls: Vec::new(),
        messages: Vec::new(),
        invalid,
        project,
        cwd: String::new(),
        new_offset,
        line_count,
    })
}

pub fn scan_all_sources(
    cfg: &MonitorConfig,
    file_state: &mut HashMap<String, CachedFileEntry>,
) -> ScanOutput {
    let (projects, mut project_roots) = load_kimi_projects();
    let mut session_meta = HashMap::new();
    let mut all_records = Vec::new();
    let mut diagnostics = Vec::new();
    let mut files_seen = HashSet::new();
    let mut changed_files = Vec::new();
    let mut removed_files = Vec::new();
    let mut reused_files = 0usize;
    let mut rebuilt_files = 0usize;

    for adapter in &cfg.sources {
        let t0 = Instant::now();
        let root_present = adapter.root.is_dir();
        let mut diag = SourceDiagnostic {
            id: adapter.id.clone(),
            tool: adapter.tool.clone(),
            optional: adapter.optional,
            root_present,
            status: "ok".into(),
            files: 0,
            inventory_mode: "full".into(),
            cached_files: 0,
            records: 0,
            invalid_records: 0,
            failed_files: 0,
            elapsed_ms: 0,
            error: String::new(),
            issue_files: Vec::new(),
        };

        if !adapter.enabled {
            diag.inventory_mode = "disabled".into();
            diag.status = "disabled".into();
            diag.elapsed_ms = t0.elapsed().as_millis() as u64;
            diagnostics.push(diag);
            continue;
        }
        if !root_present {
            diag.inventory_mode = "missing".into();
            diag.status = "missing".into();
            diag.elapsed_ms = t0.elapsed().as_millis() as u64;
            diagnostics.push(diag);
            continue;
        }

        let mut files = Vec::new();
        collect_files(&adapter.root, &adapter.filter, &mut files);
        diag.files = files.len();

        for file_path in files {
            let key = file_path.to_string_lossy().to_string();
            files_seen.insert(key.clone());
            let Ok(meta) = fs::metadata(&file_path) else {
                diag.failed_files += 1;
                diag.status = "partial".into();
                continue;
            };
            let size = meta.len();
            let (mtime_ms, ctime_ms) = file_times_ms(&meta);

            let mut incremental_done = false;
            if let Some(cached) = file_state.get_mut(&key) {
                if !cached.archived && cached.parser == adapter.parser {
                    if cached.size == size && cached.mtime_ms == mtime_ms && cached.ctime_ms == ctime_ms {
                        reused_files += 1;
                        diag.cached_files += 1;
                        diag.records += cached.recs.len();
                        diag.invalid_records += cached.invalid_records;
                        if !cached.project.is_empty() && !cached.cwd.is_empty() {
                            project_roots.entry(cached.project.clone()).or_insert_with(|| cached.cwd.clone());
                        }
                        all_records.extend(cached.recs.iter().cloned());
                        for (sk, sv) in &cached.session_meta {
                            merge_session_meta_entry(&mut session_meta, sk, sv.clone());
                        }
                        continue;
                    }
                    if cached.parsed_offset > 0
                        && size > cached.parsed_offset
                        && !cached.head_prefix.is_empty()
                        && read_head_prefix(&file_path) == cached.head_prefix
                    {
                        if adapter.parser == "codex-jsonl" {
                            if let Ok((out, new_codex_state)) = parse_codex_file_incremental(
                                &file_path,
                                mtime_ms,
                                cached.parsed_offset,
                                cached.parsed_lines,
                                cached.codex_state.as_ref(),
                            ) {
                                let advanced = out.new_offset > cached.parsed_offset;
                                cached.size = size;
                                cached.mtime_ms = mtime_ms;
                                cached.ctime_ms = ctime_ms;
                                cached.parsed_offset = out.new_offset;
                                cached.parsed_lines += out.line_count;
                                cached.invalid_records += out.invalid;
                                if cached.project.is_empty() && !out.project.is_empty() {
                                    cached.project = out.project;
                                }
                                if cached.cwd.is_empty() && !out.cwd.is_empty() {
                                    cached.cwd = out.cwd;
                                }
                                if !cached.project.is_empty() && !cached.cwd.is_empty() {
                                    project_roots.entry(cached.project.clone()).or_insert_with(|| cached.cwd.clone());
                                }
                                cached.new_recs_start = 0;
                                cached.recs = out.recs;
                                cached.new_tools_start = cached.tool_calls.len();
                                cached.tool_calls.extend(out.tool_calls);
                                cached.new_msgs_start = cached.messages.len();
                                cached.messages.extend(out.messages);
                                cached.codex_state = Some(new_codex_state);
                                populate_session_meta_from_parsed(&cached.recs, &cached.messages, &mut cached.session_meta, &adapter.tool);
                                for (sk, sv) in &cached.session_meta {
                                    merge_session_meta_entry(&mut session_meta, sk, sv.clone());
                                }
                                if advanced {
                                    rebuilt_files += 1;
                                    changed_files.push(key.clone());
                                } else {
                                    reused_files += 1;
                                    diag.cached_files += 1;
                                }
                                if cached.invalid_records > 0 && diag.issue_files.len() < 10 {
                                    diag.issue_files.push(format!("{key} ({} 条异常)", cached.invalid_records));
                                }
                                diag.records += cached.recs.len();
                                diag.invalid_records += cached.invalid_records;
                                all_records.extend(cached.recs.iter().cloned());
                                incremental_done = true;
                            }
                        } else {
                            let mut local_meta = HashMap::new();
                            let inc_res = match adapter.parser.as_str() {
                                "kimi-code" => parse_kimi_file(
                                    &file_path,
                                    &projects,
                                    &project_roots,
                                    &mut local_meta,
                                    cached.parsed_offset,
                                    cached.recs.len(),
                                    cached.parsed_lines,
                                ),
                                "claude-jsonl" => parse_claude_file(&file_path, cached.parsed_offset, cached.parsed_lines, &cached.cwd),
                                "antigravity-jsonl" => {
                                    let prev_model = cached
                                        .recs
                                        .iter()
                                        .rev()
                                        .find(|r| !r.model.is_empty() && r.model != "(unknown)")
                                        .map(|r| r.model.as_str())
                                        .unwrap_or("");
                                    parse_antigravity_file(
                                        &file_path,
                                        mtime_ms,
                                        cached.parsed_offset,
                                        cached.parsed_lines,
                                        &cached.project,
                                        &cached.cwd,
                                        prev_model,
                                    )
                                }
                                _ => parse_generic_file(&file_path, mtime_ms, &adapter.tool, cached.parsed_offset, cached.parsed_lines),
                            };
                            if let Ok(out) = inc_res {
                                let advanced = out.new_offset > cached.parsed_offset;
                                cached.size = size;
                                cached.mtime_ms = mtime_ms;
                                cached.ctime_ms = ctime_ms;
                                cached.parsed_offset = out.new_offset;
                                cached.parsed_lines += out.line_count;
                                cached.invalid_records += out.invalid;
                                let upgraded_project = (cached.project.is_empty()
                                    || (is_umbrella_project(&cached.project) && !is_umbrella_project(&out.project)))
                                    && !out.project.is_empty();
                                if upgraded_project {
                                    cached.project = out.project.clone();
                                    if !out.cwd.is_empty() {
                                        cached.cwd = out.cwd.clone();
                                    }
                                    for r in &mut cached.recs {
                                        r.project = cached.project.clone();
                                        r.cwd = cached.cwd.clone();
                                    }
                                    for tc in &mut cached.tool_calls {
                                        tc.project = cached.project.clone();
                                    }
                                    for m in &mut cached.messages {
                                        m.project = cached.project.clone();
                                    }
                                } else if cached.cwd.is_empty() && !out.cwd.is_empty() {
                                    cached.cwd = out.cwd;
                                }
                                if !cached.project.is_empty() && !cached.cwd.is_empty() {
                                    project_roots.entry(cached.project.clone()).or_insert_with(|| cached.cwd.clone());
                                }
                                cached.new_recs_start = if upgraded_project { 0 } else { cached.recs.len() };
                                cached.recs.extend(out.recs);
                                cached.new_tools_start = if upgraded_project { 0 } else { cached.tool_calls.len() };
                                cached.tool_calls.extend(out.tool_calls);
                                cached.new_msgs_start = if upgraded_project { 0 } else { cached.messages.len() };
                                cached.messages.extend(out.messages);
                                populate_session_meta_from_parsed(&cached.recs, &cached.messages, &mut local_meta, &adapter.tool);
                                for (sk, sv) in &local_meta {
                                    merge_session_meta_entry(&mut cached.session_meta, sk, sv.clone());
                                }
                                for (sk, sv) in &cached.session_meta {
                                    merge_session_meta_entry(&mut session_meta, sk, sv.clone());
                                }
                                if advanced {
                                    rebuilt_files += 1;
                                    changed_files.push(key.clone());
                                } else {
                                    reused_files += 1;
                                    diag.cached_files += 1;
                                }
                                if cached.invalid_records > 0 && diag.issue_files.len() < 10 {
                                    diag.issue_files.push(format!("{key} ({} 条异常)", cached.invalid_records));
                                }
                                diag.records += cached.recs.len();
                                diag.invalid_records += cached.invalid_records;
                                all_records.extend(cached.recs.iter().cloned());
                                incremental_done = true;
                            }
                        }
                    }
                }
            }
            if incremental_done {
                continue;
            }

            let mut local_meta = HashMap::new();
            let mut codex_state_opt = None;
            let parsed = match adapter.parser.as_str() {
                "kimi-code" => parse_kimi_file(&file_path, &projects, &project_roots, &mut local_meta, 0, 0, 0),
                "claude-jsonl" => parse_claude_file(&file_path, 0, 0, ""),
                "codex-jsonl" => parse_codex_file_incremental(&file_path, mtime_ms, 0, 0, None).map(|(out, st)| {
                    codex_state_opt = Some(st);
                    out
                }),
                "antigravity-jsonl" => parse_antigravity_file(&file_path, mtime_ms, 0, 0, "", "", ""),
                _ => parse_generic_file(&file_path, mtime_ms, &adapter.tool, 0, 0),
            };

            match parsed {
                Ok(out) => {
                    rebuilt_files += 1;
                    changed_files.push(key.clone());
                    diag.records += out.recs.len();
                    diag.invalid_records += out.invalid;
                    if out.invalid > 0 && diag.issue_files.len() < 10 {
                        diag.issue_files.push(format!("{key} ({} 条异常)", out.invalid));
                    }
                    if !out.project.is_empty() && !out.cwd.is_empty() {
                        project_roots.entry(out.project.clone()).or_insert_with(|| out.cwd.clone());
                    }
                    populate_session_meta_from_parsed(&out.recs, &out.messages, &mut local_meta, &adapter.tool);
                    for (sk, sv) in &local_meta {
                        merge_session_meta_entry(&mut session_meta, sk, sv.clone());
                    }
                    all_records.extend(out.recs.iter().cloned());
                    let head_prefix = if out.new_offset > 0 {
                        read_head_prefix(&file_path)
                    } else {
                        Vec::new()
                    };
                    file_state.insert(
                        key,
                        CachedFileEntry {
                            parser: adapter.parser.clone(),
                            size,
                            mtime_ms,
                            ctime_ms,
                            recs: out.recs,
                            tool_calls: out.tool_calls,
                            messages: out.messages,
                            invalid_records: out.invalid,
                            project: out.project,
                            cwd: out.cwd,
                            session_meta: local_meta,
                            archived: false,
                            parsed_offset: out.new_offset,
                            parsed_lines: out.line_count,
                            new_recs_start: 0,
                            new_tools_start: 0,
                            new_msgs_start: 0,
                            head_prefix,
                            codex_state: codex_state_opt,
                        },
                    );
                }
                Err(e) => {
                    diag.failed_files += 1;
                    diag.status = "partial".into();
                    if diag.issue_files.len() < 10 {
                        diag.issue_files.push(format!("{key} (读取失败: {e})"));
                    }
                    if diag.error.is_empty() {
                        diag.error = e;
                    }
                    if let Some(cached) = file_state.get(&key) {
                        if !cached.archived {
                            diag.cached_files += 1;
                            diag.records += cached.recs.len();
                            all_records.extend(cached.recs.iter().cloned());
                        }
                    }
                }
            }
        }

        diag.elapsed_ms = t0.elapsed().as_millis() as u64;
        diagnostics.push(diag);
    }

    let meta_mtime_ms = |m: &fs::Metadata| -> i64 {
        m.modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    };
    let meta_ctime_ms = |m: &fs::Metadata| -> i64 {
        m.created()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    };

    // Scan local FinOps Gateway JSONL ledger if present (`data/gateway-events.jsonl`)
    let gw_log = cfg.app_dir.join("data").join("gateway-events.jsonl");
    if gw_log.is_file() {
        let t0 = Instant::now();
        let key = gw_log.to_string_lossy().to_string();
        files_seen.insert(key.clone());
        let mut diag = SourceDiagnostic {
            id: "finops-gateway".into(),
            tool: "FinOps Gateway".into(),
            optional: true,
            root_present: true,
            inventory_mode: "direct".into(),
            files: 1,
            cached_files: 0,
            records: 0,
            invalid_records: 0,
            failed_files: 0,
            elapsed_ms: 0,
            status: "ok".into(),
            error: String::new(),
            issue_files: Vec::new(),
        };
        if let Ok(meta) = fs::metadata(&gw_log) {
            let size = meta.len();
            let mtime_ms = meta_mtime_ms(&meta);
            let ctime_ms = meta_ctime_ms(&meta);
            let mut hit = false;
            if let Some(cached) = file_state.get_mut(&key) {
                if !cached.archived && cached.size == size && cached.mtime_ms == mtime_ms {
                    cached.new_recs_start = cached.recs.len();
                    diag.cached_files = 1;
                    diag.records = cached.recs.len();
                    all_records.extend(cached.recs.iter().cloned());
                    reused_files += 1;
                    hit = true;
                }
            }
            if !hit {
                if let Ok(text) = fs::read_to_string(&gw_log) {
                    let mut recs = Vec::new();
                    for (idx, line) in text.lines().enumerate() {
                        let l = line.trim();
                        if l.is_empty() || !l.starts_with('{') {
                            continue;
                        }
                        if let Ok(j) = serde_json::from_str::<Value>(l) {
                            let inp = j.get("inputTokens").and_then(|x| x.as_i64()).unwrap_or(0);
                            let outp = j.get("outputTokens").and_then(|x| x.as_i64()).unwrap_or(0);
                            let cr = j.get("cacheReadTokens").and_then(|x| x.as_i64()).unwrap_or(0);
                            let cw = j.get("cacheWriteTokens").and_then(|x| x.as_i64()).unwrap_or(0);
                            if inp == 0 && outp == 0 && cr == 0 && cw == 0 {
                                continue;
                            }
                            let ts = j.get("timestampMs").and_then(|x| x.as_i64()).unwrap_or(mtime_ms);
                            let (day, hour) = format_local_day_hour(ts);
                            let tool = j.get("tool").and_then(|x| x.as_str()).filter(|s| !s.is_empty()).unwrap_or("FinOps Gateway").to_string();
                            let model = j.get("model").and_then(|x| x.as_str()).filter(|s| !s.is_empty()).unwrap_or("(unknown)").to_string();
                            let session = j.get("session").and_then(|x| x.as_str()).filter(|s| !s.is_empty()).unwrap_or("gateway-default").to_string();
                            let project = j.get("project").and_then(|x| x.as_str()).unwrap_or("").to_string();
                            let duration_ms = j.get("latencyMs").and_then(|x| x.as_i64()).unwrap_or(0);
                            recs.push(UsageRecord {
                                event_id: j.get("id").and_then(|x| x.as_str()).map(|s| format!("gw:{s}")).unwrap_or_else(|| format!("gw:line:{}", idx + 1)),
                                tool,
                                source_file: key.clone(),
                                model,
                                day,
                                hour,
                                ts,
                                session,
                                project,
                                input: inp,
                                output: outp,
                                cache_read: cr,
                                cache_write: cw,
                                reasoning: j.get("reasoningTokens").and_then(|x| x.as_i64()).unwrap_or(0),
                                cache_write_5m: 0,
                                cache_write_1h: 0,
                                parent_session: String::new(),
                                duration_ms,
                                cwd: String::new(),
                            });
                        }
                    }
                    rebuilt_files += 1;
                    changed_files.push(key.clone());
                    diag.records = recs.len();
                    all_records.extend(recs.iter().cloned());
                    file_state.insert(
                        key,
                        CachedFileEntry {
                            parser: "gateway-jsonl".into(),
                            size,
                            mtime_ms,
                            ctime_ms,
                            recs,
                            tool_calls: Vec::new(),
                            messages: Vec::new(),
                            invalid_records: 0,
                            project: String::new(),
                            cwd: String::new(),
                            session_meta: HashMap::new(),
                            archived: false,
                            parsed_offset: size,
                            parsed_lines: 0,
                            new_recs_start: 0,
                            new_tools_start: 0,
                            new_msgs_start: 0,
                            head_prefix: read_head_prefix(&gw_log),
                            codex_state: None,
                        },
                    );
                }
            }
        }
        diag.elapsed_ms = t0.elapsed().as_millis() as u64;
        diagnostics.push(diag);
    }

    // Scan declarative JSON adapter plugins (`adapters/*.json`)
    for plugin in crate::plugins::list_declarative_adapters(&cfg.app_dir) {
        if !plugin.enabled {
            continue;
        }
        let t0 = Instant::now();
        let root_dir = crate::plugins::resolve_adapter_root(&plugin, &cfg.app_dir);
        let mut diag = SourceDiagnostic {
            id: format!("plugin:{}", plugin.id),
            tool: plugin.tool.clone(),
            optional: true,
            root_present: root_dir.exists(),
            inventory_mode: "declarative".into(),
            files: 0,
            cached_files: 0,
            records: 0,
            invalid_records: 0,
            failed_files: 0,
            elapsed_ms: 0,
            status: if root_dir.exists() { "ok".into() } else { "missing".into() },
            error: String::new(),
            issue_files: Vec::new(),
        };
        if !root_dir.exists() {
            diagnostics.push(diag);
            continue;
        }
        let mut files = Vec::new();
        let ext = plugin.file_extension.trim().to_lowercase();
        let name_sub = plugin.filename_contains.trim().to_lowercase();
        let mut stack = vec![root_dir];
        while let Some(d) = stack.pop() {
            if let Ok(rd) = fs::read_dir(&d) {
                for ent in rd.flatten() {
                    let p = ent.path();
                    if p.is_dir() {
                        stack.push(p);
                    } else if p.is_file() {
                        let fname = p.file_name().and_then(|s| s.to_str()).unwrap_or("").to_lowercase();
                        let ext_ok = ext.is_empty() || fname.ends_with(&ext);
                        let sub_ok = name_sub.is_empty() || fname.contains(&name_sub);
                        if ext_ok && sub_ok {
                            files.push(p);
                        }
                    }
                }
            }
        }
        diag.files = files.len();
        for file_path in files {
            let key = file_path.to_string_lossy().to_string();
            files_seen.insert(key.clone());
            let Ok(meta) = fs::metadata(&file_path) else { continue };
            let size = meta.len();
            let mtime_ms = meta_mtime_ms(&meta);
            let ctime_ms = meta_ctime_ms(&meta);
            let parser_tag = format!("plugin:{}", plugin.id);
            if let Some(cached) = file_state.get_mut(&key) {
                if !cached.archived && cached.parser == parser_tag && cached.size == size && cached.mtime_ms == mtime_ms {
                    cached.new_recs_start = cached.recs.len();
                    diag.cached_files += 1;
                    diag.records += cached.recs.len();
                    all_records.extend(cached.recs.iter().cloned());
                    reused_files += 1;
                    continue;
                }
            }
            match crate::plugins::parse_declarative_file(&plugin, &file_path, mtime_ms, 0, 0) {
                Ok((recs, invalid, new_off, line_cnt)) => {
                    rebuilt_files += 1;
                    changed_files.push(key.clone());
                    diag.records += recs.len();
                    diag.invalid_records += invalid;
                    all_records.extend(recs.iter().cloned());
                    file_state.insert(
                        key,
                        CachedFileEntry {
                            parser: parser_tag,
                            size,
                            mtime_ms,
                            ctime_ms,
                            recs,
                            tool_calls: Vec::new(),
                            messages: Vec::new(),
                            invalid_records: invalid,
                            project: String::new(),
                            cwd: String::new(),
                            session_meta: HashMap::new(),
                            archived: false,
                            parsed_offset: new_off,
                            parsed_lines: line_cnt,
                            new_recs_start: 0,
                            new_tools_start: 0,
                            new_msgs_start: 0,
                            head_prefix: read_head_prefix(&file_path),
                            codex_state: None,
                        },
                    );
                }
                Err(e) => {
                    diag.failed_files += 1;
                    diag.status = "partial".into();
                    if diag.error.is_empty() {
                        diag.error = e;
                    }
                }
            }
        }
        diag.elapsed_ms = t0.elapsed().as_millis() as u64;
        diagnostics.push(diag);
    }

    for (k, entry) in file_state.iter_mut() {
        if !files_seen.contains(k) && !entry.archived {
            entry.archived = true;
            removed_files.push(k.clone());
        }
    }

    ScanOutput {
        records: all_records,
        diagnostics,
        session_meta,
        project_roots,
        files_seen_count: files_seen.len(),
        reused_files,
        rebuilt_files,
        changed_files,
        removed_files,
    }
}

pub fn read_router_usage() -> Value {
    let appdata = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join("AppData").join("Roaming"));
    let db_path = appdata.join("9router").join("db").join("data.sqlite");
    if !db_path.exists() {
        return json!({ "available": false, "error": "9router 数据库不存在" });
    }
    let Ok(conn) = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return json!({ "available": false, "error": "无法只读打开 9router 数据库" });
    };

    let mut name_of: HashMap<String, String> = HashMap::new();
    if let Ok(mut stmt) = conn.prepare("SELECT id, provider, name FROM providerConnections") {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0).unwrap_or_default(),
                r.get::<_, String>(1).unwrap_or_default(),
                r.get::<_, String>(2).unwrap_or_default(),
            ))
        }) {
            for row in rows.flatten() {
                let display = if !row.2.is_empty() {
                    row.2
                } else if !row.1.is_empty() {
                    row.1
                } else {
                    row.0.clone()
                };
                name_of.insert(row.0, display);
            }
        }
    }

    let mut type_to_name: HashMap<String, String> = HashMap::new();
    if let Ok(mut stmt) = conn.prepare("SELECT provider, connectionId, MAX(timestamp) FROM usageHistory GROUP BY provider") {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0).unwrap_or_default(),
                r.get::<_, String>(1).unwrap_or_default(),
            ))
        }) {
            for (prov, cid) in rows.flatten() {
                let resolved = name_of.get(&cid).cloned().unwrap_or_else(|| prov.clone());
                type_to_name.insert(prov, resolved);
            }
        }
    }
    let resolve = |k: &str| -> String {
        type_to_name
            .get(k)
            .or_else(|| name_of.get(k))
            .cloned()
            .unwrap_or_else(|| k.to_string())
    };

    let mut by_prov: HashMap<String, (i64, i64, i64, f64)> = HashMap::new();
    let mut tot_req = 0i64;
    let mut tot_prompt = 0i64;
    let mut tot_comp = 0i64;
    let mut tot_cached = 0i64;
    let mut tot_cost = 0.0f64;

    if let Ok(mut stmt) = conn.prepare("SELECT dateKey, data FROM usageDaily ORDER BY dateKey") {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0).unwrap_or_default(),
                r.get::<_, String>(1).unwrap_or_default(),
            ))
        }) {
            for (_date_key, data_str) in rows.flatten() {
                let Ok(d) = serde_json::from_str::<Value>(&data_str) else { continue };
                if let Some(obj) = d.get("byProvider").and_then(|x| x.as_object()) {
                    for (pid, v) in obj {
                        let key = resolve(pid);
                        let e = by_prov.entry(key).or_insert((0, 0, 0, 0.0));
                        e.0 += v.get("requests").and_then(|x| x.as_i64()).unwrap_or(0);
                        e.1 += v.get("promptTokens").and_then(|x| x.as_i64()).unwrap_or(0)
                            + v.get("completionTokens").and_then(|x| x.as_i64()).unwrap_or(0);
                        e.2 += v.get("cachedTokens").and_then(|x| x.as_i64()).unwrap_or(0);
                        e.3 += v.get("cost").and_then(|x| x.as_f64()).unwrap_or(0.0);
                    }
                }
                tot_req += d.get("requests").and_then(|x| x.as_i64()).unwrap_or(0);
                tot_prompt += d.get("promptTokens").and_then(|x| x.as_i64()).unwrap_or(0);
                tot_comp += d.get("completionTokens").and_then(|x| x.as_i64()).unwrap_or(0);
                tot_cached += d.get("cachedTokens").and_then(|x| x.as_i64()).unwrap_or(0);
                tot_cost += d.get("cost").and_then(|x| x.as_f64()).unwrap_or(0.0);
            }
        }
    }

    let mut prov_list: Vec<Value> = by_prov
        .into_iter()
        .map(|(name, (req, tok, cached, cost))| {
            json!({
                "name": name,
                "requests": req,
                "tokens": tok,
                "cachedTokens": cached,
                "cost": (cost * 10000.0).round() / 10000.0
            })
        })
        .collect();
    prov_list.sort_by(|a, b| {
        b.get("tokens")
            .and_then(|x| x.as_i64())
            .cmp(&a.get("tokens").and_then(|x| x.as_i64()))
    });

    json!({
        "available": true,
        "byProvider": prov_list,
        "totals": {
            "requests": tot_req,
            "promptTokens": tot_prompt,
            "completionTokens": tot_comp,
            "cachedTokens": tot_cached,
            "cost": (tot_cost * 10000.0).round() / 10000.0
        }
    })
}
