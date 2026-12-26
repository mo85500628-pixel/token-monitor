use crate::config::{resolve_source_root, write_json_atomic};
use crate::sources::{format_local_day_hour, parse_iso_to_ms, UsageRecord};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// Declarative JSON field extraction rules (supports dot paths `a.b.c`, JSON pointers `/a/b/c`,
/// and comma-separated fallback candidates e.g. `usage.prompt_tokens,usage.input_tokens`).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct DeclarativeFieldMap {
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub input_tokens: String,
    #[serde(default)]
    pub output_tokens: String,
    #[serde(default)]
    pub cache_read_tokens: String,
    #[serde(default)]
    pub cache_write_tokens: String,
    #[serde(default)]
    pub reasoning_tokens: String,
    #[serde(default)]
    pub timestamp: String,
    #[serde(default)]
    pub session: String,
    #[serde(default)]
    pub project: String,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub duration_ms: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeclarativeAdapter {
    pub id: String,
    pub name: String,
    pub tool: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub root: String,
    #[serde(default = "default_ext")]
    pub file_extension: String,
    #[serde(default)]
    pub filename_contains: String,
    #[serde(default)]
    pub event_filter_field: String,
    #[serde(default)]
    pub event_filter_value: String,
    #[serde(default)]
    pub default_model: String,
    #[serde(default = "default_true")]
    pub session_from_filename: bool,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub fields: DeclarativeFieldMap,
}

fn default_true() -> bool {
    true
}

fn default_ext() -> String {
    ".jsonl".to_string()
}

pub fn adapters_dir(app_root: &Path) -> PathBuf {
    app_root.join("adapters")
}

pub fn sample_adapter_template() -> DeclarativeAdapter {
    DeclarativeAdapter {
        id: "custom-ai-tool".into(),
        name: "自定义 AI 工具适配器".into(),
        tool: "Custom AI".into(),
        enabled: true,
        root: "{home}/.custom-ai/logs".into(),
        file_extension: ".jsonl".into(),
        filename_contains: String::new(),
        event_filter_field: "type".into(),
        event_filter_value: "usage".into(),
        default_model: "(unknown)".into(),
        session_from_filename: true,
        description: "声明式 JSONL 日志解析规则：无需修改 Rust 代码即可接入任意工具".into(),
        author: "community".into(),
        version: "1.0.0".into(),
        fields: DeclarativeFieldMap {
            model: "model,data.model,response.model".into(),
            input_tokens: "usage.prompt_tokens,usage.input_tokens,input_tokens".into(),
            output_tokens: "usage.completion_tokens,usage.output_tokens,output_tokens".into(),
            cache_read_tokens: "usage.prompt_tokens_details.cached_tokens,usage.cache_read_input_tokens,cache_read_tokens".into(),
            cache_write_tokens: "usage.cache_creation_input_tokens,cache_write_tokens".into(),
            reasoning_tokens: "usage.completion_tokens_details.reasoning_tokens,reasoning_tokens".into(),
            timestamp: "timestamp,created_at,ts,time".into(),
            session: "session_id,session,conversation_id".into(),
            project: "project,workspace".into(),
            cwd: "cwd,working_dir".into(),
            duration_ms: "duration_ms,latency_ms".into(),
        },
    }
}

pub fn sanitize_adapter_id(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect();
    let trimmed = cleaned.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "custom-adapter".into()
    } else {
        trimmed
    }
}

pub fn list_declarative_adapters(app_root: &Path) -> Vec<DeclarativeAdapter> {
    let dir = adapters_dir(app_root);
    let Ok(rd) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let is_json = p
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("json"))
            .unwrap_or(false);
        if !is_json {
            continue;
        }
        if let Ok(raw) = fs::read_to_string(&p) {
            if let Ok(mut ad) = serde_json::from_str::<DeclarativeAdapter>(raw.trim_start_matches('\u{feff}')) {
                if ad.id.trim().is_empty() {
                    ad.id = p
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .map(sanitize_adapter_id)
                        .unwrap_or_else(|| "custom".into());
                }
                out.push(ad);
            }
        }
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

