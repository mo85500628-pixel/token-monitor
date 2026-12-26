use crate::config::load_monitor_config;
use crate::git_roi::compute_git_roi;
use crate::ledger::search_blackbox;
use crate::xray::{analyze_global_xray, analyze_session_xray};
use crate::APP_VERSION;
use rusqlite::{params, Connection, OpenFlags};
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, Write};
use std::path::Path;

fn read_snapshot(app_dir: &Path) -> Value {
    let p = app_dir.join("data").join("snapshot.json");
    fs::read_to_string(p)
        .ok()
        .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok())
        .unwrap_or_else(|| json!({}))
}

fn find_latest_session(db_path: &Path) -> Option<String> {
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    conn.query_row(
        "SELECT session FROM usage_events WHERE active=1 AND session != '' ORDER BY timestamp_ms DESC LIMIT 1",
        [],
        |r| r.get::<_, String>(0),
    )
    .ok()
}

pub fn mcp_tool_definitions() -> Value {
    json!([
        {
            "name": "get_live_status",
            "description": "获取今日 AI 编程总花费、总 Token、缓存命中率、最近一轮明细与当前上下文膨胀预警。",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "get_session_xray",
            "description": "透视指定或当前最近活跃会话的上下文膨胀瀑布图、Top 吞金工具/MCP Server、返工报错循环与长上下文阶梯计费档位。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string", "description": "会话 ID，留空则自动分析最近活跃会话" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "get_quota_burn_rate",
            "description": "获取各供应商多维滚动配额窗口（5h/周/月）余量、当前燃尽率 ETA 倒计时、预计释放时间、会员回本倍率与推荐切换通道。",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "get_budget_guard",
            "description": "检查日预算、项目累计预算、单会话 Token 上限及上下文止损线，返回 ok / warn / stop 状态与建议动作。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "可选：待检查的项目名称" },
                    "session": { "type": "string", "description": "可选：待检查的会话 ID" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "search_sessions",
            "description": "通过本机 SQLite FTS5 全文搜索跨工具历史对话、报错信息与既往解决方案（支持中英文与报错码）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "搜索关键词（报错码、函数名、中文短语等）" },
                    "tool": { "type": "string", "description": "可选工具过滤，如 Antigravity / Claude Code / Codex / Kimi Code" },
                    "project": { "type": "string", "description": "可选项目过滤" },
                    "onlyErrors": { "type": "boolean", "description": "是否仅检索包含报错的记录" },
                    "days": { "type": "integer", "description": "检索时间窗口（天数，默认 90，0 表示全部历史）" },
                    "limit": { "type": "integer", "description": "返回最大条数（默认 15）" }
                },
                "required": ["query"],
                "additionalProperties": false
            }
        },
        {
            "name": "get_project_roi",
            "description": "获取项目累计花费、本地 Git Commit/代码行真实 ROI（¥/Commit、¥/100行）、一次通过率及吞金工具诊断。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "可选：聚焦单个项目名称，留空返回全局摘要" },
                    "days": { "type": "integer", "description": "统计天数窗口，默认 30" }
                },
                "additionalProperties": false
            }
        }
    ])
}

