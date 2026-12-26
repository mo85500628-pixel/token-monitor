use crate::config::MonitorConfig;
use crate::pricing::{calculate_pricing, get_record_group, round1, round2};
use crate::sources::UsageRecord;
use chrono::{Duration, Local, NaiveDate};
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

/// Builds a shareable "AI Coding Wrapped" summary card payload for week / month / year / all.
pub fn build_wrapped_report(
    records: &[UsageRecord],
    cfg: &MonitorConfig,
    ledger_path: &Path,
    period: &str,
    redact: bool,
) -> Value {
    let today = Local::now().date_naive();
    let (days_back, period_label) = match period {
        "week" => (7i64, "近 7 天周战报"),
        "year" => (365i64, "年度 AI 编程战报"),
        "all" => (36500i64, "全周期 AI 编程战报"),
        _ => (30i64, "近 30 天月战报"),
    };
    let start_day = (today - Duration::days(days_back - 1))
        .format("%Y-%m-%d")
        .to_string();
    let end_day = today.format("%Y-%m-%d").to_string();

    let mut total_tokens = 0i64;
    let mut total_input = 0i64;
    let mut total_output = 0i64;
    let mut total_cache_read = 0i64;
    let mut total_requests = 0i64;
    let mut total_cost_cny = 0.0f64;
    let mut cache_savings_cny = 0.0f64;

    let mut by_day: BTreeMap<String, i64> = BTreeMap::new();
    let mut by_hour: [i64; 24] = [0; 24];
    let mut by_model: HashMap<String, (i64, i64, f64)> = HashMap::new();
    let mut by_project: HashMap<String, (i64, f64)> = HashMap::new();
    let mut by_tool: HashMap<String, i64> = HashMap::new();

    for r in records {
        if period != "all" && r.day < start_day {
            continue;
        }
        let tok = r.input + r.output + r.cache_read + r.cache_write;
        if tok <= 0 {
            continue;
        }
        total_tokens += tok;
        total_input += r.input;
        total_output += r.output;
        total_cache_read += r.cache_read;
        total_requests += 1;

        let g = get_record_group(cfg, &r.model);
        let pr = calculate_pricing(
            cfg,
            g,
            &r.model,
            r.ts,
            r.input,
            r.output,
            r.cache_read,
            r.cache_write,
        );
        let cny = pr.cny;
        cache_savings_cny += pr.cache_saving_cny;
        total_cost_cny += cny;

        *by_day.entry(r.day.clone()).or_insert(0) += tok;
        if let Ok(h) = r.hour.parse::<usize>() {
            if h < 24 {
                by_hour[h] += tok;
            }
        }
        let mk = if r.model.is_empty() {
            "(unknown)".to_string()
        } else {
            r.model.clone()
        };
        let me = by_model.entry(mk).or_insert((0, 0, 0.0));
        me.0 += tok;
        me.1 += 1;
        me.2 += cny;

        if !r.project.is_empty() {
            let pe = by_project.entry(r.project.clone()).or_insert((0, 0.0));
            pe.0 += tok;
            pe.1 += cny;
        }
        *by_tool.entry(r.tool.clone()).or_insert(0) += tok;
    }

    // Active days & longest streak
    let active_days = by_day.len() as i64;
    let mut max_streak = 0i64;
    let mut cur_streak = 0i64;
    let mut prev_date: Option<NaiveDate> = None;
    for day_str in by_day.keys() {
        if let Ok(d) = NaiveDate::parse_from_str(day_str, "%Y-%m-%d") {
            if let Some(pd) = prev_date {
                if (d - pd).num_days() == 1 {
                    cur_streak += 1;
                } else {
                    cur_streak = 1;
                }
            } else {
                cur_streak = 1;
            }
            if cur_streak > max_streak {
                max_streak = cur_streak;
            }
            prev_date = Some(d);
        }
    }

    let (peak_day, peak_day_tokens) = by_day
        .iter()
        .max_by_key(|(_, v)| *v)
        .map(|(k, v)| (k.clone(), *v))
        .unwrap_or_else(|| ("-".into(), 0));

    let peak_hour = by_hour
        .iter()
        .enumerate()
        .max_by_key(|(_, v)| *v)
        .map(|(h, _)| h)
        .unwrap_or(14);
    let time_persona = match peak_hour {
        0..=5 => "深夜代码织梦者",
        6..=11 => "晨光高效架构师",
        12..=17 => "白昼全栈攻坚手",
        _ => "星夜极客指挥官",
    };

    let mut top_models: Vec<(String, i64, i64, f64)> = by_model
        .into_iter()
        .map(|(m, (t, r, c))| (m, t, r, c))
        .collect();
    top_models.sort_by(|a, b| b.1.cmp(&a.1));

    let mut top_projects: Vec<(String, i64, f64)> = by_project
        .into_iter()
        .map(|(p, (t, c))| (p, t, c))
        .collect();
    top_projects.sort_by(|a, b| b.1.cmp(&a.1));

    let mut top_tools: Vec<(String, i64)> = by_tool.into_iter().collect();
    top_tools.sort_by(|a, b| b.1.cmp(&a.1));

    // Git ROI aggregation from SQLite ledger
    let (git_commits, git_lines_added, git_lines_deleted) = query_git_totals(ledger_path, period, &start_day);

    let cache_denom = total_input + total_cache_read;
    let cache_hit_rate = if cache_denom > 0 {
        round1(100.0 * total_cache_read as f64 / cache_denom as f64)
    } else {
        0.0
    };

    let title_badge = if total_tokens >= 1_000_000_000 {
        "十亿 Token 架构师"
    } else if cache_hit_rate >= 80.0 && cache_savings_cny >= 200.0 {
        "缓存炼金术师"
    } else if git_commits >= 30 {
        "高产 AI 研发引擎"
    } else if max_streak >= 7 {
        "持续进化极客"
    } else {
        time_persona
    };

    let models_json: Vec<Value> = top_models
        .into_iter()
        .take(5)
        .map(|(m, t, r, c)| {
            let share = if total_tokens > 0 {
                round1(100.0 * t as f64 / total_tokens as f64)
            } else {
                0.0
            };
            json!({
                "model": m,
                "tokens": t,
                "requests": r,
                "share": share,
                "costCny": if redact { Value::Null } else { json!(round2(c)) },
            })
        })
        .collect();

    let projects_json: Vec<Value> = top_projects
        .into_iter()
        .take(5)
        .enumerate()
        .map(|(idx, (p, t, c))| {
            let share = if total_tokens > 0 {
                round1(100.0 * t as f64 / total_tokens as f64)
            } else {
                0.0
            };
            json!({
                "project": if redact { format!("Project #{}", idx + 1) } else { p },
                "tokens": t,
                "share": share,
                "costCny": if redact { Value::Null } else { json!(round2(c)) },
            })
        })
        .collect();

    let tools_json: Vec<Value> = top_tools
        .into_iter()
        .take(5)
        .map(|(tool, t)| {
            let share = if total_tokens > 0 {
                round1(100.0 * t as f64 / total_tokens as f64)
            } else {
                0.0
            };
            json!({ "tool": tool, "tokens": t, "share": share })
        })
        .collect();

    // Recent 30-day daily activity series (ascending, zero-filled) for poster heatmap strip
    let daily_series: Vec<Value> = (0..30)
        .rev()
        .map(|offset| {
            let d = (today - Duration::days(offset)).format("%Y-%m-%d").to_string();
            let tok = by_day.get(&d).copied().unwrap_or(0);
            json!({ "day": d, "tokens": tok })
        })
        .collect();

    let avg_daily_tokens = if active_days > 0 {
        total_tokens / active_days
    } else {
        0
    };
    let book_count = round1(total_tokens as f64 / 750_000.0);
    let coffee_count = if redact {
        Value::Null
    } else {
        json!((cache_savings_cny / 30.0).round() as i64)
    };
    let cost_per_kloc = if !redact && git_lines_added > 0 {
        json!(round2(total_cost_cny / (git_lines_added as f64 / 1000.0)))
    } else {
        Value::Null
    };

    json!({
        "period": period,
        "periodLabel": period_label,
        "range": { "start": if period == "all" { by_day.keys().next().cloned().unwrap_or(start_day) } else { start_day }, "end": end_day },
        "redacted": redact,
        "titleBadge": title_badge,
        "timePersona": time_persona,
        "totals": {
            "tokens": total_tokens,
            "input": total_input,
            "output": total_output,
            "cacheRead": total_cache_read,
            "requests": total_requests,
            "costCny": if redact { Value::Null } else { json!(round2(total_cost_cny)) },
            "cacheSavingsCny": if redact { Value::Null } else { json!(round2(cache_savings_cny)) },
            "cacheHitRate": cache_hit_rate,
        },
        "activity": {
            "activeDays": active_days,
            "longestStreak": max_streak,
            "peakDay": peak_day,
            "peakDayTokens": peak_day_tokens,
            "peakHour": peak_hour,
            "hourly": by_hour,
            "dailySeries": daily_series,
        },
        "highlights": {
            "avgDailyTokens": avg_daily_tokens,
            "bookCount": book_count,
            "coffeeCount": coffee_count,
            "costPerKloc": cost_per_kloc,
        },
        "git": {
            "commits": git_commits,
            "linesAdded": git_lines_added,
            "linesDeleted": git_lines_deleted,
            "netLines": git_lines_added - git_lines_deleted,
        },
        "topModels": models_json,
        "topProjects": projects_json,
        "topTools": tools_json,
    })
}

fn query_git_totals(ledger_path: &Path, period: &str, start_day: &str) -> (i64, i64, i64) {
    if !ledger_path.exists() {
        return (0, 0, 0);
    }
    let Ok(conn) = Connection::open_with_flags(ledger_path, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return (0, 0, 0);
    };
    let sql = if period == "all" {
        "SELECT COALESCE(SUM(commits),0), COALESCE(SUM(lines_added),0), COALESCE(SUM(lines_deleted),0) FROM git_daily_metrics"
    } else {
        "SELECT COALESCE(SUM(commits),0), COALESCE(SUM(lines_added),0), COALESCE(SUM(lines_deleted),0) FROM git_daily_metrics WHERE day >= ?1"
    };
    if period == "all" {
        conn.query_row(sql, [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap_or((0, 0, 0))
    } else {
        conn.query_row(sql, [start_day], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap_or((0, 0, 0))
    }
}
