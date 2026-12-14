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

#[derive(Debug, Clone, Serialize, Deserialize)]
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionMetaEntry {
    pub title: String,
    pub project: String,
}

#[derive(Debug, Clone)]
pub struct CachedFileEntry {
    pub parser: String,
    pub size: u64,
    pub mtime_ms: i64,
    pub ctime_ms: i64,
    pub recs: Vec<UsageRecord>,
    pub invalid_records: usize,
    pub project: String,
    pub session_meta: HashMap<String, SessionMetaEntry>,
    pub archived: bool,
    pub parsed_offset: u64,
    pub parsed_lines: usize,
    pub new_recs_start: usize,
    pub head_prefix: Vec<u8>,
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
    pub files_seen_count: usize,
    pub reused_files: usize,
    pub rebuilt_files: usize,
    pub changed_files: Vec<String>,
    pub removed_files: Vec<String>,
}

fn format_local_day_hour(ts_ms: i64) -> (String, String) {
    if let Some(dt) = Local.timestamp_millis_opt(ts_ms).single() {
        (dt.format("%Y-%m-%d").to_string(), dt.format("%H").to_string())
    } else {
        let now = Local::now();
        (now.format("%Y-%m-%d").to_string(), now.format("%H").to_string())
    }
}

fn parse_iso_to_ms(s: &str) -> Option<i64> {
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

fn load_kimi_projects_from(idx: &Path) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Ok(text) = fs::read_to_string(idx) else {
        return map;
    };
    let Ok(val) = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) else {
        return map;
    };
    let source_obj = val.get("projects").and_then(|x| x.as_object()).or_else(|| val.as_object());
    if let Some(obj) = source_obj {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                map.insert(k.clone(), s.to_string());
            } else if let Some(name) = v.get("name").or_else(|| v.get("project")).and_then(|x| x.as_str()) {
                map.insert(k.clone(), name.to_string());
            } else if let Some(root) = v.get("root").and_then(|x| x.as_str()) {
                if let Some(base) = Path::new(root).file_name().and_then(|x| x.to_str()) {
                    map.insert(k.clone(), base.to_string());
                }
            }
        }
    }
    map
}

fn load_kimi_projects() -> HashMap<String, String> {
    load_kimi_projects_from(&home_dir().join(".kimi-code").join("projects.json"))
}

#[cfg(test)]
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

fn parse_kimi_file(
    path: &Path,
    projects: &HashMap<String, String>,
    meta_out: &mut HashMap<String, SessionMetaEntry>,
    start_offset: u64,
    start_ordinal: usize,
) -> Result<(Vec<UsageRecord>, usize, String, u64, usize), String> {
    let dir = path.parent().unwrap_or(path);
    let mut session_dir = dir.parent().unwrap_or(dir);
    if session_dir.file_name().and_then(|x| x.to_str()) == Some("agents") {
        session_dir = session_dir.parent().unwrap_or(session_dir);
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
        },
    );

    let (bytes, new_offset) = read_complete_bytes_from(path, start_offset)?;
    let text = String::from_utf8_lossy(&bytes);
    let mut records = Vec::new();
    let mut invalid = 0usize;
    let mut ordinal = start_ordinal;
    let mut line_count = 0usize;
    let path_str = path.to_string_lossy().to_string();

    for raw_line in text.split_terminator('\n') {
        line_count += 1;
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() || (!line.contains("\"type\":\"usage.record\"") && !line.contains("\"type\": \"usage.record\"")) {
            continue;
        }
        let Ok(j) = serde_json::from_str::<Value>(line) else {
            invalid += 1;
            continue;
        };
        if j.get("type").and_then(|x| x.as_str()) != Some("usage.record") {
            continue;
        }
        let Some(u) = j.get("usage") else {
            invalid += 1;
            continue;
        };
        let ts = j.get("time").and_then(|x| x.as_i64()).unwrap_or(0);
        let (day, hour) = format_local_day_hour(ts);
        records.push(UsageRecord {
            event_id: format!("record:{ordinal}"),
            tool: "Kimi Code".into(),
            source_file: path_str.clone(),
            model: j.get("model").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            day,
            hour,
            ts,
            session: session.clone(),
            project: project.clone(),
            input: u.get("inputOther").and_then(|x| x.as_i64()).unwrap_or(0),
            output: u.get("output").and_then(|x| x.as_i64()).unwrap_or(0),
            cache_read: u.get("inputCacheRead").and_then(|x| x.as_i64()).unwrap_or(0),
            cache_write: u.get("inputCacheCreation").and_then(|x| x.as_i64()).unwrap_or(0),
        });
        ordinal += 1;
    }

    Ok((records, invalid, project, new_offset, line_count))
}