pub fn execute_mcp_tool(app_dir: &Path, name: &str, args: &Value) -> Result<Value, String> {
    let db_path = app_dir.join("data").join("usage-ledger.sqlite");
    let cfg_path = app_dir.join("monitor-config.json");
    let snap = read_snapshot(app_dir);

    match name {
        "get_live_status" => Ok(json!({
            "today": snap.get("today"),
            "todayCostCny": snap.pointer("/anomaly/todayCostCny").and_then(|x| x.as_f64()).unwrap_or(0.0),
            "todayTokens": snap.pointer("/todayTotals/totalTokens").and_then(|x| x.as_i64()).unwrap_or(0),
            "todayRequests": snap.pointer("/todayTotals/requests").and_then(|x| x.as_i64()).unwrap_or(0),
            "monthCostCny": snap.pointer("/quota/valueCny").and_then(|x| x.as_f64()).unwrap_or(0.0),
            "cacheHitRate": snap.pointer("/totals/cacheHitRate").and_then(|x| x.as_f64()).unwrap_or(0.0),
            "cacheSavingsCny": snap.get("cacheSavingsCny").and_then(|x| x.as_f64()).unwrap_or(0.0),
            "lastTurn": snap.pointer("/finops/lastTurn"),
            "contextAlerts": snap.pointer("/finops/contextAlerts"),
            "anomaly": snap.get("anomaly")
        })),
        "get_session_xray" => {
            let cfg = load_monitor_config(&cfg_path, app_dir)?;
            let sid = args
                .get("session")
                .and_then(|x| x.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    snap.pointer("/finops/lastTurn/session")
                        .and_then(|x| x.as_str())
                        .map(|s| s.to_string())
                        .filter(|s| !s.is_empty())
                })
                .or_else(|| find_latest_session(&db_path))
                .ok_or_else(|| "未找到可分析的活跃会话".to_string())?;
            Ok(analyze_session_xray(&db_path, &cfg, &sid))
        }
        "get_quota_burn_rate" => Ok(json!({
            "month": snap.pointer("/quota/month"),
            "quotaEngine": snap.get("quotaEngine").cloned().unwrap_or_else(|| json!({})),
            "providers": snap.pointer("/quota/providers").cloned().unwrap_or_else(|| json!([]))
        })),
        "get_budget_guard" => {
            let cfg = load_monitor_config(&cfg_path, app_dir)?;
            let project = args.get("project").and_then(|x| x.as_str()).unwrap_or("").trim();
            let session = args.get("session").and_then(|x| x.as_str()).unwrap_or("").trim();

            let today_cny = snap.pointer("/anomaly/todayCostCny").and_then(|x| x.as_f64()).unwrap_or(0.0);
            let daily_limit = cfg.anomaly.daily_budget_cny;
            let proj_limit = cfg.anomaly.project_budget_cny;
            let sess_limit = cfg.anomaly.session_token_limit;
            let ctx_warn = cfg.anomaly.context_warn_tokens.max(50_000);

            let mut status = "ok";
            let mut reasons: Vec<String> = Vec::new();
            let mut actions: Vec<String> = Vec::new();

            if daily_limit > 0.0 && today_cny >= daily_limit {
                status = "stop";
                reasons.push(format!("今日花费 ¥{today_cny:.2} 已达到日预算上限 ¥{daily_limit:.2}"));
                actions.push("暂停非必要高成本调用或切换至轻量档模型".into());
            } else if daily_limit > 0.0 && today_cny >= daily_limit * 0.8 {
                status = "warn";
                reasons.push(format!("今日花费 ¥{today_cny:.2} 已超过日预算 80% (上限 ¥{daily_limit:.2})"));
            }

            if !project.is_empty() && proj_limit > 0.0 {
                let p_cost = snap
                    .get("projectInsights")
                    .and_then(|x| x.as_array())
                    .and_then(|arr| arr.iter().find(|p| p.get("name").and_then(|n| n.as_str()) == Some(project)))
                    .and_then(|p| p.get("costCny"))
                    .and_then(|x| x.as_f64())
                    .unwrap_or(0.0);
                if p_cost >= proj_limit {
                    status = "stop";
                    reasons.push(format!("项目 {project} 累计花费 ¥{p_cost:.2} 已达项目预算上限 ¥{proj_limit:.2}"));
                }
            }

            if !session.is_empty() && db_path.exists() {
                if let Ok(conn) = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
                    if let Ok((tot_tok, last_ctx, last_cr)) = conn.query_row(
                        "SELECT COALESCE(SUM(input_tokens + output_tokens + cache_read_tokens + cache_write_tokens), 0),
                                COALESCE((SELECT input_tokens + cache_read_tokens + cache_write_tokens FROM usage_events WHERE active=1 AND session=?1 ORDER BY timestamp_ms DESC LIMIT 1), 0),
                                COALESCE((SELECT cache_read_tokens FROM usage_events WHERE active=1 AND session=?1 ORDER BY timestamp_ms DESC LIMIT 1), 0)
                         FROM usage_events WHERE active=1 AND session=?1",
                        params![session],
                        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)),
                    ) {
                        if sess_limit > 0 && tot_tok >= sess_limit {
                            status = "stop";
                            reasons.push(format!("当前会话累计消耗 {tot_tok} Tokens 已超过阈值 {sess_limit}"));
                            actions.push("建议立即开启新会话并总结当前任务状态".into());
                        }
                        let hit = if last_ctx > 0 { 100.0 * last_cr as f64 / last_ctx as f64 } else { 100.0 };
                        if last_ctx >= ctx_warn && hit < 45.0 {
                            if status == "ok" {
                                status = "warn";
                            }
                            reasons.push(format!(
                                "当前会话单轮上下文达 {:.0}K 且缓存命中率仅 {:.1}%",
                                last_ctx as f64 / 1000.0,
                                hit
                            ));
                            actions.push("建议立刻执行 /compact 压缩历史上下文并减少大体积工具输出".into());
                        }
                    }
                }
            }

            if let Some(qa) = snap.pointer("/quotaEngine/alerts/0") {
                let qst = qa.get("status").and_then(|x| x.as_str()).unwrap_or("");
                if qst == "exceeded" || qst == "critical" {
                    if status == "ok" {
                        status = "warn";
                    }
                    reasons.push(format!(
                        "{} {} 已用 {}% ({})",
                        qa.get("label").and_then(|x| x.as_str()).unwrap_or(""),
                        qa.get("windowLabel").and_then(|x| x.as_str()).unwrap_or(""),
                        qa.get("usedPercent").and_then(|x| x.as_f64()).unwrap_or(0.0),
                        qa.get("etaText").and_then(|x| x.as_str()).unwrap_or("")
                    ));
                }
            }

            Ok(json!({
                "status": status,
                "todayCostCny": today_cny,
                "dailyBudgetCny": daily_limit,
                "projectBudgetCny": proj_limit,
                "sessionTokenLimit": sess_limit,
                "contextWarnTokens": ctx_warn,
                "reasons": reasons,
                "recommendedActions": actions,
                "recommendedChannels": snap.pointer("/quotaEngine/recommendedChannels").cloned().unwrap_or_else(|| json!([]))
            }))
        }
        "search_sessions" => {
            let query = args.get("query").and_then(|x| x.as_str()).unwrap_or("");
            let tool = args.get("tool").and_then(|x| x.as_str()).unwrap_or("");
            let project = args.get("project").and_then(|x| x.as_str()).unwrap_or("");
            let only_errors = args.get("onlyErrors").and_then(|x| x.as_bool()).unwrap_or(false);
            let days = args.get("days").and_then(|x| x.as_i64()).unwrap_or(90);
            let limit = args.get("limit").and_then(|x| x.as_u64()).unwrap_or(15) as usize;
            Ok(search_blackbox(&db_path, query, tool, project, only_errors, days, limit))
        }
        "get_project_roi" => {
            let days = args.get("days").and_then(|x| x.as_i64()).unwrap_or(30);
            let project = args.get("project").and_then(|x| x.as_str()).unwrap_or("").trim();
            let roi = compute_git_roi(&db_path, days, false);
            let xray = analyze_global_xray(&db_path, days);
            if project.is_empty() {
                Ok(json!({
                    "roi": roi,
                    "topBloatTools": xray.get("topTools").and_then(|x| x.as_array()).map(|a| a.iter().take(6).cloned().collect::<Vec<_>>()).unwrap_or_default()
                }))
            } else {
                let proj_entry = roi
                    .get("projects")
                    .and_then(|x| x.as_array())
                    .and_then(|arr| arr.iter().find(|p| p.get("project").and_then(|n| n.as_str()) == Some(project)))
                    .cloned()
                    .unwrap_or(Value::Null);
                let paths: Vec<Value> = xray
                    .get("topBloatedPaths")
                    .and_then(|x| x.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter(|p| p.get("project").and_then(|n| n.as_str()) == Some(project))
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default();
                Ok(json!({
                    "project": project,
                    "windowDays": days,
                    "roi": proj_entry,
                    "bloatedPaths": paths
                }))
            }
        }
        other => Err(format!("未知的 MCP 工具: {other}")),
    }
}

