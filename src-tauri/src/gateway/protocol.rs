use super::config::GatewayUpstream;
use super::security::format_cors_headers;
use serde_json::Value;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(crate) struct HttpRequest {
    pub method: String,
    pub path: String,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

pub(crate) fn read_http_request(stream: &mut TcpStream) -> Result<HttpRequest, String> {
    let mut reader = BufReader::new(&mut *stream);
    let mut request_line = String::new();
    let n = reader.read_line(&mut request_line).map_err(|e| e.to_string())?;
    if n == 0 {
        return Err("EOF".into());
    }
    let parts: Vec<&str> = request_line.trim().split_whitespace().collect();
    if parts.len() < 2 {
        return Err("Invalid HTTP request line".into());
    }
    let method = parts[0].to_uppercase();
    let path = parts[1].to_string();

    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line).map_err(|e| e.to_string())?;
        if read == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_lowercase(), v.trim().to_string());
        }
    }

    if headers
        .get("expect")
        .map(|v| v.to_ascii_lowercase().contains("100-continue"))
        .unwrap_or(false)
    {
        let _ = reader.get_mut().write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
        let _ = reader.get_mut().flush();
    }

    let mut body = Vec::new();
    let is_chunked = headers
        .get("transfer-encoding")
        .map(|v| v.to_lowercase().contains("chunked"))
        .unwrap_or(false);
    if is_chunked {
        loop {
            let mut size_line = String::new();
            if reader.read_line(&mut size_line).unwrap_or(0) == 0 {
                break;
            }
            let hex_sz = size_line.split(';').next().unwrap_or("").trim();
            let sz = usize::from_str_radix(hex_sz, 16).unwrap_or(0);
            if sz == 0 {
                let mut trailer = String::new();
                let _ = reader.read_line(&mut trailer);
                break;
            }
            let mut chunk = vec![0u8; sz];
            reader.read_exact(&mut chunk).map_err(|e| e.to_string())?;
            body.extend_from_slice(&chunk);
            let mut crlf = [0u8; 2];
            let _ = reader.read_exact(&mut crlf);
        }
    } else if let Some(cl) = headers.get("content-length").and_then(|s| s.parse::<usize>().ok()) {
        let cap = cl.min(32 * 1024 * 1024);
        body.resize(cap, 0);
        reader.read_exact(&mut body).map_err(|e| e.to_string())?;
    }

    Ok(HttpRequest {
        method,
        path,
        headers,
        body,
    })
}

/// Flushes and drains briefly without calling `stream.shutdown(Shutdown::Write)` (avoids Winsock2 10054).
pub(crate) fn graceful_finish(stream: &mut TcpStream) {
    let _ = stream.flush();
    let deadline = Instant::now() + Duration::from_millis(300);
    let mut drain = [0u8; 64];
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let _ = stream.set_read_timeout(Some(deadline.saturating_duration_since(now)));
        match stream.read(&mut drain) {
            Ok(0) | Err(_) => break,
            Ok(_) => continue,
        }
    }
}

pub(crate) fn write_json_response_with_cors(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    body: &Value,
    allowed_origin: Option<&str>,
) {
    let payload = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    let cors = format_cors_headers(allowed_origin);
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\n{cors}Connection: close\r\n\r\n",
        payload.len()
    );
    let mut out = Vec::with_capacity(head.len() + payload.len());
    out.extend_from_slice(head.as_bytes());
    out.extend_from_slice(&payload);
    let _ = stream.write_all(&out);
    let _ = stream.flush();
    graceful_finish(stream);
}

pub(crate) fn detect_protocol(path: &str) -> &'static str {
    if path.starts_with("/v1/messages") {
        "anthropic"
    } else if path.contains("/v1beta/")
        || path.contains(":generateContent")
        || path.contains(":streamGenerateContent")
    {
        "gemini"
    } else {
        "openai"
    }
}