fn parse_claude_file(
    path: &Path,
    start_offset: u64,
    start_line_idx: usize,
) -> Result<(Vec<UsageRecord>, usize, String, u64, usize), String> {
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
    let mut invalid = 0usize;
    let mut line_count = 0usize;

    for (idx, raw_line) in text.split_terminator('\n').enumerate() {
        line_count += 1;
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() || !line.contains("\"usage\"") {
            continue;
        }
        let Ok(j) = serde_json::from_str::<Value>(line) else {
            invalid += 1;
            continue;
        };
        let Some(msg) = j.get("message") else { continue };
        let Some(u) = msg.get("usage") else { continue };
        let model = msg.get("model").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
        let inp = u.get("input_tokens").and_then(|x| x.as_i64()).unwrap_or(0);
        let outp = u.get("output_tokens").and_then(|x| x.as_i64()).unwrap_or(0);
        let cr = u.get("cache_read_input_tokens").and_then(|x| x.as_i64()).unwrap_or(0);
        let cw = u.get("cache_creation_input_tokens").and_then(|x| x.as_i64()).unwrap_or(0);
        if model == "<synthetic>" || (inp == 0 && outp == 0 && cr == 0 && cw == 0) {
            continue;
        }
        let ts = j
            .get("timestamp")
            .and_then(|x| x.as_str())
            .and_then(parse_iso_to_ms)
            .unwrap_or(0);
        let (day, hour) = if ts > 0 {
            format_local_day_hour(ts)
        } else {
            (String::new(), String::new())
        };
        records.push(UsageRecord {
            event_id: format!("line:{}", start_line_idx + idx + 1),
            tool: "Claude Code".into(),
            source_file: path_str.clone(),
            model,
            day,
            hour,
            ts,
            session: session.clone(),
            project: project.clone(),
            input: inp,
            output: outp,
            cache_read: cr,
            cache_write: cw,
        });
    }
    Ok((records, invalid, project, new_offset, line_count))
}

