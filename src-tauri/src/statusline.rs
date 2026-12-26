use crate::format_tokens;
use crate::pricing::round1;
use rusqlite::{params, Connection, OpenFlags};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;

#[derive(Default)]
struct SessionStats {
    cost_cny: f64,
    last_ctx: i64,
    hit_rate: f64,
    model: String,
}

fn query_session_fast(db_path: &Path, session_id: &str) -> Option<SessionStats> {
    if session_id.is_empty() || !db_path.exists() {
        return None;
    }
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    let total_cost: f64 = conn
        .query_row(
            "SELECT COALESCE(SUM(COALESCE(first_cost_cny, cost_cny)), 0) FROM usage_events WHERE active=1 AND session=?1",
            params![session_id],
            |r| r.get(0),
        )
        .ok()?;
    let (inp, cr, cw, model): (i64, i64, i64, String) = conn
        .query_row(
            "SELECT input_tokens, cache_read_tokens, cache_write_tokens, model
             FROM usage_events WHERE active=1 AND session=?1 ORDER BY timestamp_ms DESC LIMIT 1",
            params![session_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .ok()?;
    let ctx = inp + cr + cw;
    let hit = if ctx > 0 { round1(100.0 * cr as f64 / ctx as f64) } else { 0.0 };
    Some(SessionStats {
        cost_cny: total_cost,
        last_ctx: ctx,
        hit_rate: hit,
        model,
    })
}

/// Ultra-fast (<20ms) statusline renderer for Claude Code `statusLine`, PowerShell, Bash, and Starship.
/// Reads `data/snapshot.json` directly and optionally resolves exact `session_id` from stdin JSON.
pub fn render_statusline(app_dir: &Path, stdin_json: Option<&str>, format: &str, color: bool) -> String {
    let snap_path = app_dir.join("data").join("snapshot.json");
    let snap: Value = fs::read_to_string(&snap_path)
        .ok()
        .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok())
        .unwrap_or_else(|| json!({}));

    let today_cny = snap.pointer("/anomaly/todayCostCny").and_then(|x| x.as_f64()).unwrap_or(0.0);
    let today_tok = snap.pointer("/todayTotals/totalTokens").and_then(|x| x.as_i64()).unwrap_or(0);
    let hit_global = snap.pointer("/totals/cacheHitRate").and_then(|x| x.as_f64()).unwrap_or(0.0);
    let ctx_warn = snap
        .pointer("/budgetRules/contextWarnTokens")
        .and_then(|x| x.as_i64())
        .unwrap_or(250_000)
        .max(50_000);
    let daily_budget = snap
        .pointer("/budgetRules/dailyBudgetCny")
        .and_then(|x| x.as_f64())
        .unwrap_or(0.0);

    // Optional Claude Code statusLine stdin JSON: { "session_id": "...", "model": { "display_name": "..." }, "cost": { "total_cost_usd": ... } }
    let parsed_stdin: Option<Value> = stdin_json
        .map(|s| s.trim())
        .filter(|s| s.starts_with('{'))
        .and_then(|s| serde_json::from_str(s).ok());
    let stdin_session = parsed_stdin
        .as_ref()
        .and_then(|v| v.get("session_id").or_else(|| v.get("sessionId")))
        .and_then(|x| x.as_str())
        .unwrap_or("");

    let db_path = app_dir.join("data").join("usage-ledger.sqlite");
    let sess_stats = query_session_fast(&db_path, stdin_session).or_else(|| {
        snap.pointer("/finops/lastTurn").map(|lt| SessionStats {
            cost_cny: lt.get("costCny").and_then(|x| x.as_f64()).unwrap_or(0.0),
            last_ctx: lt.get("contextTokens").and_then(|x| x.as_i64()).unwrap_or(0),
            hit_rate: lt.get("cacheHitRate").and_then(|x| x.as_f64()).unwrap_or(hit_global),
            model: lt.get("model").and_then(|x| x.as_str()).unwrap_or("").to_string(),
        })
    });

    let top_q_alert = snap.pointer("/quotaEngine/alerts/0");
    let mut warn_flag = String::new();
    let mut is_crit = false;
    if daily_budget > 0.0 && today_cny >= daily_budget {
        warn_flag = "[超日预算!]".into();
        is_crit = true;
    } else if let Some(ref st) = sess_stats {
        if st.last_ctx >= ctx_warn && st.hit_rate < 45.0 {
            warn_flag = "[建议 /compact]".into();
        }
    }
    if warn_flag.is_empty() {
        if let Some(qa) = top_q_alert {
            let st = qa.get("status").and_then(|x| x.as_str()).unwrap_or("");
            if st == "exceeded" || st == "critical" {
                is_crit = true;
                warn_flag = format!(
                    "[{} {}%]",
                    qa.get("windowLabel").and_then(|x| x.as_str()).unwrap_or("配额"),
                    qa.get("usedPercent").and_then(|x| x.as_f64()).unwrap_or(0.0)
                );
            }
        }
    }

    if format.eq_ignore_ascii_case("json") {
        return json!({
            "todayCostCny": today_cny,
            "todayTokens": today_tok,
            "session": sess_stats.as_ref().map(|s| json!({
                "costCny": s.cost_cny,
                "contextTokens": s.last_ctx,
                "cacheHitRate": s.hit_rate,
                "model": s.model
            })),
            "quotaAlert": top_q_alert,
            "warning": warn_flag
        })
        .to_string();
    }

    let mut segs = Vec::new();
    segs.push(format!("TM ¥{today_cny:.2}今日"));
    if let Some(ref st) = sess_stats {
        if st.last_ctx > 0 {
            if format.eq_ignore_ascii_case("detail") && !st.model.is_empty() {
                segs.push(format!(
                    "{} · ¥{:.2} · {} · 缓存{:.0}%",
                    st.model,
                    st.cost_cny,
                    format_tokens(st.last_ctx),
                    st.hit_rate
                ));
            } else {
                segs.push(format!(
                    "会话¥{:.2}·{}·缓存{:.0}%",
                    st.cost_cny,
                    format_tokens(st.last_ctx),
                    st.hit_rate
                ));
            }
        } else {
            segs.push(format!("{} · 缓存{:.0}%", format_tokens(today_tok), hit_global));
        }
    } else {
        segs.push(format!("{} · 缓存{:.0}%", format_tokens(today_tok), hit_global));
    }

    if let Some(qa) = top_q_alert {
        let lbl = qa.get("windowLabel").and_then(|x| x.as_str()).unwrap_or("窗口");
        let pct = qa.get("usedPercent").and_then(|x| x.as_f64()).unwrap_or(0.0);
        let eta = qa
            .get("etaMinutes")
            .and_then(|x| x.as_f64())
            .map(|m| {
                let mins = m.round() as i64;
                if mins < 60 {
                    format!(" ETA {mins}m")
                } else {
                    format!(" ETA {}h{}m", mins / 60, mins % 60)
                }
            })
            .unwrap_or_default();
        segs.push(format!("{lbl} {pct:.0}%{eta}"));
    }

    if !warn_flag.is_empty() {
        segs.push(warn_flag.clone());
    }

    let plain = segs.join(" | ");
    if !color {
        return plain;
    }
    if is_crit {
        format!("\x1b[31m{plain}\x1b[0m")
    } else if !warn_flag.is_empty() {
        format!("\x1b[33m{plain}\x1b[0m")
    } else {
        format!("\x1b[36m{plain}\x1b[0m")
    }
}