pub(crate) fn extract_prompt_chars_and_tools(body: &Value) -> (usize, bool) {
    let has_tools = body
        .get("tools")
        .and_then(|x| x.as_array())
        .map(|a| !a.is_empty())
        .unwrap_or(false);
    let mut total_chars = 0usize;
    if let Some(sys) = body.get("system").and_then(|x| x.as_str()) {
        total_chars += sys.chars().count();
    }
    if let Some(msgs) = body.get("messages").and_then(|x| x.as_array()) {
        for m in msgs {
            if let Some(s) = m.get("content").and_then(|x| x.as_str()) {
                total_chars += s.chars().count();
            } else if let Some(arr) = m.get("content").and_then(|x| x.as_array()) {
                for item in arr {
                    if let Some(t) = item.get("text").and_then(|x| x.as_str()) {
                        total_chars += t.chars().count();
                    }
                }
            }
        }
    } else if let Some(contents) = body.get("contents").and_then(|x| x.as_array()) {
        for c in contents {
            if let Some(parts) = c.get("parts").and_then(|x| x.as_array()) {
                for p in parts {
                    if let Some(t) = p.get("text").and_then(|x| x.as_str()) {
                        total_chars += t.chars().count();
                    }
                }
            }
        }
    } else if let Some(input_str) = body.get("input").and_then(|x| x.as_str()) {
        total_chars += input_str.chars().count();
    } else if let Some(items) = body.get("input").and_then(|x| x.as_array()) {
        for it in items {
            if let Some(s) = it.get("content").and_then(|x| x.as_str()) {
                total_chars += s.chars().count();
            } else if let Some(arr) = it.get("content").and_then(|x| x.as_array()) {
                for sub in arr {
                    if let Some(t) = sub.get("text").and_then(|x| x.as_str()) {
                        total_chars += t.chars().count();
                    }
                }
            } else if let Some(s) = it.get("output").and_then(|x| x.as_str()) {
                total_chars += s.chars().count();
            }
        }
    }
    (total_chars, has_tools)
}

pub(crate) fn extract_usage_from_json(v: &Value) -> (i64, i64, i64, i64, i64) {
    // OpenAI & Anthropic `usage`
    if let Some(u) = v.get("usage") {
        let mut inp = u
            .get("prompt_tokens")
            .or_else(|| u.get("input_tokens"))
            .and_then(|x| x.as_i64())
            .unwrap_or(0);
        let outp = u
            .get("completion_tokens")
            .or_else(|| u.get("output_tokens"))
            .and_then(|x| x.as_i64())
            .unwrap_or(0);
        let cr = u
            .pointer("/prompt_tokens_details/cached_tokens")
            .or_else(|| u.get("cache_read_input_tokens"))
            .or_else(|| u.get("cached_tokens"))
            .and_then(|x| x.as_i64())
            .unwrap_or(0);
        let cw = u
            .get("cache_creation_input_tokens")
            .and_then(|x| x.as_i64())
            .unwrap_or(0);
        let rsn = u
            .pointer("/completion_tokens_details/reasoning_tokens")
            .or_else(|| u.get("reasoning_tokens"))
            .and_then(|x| x.as_i64())
            .unwrap_or(0);
        // OpenAI prompt_tokens includes cached_tokens
        if u.get("prompt_tokens").is_some() && cr > 0 && inp >= cr {
            inp -= cr;
        }
        if inp > 0 || outp > 0 || cr > 0 || cw > 0 {
            return (inp, outp, cr, cw, rsn);
        }
    }
    // Anthropic message_start nested usage
    if let Some(u) = v.pointer("/message/usage") {
        let inp = u.get("input_tokens").and_then(|x| x.as_i64()).unwrap_or(0);
        let outp = u.get("output_tokens").and_then(|x| x.as_i64()).unwrap_or(0);
        let cr = u.get("cache_read_input_tokens").and_then(|x| x.as_i64()).unwrap_or(0);
        let cw = u.get("cache_creation_input_tokens").and_then(|x| x.as_i64()).unwrap_or(0);
        if inp > 0 || outp > 0 || cr > 0 || cw > 0 {
            return (inp, outp, cr, cw, 0);
        }
    }
    // Gemini `usageMetadata`
    if let Some(u) = v.get("usageMetadata") {
        let mut inp = u.get("promptTokenCount").and_then(|x| x.as_i64()).unwrap_or(0);
        let outp = u.get("candidatesTokenCount").and_then(|x| x.as_i64()).unwrap_or(0);
        let cr = u.get("cachedContentTokenCount").and_then(|x| x.as_i64()).unwrap_or(0);
        let rsn = u.get("thoughtsTokenCount").and_then(|x| x.as_i64()).unwrap_or(0);
        if cr > 0 && inp >= cr {
            inp -= cr;
        }
        if inp > 0 || outp > 0 || cr > 0 {
            return (inp, outp, cr, 0, rsn);
        }
    }
    (0, 0, 0, 0, 0)
}