fn parse_codex_file(path: &Path, mtime_ms: i64) -> Result<(Vec<UsageRecord>, usize, String), String> {
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    let mut invalid = 0usize;
    let mut marks: Vec<(String, String)> = Vec::new();
    let mut current_model = "(unknown)".to_string();
    let mut codex_project = String::new();
    let mut pending_usage: Option<String> = None;

    for line in text.lines() {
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
                        if codex_project.is_empty() {
                            if let Some(cwd) = v.pointer("/payload/cwd").and_then(|x| x.as_str()) {
                                let parts: Vec<String> = cwd
                                    .split(|c| c == '\\' || c == '/')
                                    .map(|s| s.trim().to_string())
                                    .filter(|s| !s.is_empty())
                                    .collect();
                                if let Some(found) = parts.iter().rev().find(|s| !is_generic_or_file_segment(s)) {
                                    codex_project = found.clone();
                                } else if let Some(last) = parts.last() {
                                    codex_project = last.clone();
                                }
                            }
                        }
                    }
                }
                Err(_) => invalid += 1,
            }
            if !next_model.is_empty() && next_model != current_model {
                if let Some(pu) = pending_usage.take() {
                    marks.push((current_model, pu));
                }
                current_model = next_model;
            }
            continue;
        }
        if line.contains("total_token_usage") {
            pending_usage = Some(line.to_string());
        }
    }
    if let Some(pu) = pending_usage {
        marks.push((current_model, pu));
    }

    let mut seg_order: Vec<String> = Vec::new();
    let mut segments: HashMap<String, (i64, i64, i64, i64)> = HashMap::new();
    let (mut prev_in, mut prev_out, mut prev_cached) = (0i64, 0i64, 0i64);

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
        let (mut d_in, mut d_out, mut d_cached) = (tot_in - prev_in, tot_out - prev_out, tot_cached - prev_cached);
        if d_in < 0 || d_out < 0 || d_cached < 0 {
            d_in = tot_in;
            d_out = tot_out;
            d_cached = tot_cached;
        }
        prev_in = tot_in;
        prev_out = tot_out;
        prev_cached = tot_cached;

        if !segments.contains_key(&model_key) {
            seg_order.push(model_key.clone());
            segments.insert(model_key.clone(), (0, 0, 0, line_ts));
        }
        if let Some(entry) = segments.get_mut(&model_key) {
            entry.0 += (d_in - d_cached).max(0);
            entry.1 += d_out;
            entry.2 += d_cached;
            if line_ts > 0 {
                entry.3 = line_ts;
            }
        }
    }

    let session = path
        .file_stem()
        .and_then(|x| x.to_str())
        .unwrap_or("unknown")
        .to_string();
    let path_str = path.to_string_lossy().to_string();
    let mut records = Vec::new();
    for key in seg_order {
        if let Some(&(inp, outp, cr, seg_ts)) = segments.get(&key) {
            if inp == 0 && outp == 0 && cr == 0 {
                continue;
            }
            let (day, hour) = format_local_day_hour(seg_ts);
            records.push(UsageRecord {
                event_id: format!("token-count:{key}"),
                tool: "Codex".into(),
                source_file: path_str.clone(),
                model: key,
                day,
                hour,
                ts: seg_ts,
                session: session.clone(),
                project: codex_project.clone(),
                input: inp,
                output: outp,
                cache_read: cr,
                cache_write: 0,
            });
        }
    }
    Ok((records, invalid, codex_project))
}

fn is_generic_or_file_segment(seg: &str) -> bool {
    if seg.is_empty() || seg.starts_with('.') || seg.len() > 80 {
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
            | "scripts" | "assets" | "images" | "tmp" | "temp" | "node_modules"
    )
}

fn infer_antigravity_project(tool_calls: &Value) -> Option<String> {
    let arr = tool_calls.as_array()?;
    for tc in arr {
        let Some(args) = tc.get("args").and_then(|x| x.as_object()) else {
            continue;
        };
        for val in args.values() {
            let Some(s) = val.as_str() else { continue };
            let cleaned = s.trim_matches(|c| c == '"' || c == '\'').replace("\\\\", "\\");
            let cleaned_low = cleaned.to_ascii_lowercase();
            if cleaned_low.contains("\\.gemini\\") {
                continue;
            }
            for marker in ["Desktop\\my-code\\", "Desktop/my-code/", "\\projects\\", "/projects/", "\\workspace\\", "\\repos\\"] {
                let marker_low = marker.to_ascii_lowercase();
                if let Some(pos) = cleaned_low.find(&marker_low) {
                    let rest = &cleaned.get(pos + marker.len()..).unwrap_or("");
                    let parts: Vec<String> = rest
                        .split(|c| c == '\\' || c == '/')
                        .map(|p| p.trim_matches(|c: char| c == '"' || c == '\'' || c.is_whitespace()).to_string())
                        .filter(|p| !p.is_empty())
                        .collect();
                    if let Some(first) = parts.first() {
                        if !is_generic_or_file_segment(first) {
                            return Some(first.clone());
                        }
                        if let Some(second) = parts.get(1) {
                            if !is_generic_or_file_segment(second) {
                                return Some(second.clone());
                            }
                        }
                        if marker_low.contains("my-code") {
                            return Some("my-code".to_string());
                        }
                    }
                }
            }
        }
    }
    None
}

