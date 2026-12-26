use crate::finops_shield::config::AuxRoutingConfig;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};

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
        "commit message",
        "git commit",
        "起个标题",
        "生成标题",
        "翻译成",
        "translate to",
        "translate into",
    ];
    if !has_tools && HIGH_PRECISION_PHRASES.iter().any(|ph| last_user.contains(ph)) {
        return true;
    }

    // Hard technical-question exclusion guard so critical debugging questions never downgrade
    const TECH_EXCLUSION_KEYWORDS: &[&str] = &[
        "为什么",
        "死锁",
        "报错",
        "异常",
        "堆栈",
        "崩溃",
        "竞态",
        "内存泄漏",
        "泄漏",
        "原理",
        "排查",
        "调试",
        "架构",
        "重构",
        "性能瓶颈",
        "修复",
        "bug",
        "deadlock",
        "stack trace",
        "traceback",
        "segfault",
        "panic",
        "race condition",
        "memory leak",
        "root cause",
        "why does",
        "debug",
        "refactor",
        "fix ",
    ];
    if TECH_EXCLUSION_KEYWORDS.iter().any(|ex| last_user.contains(ex)) {
        return false;
    }

    if !cfg.lock_flagship_when_tools_present && has_tools {
        const CODING_VERBS: &[&str] = &[
            "修改",
            "改一下",
            "重构",
            "修复",
            "实现",
            "编译",
            "运行",
            "测试",
            "删除",
            "写入",
            "edit",
            "implement",
            "build",
            "run",
            "write",
            "delete",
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
            "请",
            "帮我",
            "帮忙",
            "麻烦",
            "给我",
            "能不能",
            "可以",
            "please ",
            "can you ",
            "could you ",
            "help me ",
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