pub fn save_declarative_adapter(app_root: &Path, mut adapter: DeclarativeAdapter) -> Result<DeclarativeAdapter, String> {
    adapter.id = sanitize_adapter_id(&adapter.id);
    if adapter.tool.trim().is_empty() {
        return Err("工具名称 (tool) 不能为空".into());
    }
    if adapter.name.trim().is_empty() {
        adapter.name = adapter.tool.clone();
    }
    let dir = adapters_dir(app_root);
    fs::create_dir_all(&dir).map_err(|e| format!("创建 adapters 目录失败: {e}"))?;
    let path = dir.join(format!("{}.json", adapter.id));
    let val = serde_json::to_value(&adapter).map_err(|e| e.to_string())?;
    write_json_atomic(&path, &val)?;
    Ok(adapter)
}

pub fn delete_declarative_adapter(app_root: &Path, id: &str) -> Result<bool, String> {
    let safe_id = sanitize_adapter_id(id);
    let path = adapters_dir(app_root).join(format!("{safe_id}.json"));
    if path.exists() {
        fs::remove_file(&path).map_err(|e| format!("删除适配器失败: {e}"))?;
        Ok(true)
    } else {
        Ok(false)
    }
}

fn lookup_single_path<'a>(v: &'a Value, path: &str) -> Option<&'a Value> {
    let p = path.trim();
    if p.is_empty() {
        return None;
    }
    if p.starts_with('/') {
        return v.pointer(p);
    }
    let mut cur = v;
    for seg in p.split('.') {
        let s = seg.trim();
        if s.is_empty() {
            continue;
        }
        if let Ok(idx) = s.parse::<usize>() {
            cur = cur.get(idx)?;
        } else {
            cur = cur.get(s)?;
        }
    }
    Some(cur)
}

pub fn extract_value<'a>(v: &'a Value, candidates: &str) -> Option<&'a Value> {
    for cand in candidates.split(',') {
        let c = cand.trim();
        if c.is_empty() {
            continue;
        }
        if let Some(found) = lookup_single_path(v, c) {
            if !found.is_null() {
                return Some(found);
            }
        }
    }
    None
}