fn parse_antigravity_file(
    path: &Path,
    mtime_ms: i64,
    start_offset: u64,
    start_line_idx: usize,
    prev_project: &str,
) -> Result<(Vec<UsageRecord>, usize, String, u64, usize), String> {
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
    let mut invalid = 0usize;
    let mut line_count = 0usize;
    let mut inferred_project = prev_project.to_string();

    for (idx, raw_line) in text.split_terminator('\n').enumerate() {
        line_count += 1;
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() || (!line.contains("\"input_tokens\"") && !line.contains("\"output_tokens\"")) {
            continue;
        }
        let Ok(j) = serde_json::from_str::<Value>(line) else {
            invalid += 1;
            continue;
        };
        if inferred_project.is_empty() {
            if let Some(tc) = j.get("tool_calls") {
                if let Some(p) = infer_antigravity_project(tc) {
                    inferred_project = p;
                }
            }
        }
        let inp = j.get("input_tokens").and_then(|x| x.as_i64()).unwrap_or(0);
        let outp = j.get("output_tokens").and_then(|x| x.as_i64()).unwrap_or(0);
        let cr = j.get("cache_read_tokens").and_then(|x| x.as_i64()).unwrap_or(0);
        let cw = j.get("cache_write_tokens").and_then(|x| x.as_i64()).unwrap_or(0);
        if inp == 0 && outp == 0 && cr == 0 && cw == 0 {
            continue;
        }
        let ts = j
            .get("created_at")
            .and_then(|x| x.as_str())
            .and_then(parse_iso_to_ms)
            .unwrap_or(mtime_ms);
        let (day, hour) = format_local_day_hour(ts);
        let event_id = if let Some(step) = j.get("step_index").and_then(|x| x.as_i64()) {
            format!("step:{step}")
        } else {
            format!("line:{}", start_line_idx + idx + 1)
        };
        records.push(UsageRecord {
            event_id,
            tool: "Antigravity".into(),
            source_file: path_str.clone(),
            model: j.get("model").and_then(|x| x.as_str()).unwrap_or("(unknown)").to_string(),
            day,
            hour,
            ts,
            session: session.clone(),
            project: String::new(),
            input: inp,
            output: outp,
            cache_read: cr,
            cache_write: cw,
        });
    }
    if !inferred_project.is_empty() {
        for r in &mut records {
            r.project = inferred_project.clone();
        }
    }
    Ok((records, invalid, inferred_project, new_offset, line_count))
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
    // Handle Cline / Roo Code ui_messages.json entries: { type: "say", say: "api_req_started", text: "{...}" }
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
    })
}

fn parse_generic_file(path: &Path, mtime_ms: i64, tool_name: &str) -> Result<(Vec<UsageRecord>, usize, String), String> {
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
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    let path_str = path.to_string_lossy().to_string();
    let mut records = Vec::new();
    let mut invalid = 0usize;

    let trimmed = text.trim_start_matches('\u{feff}').trim();
    if trimmed.starts_with('[') || (trimmed.starts_with('{') && !trimmed.contains('\n') || path.extension().and_then(|e| e.to_str()).map(|e| e.eq_ignore_ascii_case("json")).unwrap_or(false)) {
        if let Ok(root_val) = serde_json::from_str::<Value>(trimmed) {
            if let Some(arr) = root_val.as_array() {
                for (idx, item) in arr.iter().enumerate() {
                    if let Some(rec) = extract_record_from_value(item, format!("json:{idx}"), mtime_ms, tool_name, &path_str, &session, &project) {
                        records.push(rec);
                    }
                }
                return Ok((records, invalid, project));
            }
            if let Some(msgs) = root_val.get("messages").and_then(|x| x.as_array()) {
                let sess_id = root_val.get("sessionId").and_then(|x| x.as_str()).unwrap_or(&session);
                for (idx, item) in msgs.iter().enumerate() {
                    if let Some(rec) = extract_record_from_value(item, format!("msg:{idx}"), mtime_ms, tool_name, &path_str, sess_id, &project) {
                        records.push(rec);
                    }
                }
                return Ok((records, invalid, project));
            }
            if let Some(rec) = extract_record_from_value(&root_val, "json:0".into(), mtime_ms, tool_name, &path_str, &session, &project) {
                records.push(rec);
            }
            return Ok((records, invalid, project));
        }
    }

    for (idx, line) in text.lines().enumerate() {
        if line.is_empty() || !line.contains('{') {
            continue;
        }
        let Ok(j) = serde_json::from_str::<Value>(line) else {
            invalid += 1;
            continue;
        };
        if let Some(rec) = extract_record_from_value(&j, format!("line:{}", idx + 1), mtime_ms, tool_name, &path_str, &session, &project) {
            records.push(rec);
        }
    }
    Ok((records, invalid, project))
}

