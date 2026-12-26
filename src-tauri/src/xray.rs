use crate::config::MonitorConfig;
use crate::pricing::{round1, round2};
use chrono::{Duration, Local};
use rusqlite::{params, Connection, OpenFlags};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;

/// Session-level Context Bloat X-Ray:
/// - Builds a per-turn context waterfall with exact delta jumps and culprit Tool/MCP attributions
/// - Detects consecutive tool error / rework loops and estimates wasted cost
/// - Lists subagent child sessions & top token-gobbling tools inside the session
pub fn analyze_session_xray(db_path: &Path, cfg: &MonitorConfig, session: &str) -> Value {
    if !db_path.exists() {
        return json!({ "ok": false, "error": "事件账本尚未生成" });
    }
    let Ok(conn) = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return json!({ "ok": false, "error": "无法读取事件账本" });
    };

    let use_first = cfg.pricing_history_mode == "preserve-first";
    let sql = if use_first {
        "SELECT timestamp_ms, day, hour, model, project, tool, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
                reasoning_tokens, pricing_tier, COALESCE(first_cost_cny, cost_cny), parent_session
         FROM usage_events WHERE active=1 AND session=?1 ORDER BY timestamp_ms"
    } else {
        "SELECT timestamp_ms, day, hour, model, project, tool, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
                reasoning_tokens, pricing_tier, cost_cny, parent_session
         FROM usage_events WHERE active=1 AND session=?1 ORDER BY timestamp_ms"
    };

    struct TurnRow {
        ts: i64,
        day: String,
        hour: String,
        model: String,
        project: String,
        tool: String,
        input: i64,
        output: i64,
        cache_read: i64,
        cache_write: i64,
        reasoning: i64,
        pricing_tier: String,
        cost: f64,
        parent_session: String,
    }

    let mut turns: Vec<TurnRow> = Vec::new();
    if let Ok(mut stmt) = conn.prepare(sql) {
        if let Ok(rows) = stmt.query_map(params![session], |r| {
            Ok(TurnRow {
                ts: r.get(0).unwrap_or(0),
                day: r.get(1).unwrap_or_default(),
                hour: r.get(2).unwrap_or_default(),
                model: r.get(3).unwrap_or_default(),
                project: r.get(4).unwrap_or_default(),
                tool: r.get(5).unwrap_or_default(),
                input: r.get(6).unwrap_or(0),
                output: r.get(7).unwrap_or(0),
                cache_read: r.get(8).unwrap_or(0),
                cache_write: r.get(9).unwrap_or(0),
                reasoning: r.get(10).unwrap_or(0),
                pricing_tier: r.get(11).unwrap_or_default(),
                cost: r.get(12).unwrap_or(0.0),
                parent_session: r.get(13).unwrap_or_default(),
            })
        }) {
            turns = rows.flatten().collect();
        }
    }

    #[derive(Clone)]
    struct ToolEv {
        tool_name: String,
        mcp_server: String,
        args_bytes: i64,
        result_bytes: i64,
        est_tokens: i64,
        is_error: bool,
        error_kind: String,
        target_path: String,
        ts: i64,
    }

    let mut tools: Vec<ToolEv> = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT tool_name, mcp_server, args_bytes, result_bytes, est_tokens, is_error, error_kind, target_path, timestamp_ms
         FROM turn_tools WHERE session=?1 ORDER BY timestamp_ms",
    ) {
        if let Ok(rows) = stmt.query_map(params![session], |r| {
            Ok(ToolEv {
                tool_name: r.get(0).unwrap_or_default(),
                mcp_server: r.get(1).unwrap_or_default(),
                args_bytes: r.get(2).unwrap_or(0),
                result_bytes: r.get(3).unwrap_or(0),
                est_tokens: r.get(4).unwrap_or(0),
                is_error: r.get::<_, i64>(5).unwrap_or(0) != 0,
                error_kind: r.get(6).unwrap_or_default(),
                target_path: r.get(7).unwrap_or_default(),
                ts: r.get(8).unwrap_or(0),
            })
        }) {
            tools = rows.flatten().collect();
        }
    }

    // Aggregate per-tool stats inside session
    let mut tool_summary: HashMap<(String, String), (i64, i64, i64)> = HashMap::new(); // (calls, est_tokens, errors)
    for tc in &tools {
        let e = tool_summary
            .entry((tc.tool_name.clone(), tc.mcp_server.clone()))
            .or_insert((0, 0, 0));
        e.0 += 1;
        e.1 += tc.est_tokens;
        if tc.is_error {
            e.2 += 1;
        }
    }
    let mut top_tools: Vec<Value> = tool_summary
        .into_iter()
        .map(|((name, mcp), (calls, est_tok, errs))| {
            json!({
                "toolName": name,
                "mcpServer": mcp,
                "calls": calls,
                "estTokens": est_tok,
                "errors": errs,
                "errorRate": if calls > 0 { round1(100.0 * errs as f64 / calls as f64) } else { 0.0 }
            })
        })
        .collect();
    top_tools.sort_by(|a, b| {
        b.get("estTokens")
            .and_then(|x| x.as_i64())
            .cmp(&a.get("estTokens").and_then(|x| x.as_i64()))
    });

    // Build waterfall: attribute tool events between (prev_ts, cur_ts] to each turn
    let mut waterfall = Vec::with_capacity(turns.len());
    let mut prev_ctx = 0i64;
    let mut prev_ts = i64::MIN;
    let mut total_cost = 0.0f64;
    let mut total_tokens = 0i64;
    let mut total_reasoning = 0i64;
    let mut peak_ctx = 0i64;
    let mut err_streak = 0i64;
    let mut rework_turns = 0i64;
    let mut rework_cost = 0.0f64;
    let mut rework_loops: Vec<Value> = Vec::new();
    let mut loop_start_idx = 0usize;
    let mut loop_cost = 0.0f64;

    for (idx, t) in turns.iter().enumerate() {
        let ctx = t.input + t.cache_read + t.cache_write;
        let tok = ctx + t.output;
        total_cost += t.cost;
        total_tokens += tok;
        total_reasoning += t.reasoning;
        if ctx > peak_ctx {
            peak_ctx = ctx;
        }
        let delta_ctx = ctx - prev_ctx;
        let hit_rate = if ctx > 0 {
            round1(100.0 * t.cache_read as f64 / ctx as f64)
        } else {
            0.0
        };

        // Match tool calls occurring right before/during this turn
        let window_hi = if idx + 1 < turns.len() {
            t.ts + 500
        } else {
            i64::MAX
        };
        let mut matched_tools: Vec<&ToolEv> = tools
            .iter()
            .filter(|tc| tc.ts > prev_ts && tc.ts <= window_hi)
            .collect();
        matched_tools.sort_by(|a, b| b.est_tokens.cmp(&a.est_tokens));

        let turn_has_err = matched_tools.iter().any(|tc| tc.is_error);
        if turn_has_err {
            if err_streak == 0 {
                loop_start_idx = idx;
                loop_cost = 0.0;
            }
            err_streak += 1;
            loop_cost += t.cost;
        } else {
            if err_streak >= 2 {
                rework_turns += err_streak;
                rework_cost += loop_cost;
                rework_loops.push(json!({
                    "startTurn": loop_start_idx + 1,
                    "endTurn": idx,
                    "turns": err_streak,
                    "wastedCostCny": round2(loop_cost)
                }));
            }
            err_streak = 0;
            loop_cost = 0.0;
        }

        let culprits: Vec<Value> = matched_tools
            .iter()
            .take(4)
            .map(|tc| {
                json!({
                    "toolName": tc.tool_name,
                    "mcpServer": tc.mcp_server,
                    "estTokens": tc.est_tokens,
                    "resultBytes": tc.result_bytes,
                    "argsBytes": tc.args_bytes,
                    "isError": tc.is_error,
                    "errorKind": tc.error_kind,
                    "targetPath": tc.target_path
                })
            })
            .collect();

        waterfall.push(json!({
            "turn": idx + 1,
            "timestamp": t.ts,
            "day": t.day,
            "hour": t.hour,
            "model": t.model,
            "input": t.input,
            "output": t.output,
            "cacheRead": t.cache_read,
            "cacheWrite": t.cache_write,
            "reasoning": t.reasoning,
            "contextTokens": ctx,
            "contextDelta": delta_ctx,
            "cacheHitRate": hit_rate,
            "costCny": round2(t.cost),
            "pricingTier": t.pricing_tier,
            "hasError": turn_has_err,
            "culprits": culprits
        }));

        prev_ctx = ctx;
        prev_ts = t.ts + 500;
    }
    if err_streak >= 2 {
        rework_turns += err_streak;
        rework_cost += loop_cost;
        rework_loops.push(json!({
            "startTurn": loop_start_idx + 1,
            "endTurn": turns.len(),
            "turns": err_streak,
            "wastedCostCny": round2(loop_cost)
        }));
    }

    // Subagent child sessions linked to this session
    let mut subagents = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT session, COUNT(*), SUM(input_tokens + output_tokens + cache_read_tokens + cache_write_tokens), SUM(COALESCE(first_cost_cny, cost_cny))
         FROM usage_events WHERE active=1 AND parent_session=?1 GROUP BY session ORDER BY 3 DESC",
    ) {
        if let Ok(rows) = stmt.query_map(params![session], |r| {
            Ok(json!({
                "session": r.get::<_, String>(0).unwrap_or_default(),
                "requests": r.get::<_, i64>(1).unwrap_or(0),
                "totalTokens": r.get::<_, i64>(2).unwrap_or(0),
                "costCny": round2(r.get::<_, f64>(3).unwrap_or(0.0))
            }))
        }) {
            subagents = rows.flatten().collect();
        }
    }

    // Load recent messages preview (up to 40) for inline blackbox inspection
    let mut messages = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT role, content, has_error, timestamp_ms, model
         FROM session_messages WHERE session=?1 ORDER BY timestamp_ms DESC LIMIT 40",
    ) {
        if let Ok(rows) = stmt.query_map(params![session], |r| {
            let content: String = r.get(1).unwrap_or_default();
            let preview: String = content.chars().take(400).collect();
            Ok(json!({
                "role": r.get::<_, String>(0).unwrap_or_default(),
                "preview": preview,
                "hasError": r.get::<_, i64>(2).unwrap_or(0) != 0,
                "timestamp": r.get::<_, i64>(3).unwrap_or(0),
                "model": r.get::<_, String>(4).unwrap_or_default()
            }))
        }) {
            messages = rows.flatten().collect();
            messages.reverse();
        }
    }

    let first_user_prompt: String = conn
        .query_row(
            "SELECT content FROM session_messages WHERE session=?1 AND role='user' ORDER BY timestamp_ms ASC LIMIT 1",
            params![session],
            |r| r.get::<_, String>(0),
        )
        .map(|s| s.chars().take(280).collect())
        .unwrap_or_default();

    let project = turns.first().map(|t| t.project.clone()).unwrap_or_default();
    let tool = turns.first().map(|t| t.tool.clone()).unwrap_or_default();
    let parent = turns.first().map(|t| t.parent_session.clone()).unwrap_or_default();

    json!({
        "ok": true,
        "session": session,
        "project": project,
        "tool": tool,
        "parentSession": parent,
        "firstUserPrompt": first_user_prompt,
        "summary": {
            "turns": turns.len(),
            "totalTokens": total_tokens,
            "totalReasoningTokens": total_reasoning,
            "peakContextTokens": peak_ctx,
            "totalCostCny": round2(total_cost),
            "toolCalls": tools.len(),
            "reworkTurns": rework_turns,
            "reworkCostCny": round2(rework_cost),
            "reworkPercent": if total_cost > 0.0 { round1((rework_cost / total_cost) * 100.0) } else { 0.0 }
        },
        "topTools": top_tools,
        "reworkLoops": rework_loops,
        "subagents": subagents,
        "waterfall": waterfall,
        "messages": messages
    })
}

