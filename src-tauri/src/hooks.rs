use crate::config::load_monitor_config;
use crate::sources::estimate_tokens_from_bytes;
use rusqlite::{params, Connection, OpenFlags};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;

const FAT_TOOL_OUTPUT_TOKENS: i64 = 25_000;

/// Evaluates real-time Agent Hook guardrails (`post-tool`, `stop`, `prompt`) in <15ms.
/// Compatible with Claude Code & Codex JSON Hook stdin/stdout contracts.
pub fn evaluate_hook(app_dir: &Path, event: &str, stdin_payload: &str) -> Value {
    let input: Value = serde_json::from_str(stdin_payload.trim()).unwrap_or_else(|_| json!({}));
    let snap: Value = fs::read_to_string(app_dir.join("data").join("snapshot.json"))
        .ok()
        .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok())
        .unwrap_or_else(|| json!({}));
    let cfg = load_monitor_config(&app_dir.join("monitor-config.json"), app_dir).ok();

    let session_id = input
        .get("session_id")
        .or_else(|| input.get("sessionId"))
        .and_then(|x| x.as_str())
        .unwrap_or("");
    let tool_name = input
        .get("tool_name")
        .or_else(|| input.get("toolName"))
        .and_then(|x| x.as_str())
        .unwrap_or("");

    let mut warnings: Vec<String> = Vec::new();
    let ev_low = event.trim().to_lowercase();

    // 1. Fat Tool Output Guard on PostToolUse
    if ev_low == "post-tool" || ev_low == "posttooluse" {
        let resp_val = input
            .get("tool_response")
            .or_else(|| input.get("toolResponse"))
            .or_else(|| input.get("output"));
        let bytes = resp_val
            .map(|v| {
                if let Some(s) = v.as_str() {
                    s.len() as i64
                } else {
                    serde_json::to_string(v).map(|s| s.len() as i64).unwrap_or(0)
                }
            })
            .unwrap_or(0);
        let est_tok = estimate_tokens_from_bytes(bytes);
        if est_tok >= FAT_TOOL_OUTPUT_TOKENS {
            let tlabel = if tool_name.is_empty() { "工具调用" } else { tool_name };
            warnings.push(format!(
                "Token Monitor 护栏提醒：刚才的 `{tlabel}` 返回体约 {:.1}K Tokens（{:.0} KB），会显著拉高后续每轮上下文费用。建议后续加行数/过滤限制，若已完成排查请考虑 /compact。",
                est_tok as f64 / 1000.0,
                bytes as f64 / 1024.0
            ));
        }
    }

    // 2. Active Session Context & Cache-Drop Guard + Session Token Limit
    let ctx_warn = cfg
        .as_ref()
        .map(|c| c.anomaly.context_warn_tokens.max(50_000))
        .unwrap_or(250_000);
    let sess_limit = cfg.as_ref().map(|c| c.anomaly.session_token_limit).unwrap_or(0);
    let daily_limit = cfg.as_ref().map(|c| c.anomaly.daily_budget_cny).unwrap_or(0.0);

    let db_path = app_dir.join("data").join("usage-ledger.sqlite");
    if !session_id.is_empty() && db_path.exists() {
        if let Ok(conn) = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
            if let Ok((tot_tok, last_ctx, last_cr)) = conn.query_row(
                "SELECT COALESCE(SUM(input_tokens + output_tokens + cache_read_tokens + cache_write_tokens), 0),
                        COALESCE((SELECT input_tokens + cache_read_tokens + cache_write_tokens FROM usage_events WHERE active=1 AND session=?1 ORDER BY timestamp_ms DESC LIMIT 1), 0),
                        COALESCE((SELECT cache_read_tokens FROM usage_events WHERE active=1 AND session=?1 ORDER BY timestamp_ms DESC LIMIT 1), 0)
                 FROM usage_events WHERE active=1 AND session=?1",
                params![session_id],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)),
            ) {
                let hit = if last_ctx > 0 { 100.0 * last_cr as f64 / last_ctx as f64 } else { 100.0 };
                if last_ctx >= ctx_warn && hit < 45.0 {
                    warnings.push(format!(
                        "Token Monitor 上下文止损：当前会话最新单轮达 {:.0}K Tokens 且缓存命中仅 {:.0}%，建议立即执行 /compact 避免重复全量计费。",
                        last_ctx as f64 / 1000.0,
                        hit
                    ));
                }
                if sess_limit > 0 && tot_tok >= sess_limit {
                    warnings.push(format!(
                        "Token Monitor 会话预算提醒：当前会话已累计消耗 {:.1}K Tokens（预警线 {:.1}K）。",
                        tot_tok as f64 / 1000.0,
                        sess_limit as f64 / 1000.0
                    ));
                }
            }
        }
    }

    // 3. Daily Budget & Rolling Quota Burn-Rate Guard
    let today_cny = snap.pointer("/anomaly/todayCostCny").and_then(|x| x.as_f64()).unwrap_or(0.0);
    if daily_limit > 0.0 && today_cny >= daily_limit {
        warnings.push(format!(
            "Token Monitor 日预算触发：今日累计费用 ¥{today_cny:.2} 已达日预算上限 ¥{daily_limit:.2}。"
        ));
    }
    if let Some(qa) = snap.pointer("/quotaEngine/alerts/0") {
        let qst = qa.get("status").and_then(|x| x.as_str()).unwrap_or("");
        if qst == "exceeded" || qst == "critical" {
            let rec = snap
                .pointer("/quotaEngine/recommendedChannels/0/label")
                .and_then(|x| x.as_str())
                .map(|l| format!("，建议优先切换至 {l}"))
                .unwrap_or_default();
            warnings.push(format!(
                "Token Monitor 配额燃尽预警：{} {} 已用 {}%（{}）{rec}。",
                qa.get("label").and_then(|x| x.as_str()).unwrap_or(""),
                qa.get("windowLabel").and_then(|x| x.as_str()).unwrap_or(""),
                qa.get("usedPercent").and_then(|x| x.as_f64()).unwrap_or(0.0),
                qa.get("etaText").and_then(|x| x.as_str()).unwrap_or("")
            ));
        }
    }

    if warnings.is_empty() {
        return json!({
            "continue": true,
            "triggered": false,
            "warnings": []
        });
    }

    let combined = warnings.join("\n");
    let hook_event_name = match ev_low.as_str() {
        "post-tool" | "posttooluse" => "PostToolUse",
        "prompt" | "userpromptsubmit" => "UserPromptSubmit",
        _ => "Stop",
    };

    json!({
        "continue": true,
        "triggered": true,
        "warnings": warnings,
        "systemMessage": combined,
        "hookSpecificOutput": {
            "hookEventName": hook_event_name,
            "additionalContext": combined
        }
    })
}