pub fn scan_all_sources(
    cfg: &MonitorConfig,
    file_state: &mut HashMap<String, CachedFileEntry>,
) -> ScanOutput {
    let projects = load_kimi_projects();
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
                        all_records.extend(cached.recs.iter().cloned());
                        for (sk, sv) in &cached.session_meta {
                            session_meta.insert(sk.clone(), sv.clone());
                        }
                        continue;
                    }
                    if (adapter.parser == "kimi-code" || adapter.parser == "claude-jsonl" || adapter.parser == "antigravity-jsonl")
                        && cached.parsed_offset > 0
                        && size > cached.parsed_offset
                        && !cached.head_prefix.is_empty()
                        && read_head_prefix(&file_path) == cached.head_prefix
                    {
                        let mut local_meta = HashMap::new();
                        let inc_res = match adapter.parser.as_str() {
                            "kimi-code" => parse_kimi_file(&file_path, &projects, &mut local_meta, cached.parsed_offset, cached.recs.len()),
                            "claude-jsonl" => parse_claude_file(&file_path, cached.parsed_offset, cached.parsed_lines),
                            "antigravity-jsonl" => parse_antigravity_file(&file_path, mtime_ms, cached.parsed_offset, cached.parsed_lines, &cached.project),
                            _ => unreachable!(),
                        };
                        if let Ok((new_recs, new_invalid, new_proj, new_offset, new_lines)) = inc_res {
                            let advanced = new_offset > cached.parsed_offset;
                            cached.size = size;
                            cached.mtime_ms = mtime_ms;
                            cached.ctime_ms = ctime_ms;
                            cached.parsed_offset = new_offset;
                            cached.parsed_lines += new_lines;
                            cached.invalid_records += new_invalid;
                            if cached.project.is_empty() && !new_proj.is_empty() {
                                cached.project = new_proj;
                            }
                            cached.new_recs_start = cached.recs.len();
                            cached.recs.extend(new_recs);
                            for (sk, sv) in &local_meta {
                                cached.session_meta.insert(sk.clone(), sv.clone());
                                session_meta.insert(sk.clone(), sv.clone());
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
            if incremental_done {
                continue;
            }

            let mut local_meta = HashMap::new();
            let parsed = match adapter.parser.as_str() {
                "kimi-code" => parse_kimi_file(&file_path, &projects, &mut local_meta, 0, 0),
                "claude-jsonl" => parse_claude_file(&file_path, 0, 0),
                "codex-jsonl" => parse_codex_file(&file_path, mtime_ms)
                    .map(|(r, inv, p)| (r, inv, p, 0u64, 0usize)),
                "antigravity-jsonl" => parse_antigravity_file(&file_path, mtime_ms, 0, 0, ""),
                _ => parse_generic_file(&file_path, mtime_ms, &adapter.tool)
                    .map(|(r, inv, p)| (r, inv, p, 0u64, 0usize)),
            };

            match parsed {
                Ok((recs, invalid, proj, parsed_offset, parsed_lines)) => {
                    rebuilt_files += 1;
                    changed_files.push(key.clone());
                    diag.records += recs.len();
                    diag.invalid_records += invalid;
                    if invalid > 0 && diag.issue_files.len() < 10 {
                        diag.issue_files.push(format!("{key} ({invalid} 条异常)"));
                    }
                    for (sk, sv) in &local_meta {
                        session_meta.insert(sk.clone(), sv.clone());
                    }
                    all_records.extend(recs.iter().cloned());
                    let head_prefix = if adapter.parser == "kimi-code" || adapter.parser == "claude-jsonl" || adapter.parser == "antigravity-jsonl" {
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
                            recs,
                            invalid_records: invalid,
                            project: proj,
                            session_meta: local_meta,
                            archived: false,
                            parsed_offset,
                            parsed_lines,
                            new_recs_start: 0,
                            head_prefix,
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
