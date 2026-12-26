use serde_json::{json, Value};
use std::collections::HashMap;

pub(crate) fn strip_ansi(text: &str) -> String {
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

pub(crate) fn est_saved_tokens(before: &str, after: &str) -> i64 {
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
            let trimmed =
                rest.trim_start_matches(|c: char| c == ' ' || c == '\t' || c == '"' || c == '\'');
            if !(trimmed.starts_with('=') || trimmed.starts_with(':')) {
                continue;
            }
            let sep_off = line.len() - trimmed.len() + 1;
            let val_raw = &line[sep_off..];
            let val_trim = val_raw.trim_start_matches(|c: char| c == ' ' || c == '\t');
            let val_prefix_len = val_raw.len() - val_trim.len();
            let val_start = sep_off + val_prefix_len;
            let quote = val_trim.chars().next().filter(|c| *c == '"' || *c == '\'');
            let inner_start = if quote.is_some() {
                val_start + 1
            } else {
                val_start
            };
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
        [
            "password",
            "passwd",
            "secret",
            "api_key",
            "apikey",
            "access_token",
            "auth_token",
            "cookie",
            "authorization",
        ]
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
pub(crate) enum ToolOutputKind {
    Unknown,
    SourceCode(String),
    CommandLog,
    GitDiff,
}

#[derive(Debug, Clone)]
pub(crate) struct ToolCallHint {
    pub(crate) tool_name: String,
    pub(crate) kind: ToolOutputKind,
}

fn code_ext_from_path(path: &str) -> Option<String> {
    const EXTS: &[&str] = &[
        ".rs", ".go", ".java", ".kt", ".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ".py", ".c",
        ".cc", ".cpp", ".cxx", ".h", ".hpp", ".cs", ".rb", ".php", ".swift", ".scala", ".vue",
        ".svelte", ".lua", ".zig", ".sql", ".css", ".scss", ".html",
    ];
    let clean = path
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .to_ascii_lowercase();
    EXTS.iter()
        .find(|e| clean.ends_with(*e))
        .map(|e| (*e).to_string())
}

fn classify_tool_call(tool_name: &str, args: &Value) -> ToolCallHint {
    let low_name = tool_name.trim().to_ascii_lowercase();
    let is_read = matches!(
        low_name.as_str(),
        "read" | "read_file" | "view_file" | "view_code_item" | "cat" | "open_file" | "get_file"
    );
    let is_shell = matches!(
        low_name.as_str(),
        "bash"
            | "run_command"
            | "execute_command"
            | "shell"
            | "terminal"
            | "exec"
            | "powershell"
            | "grep"
            | "rg"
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

pub(crate) fn build_tool_call_hints(body: &Value, protocol: &str) -> HashMap<String, ToolCallHint> {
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
                    let name = tc
                        .pointer("/function/name")
                        .and_then(|x| x.as_str())
                        .unwrap_or("");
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

pub(crate) fn looks_like_git_diff(text: &str) -> bool {
    text.contains("diff --git ")
        || (text.contains("--- a/") && text.contains("+++ b/") && text.contains("@@ "))
}

pub(crate) fn summarize_git_diff(clean_text: &str, mode: &str) -> String {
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
            if rest.starts_with('|')
                || rest.starts_with('\t')
                || rest.starts_with(": ")
                || rest.starts_with("->")
            {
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

pub(crate) fn summarize_json_array(arr: &[Value], mode: &str) -> Option<String> {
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

pub(crate) fn summarize_verbose_text(clean_text: &str, mode: &str) -> String {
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

pub(crate) fn summarize_source_code_skeleton(clean_text: &str, mode: &str) -> String {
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
