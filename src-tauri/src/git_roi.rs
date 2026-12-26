use crate::pricing::{round1, round2};
use chrono::{Duration, Local};
use rusqlite::{params, Connection, OpenFlags};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x08000000;

/// Walks up at most 3 levels from a candidate directory to locate a `.git` repository root.
pub fn find_git_repo_root(start: &Path) -> Option<PathBuf> {
    let mut cur = if start.is_file() {
        start.parent()?.to_path_buf()
    } else {
        start.to_path_buf()
    };
    for _ in 0..4 {
        if cur.join(".git").exists() {
            return Some(cur);
        }
        let Some(parent) = cur.parent() else { break };
        cur = parent.to_path_buf();
    }
    None
}

/// Persists auto-detected project -> repo_path mappings (without overwriting manual overrides).
pub fn upsert_auto_project_links(conn: &Connection, project_roots: &HashMap<String, String>) {
    let now = Local::now().to_rfc3339();
    for (proj, raw_root) in project_roots {
        if proj.is_empty() || raw_root.is_empty() {
            continue;
        }
        let Some(repo_root) = find_git_repo_root(Path::new(raw_root)) else {
            continue;
        };
        let repo_str = repo_root.to_string_lossy().to_string();
        let existing_manual: Option<i64> = conn
            .query_row(
                "SELECT auto_detected FROM git_project_links WHERE project=?1",
                params![proj],
                |r| r.get(0),
            )
            .ok();
        if existing_manual == Some(0) {
            continue; // keep user's manual link
        }
        let _ = conn.execute(
            "INSERT INTO git_project_links (project, repo_path, auto_detected, updated_at)
             VALUES (?1, ?2, 1, ?3)
             ON CONFLICT(project) DO UPDATE SET repo_path=excluded.repo_path, updated_at=excluded.updated_at
             WHERE git_project_links.auto_detected=1",
            params![proj, repo_str, &now],
        );
    }
}

pub fn set_manual_git_link(db_path: &Path, project: &str, repo_path: &str) -> Result<Value, String> {
    let proj = project.trim();
    if proj.is_empty() {
        return Err("项目名称不能为空".into());
    }
    let conn = Connection::open(db_path).map_err(|e| e.to_string())?;
    let trimmed = repo_path.trim();
    if trimmed.is_empty() {
        let _ = conn.execute("DELETE FROM git_project_links WHERE project=?1", params![proj]);
        return Ok(json!({ "ok": true, "removed": true }));
    }
    let resolved = find_git_repo_root(Path::new(trimmed))
        .ok_or_else(|| "所选目录及其上级未找到 .git 仓库".to_string())?;
    let repo_str = resolved.to_string_lossy().to_string();
    let now = Local::now().to_rfc3339();
    conn.execute(
        "INSERT INTO git_project_links (project, repo_path, auto_detected, updated_at)
         VALUES (?1, ?2, 0, ?3)
         ON CONFLICT(project) DO UPDATE SET repo_path=excluded.repo_path, auto_detected=0, updated_at=excluded.updated_at",
        params![proj, &repo_str, &now],
    )
    .map_err(|e| e.to_string())?;
    let _ = refresh_repo_git_metrics(&conn, &repo_str, 90);
    Ok(json!({ "ok": true, "project": proj, "repoPath": repo_str }))
}

#[derive(Default)]
struct DayGitStats {
    commits: i64,
    lines_added: i64,
    lines_deleted: i64,
    files_changed: i64,
    last_hash: String,
}