/// Processes a single JSON-RPC 2.0 request line and returns an optional JSON-RPC response Value
/// (`None` for notifications that do not expect a response).
pub fn handle_mcp_request(app_dir: &Path, req: &Value) -> Option<Value> {
    let method = req.get("method").and_then(|x| x.as_str()).unwrap_or("");
    let id = req.get("id").cloned();

    // JSON-RPC notifications have no `id`
    if id.is_none() || method.starts_with("notifications/") {
        return None;
    }
    let req_id = id.unwrap();

    match method {
        "initialize" => Some(json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": {
                    "tools": { "listChanged": false }
                },
                "serverInfo": {
                    "name": "token-monitor",
                    "version": APP_VERSION
                }
            }
        })),
        "ping" => Some(json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {}
        })),
        "tools/list" => Some(json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "tools": mcp_tool_definitions()
            }
        })),
        "tools/call" => {
            let params = req.get("params").cloned().unwrap_or_else(|| json!({}));
            let tool_name = params.get("name").and_then(|x| x.as_str()).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            match execute_mcp_tool(app_dir, tool_name, &args) {
                Ok(val) => {
                    let text = serde_json::to_string_pretty(&val).unwrap_or_else(|_| "{}".into());
                    Some(json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "content": [{ "type": "text", "text": text }],
                            "isError": false
                        }
                    }))
                }
                Err(err) => Some(json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "content": [{ "type": "text", "text": err }],
                        "isError": true
                    }
                })),
            }
        }
        _ => Some(json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "error": {
                "code": -32601,
                "message": format!("Method not found: {method}")
            }
        })),
    }
}

/// Runs the stdio JSON-RPC 2.0 MCP server loop over arbitrary reader/writer streams.
pub fn run_mcp_stdio<R: BufRead, W: Write>(app_dir: &Path, mut reader: R, mut writer: W) -> std::io::Result<()> {
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<Value>(trimmed) else {
            let err_resp = json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32700, "message": "Parse error" }
            });
            writeln!(writer, "{}", err_resp)?;
            writer.flush()?;
            continue;
        };
        if let Some(resp) = handle_mcp_request(app_dir, &req) {
            writeln!(writer, "{}", resp)?;
            writer.flush()?;
        }
    }
    Ok(())
}