/// Global Context Bloat X-Ray across all sessions in the requested time window:
/// - Top token-gobbling Tools & MCP Servers
/// - Top bloated file paths / targets (powers `.claudeignore` optimizer!)
/// - Top error / rework sessions
pub fn analyze_global_xray(db_path: &Path, window_days: i64) -> Value {
    if !db_path.exists() {
        return json!({ "ok": false, "error": "事件账本尚未生成" });
    }
    let Ok(conn) = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return json!({ "ok": false, "error": "无法读取事件账本" });
    };

    let cutoff_ms = if window_days > 0 {
        (Local::now() - Duration::days(window_days - 1)).timestamp_millis()
    } else {
        0
    };
    let cutoff_day = if window_days > 0 {
        (Local::now() - Duration::days(window_days - 1))
            .format("%Y-%m-%d")
            .to_string()
    } else {
        String::new()
    };

    // Map session -> (avg cost per token, project, total cost)
    let mut sess_cost_map: HashMap<String, (f64, i64, String)> = HashMap::new();
    let mut total_window_cost = 0.0f64;
    if let Ok(mut stmt) = conn.prepare(
        "SELECT session, project, SUM(COALESCE(first_cost_cny, cost_cny)), SUM(input_tokens + output_tokens + cache_read_tokens + cache_write_tokens)
         FROM usage_events WHERE active=1 AND (?1 = '' OR day >= ?1) GROUP BY session",
    ) {
        if let Ok(rows) = stmt.query_map(params![&cutoff_day], |r| {
            Ok((
                r.get::<_, String>(0).unwrap_or_default(),
                r.get::<_, String>(1).unwrap_or_default(),
                r.get::<_, f64>(2).unwrap_or(0.0),
                r.get::<_, i64>(3).unwrap_or(0),
            ))
        }) {
            for (s, p, c, t) in rows.flatten() {
                total_window_cost += c;
                sess_cost_map.insert(s, (c, t, p));
            }
        }
    }

    struct ToolAgg {
        calls: i64,
        est_tokens: i64,
        result_bytes: i64,
        errors: i64,
        est_cost_cny: f64,
        projects: std::collections::HashSet<String>,
    }
    let mut by_tool: HashMap<(String, String), ToolAgg> = HashMap::new();
    let mut by_mcp: HashMap<String, ToolAgg> = HashMap::new();
    let mut by_path: HashMap<(String, String), (i64, i64, i64)> = HashMap::new(); // (project, path) -> (calls, est_tokens, errors)
    let mut by_sess_err: HashMap<String, (i64, i64, i64, String)> = HashMap::new(); // session -> (calls, errors, est_tokens, project)

    let mut total_tool_calls = 0i64;
    let mut total_tool_errors = 0i64;
    let mut total_injected_tokens = 0i64;

    if let Ok(mut stmt) = conn.prepare(
        "SELECT session, project, tool_name, mcp_server, result_bytes, est_tokens, is_error, target_path
         FROM turn_tools WHERE timestamp_ms >= ?1",
    ) {
        if let Ok(rows) = stmt.query_map(params![cutoff_ms], |r| {
            Ok((
                r.get::<_, String>(0).unwrap_or_default(),
                r.get::<_, String>(1).unwrap_or_default(),
                r.get::<_, String>(2).unwrap_or_default(),
                r.get::<_, String>(3).unwrap_or_default(),
                r.get::<_, i64>(4).unwrap_or(0),
                r.get::<_, i64>(5).unwrap_or(0),
                r.get::<_, i64>(6).unwrap_or(0) != 0,
                r.get::<_, String>(7).unwrap_or_default(),
            ))
        }) {
            for (sess, proj, tname, mcp, rbytes, est_tok, is_err, tpath) in rows.flatten() {
                total_tool_calls += 1;
                total_injected_tokens += est_tok;
                if is_err {
                    total_tool_errors += 1;
                }
                let unit_cost = sess_cost_map
                    .get(&sess)
                    .map(|(c, t, _)| if *t > 0 { *c / *t as f64 } else { 0.0 })
                    .unwrap_or(0.0);
                // Injected tokens persist across subsequent context turns (~3x conservative multiplier capped at session cost)
                let est_cny = (est_tok as f64 * unit_cost).min(sess_cost_map.get(&sess).map(|x| x.0).unwrap_or(0.0));

                let te = by_tool.entry((tname.clone(), mcp.clone())).or_insert_with(|| ToolAgg {
                    calls: 0,
                    est_tokens: 0,
                    result_bytes: 0,
                    errors: 0,
                    est_cost_cny: 0.0,
                    projects: std::collections::HashSet::new(),
                });
                te.calls += 1;
                te.est_tokens += est_tok;
                te.result_bytes += rbytes;
                if is_err {
                    te.errors += 1;
                }
                te.est_cost_cny += est_cny;
                if !proj.is_empty() {
                    te.projects.insert(proj.clone());
                }

                if !mcp.is_empty() {
                    let me = by_mcp.entry(mcp.clone()).or_insert_with(|| ToolAgg {
                        calls: 0,
                        est_tokens: 0,
                        result_bytes: 0,
                        errors: 0,
                        est_cost_cny: 0.0,
                        projects: std::collections::HashSet::new(),
                    });
                    me.calls += 1;
                    me.est_tokens += est_tok;
                    me.result_bytes += rbytes;
                    if is_err {
                        me.errors += 1;
                    }
                    me.est_cost_cny += est_cny;
                    if !proj.is_empty() {
                        me.projects.insert(proj.clone());
                    }
                }

                if !tpath.is_empty() && est_tok >= 500 {
                    let pe = by_path.entry((proj.clone(), tpath)).or_insert((0, 0, 0));
                    pe.0 += 1;
                    pe.1 += est_tok;
                    if is_err {
                        pe.2 += 1;
                    }
                }

                let se = by_sess_err.entry(sess).or_insert((0, 0, 0, proj));
                se.0 += 1;
                if is_err {
                    se.1 += 1;
                }
                se.2 += est_tok;
            }
        }
    }

    let mut top_tools: Vec<Value> = by_tool
        .into_iter()
        .map(|((name, mcp), v)| {
            json!({
                "toolName": name,
                "mcpServer": mcp,
                "calls": v.calls,
                "estTokens": v.est_tokens,
                "avgTokens": if v.calls > 0 { v.est_tokens / v.calls } else { 0 },
                "resultBytes": v.result_bytes,
                "errors": v.errors,
                "errorRate": if v.calls > 0 { round1(100.0 * v.errors as f64 / v.calls as f64) } else { 0.0 },
                "estCostCny": round2(v.est_cost_cny),
                "projects": v.projects.len()
            })
        })
        .collect();
    top_tools.sort_by(|a, b| {
        b.get("estTokens")
            .and_then(|x| x.as_i64())
            .cmp(&a.get("estTokens").and_then(|x| x.as_i64()))
    });
    top_tools.truncate(20);

    let mut top_mcp: Vec<Value> = by_mcp
        .into_iter()
        .map(|(mcp, v)| {
            json!({
                "mcpServer": mcp,
                "calls": v.calls,
                "estTokens": v.est_tokens,
                "avgTokens": if v.calls > 0 { v.est_tokens / v.calls } else { 0 },
                "errors": v.errors,
                "errorRate": if v.calls > 0 { round1(100.0 * v.errors as f64 / v.calls as f64) } else { 0.0 },
                "estCostCny": round2(v.est_cost_cny)
            })
        })
        .collect();
    top_mcp.sort_by(|a, b| {
        b.get("estTokens")
            .and_then(|x| x.as_i64())
            .cmp(&a.get("estTokens").and_then(|x| x.as_i64()))
    });
    top_mcp.truncate(12);

    let mut top_paths: Vec<Value> = by_path
        .into_iter()
        .map(|((proj, p), (calls, tok, errs))| {
            json!({
                "project": proj,
                "targetPath": p,
                "calls": calls,
                "estTokens": tok,
                "errors": errs
            })
        })
        .collect();
    top_paths.sort_by(|a, b| {
        b.get("estTokens")
            .and_then(|x| x.as_i64())
            .cmp(&a.get("estTokens").and_then(|x| x.as_i64()))
    });
    top_paths.truncate(15);

    let mut rework_sessions: Vec<Value> = by_sess_err
        .into_iter()
        .filter(|(_, (_, errs, _, _))| *errs >= 2)
        .map(|(sess, (calls, errs, est_tok, proj))| {
            let (scost, _, sp) = sess_cost_map
                .get(&sess)
                .cloned()
                .unwrap_or((0.0, 0, proj.clone()));
            let err_ratio = if calls > 0 { errs as f64 / calls as f64 } else { 0.0 };
            let wasted = round2(scost * err_ratio);
            json!({
                "session": sess,
                "project": if proj.is_empty() { sp } else { proj },
                "toolCalls": calls,
                "toolErrors": errs,
                "errorRate": round1(err_ratio * 100.0),
                "injectedTokens": est_tok,
                "sessionCostCny": round2(scost),
                "estWastedCny": wasted
            })
        })
        .collect();
    rework_sessions.sort_by(|a, b| {
        b.get("estWastedCny")
            .and_then(|x| x.as_f64())
            .partial_cmp(&a.get("estWastedCny").and_then(|x| x.as_f64()))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let total_rework_wasted: f64 = rework_sessions
        .iter()
        .filter_map(|x| x.get("estWastedCny").and_then(|v| v.as_f64()))
        .sum();
    rework_sessions.truncate(10);

    let indexed_messages: i64 = conn
        .query_row("SELECT COUNT(*) FROM session_messages", [], |r| r.get(0))
        .unwrap_or(0);

    json!({
        "ok": true,
        "windowDays": window_days,
        "summary": {
            "totalToolCalls": total_tool_calls,
            "totalToolErrors": total_tool_errors,
            "overallErrorRate": if total_tool_calls > 0 { round1(100.0 * total_tool_errors as f64 / total_tool_calls as f64) } else { 0.0 },
            "totalInjectedTokens": total_injected_tokens,
            "totalWindowCostCny": round2(total_window_cost),
            "estReworkWastedCny": round2(total_rework_wasted),
            "reworkSessionCount": rework_sessions.len(),
            "indexedMessages": indexed_messages
        },
        "topTools": top_tools,
        "topMcpServers": top_mcp,
        "topBloatedPaths": top_paths,
        "reworkSessions": rework_sessions
    })
}