/// Collects daily git commit & LOC metrics using read-only `git log --numstat` and caches in SQLite.
pub fn refresh_repo_git_metrics(conn: &Connection, repo_path: &str, days: i64) -> Result<usize, String> {
    if !Path::new(repo_path).join(".git").exists() {
        return Err("Git 仓库不存在".into());
    }
    let since = (Local::now() - Duration::days(days.max(7)))
        .format("%Y-%m-%d")
        .to_string();
    let mut cmd = Command::new("git");
    cmd.args([
        "-C",
        repo_path,
        "log",
        &format!("--since={since} 00:00:00"),
        "--no-merges",
        "--date=short",
        "--pretty=format:TM_COMMIT|%H|%ad",
        "--numstat",
    ])
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
    #[cfg(target_os = "windows")]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let output = cmd.output().map_err(|e| format!("执行 git 失败: {e}"))?;
    if !output.status.success() {
        return Ok(0);
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut by_day: HashMap<String, DayGitStats> = HashMap::new();
    let mut cur_day = String::new();

    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("TM_COMMIT|") {
            let mut parts = rest.split('|');
            let cur_hash = parts.next().unwrap_or("").to_string();
            cur_day = parts.next().unwrap_or("").to_string();
            if !cur_day.is_empty() {
                let entry = by_day.entry(cur_day.clone()).or_default();
                entry.commits += 1;
                if entry.last_hash.is_empty() {
                    entry.last_hash = cur_hash.clone();
                }
            }
            continue;
        }
        if cur_day.is_empty() {
            continue;
        }
        // numstat format: <added>\t<deleted>\t<path> (binary files show "-\t-\t<path>")
        let mut cols = trimmed.split('\t');
        let add_str = cols.next().unwrap_or("");
        let del_str = cols.next().unwrap_or("");
        if let (Ok(add), Ok(del)) = (add_str.parse::<i64>(), del_str.parse::<i64>()) {
            let entry = by_day.entry(cur_day.clone()).or_default();
            entry.lines_added += add.min(50_000); // guard against single huge generated file skewing ROI
            entry.lines_deleted += del.min(50_000);
            entry.files_changed += 1;
        }
    }

    let now = Local::now().to_rfc3339();
    let count = by_day.len();
    for (day, st) in by_day {
        let _ = conn.execute(
            "INSERT INTO git_daily_metrics (repo_path, day, commits, lines_added, lines_deleted, files_changed, last_commit_hash, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(repo_path, day) DO UPDATE SET
               commits=excluded.commits,
               lines_added=excluded.lines_added,
               lines_deleted=excluded.lines_deleted,
               files_changed=excluded.files_changed,
               last_commit_hash=excluded.last_commit_hash,
               updated_at=excluded.updated_at",
            params![
                repo_path,
                &day,
                st.commits,
                st.lines_added,
                st.lines_deleted,
                st.files_changed,
                &st.last_hash,
                &now
            ],
        );
    }
    Ok(count)
}