fn extract_str(v: &Value, candidates: &str) -> String {
    extract_value(v, candidates)
        .and_then(|x| match x {
            Value::String(s) => Some(s.trim().to_string()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
        .unwrap_or_default()
}

fn extract_i64(v: &Value, candidates: &str) -> i64 {
    extract_value(v, candidates)
        .and_then(|x| {
            x.as_i64()
                .or_else(|| x.as_u64().map(|u| u as i64))
                .or_else(|| x.as_f64().map(|f| f.round() as i64))
                .or_else(|| x.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
        })
        .unwrap_or(0)
        .max(0)
}

fn extract_ts_ms(v: &Value, candidates: &str, fallback_ms: i64) -> i64 {
    let Some(val) = extract_value(v, candidates) else {
        return fallback_ms;
    };
    if let Some(n) = val.as_i64() {
        return if n > 10_000_000_000 { n } else if n > 1_000_000_000 { n * 1000 } else { fallback_ms };
    }
    if let Some(f) = val.as_f64() {
        let n = f.round() as i64;
        return if n > 10_000_000_000 { n } else if n > 1_000_000_000 { n * 1000 } else { fallback_ms };
    }
    if let Some(s) = val.as_str() {
        if let Some(ms) = parse_iso_to_ms(s) {
            return ms;
        }
        if let Ok(n) = s.trim().parse::<i64>() {
            return if n > 10_000_000_000 { n } else if n > 1_000_000_000 { n * 1000 } else { fallback_ms };
        }
    }
    fallback_ms
}

pub fn parse_declarative_lines(
    adapter: &DeclarativeAdapter,
    text: &str,
    source_file: &str,
    default_session: &str,
    mtime_ms: i64,
    start_line_idx: usize,
) -> (Vec<UsageRecord>, usize, usize) {
    let mut recs = Vec::new();
    let mut invalid = 0usize;
    let mut line_count = 0usize;
    let filter_field = adapter.event_filter_field.trim();
    let filter_val = adapter.event_filter_value.trim();

    for (idx, raw_line) in text.split_terminator('\n').enumerate() {
        line_count += 1;
        let line_no = start_line_idx + idx + 1;
        let line = raw_line.trim();
        if line.is_empty() || !line.starts_with('{') {
            continue;
        }
        let Ok(j) = serde_json::from_str::<Value>(line) else {
            invalid += 1;
            continue;
        };
        if !filter_field.is_empty() {
            let actual = extract_str(&j, filter_field);
            if !filter_val.is_empty() && !actual.eq_ignore_ascii_case(filter_val) {
                continue;
            }
            if filter_val.is_empty() && actual.is_empty() {
                continue;
            }
        }
        let inp = extract_i64(&j, &adapter.fields.input_tokens);
        let outp = extract_i64(&j, &adapter.fields.output_tokens);
        let cr = extract_i64(&j, &adapter.fields.cache_read_tokens);
        let cw = extract_i64(&j, &adapter.fields.cache_write_tokens);
        let rsn = extract_i64(&j, &adapter.fields.reasoning_tokens);
        if inp == 0 && outp == 0 && cr == 0 && cw == 0 {
            continue;
        }
        let mut model = extract_str(&j, &adapter.fields.model);
        if model.is_empty() {
            model = if adapter.default_model.trim().is_empty() {
                "(unknown)".into()
            } else {
                adapter.default_model.trim().to_string()
            };
        }
        let ts = extract_ts_ms(&j, &adapter.fields.timestamp, mtime_ms);
        let (day, hour) = format_local_day_hour(ts);
        let mut session = extract_str(&j, &adapter.fields.session);
        if session.is_empty() {
            session = default_session.to_string();
        }
        let project = extract_str(&j, &adapter.fields.project);
        let cwd = extract_str(&j, &adapter.fields.cwd);
        let duration_ms = extract_i64(&j, &adapter.fields.duration_ms);
        recs.push(UsageRecord {
            event_id: format!("decl:{}:line:{}", adapter.id, line_no),
            tool: adapter.tool.clone(),
            source_file: source_file.to_string(),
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
            reasoning: rsn,
            cache_write_5m: 0,
            cache_write_1h: 0,
            parent_session: String::new(),
            duration_ms,
            cwd,
        });
    }
    (recs, invalid, line_count)
}

pub fn parse_declarative_file(
    adapter: &DeclarativeAdapter,
    path: &Path,
    mtime_ms: i64,
    start_offset: u64,
    start_line_idx: usize,
) -> Result<(Vec<UsageRecord>, usize, u64, usize), String> {
    let mut f = fs::File::open(path).map_err(|e| e.to_string())?;
    let file_len = f.metadata().map(|m| m.len()).unwrap_or(0);
    if start_offset >= file_len {
        return Ok((Vec::new(), 0, start_offset, 0));
    }
    f.seek(SeekFrom::Start(start_offset)).map_err(|e| e.to_string())?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).map_err(|e| e.to_string())?;
    let usable_len = match buf.iter().rposition(|&b| b == b'\n') {
        Some(pos) => pos + 1,
        None => {
            if start_offset == 0 && !buf.is_empty() {
                buf.len()
            } else {
                0
            }
        }
    };
    let text = String::from_utf8_lossy(&buf[..usable_len]);
    let default_sess = if adapter.session_from_filename {
        path.file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("plugin-session")
            .to_string()
    } else {
        adapter.id.clone()
    };
    let path_str = path.to_string_lossy().to_string();
    let (recs, invalid, line_count) = parse_declarative_lines(
        adapter,
        &text,
        &path_str,
        &default_sess,
        mtime_ms,
        start_line_idx,
    );
    Ok((recs, invalid, start_offset + usable_len as u64, line_count))
}

pub fn resolve_adapter_root(adapter: &DeclarativeAdapter, app_root: &Path) -> PathBuf {
    resolve_source_root(&adapter.root, app_root)
}

pub fn test_declarative_adapter(adapter: &DeclarativeAdapter, sample_jsonl: &str) -> Value {
    let now_ms = chrono::Local::now().timestamp_millis();
    let (recs, invalid, lines) = parse_declarative_lines(
        adapter,
        sample_jsonl,
        "<sample.jsonl>",
        "sample-session",
        now_ms,
        0,
    );
    let preview: Vec<Value> = recs
        .iter()
        .take(10)
        .map(|r| {
            json!({
                "tool": r.tool,
                "model": r.model,
                "day": r.day,
                "hour": r.hour,
                "session": r.session,
                "project": r.project,
                "input": r.input,
                "output": r.output,
                "cacheRead": r.cache_read,
                "cacheWrite": r.cache_write,
                "reasoning": r.reasoning,
            })
        })
        .collect();
    json!({
        "ok": true,
        "lines": lines,
        "matchedRecords": recs.len(),
        "invalidLines": invalid,
        "preview": preview,
    })
}

/// Curated ready-to-use declarative adapter presets for popular AI coding tools.
pub fn builtin_adapter_presets() -> Vec<DeclarativeAdapter> {
    vec![
        DeclarativeAdapter {
            id: "aider-jsonl".into(),
            name: "Aider 日志适配器".into(),
            tool: "Aider".into(),
            enabled: true,
            root: "{home}/.aider".into(),
            file_extension: ".jsonl".into(),
            filename_contains: String::new(),
            event_filter_field: String::new(),
            event_filter_value: String::new(),
            default_model: "(unknown)".into(),
            session_from_filename: true,
            description: "适配 Aider 导出的 JSONL 用量/成本日志（支持 prompt_tokens / completion_tokens）。".into(),
            author: "builtin".into(),
            version: "1.0.0".into(),
            fields: DeclarativeFieldMap {
                model: "model,main_model,data.model".into(),
                input_tokens: "usage.prompt_tokens,prompt_tokens,input_tokens".into(),
                output_tokens: "usage.completion_tokens,completion_tokens,output_tokens".into(),
                cache_read_tokens: "usage.prompt_tokens_details.cached_tokens,cache_read_input_tokens,cached_tokens".into(),
                cache_write_tokens: "usage.cache_creation_input_tokens,cache_creation_input_tokens".into(),
                reasoning_tokens: "usage.completion_tokens_details.reasoning_tokens,reasoning_tokens".into(),
                timestamp: "timestamp,created_at,ts,time".into(),
                session: "session_id,session,chat_id".into(),
                project: "project,repo".into(),
                cwd: "cwd,working_dir".into(),
                duration_ms: "duration_ms,latency_ms".into(),
            },
        },
        DeclarativeAdapter {
            id: "continue-dev".into(),
            name: "Continue.dev 日志适配器".into(),
            tool: "Continue".into(),
            enabled: true,
            root: "{home}/.continue/dev_data".into(),
            file_extension: ".jsonl".into(),
            filename_contains: String::new(),
            event_filter_field: String::new(),
            event_filter_value: String::new(),
            default_model: "(unknown)".into(),
            session_from_filename: true,
            description: "适配 Continue.dev 本地 dev_data 目录下的 JSONL 调用记录。".into(),
            author: "builtin".into(),
            version: "1.0.0".into(),
            fields: DeclarativeFieldMap {
                model: "modelName,model,modelTitle,data.model".into(),
                input_tokens: "promptTokens,usage.prompt_tokens,inputTokens".into(),
                output_tokens: "generatedTokens,usage.completion_tokens,outputTokens".into(),
                cache_read_tokens: "usage.prompt_tokens_details.cached_tokens,cachedTokens,cacheReadTokens".into(),
                cache_write_tokens: "usage.cache_creation_input_tokens,cacheWriteTokens".into(),
                reasoning_tokens: "reasoningTokens,usage.completion_tokens_details.reasoning_tokens".into(),
                timestamp: "timestamp,createdAt,ts".into(),
                session: "sessionId,session_id,session".into(),
                project: "workspace,projectName,project".into(),
                cwd: "cwd,workspacePath".into(),
                duration_ms: "durationMs,latencyMs,duration_ms".into(),
            },
        },
        DeclarativeAdapter {
            id: "litellm-proxy".into(),
            name: "LiteLLM / OpenAI 兼容代理日志".into(),
            tool: "LiteLLM".into(),
            enabled: true,
            root: "{home}/.litellm/logs".into(),
            file_extension: ".jsonl".into(),
            filename_contains: String::new(),
            event_filter_field: String::new(),
            event_filter_value: String::new(),
            default_model: "(unknown)".into(),
            session_from_filename: true,
            description: "适配 LiteLLM Proxy / OpenAI 兼容网关输出的标准 JSONL 遥测日志。".into(),
            author: "builtin".into(),
            version: "1.0.0".into(),
            fields: DeclarativeFieldMap {
                model: "model,model_name,response.model".into(),
                input_tokens: "usage.prompt_tokens,prompt_tokens,usage.input_tokens".into(),
                output_tokens: "usage.completion_tokens,completion_tokens,usage.output_tokens".into(),
                cache_read_tokens: "usage.prompt_tokens_details.cached_tokens,usage.cache_read_input_tokens,cached_tokens".into(),
                cache_write_tokens: "usage.cache_creation_input_tokens,cache_write_tokens".into(),
                reasoning_tokens: "usage.completion_tokens_details.reasoning_tokens,reasoning_tokens".into(),
                timestamp: "startTime,timestamp,created_at,ts".into(),
                session: "session_id,metadata.session_id,request_id".into(),
                project: "metadata.project,project,user".into(),
                cwd: "metadata.cwd,cwd".into(),
                duration_ms: "response_duration_ms,duration_ms,latency_ms".into(),
            },
        },
        DeclarativeAdapter {
            id: "cherry-studio".into(),
            name: "Cherry Studio / 通用客户端日志".into(),
            tool: "Cherry Studio".into(),
            enabled: true,
            root: "{home}/.cherry-studio/logs".into(),
            file_extension: ".jsonl".into(),
            filename_contains: String::new(),
            event_filter_field: String::new(),
            event_filter_value: String::new(),
            default_model: "(unknown)".into(),
            session_from_filename: true,
            description: "适配 Cherry Studio 及其他通用桌面 AI 客户端导出的 JSONL 用量日志。".into(),
            author: "builtin".into(),
            version: "1.0.0".into(),
            fields: DeclarativeFieldMap {
                model: "model,model_id,data.model,response.model".into(),
                input_tokens: "usage.prompt_tokens,usage.input_tokens,input_tokens,prompt_tokens".into(),
                output_tokens: "usage.completion_tokens,usage.output_tokens,output_tokens,completion_tokens".into(),
                cache_read_tokens: "usage.prompt_tokens_details.cached_tokens,usage.cache_read_input_tokens,cache_read_tokens".into(),
                cache_write_tokens: "usage.cache_creation_input_tokens,cache_write_tokens".into(),
                reasoning_tokens: "usage.completion_tokens_details.reasoning_tokens,reasoning_tokens".into(),
                timestamp: "timestamp,created_at,createdAt,ts,time".into(),
                session: "session_id,conversation_id,topic_id,session".into(),
                project: "project,assistant,workspace".into(),
                cwd: "cwd,working_dir".into(),
                duration_ms: "duration_ms,latency_ms,elapsed_ms".into(),
            },
        },
    ]
}

#[derive(Default)]
struct LeafStat {
    count: usize,
    is_num: bool,
    is_str: bool,
    sample_num: Option<f64>,
    sample_str: Option<String>,
}

fn collect_leaf_stats(v: &Value, prefix: &str, depth: usize, out: &mut BTreeMap<String, LeafStat>) {
    if depth > 6 {
        return;
    }
    match v {
        Value::Object(map) => {
            for (k, child) in map {
                let path = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                collect_leaf_stats(child, &path, depth + 1, out);
            }
        }
        Value::Array(arr) => {
            if arr.len() > 32 {
                return;
            }
            for (idx, child) in arr.iter().take(4).enumerate() {
                if child.is_object() {
                    let path = format!("{prefix}.{idx}");
                    collect_leaf_stats(child, &path, depth + 1, out);
                }
            }
        }
        Value::Number(n) => {
            if !prefix.is_empty() {
                let st = out.entry(prefix.to_string()).or_default();
                st.count += 1;
                st.is_num = true;
                if st.sample_num.is_none() {
                    st.sample_num = n.as_f64();
                }
            }
        }
        Value::String(s) => {
            if !prefix.is_empty() && !s.trim().is_empty() {
                let st = out.entry(prefix.to_string()).or_default();
                st.count += 1;
                st.is_str = true;
                if st.sample_str.is_none() {
                    st.sample_str = Some(s.trim().to_string());
                }
            }
        }
        _ => {}
    }
}

fn pick_best_path(
    stats: &BTreeMap<String, LeafStat>,
    key_candidates: &[&str],
    exclude_substrings: &[&str],
    prefer_num: bool,
    prefer_ts: bool,
) -> Option<String> {
    let mut best: Option<(i32, String)> = None;
    for (path, st) in stats {
        let lp = path.to_lowercase();
        if exclude_substrings.iter().any(|ex| lp.contains(ex)) {
            continue;
        }
        let leaf = lp.rsplit('.').next().unwrap_or(&lp);
        let Some(pos) = key_candidates.iter().position(|c| *c == leaf) else {
            continue;
        };
        if prefer_num && !st.is_num {
            let numeric_str = st
                .sample_str
                .as_ref()
                .map(|s| s.parse::<f64>().is_ok())
                .unwrap_or(false);
            if !numeric_str {
                continue;
            }
        }
        if prefer_ts {
            let ok_num = st.is_num && st.sample_num.map(|n| n > 1_500_000_000.0).unwrap_or(false);
            let ok_str = st
                .sample_str
                .as_ref()
                .map(|s| parse_iso_to_ms(s).is_some() || s.parse::<i64>().map(|n| n > 1_500_000_000).unwrap_or(false))
                .unwrap_or(false);
            if !ok_num && !ok_str {
                continue;
            }
        }
        let depth = path.matches('.').count() as i32;
        let usage_bonus = if lp.contains("usage") { 10 } else { 0 };
        let specificity_score = (100 - pos as i32 * 5) + usage_bonus + (st.count as i32).min(20) - depth;
        if best
            .as_ref()
            .map(|(s, _)| specificity_score > *s)
            .unwrap_or(true)
        {
            best = Some((specificity_score, path.clone()));
        }
    }
    best.map(|(_, p)| p)
}

/// Inspects pasted JSONL log samples and auto-generates a declarative adapter with test preview.
pub fn sniff_declarative_adapter(sample_jsonl: &str, tool_hint: Option<&str>) -> Value {
    let mut objects = Vec::new();
    for raw_line in sample_jsonl.split_terminator('\n') {
        if objects.len() >= 50 {
            break;
        }
        let line = raw_line.trim();
        if line.is_empty() || !line.starts_with('{') {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(line) {
            if v.is_object() {
                objects.push(v);
            }
        }
    }
    if objects.is_empty() {
        return json!({
            "ok": false,
            "error": "未在样本中解析出有效 JSON 行，请粘贴至少一行 JSONL 日志",
        });
    }

    let mut stats: BTreeMap<String, LeafStat> = BTreeMap::new();
    for obj in &objects {
        collect_leaf_stats(obj, "", 0, &mut stats);
    }

    let model = pick_best_path(
        &stats,
        &["model", "model_id", "model_name", "modelname", "deployment"],
        &[],
        false,
        false,
    )
    .unwrap_or_default();

    let cache_read_tokens = pick_best_path(
        &stats,
        &[
            "cached_tokens",
            "cache_read_input_tokens",
            "cache_read_tokens",
            "cachereadtokens",
            "cachedcontenttokencount",
            "cache_read",
        ],
        &[],
        true,
        false,
    )
    .unwrap_or_default();

    let cache_write_tokens = pick_best_path(
        &stats,
        &[
            "cache_creation_input_tokens",
            "cache_write_tokens",
            "cachewritetokens",
            "cache_write",
        ],
        &[],
        true,
        false,
    )
    .unwrap_or_default();

    let input_tokens = pick_best_path(
        &stats,
        &[
            "prompt_tokens",
            "input_tokens",
            "inputtokens",
            "prompttokencount",
            "prompt_toks",
            "input",
        ],
        &["cache_read", "cached", "cache_creation", "cache_write"],
        true,
        false,
    )
    .unwrap_or_default();

    let output_tokens = pick_best_path(
        &stats,
        &[
            "completion_tokens",
            "output_tokens",
            "outputtokens",
            "candidatestokencount",
            "completion_toks",
            "output",
        ],
        &[],
        true,
        false,
    )
    .unwrap_or_default();

    let reasoning_tokens = pick_best_path(
        &stats,
        &[
            "reasoning_tokens",
            "thoughtstokencount",
            "thinking_tokens",
            "reasoningtokens",
        ],
        &[],
        true,
        false,
    )
    .unwrap_or_default();

    let timestamp = pick_best_path(
        &stats,
        &["timestamp", "created_at", "createdat", "ts", "time", "date", "datetime"],
        &[],
        false,
        true,
    )
    .unwrap_or_default();

    let session = pick_best_path(
        &stats,
        &[
            "session_id",
            "sessionid",
            "session",
            "conversation_id",
            "conversationid",
            "thread_id",
            "chat_id",
        ],
        &[],
        false,
        false,
    )
    .unwrap_or_default();

    let project = pick_best_path(
        &stats,
        &["project", "project_name", "projectname", "workspace", "repo"],
        &[],
        false,
        false,
    )
    .unwrap_or_default();

    let cwd = pick_best_path(
        &stats,
        &["cwd", "working_dir", "workingdir", "workdir"],
        &[],
        false,
        false,
    )
    .unwrap_or_default();

    let duration_ms = pick_best_path(
        &stats,
        &["duration_ms", "latency_ms", "elapsed_ms", "durationms", "latencyms"],
        &[],
        true,
        false,
    )
    .unwrap_or_default();

    // Detect optional event filter when multiple objects share `type` or `event`
    // and only a strict subset of types carry token counts.
    let mut event_filter_field = String::new();
    let mut event_filter_value = String::new();
    if objects.len() > 1 {
        for cand_field in ["type", "event"] {
            let mut all_vals: BTreeSet<String> = BTreeSet::new();
            let mut token_vals: BTreeSet<String> = BTreeSet::new();
            for obj in &objects {
                let tv = extract_str(obj, cand_field);
                if tv.is_empty() {
                    continue;
                }
                all_vals.insert(tv.clone());
                let has_tok = (!input_tokens.is_empty() && extract_i64(obj, &input_tokens) > 0)
                    || (!output_tokens.is_empty() && extract_i64(obj, &output_tokens) > 0)
                    || (!cache_read_tokens.is_empty() && extract_i64(obj, &cache_read_tokens) > 0);
                if has_tok {
                    token_vals.insert(tv);
                }
            }
            if all_vals.len() > 1 && token_vals.len() == 1 {
                event_filter_field = cand_field.into();
                event_filter_value = token_vals.into_iter().next().unwrap_or_default();
                break;
            }
        }
    }

    let tool_clean = tool_hint
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("Custom AI");
    let id = sanitize_adapter_id(&format!("{tool_clean}-auto"));

    let adapter = DeclarativeAdapter {
        id,
        name: format!("{tool_clean} 自动识别适配器"),
        tool: tool_clean.to_string(),
        enabled: true,
        root: "{home}/.custom-ai/logs".into(),
        file_extension: ".jsonl".into(),
        filename_contains: String::new(),
        event_filter_field: event_filter_field.clone(),
        event_filter_value: event_filter_value.clone(),
        default_model: "(unknown)".into(),
        session_from_filename: true,
        description: "由 JSONL 样本自动嗅探生成，请核对 root 日志目录后保存启用。".into(),
        author: "auto-sniffer".into(),
        version: "1.0.0".into(),
        fields: DeclarativeFieldMap {
            model,
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens,
            reasoning_tokens,
            timestamp,
            session,
            project,
            cwd,
            duration_ms,
        },
    };

    let preview = test_declarative_adapter(&adapter, sample_jsonl);
    let mut detected = serde_json::Map::new();
    for (k, v) in [
        ("model", &adapter.fields.model),
        ("inputTokens", &adapter.fields.input_tokens),
        ("outputTokens", &adapter.fields.output_tokens),
        ("cacheReadTokens", &adapter.fields.cache_read_tokens),
        ("cacheWriteTokens", &adapter.fields.cache_write_tokens),
        ("reasoningTokens", &adapter.fields.reasoning_tokens),
        ("timestamp", &adapter.fields.timestamp),
        ("session", &adapter.fields.session),
        ("project", &adapter.fields.project),
        ("cwd", &adapter.fields.cwd),
        ("durationMs", &adapter.fields.duration_ms),
        ("eventFilterField", &event_filter_field),
        ("eventFilterValue", &event_filter_value),
    ] {
        if !v.is_empty() {
            detected.insert(k.to_string(), Value::String(v.clone()));
        }
    }

    json!({
        "ok": true,
        "sampledLines": objects.len(),
        "adapter": adapter,
        "detectedFields": Value::Object(detected),
        "preview": preview,
    })
}