pub(crate) fn build_gateway_agent(is_local: bool, timeout_secs: u64) -> ureq::Agent {
    let mut builder = ureq::AgentBuilder::new()
        .try_proxy_from_env(!is_local)
        .timeout(Duration::from_secs(timeout_secs));
    if let Ok(tls) = native_tls::TlsConnector::new() {
        builder = builder.tls_connector(Arc::new(tls));
    }
    builder.build()
}

pub(crate) fn is_local_url(url: &str) -> bool {
    let u = url.trim().to_ascii_lowercase();
    u.starts_with("http://127.0.0.1")
        || u.starts_with("http://localhost")
        || u.starts_with("http://[::1]")
        || u.starts_with("https://127.0.0.1")
        || u.starts_with("https://localhost")
        || u.starts_with("https://[::1]")
}

pub(crate) fn matches_model_pattern(pattern_csv: &str, model: &str) -> bool {
    let m = model.to_lowercase();
    pattern_csv
        .split(',')
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .any(|tok| m.contains(&tok))
}

pub(crate) fn select_candidate_upstreams(
    upstreams: &[GatewayUpstream],
    protocol: &str,
    model: &str,
) -> Vec<GatewayUpstream> {
    let enabled_same_proto: Vec<GatewayUpstream> = upstreams
        .iter()
        .filter(|u| {
            u.enabled
                && !u.base_url.trim().is_empty()
                && u.protocol.eq_ignore_ascii_case(protocol)
        })
        .cloned()
        .collect();
    let mut matched: Vec<GatewayUpstream> = enabled_same_proto
        .iter()
        .filter(|u| !u.model_match.trim().is_empty() && matches_model_pattern(&u.model_match, model))
        .cloned()
        .collect();
    let mut wildcards: Vec<GatewayUpstream> = enabled_same_proto
        .iter()
        .filter(|u| u.model_match.trim().is_empty())
        .cloned()
        .collect();
    matched.sort_by_key(|u| u.priority);
    wildcards.sort_by_key(|u| u.priority);
    if matched.is_empty() && wildcards.is_empty() {
        let mut fallback = enabled_same_proto;
        fallback.sort_by_key(|u| u.priority);
        fallback
    } else {
        matched.extend(wildcards);
        matched
    }
}

pub(crate) fn build_upstream_url(base_url: &str, req_path: &str) -> String {
    let base = base_url.trim_end_matches('/');
    // Avoid double `/v1/v1/...` when base_url already ends with `/v1` and path starts with `/v1/`
    if base.ends_with("/v1") && req_path.starts_with("/v1/") {
        format!("{}{}", base, &req_path[3..])
    } else if base.ends_with("/v1beta") && req_path.starts_with("/v1beta/") {
        format!("{}{}", base, &req_path[7..])
    } else {
        format!("{base}{req_path}")
    }
}