/// Computes Cost-per-Outcome ROI across projects, models, and tools by joining SQLite usage + tool errors + Git metrics.
pub fn compute_git_roi(db_path: &Path, window_days: i64, refresh_git: bool) -> Value {
    if !db_path.exists() {
        return json!({ "ok": false, "error": "事件账本尚未生成" });
    }
    let conn = if refresh_git {
        Connection::open(db_path)
    } else {
        Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
    };
    let Ok(conn) = conn else {
        return json!({ "ok": false, "error": "无法打开事件账本" });
    };

    let cutoff = if window_days > 0 {
        (Local::now() - Duration::days(window_days - 1))
            .format("%Y-%m-%d")
            .to_string()
    } else {
        String::new()
    };

    // Load project -> repo links
    let mut links: HashMap<String, (String, bool)> = HashMap::new();
    if let Ok(mut stmt) = conn.prepare("SELECT project, repo_path, auto_detected FROM git_project_links") {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0).unwrap_or_default(),
                r.get::<_, String>(1).unwrap_or_default(),
                r.get::<_, i64>(2).unwrap_or(1) != 0,
            ))
        }) {
            for (p, rp, auto) in rows.flatten() {
                links.insert(p, (rp, auto));
            }
        }
    }

    if refresh_git {
        let mut seen_repos = std::collections::HashSet::new();
        let scan_days = if window_days > 0 { window_days.max(30) } else { 180 };
        for (rp, _) in links.values() {
            if seen_repos.insert(rp.clone()) {
                let _ = refresh_repo_git_metrics(&conn, rp, scan_days);
            }
        }
    }

    // Load git daily metrics per repo within window
    let mut repo_metrics: HashMap<String, (i64, i64, i64, i64)> = HashMap::new(); // (commits, added, deleted, files)
    let mut repo_day_commits: HashMap<(String, String), (i64, i64)> = HashMap::new(); // (commits, net_loc)
    if let Ok(mut stmt) = conn.prepare(
        "SELECT repo_path, day, commits, lines_added, lines_deleted, files_changed
         FROM git_daily_metrics WHERE (?1 = '' OR day >= ?1)",
    ) {
        if let Ok(rows) = stmt.query_map(params![&cutoff], |r| {
            Ok((
                r.get::<_, String>(0).unwrap_or_default(),
                r.get::<_, String>(1).unwrap_or_default(),
                r.get::<_, i64>(2).unwrap_or(0),
                r.get::<_, i64>(3).unwrap_or(0),
                r.get::<_, i64>(4).unwrap_or(0),
                r.get::<_, i64>(5).unwrap_or(0),
            ))
        }) {
            for (rp, day, c, add, del, files) in rows.flatten() {
                let e = repo_metrics.entry(rp.clone()).or_insert((0, 0, 0, 0));
                e.0 += c;
                e.1 += add;
                e.2 += del;
                e.3 += files;
                repo_day_commits.insert((rp, day), (c, (add + del).max(add)));
            }
        }
    }

    // Load project spend & requests & model breakdown
    struct ProjCost {
        cost_cny: f64,
        tokens: i64,
        requests: i64,
        sessions: std::collections::HashSet<String>,
    }
    struct ModelAgg {
        cost_cny: f64,
        tokens: i64,
        requests: i64,
        attributed_commits: f64,
        attributed_loc: f64,
        error_turns: i64,
        total_tool_calls: i64,
    }
    let mut proj_map: HashMap<String, ProjCost> = HashMap::new();
    let mut proj_day_model_cost: HashMap<(String, String), HashMap<String, f64>> = HashMap::new();
    let mut model_map: HashMap<String, ModelAgg> = HashMap::new();
    let mut session_model: HashMap<String, String> = HashMap::new();

    if let Ok(mut stmt) = conn.prepare(
        "SELECT project, model, day, session, input_tokens + output_tokens + cache_read_tokens + cache_write_tokens, COALESCE(first_cost_cny, cost_cny)
         FROM usage_events WHERE active=1 AND (?1 = '' OR day >= ?1)",
    ) {
        if let Ok(rows) = stmt.query_map(params![&cutoff], |r| {
            Ok((
                r.get::<_, String>(0).unwrap_or_default(),
                r.get::<_, String>(1).unwrap_or_default(),
                r.get::<_, String>(2).unwrap_or_default(),
                r.get::<_, String>(3).unwrap_or_default(),
                r.get::<_, i64>(4).unwrap_or(0),
                r.get::<_, f64>(5).unwrap_or(0.0),
            ))
        }) {
            for (proj, model, day, sess, tok, cost) in rows.flatten() {
                let pname = if proj.is_empty() { "(未关联项目)".to_string() } else { proj };
                let pe = proj_map.entry(pname.clone()).or_insert_with(|| ProjCost {
                    cost_cny: 0.0,
                    tokens: 0,
                    requests: 0,
                    sessions: std::collections::HashSet::new(),
                });
                pe.cost_cny += cost;
                pe.tokens += tok;
                pe.requests += 1;
                if !sess.is_empty() {
                    pe.sessions.insert(sess.clone());
                    if !model.is_empty() {
                        session_model.insert(sess, model.clone());
                    }
                }
                if !model.is_empty() {
                    let me = model_map.entry(model.clone()).or_insert(ModelAgg {
                        cost_cny: 0.0,
                        tokens: 0,
                        requests: 0,
                        attributed_commits: 0.0,
                        attributed_loc: 0.0,
                        error_turns: 0,
                        total_tool_calls: 0,
                    });
                    me.cost_cny += cost;
                    me.tokens += tok;
                    me.requests += 1;
                    *proj_day_model_cost
                        .entry((pname, day))
                        .or_default()
                        .entry(model)
                        .or_insert(0.0) += cost.max(0.0001);
                }
            }
        }
    }

    // Proportional attribution of daily repo commits/LOC to models active on that project-day
    for ((pname, day), mcosts) in &proj_day_model_cost {
        let Some((rp, _)) = links.get(pname) else { continue };
        let Some(&(commits, loc)) = repo_day_commits.get(&(rp.clone(), day.clone())) else {
            continue;
        };
        let total_c: f64 = mcosts.values().sum();
        if total_c <= 0.0 {
            continue;
        }
        for (m, &mc) in mcosts {
            let share = mc / total_c;
            if let Some(me) = model_map.get_mut(m) {
                me.attributed_commits += commits as f64 * share;
                me.attributed_loc += loc as f64 * share;
            }
        }
    }

    // Load tool error counts per project and per session -> model
    let mut proj_tool_stats: HashMap<String, (i64, i64)> = HashMap::new(); // (calls, errors)
    let cutoff_ms = if window_days > 0 {
        (Local::now() - Duration::days(window_days - 1)).timestamp_millis()
    } else {
        0
    };
    if let Ok(mut stmt) = conn.prepare(
        "SELECT project, session, is_error FROM turn_tools WHERE timestamp_ms >= ?1",
    ) {
        if let Ok(rows) = stmt.query_map(params![cutoff_ms], |r| {
            Ok((
                r.get::<_, String>(0).unwrap_or_default(),
                r.get::<_, String>(1).unwrap_or_default(),
                r.get::<_, i64>(2).unwrap_or(0) != 0,
            ))
        }) {
            for (proj, sess, is_err) in rows.flatten() {
                let pname = if proj.is_empty() { "(未关联项目)".to_string() } else { proj };
                let e = proj_tool_stats.entry(pname).or_insert((0, 0));
                e.0 += 1;
                if is_err {
                    e.1 += 1;
                }
                if let Some(m) = session_model.get(&sess) {
                    if let Some(me) = model_map.get_mut(m) {
                        me.total_tool_calls += 1;
                        if is_err {
                            me.error_turns += 1;
                        }
                    }
                }
            }
        }
    }

    let mut project_roi = Vec::new();
    let mut total_commits = 0i64;
    let mut total_loc_changed = 0i64;
    let mut total_linked_cost = 0.0f64;

    for (pname, pc) in proj_map {
        let link_info = links.get(&pname);
        let repo_path = link_info.map(|x| x.0.clone()).unwrap_or_default();
        let auto_detected = link_info.map(|x| x.1).unwrap_or(false);
        let (commits, added, deleted, files) = if !repo_path.is_empty() {
            repo_metrics.get(&repo_path).copied().unwrap_or((0, 0, 0, 0))
        } else {
            (0, 0, 0, 0)
        };
        let net_loc = (added - deleted).max(0);
        let churn_loc = added + deleted;
        if !repo_path.is_empty() && commits > 0 {
            total_commits += commits;
            total_loc_changed += churn_loc;
            total_linked_cost += pc.cost_cny;
        }
        let cost_per_commit = if commits > 0 {
            Some(round2(pc.cost_cny / commits as f64))
        } else {
            None
        };
        let cost_per_100_loc = if churn_loc > 0 {
            Some(round2(pc.cost_cny / (churn_loc as f64 / 100.0)))
        } else {
            None
        };
        let (tcalls, terrs) = proj_tool_stats.get(&pname).copied().unwrap_or((0, 0));
        let rework_rate = if tcalls > 0 {
            round1(100.0 * terrs as f64 / tcalls as f64)
        } else {
            0.0
        };
        project_roi.push(json!({
            "project": pname,
            "repoPath": repo_path,
            "gitLinked": !repo_path.is_empty(),
            "autoDetected": auto_detected,
            "costCny": round2(pc.cost_cny),
            "tokens": pc.tokens,
            "requests": pc.requests,
            "sessions": pc.sessions.len(),
            "commits": commits,
            "linesAdded": added,
            "linesDeleted": deleted,
            "netLoc": net_loc,
            "churnLoc": churn_loc,
            "filesChanged": files,
            "costPerCommit": cost_per_commit,
            "costPer100Loc": cost_per_100_loc,
            "toolCalls": tcalls,
            "toolErrors": terrs,
            "reworkRate": rework_rate,
            "firstPassRate": round1((100.0 - rework_rate).max(0.0))
        }));
    }
    project_roi.sort_by(|a, b| {
        b.get("costCny")
            .and_then(|x| x.as_f64())
            .partial_cmp(&a.get("costCny").and_then(|x| x.as_f64()))
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut model_roi: Vec<Value> = model_map
        .into_iter()
        .filter(|(_, m)| m.requests > 0)
        .map(|(model, m)| {
            let rework_rate = if m.total_tool_calls > 0 {
                round1(100.0 * m.error_turns as f64 / m.total_tool_calls as f64)
            } else {
                0.0
            };
            let first_pass = round1((100.0 - rework_rate).max(0.0));
            let c_per_commit = if m.attributed_commits >= 0.25 {
                Some(round2(m.cost_cny / m.attributed_commits))
            } else {
                None
            };
            let c_per_100 = if m.attributed_loc >= 10.0 {
                Some(round2(m.cost_cny / (m.attributed_loc / 100.0)))
            } else {
                None
            };
            json!({
                "model": model,
                "costCny": round2(m.cost_cny),
                "tokens": m.tokens,
                "requests": m.requests,
                "attributedCommits": round1(m.attributed_commits),
                "attributedLoc": m.attributed_loc.round() as i64,
                "costPerCommit": c_per_commit,
                "costPer100Loc": c_per_100,
                "reworkRate": rework_rate,
                "firstPassRate": first_pass,
                "toolCalls": m.total_tool_calls
            })
        })
        .collect();
    model_roi.sort_by(|a, b| {
        b.get("costCny")
            .and_then(|x| x.as_f64())
            .partial_cmp(&a.get("costCny").and_then(|x| x.as_f64()))
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let linked_count = project_roi
        .iter()
        .filter(|p| p.get("gitLinked").and_then(|x| x.as_bool()) == Some(true))
        .count();

    json!({
        "ok": true,
        "windowDays": window_days,
        "summary": {
            "linkedProjects": linked_count,
            "totalProjects": project_roi.len(),
            "totalCommits": total_commits,
            "totalLocChanged": total_loc_changed,
            "avgCostPerCommit": if total_commits > 0 { Some(round2(total_linked_cost / total_commits as f64)) } else { None },
            "avgCostPer100Loc": if total_loc_changed > 0 { Some(round2(total_linked_cost / (total_loc_changed as f64 / 100.0))) } else { None }
        },
        "projects": project_roi,
        "models": model_roi
    })
}
