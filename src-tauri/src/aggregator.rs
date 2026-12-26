use crate::balance::{BalanceCalibration, BalanceSnapshot};
use crate::config::MonitorConfig;
use crate::ledger::hash_record;
use crate::pricing::{calculate_pricing, get_group_price, get_record_group, round1, round2, round4};
use crate::quota::compute_quota_engine;
use crate::sources::{SessionMetaEntry, SourceDiagnostic, UsageRecord};
use chrono::{Datelike, Duration, Local, NaiveDate};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};

#[derive(Default, Clone, Copy)]
struct RecAcc {
    input: i64,
    output: i64,
    cache_read: i64,
    cache_write: i64,
    requests: i64,
    tracked_input: i64,
    tracked_read: i64,
    tracked_write: i64,
    cost_cny: f64,
}

impl RecAcc {
    fn add(&mut self, r: &UsageRecord, track_cache: bool, cost_cny: f64) {
        self.input += r.input;
        self.output += r.output;
        self.cache_read += r.cache_read;
        self.cache_write += r.cache_write;
        self.requests += 1;
        self.cost_cny += cost_cny;
        if track_cache {
            self.tracked_input += r.input;
            self.tracked_read += r.cache_read;
            self.tracked_write += r.cache_write;
        }
    }

    fn to_json(self) -> Value {
        let tot_in = self.input + self.cache_read + self.cache_write;
        let tracked_in = self.tracked_input + self.tracked_read + self.tracked_write;
        let hit_rate = if tracked_in > 0 {
            round1(100.0 * self.tracked_read as f64 / tracked_in as f64)
        } else {
            0.0
        };
        json!({
            "input": self.input,
            "output": self.output,
            "cacheRead": self.cache_read,
            "cacheWrite": self.cache_write,
            "requests": self.requests,
            "totalTokens": tot_in + self.output,
            "cacheHitRate": hit_rate,
            "cacheTracked": tracked_in > 0,
            "costCny": round2(self.cost_cny)
        })
    }
}

pub fn aggregate_snapshot(
    cfg: &MonitorConfig,
    records: &[UsageRecord],
    diagnostics: &[SourceDiagnostic],
    session_meta: &HashMap<String, SessionMetaEntry>,
    files_seen_count: usize,
    reused_files: usize,
    rebuilt_files: usize,
    notes: &HashMap<String, String>,
    first_cost_map: &HashMap<String, f64>,
    router: Value,
    balances: &HashMap<String, BalanceSnapshot>,
    calibrations: &HashMap<String, BalanceCalibration>,
) -> Value {
    let now = Local::now();
    let today_date = now.date_naive();
    let today = today_date.format("%Y-%m-%d").to_string();
    let month = today[..7].to_string();

    let mut total = RecAcc::default();
    let mut by_tool: BTreeMap<String, RecAcc> = BTreeMap::new();
    let mut by_model: BTreeMap<String, RecAcc> = BTreeMap::new();
    let mut by_day: BTreeMap<String, RecAcc> = BTreeMap::new();
    let mut by_session: HashMap<String, RecAcc> = HashMap::new();
    let mut by_project: BTreeMap<String, RecAcc> = BTreeMap::new();

    let mut day_tokens: HashMap<String, i64> = HashMap::new();
    let mut day_requests: HashMap<String, i64> = HashMap::new();
    let mut day_current_cost: HashMap<String, f64> = HashMap::new();
    let mut day_first_cost: HashMap<String, f64> = HashMap::new();
    let mut day_model_tokens: HashMap<String, HashMap<String, i64>> = HashMap::new();
    let mut project_day_cost: HashMap<String, HashMap<String, f64>> = HashMap::new();
    let mut hour_day: HashMap<String, HashMap<u32, i64>> = HashMap::new();

    struct GroupAcc {
        id: String,
        label: String,
        currency: String,
        cost: f64,
        cny: f64,
        unpriced: BTreeSet<String>,
    }
    struct MonthGroupAcc {
        input: i64,
        output: i64,
        cache_read: i64,
        cache_write: i64,
        requests: i64,
        cost: f64,
        cny: f64,
        unpriced: BTreeSet<String>,
    }

    let mut groups_map: BTreeMap<String, GroupAcc> = BTreeMap::new();
    let mut month_groups: HashMap<String, HashMap<String, MonthGroupAcc>> = HashMap::new();

    let mut cache_saving_cny = 0.0f64;
    let mut current_cost_cny = 0.0f64;
    let mut first_estimate_cny = 0.0f64;
    let mut tiered_turn_count = 0i64;

    // Track latest turn overall and per-session latest turn for FinOps Context Stop-Loss
    let mut latest_turn: Option<(&UsageRecord, f64)> = None;
    let mut session_latest: HashMap<&str, (&UsageRecord, f64)> = HashMap::new();

    let mut record_costs: Vec<(f64, f64)> = Vec::with_capacity(records.len());
    for r in records {
        let tokens = r.input + r.output + r.cache_read + r.cache_write;
        let group = get_record_group(cfg, &r.model);
        let track_cache = group.track_cache;

        let mut priced = calculate_pricing(cfg, group, &r.model, r.ts, r.input, r.output, r.cache_read, r.cache_write);
        if priced.tier_threshold > 0 {
            tiered_turn_count += 1;
        }
        if cfg.pricing_history_mode == "preserve-first" {
            let h = hash_record(r);
            if let Some(&saved) = first_cost_map.get(&h) {
                priced.first_cost_cny = saved;
                priced.cny = saved;
                priced.cost = if group.currency == "USD" && cfg.usd_to_cny > 0.0 {
                    saved / cfg.usd_to_cny
                } else {
                    saved
                };
            }
        }

        total.add(r, track_cache, priced.cny);
        by_tool.entry(r.tool.clone()).or_default().add(r, track_cache, priced.cny);
        by_session.entry(r.session.clone()).or_default().add(r, track_cache, priced.cny);
        let proj_name = if r.project.is_empty() {
            "(未关联项目)".to_string()
        } else {
            r.project.clone()
        };
        by_project.entry(proj_name.clone()).or_default().add(r, track_cache, priced.cny);
        if !r.model.is_empty() {
            by_model.entry(r.model.clone()).or_default().add(r, track_cache, priced.cny);
        }
        by_day.entry(r.day.clone()).or_default().add(r, track_cache, priced.cny);

        current_cost_cny += priced.current_cost_cny;
        first_estimate_cny += priced.first_cost_cny;
        cache_saving_cny += priced.cache_saving_cny;
        record_costs.push((priced.cny, priced.cache_saving_cny));

        if r.ts > 0 {
            if latest_turn.map(|(prev, _)| r.ts >= prev.ts).unwrap_or(true) {
                latest_turn = Some((r, priced.cny));
            }
            if !r.session.is_empty() {
                let replace = session_latest
                    .get(r.session.as_str())
                    .map(|(prev, _)| r.ts >= prev.ts)
                    .unwrap_or(true);
                if replace {
                    session_latest.insert(r.session.as_str(), (r, priced.cny));
                }
            }
        }

        let g_entry = groups_map.entry(group.id.clone()).or_insert_with(|| GroupAcc {
            id: group.id.clone(),
            label: group.label.clone(),
            currency: group.currency.clone(),
            cost: 0.0,
            cny: 0.0,
            unpriced: BTreeSet::new(),
        });
        g_entry.cost += priced.cost;
        g_entry.cny += priced.cny;
        if !priced.priced && !r.model.is_empty() {
            g_entry.unpriced.insert(r.model.clone());
        }

        if r.day.len() >= 7 {
            let m_key = r.day[..7].to_string();
            let mg = month_groups
                .entry(m_key)
                .or_default()
                .entry(group.id.clone())
                .or_insert_with(|| MonthGroupAcc {
                    input: 0,
                    output: 0,
                    cache_read: 0,
                    cache_write: 0,
                    requests: 0,
                    cost: 0.0,
                    cny: 0.0,
                    unpriced: BTreeSet::new(),
                });
            mg.input += r.input;
            mg.output += r.output;
            mg.cache_read += r.cache_read;
            mg.cache_write += r.cache_write;
            mg.requests += 1;
            mg.cost += priced.cost;
            mg.cny += priced.cny;
            if !priced.priced && !r.model.is_empty() {
                mg.unpriced.insert(r.model.clone());
            }
        }

        if !r.day.is_empty() {
            *day_tokens.entry(r.day.clone()).or_insert(0) += tokens;
            *day_requests.entry(r.day.clone()).or_insert(0) += 1;
            *day_current_cost.entry(r.day.clone()).or_insert(0.0) += priced.current_cost_cny;
            *day_first_cost.entry(r.day.clone()).or_insert(0.0) += priced.first_cost_cny;
            *day_model_tokens
                .entry(r.day.clone())
                .or_default()
                .entry(r.model.clone())
                .or_insert(0) += tokens;
            *project_day_cost
                .entry(proj_name)
                .or_default()
                .entry(r.day.clone())
                .or_insert(0.0) += priced.cny;

            if let Ok(h) = r.hour.parse::<u32>() {
                if h < 24 {
                    *hour_day.entry(r.day.clone()).or_default().entry(h).or_insert(0) += tokens;
                }
            }
        }
    }

    let today_rec = by_day.get(&today).copied().unwrap_or_default();
    let mut today_hours = vec![0i64; 24];
    if let Some(hmap) = hour_day.get(&today) {
        for (&h, &v) in hmap {
            if (h as usize) < 24 {
                today_hours[h as usize] = v;
            }
        }
    }

    let active_day_cost = if cfg.pricing_history_mode == "preserve-first" {
        &day_first_cost
    } else {
        &day_current_cost
    };
    let mut days = Vec::with_capacity(30);
    for i in (0..30).rev() {
        let d = (today_date - Duration::days(i)).format("%Y-%m-%d").to_string();
        let tot = by_day
            .get(&d)
            .map(|x| x.input + x.output + x.cache_read + x.cache_write)
            .unwrap_or(0);
        let reqs = day_requests.get(&d).copied().unwrap_or(0);
        let cost = round2(active_day_cost.get(&d).copied().unwrap_or(0.0));
        days.push(json!({ "day": d, "total": tot, "requests": reqs, "costCny": cost }));
    }

    let mut heat_hours = vec![vec![0i64; 24]; 7];
    let hour_cutoff = today_date - Duration::days(27);
    for (day_str, hmap) in &hour_day {
        if let Ok(dt) = NaiveDate::parse_from_str(day_str, "%Y-%m-%d") {
            if dt >= hour_cutoff {
                let wd = dt.weekday().num_days_from_monday() as usize;
                for (&h, &v) in hmap {
                    if (h as usize) < 24 {
                        heat_hours[wd][h as usize] += v;
                    }
                }
            }
        }
    }

    let mut heat_days = Vec::with_capacity(182);
    for i in (0..182).rev() {
        let d = (today_date - Duration::days(i)).format("%Y-%m-%d").to_string();
        let mut main_model = String::new();
        let mut best = -1i64;
        if let Some(mmap) = day_model_tokens.get(&d) {
            for (m, &v) in mmap {
                if v > best || (v == best && !main_model.is_empty() && m < &main_model) {
                    best = v;
                    main_model = m.clone();
                }
            }
        }
        heat_days.push(json!({
            "day": d,
            "tokens": day_tokens.get(&d).copied().unwrap_or(0),
            "requests": day_requests.get(&d).copied().unwrap_or(0),
            "costCny": round2(active_day_cost.get(&d).copied().unwrap_or(0.0)),
            "mainModel": main_model,
            "note": notes.get(&d).cloned().unwrap_or_default()
        }));
    }

    let mut total_value_cny = 0.0f64;
    let cost_by_group: Vec<Value> = groups_map
        .values()
        .map(|g| {
            total_value_cny += g.cny;
                json!({
                "id": g.id,
                "label": g.label,
                "currency": g.currency,
                "cost": round4(g.cost),
                "cny": round2(g.cny),
                "unpricedModels": g.unpriced.iter().cloned().collect::<Vec<_>>()
            })
        })
        .collect();

    let mut by_tool_obj = Map::new();
    for (k, v) in &by_tool {
        by_tool_obj.insert(k.clone(), v.to_json());
    }
    let mut by_model_obj = Map::new();
    for (k, v) in &by_model {
        by_model_obj.insert(k.clone(), v.to_json());
    }
    let mut by_proj_obj = Map::new();
    for (k, v) in &by_project {
        by_proj_obj.insert(k.clone(), v.to_json());
    }
    let mut by_day_obj = Map::new();
    for (k, v) in &by_day {
        by_day_obj.insert(k.clone(), v.to_json());
    }

    let mut sess_vec: Vec<(&String, &RecAcc)> = by_session.iter().collect();
    sess_vec.sort_by(|a, b| {
        let tb = b.1.input + b.1.output + b.1.cache_read + b.1.cache_write;
        let ta = a.1.input + a.1.output + a.1.cache_read + a.1.cache_write;
        tb.cmp(&ta).then_with(|| a.0.cmp(b.0))
    });
    let max_session_tokens = sess_vec
        .first()
        .map(|(_, v)| v.input + v.output + v.cache_read + v.cache_write)
        .unwrap_or(0);
    let mut by_sess_obj = Map::new();
    for (k, v) in sess_vec.into_iter().take(15) {
        by_sess_obj.insert(k.clone(), v.to_json());
    }

    // Quality score
    let mut unknown_models = BTreeSet::new();
    let mut unpriced_models = BTreeSet::new();
    let mut cache_unsupported = BTreeSet::new();
    let mut all_model_tokens = 0i64;
    let mut priced_model_tokens = 0i64;

    for (mname, rec) in &by_model {
        let t = rec.input + rec.output + rec.cache_read + rec.cache_write;
        if t <= 0 {
            continue;
        }
        all_model_tokens += t;
        let g = get_record_group(cfg, mname);
        if get_group_price(g, mname).is_none() {
            unpriced_models.insert(mname.clone());
        } else {
            priced_model_tokens += t;
        }
        if g.id == cfg.fallback_group.id {
            unknown_models.insert(mname.clone());
        }
        if !g.track_cache {
            cache_unsupported.insert(mname.clone());
        }
    }

    let invalid_records: usize = diagnostics.iter().map(|d| d.invalid_records).sum();
    let source_failures: usize = diagnostics.iter().map(|d| d.failed_files).sum();
    let coverage = if all_model_tokens > 0 {
        Some(round1(100.0 * priced_model_tokens as f64 / all_model_tokens as f64))
    } else {
        None
    };
    let mut q_score: i32 = 100;
    if source_failures > 0 {
        q_score -= (source_failures as i32 * 5).min(30);
    }
    if invalid_records > 0 {
        q_score -= (invalid_records as i32).min(25);
    }
    if !unknown_models.is_empty() {
        q_score -= (unknown_models.len() as i32 * 3).min(20);
    }
    if let Some(cov) = coverage {
        if cov < 100.0 {
            q_score -= (((100.0 - cov) / 4.0).ceil() as i32).min(25);
        }
    }
    q_score = q_score.clamp(0, 100);
    let q_status = if q_score >= 90 {
        "good"
    } else if q_score >= 70 {
        "warning"
    } else {
        "critical"
    };
    let issue_files: Vec<String> = diagnostics
        .iter()
        .flat_map(|s| s.issue_files.iter().cloned())
        .take(20)
        .collect();
    let quality = json!({
        "score": q_score,
        "status": q_status,
        "records": records.len(),
        "files": files_seen_count,
        "pricedCoverage": coverage,
        "issueFiles": issue_files,
        "checks": [
            { "id": "sources", "label": "来源完整性", "status": if source_failures == 0 { "pass" } else { "warn" }, "value": format!("{source_failures} 个文件失败") },
            { "id": "records", "label": "记录解析", "status": if invalid_records == 0 { "pass" } else { "warn" }, "value": format!("{invalid_records} 条异常记录") },
            { "id": "pricing", "label": "价格覆盖", "status": match coverage { None => "pass", Some(c) if c >= 95.0 => "pass", Some(c) if c >= 70.0 => "warn", _ => "fail" }, "value": coverage.map(|c| format!("{c}% Tokens")).unwrap_or_else(|| "暂无模型用量".into()) },
            { "id": "models", "label": "模型归类", "status": if unknown_models.is_empty() { "pass" } else { "warn" }, "value": format!("{} 个未归类", unknown_models.len()) },
            { "id": "cache", "label": "缓存可观测性", "status": if cache_unsupported.is_empty() { "pass" } else { "info" }, "value": format!("{} 个模型未上报缓存", cache_unsupported.len()) }
        ]
    });

    // Multi-dimensional rolling quota & burn-rate engine
    let quota_engine = compute_quota_engine(cfg, records, &record_costs, now.timestamp_millis());
    let windows_by_provider = quota_engine.get("byProvider").and_then(|x| x.as_object());

    // Monthly Quota + Real Balances + Rolling Windows + Calibration attached per provider!
    let cur_month = month_groups.get(&month);
    let mut providers = Vec::new();
    let mut total_used = 0i64;
    let mut total_quota = 0i64;
    let mut month_val_cny = 0.0f64;

    let mut ordered_groups: Vec<_> = cfg.groups.iter().collect();
    if !ordered_groups.iter().any(|g| g.id == cfg.fallback_group.id) {
        ordered_groups.push(&cfg.fallback_group);
    }

    for g in ordered_groups {
        let st = cur_month.and_then(|m| m.get(&g.id));
        let used = st.map(|s| s.input + s.output + s.cache_read + s.cache_write).unwrap_or(0);
        if g.id == cfg.fallback_group.id && used == 0 && cfg.primary_group_id != g.id {
            continue;
        }
        let req = st.map(|s| s.requests).unwrap_or(0);
        let cost = st.map(|s| s.cost).unwrap_or(0.0);
        let cny = st.map(|s| s.cny).unwrap_or(0.0);
        let q = g.quota_monthly_tokens;
        let pct = if q > 0 {
            Some(round2(100.0 * used as f64 / q as f64))
        } else {
            None
        };
        let warn_at = (q as f64 * g.warn_fraction).round() as i64;
        let over = q > 0 && used >= warn_at;
        let payback = if g.member_fee_cny > 0.0 {
            Some(round2(cny / g.member_fee_cny))
        } else {
            None
        };
        let bal = balances.get(&g.id);
        let cal = calibrations.get(&g.id);
        let q_wins = windows_by_provider
            .and_then(|m| m.get(&g.id))
            .cloned()
            .unwrap_or_else(|| json!([]));
        providers.push(json!({
            "id": g.id,
            "label": g.label,
            "plan": g.plan,
            "kind": g.quota_kind,
            "used": used,
            "quota": q,
            "usedPercent": pct,
            "warnThreshold": warn_at,
            "overWarn": over,
            "requests": req,
            "cost": round4(cost),
            "costCny": round2(cny),
            "currency": g.currency,
            "payback": payback,
            "memberFeeCny": g.member_fee_cny,
            "balanceProvider": g.balance_provider,
            "balance": bal,
            "calibrationFactor": g.calibration_factor,
            "balanceCalibration": cal,
            "quotaWindows": q_wins
        }));
        total_used += used;
        if q > 0 {
            total_quota += q;
        }
        month_val_cny += cny;
    }

    let quota = json!({
        "month": month,
        "valueCny": round2(month_val_cny),
        "totalUsed": total_used,
        "totalQuota": total_quota,
        "usdToCny": cfg.usd_to_cny,
        "providers": providers
    });

    // Anomaly (daily)
    let today_tokens = day_tokens.get(&today).copied().unwrap_or(0);
    let today_cost = active_day_cost.get(&today).copied().unwrap_or(0.0);
    let mut baseline: Vec<i64> = (1..=cfg.anomaly.window_days as i64)
        .filter_map(|i| {
            let d = (today_date - Duration::days(i)).format("%Y-%m-%d").to_string();
            let v = day_tokens.get(&d).copied().unwrap_or(0);
            if v > 0 { Some(v) } else { None }
        })
        .collect();
    baseline.sort_unstable();
    let median = if baseline.is_empty() {
        0
    } else {
        baseline[(baseline.len() - 1) / 2]
    };
    let ratio = if median > 0 {
        today_tokens as f64 / median as f64
    } else {
        0.0
    };
    let mut severity = "normal";
    let mut reasons: Vec<String> = Vec::new();
    if cfg.anomaly.enabled && today_tokens > 0 {
        if ratio >= cfg.anomaly.critical_ratio {
            severity = "critical";
            reasons.push(format!("今日 Tokens 达到近 {} 日中位数 {:.1} 倍", cfg.anomaly.window_days, ratio));
        } else if ratio >= cfg.anomaly.warn_ratio {
            severity = "warning";
            reasons.push(format!("今日 Tokens 达到近 {} 日中位数 {:.1} 倍", cfg.anomaly.window_days, ratio));
        }
        if cfg.anomaly.daily_budget_cny > 0.0 && today_cost >= cfg.anomaly.daily_budget_cny {
            severity = "critical";
            reasons.push(format!("今日费用 ¥{:.2} 已达日预算 ¥{:.2}", today_cost, cfg.anomaly.daily_budget_cny));
        } else if cfg.anomaly.daily_budget_cny > 0.0 && today_cost >= cfg.anomaly.daily_budget_cny * 0.8 {
            if severity == "normal" {
                severity = "warning";
            }
            reasons.push(format!("今日费用接近预算上限 (¥{:.2} / ¥{:.2})", today_cost, cfg.anomaly.daily_budget_cny));
        }
    }
    let anomaly = json!({
        "enabled": cfg.anomaly.enabled,
        "isAnomaly": severity == "warning" || severity == "critical",
        "today": today,
        "todayTokens": today_tokens,
        "todayCostCny": round2(today_cost),
        "severity": severity,
        "reasons": reasons
    });

    // Enrich sessionMeta with tool, project & lastActive from records so every session is human-identifiable
    let mut enriched_session_meta: HashMap<String, SessionMetaEntry> = session_meta.clone();
    let mut sess_latest_ts: HashMap<&str, i64> = HashMap::new();
    for r in records {
        if r.session.is_empty() {
            continue;
        }
        let e = enriched_session_meta.entry(r.session.clone()).or_default();
        if e.tool.is_empty() && !r.tool.is_empty() {
            e.tool = r.tool.clone();
        }
        if e.project.is_empty() && !r.project.is_empty() {
            e.project = r.project.clone();
        }
        let prev_ts = sess_latest_ts.entry(r.session.as_str()).or_insert(0);
        if r.ts > *prev_ts {
            *prev_ts = r.ts;
        }
    }
    for (sess, max_ts) in sess_latest_ts {
        if let Some(e) = enriched_session_meta.get_mut(sess) {
            if e.last_active.is_empty() && max_ts > 0 {
                if let Some(dt) = chrono::TimeZone::timestamp_millis_opt(&Local, max_ts).single() {
                    e.last_active = dt.format("%m-%d %H:%M").to_string();
                }
            }
        }
    }

    // Project insights & Anomaly sessions
    let project_insights = build_project_insights(records, &project_day_cost);
    let anomaly_sessions = build_anomaly_sessions(records, cfg, &enriched_session_meta);

    // FinOps: Latest turn + Context Stop-Loss Alerts + Candidate Models for What-If Simulator
    let last_turn_json = latest_turn.map(|(r, cny)| {
        let tot_in = r.input + r.cache_read + r.cache_write;
        let hit = if tot_in > 0 {
            round1(100.0 * r.cache_read as f64 / tot_in as f64)
        } else {
            0.0
        };
            json!({
            "session": r.session,
            "tool": r.tool,
            "model": r.model,
            "day": r.day,
            "ts": r.ts,
            "tokens": tot_in + r.output,
            "contextTokens": tot_in,
            "output": r.output,
            "cacheHitRate": hit,
            "costCny": round2(cny)
        })
    });

    let warn_ctx = cfg.anomaly.context_warn_tokens.max(50_000);
    let mut context_alerts: Vec<Value> = Vec::new();
    for (&sess_id, &(r, cny)) in &session_latest {
        // Focus on today's active sessions
        if r.day != today {
            continue;
        }
        let ctx = r.input + r.cache_read + r.cache_write;
        let hit = if ctx > 0 {
            100.0 * r.cache_read as f64 / ctx as f64
        } else {
            100.0
        };
        if ctx >= warn_ctx && (hit < 45.0 || cny >= 0.80) {
            let sev = if ctx >= warn_ctx * 2 || (hit < 15.0 && cny >= 1.2) {
                "critical"
            } else {
                "warning"
            };
            let title = enriched_session_meta
                .get(sess_id)
                .map(|m| m.title.as_str())
                .filter(|t| !t.is_empty())
                .unwrap_or(sess_id);
            context_alerts.push(json!({
                "session": sess_id,
                "title": title,
                "tool": r.tool,
                "model": r.model,
                "contextTokens": ctx,
                "cacheHitRate": round1(hit),
                "turnCostCny": round2(cny),
                "severity": sev,
                "advice": format!(
                    "最新一轮携带 {:.0}K 上下文（缓存命中 {:.0}%），单轮耗费 ¥{:.2}。建议立即执行 /compact 或开启新会话止损。",
                    ctx as f64 / 1000.0, hit, cny
                )
            }));
        }
    }
    context_alerts.sort_by(|a, b| {
        b.get("turnCostCny")
            .and_then(|x| x.as_f64())
            .partial_cmp(&a.get("turnCostCny").and_then(|x| x.as_f64()))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    context_alerts.truncate(6);

    let mut candidate_models: Vec<Value> = Vec::new();
    for g in &cfg.groups {
        let factor = if g.currency == "USD" { cfg.usd_to_cny } else { 1.0 };
        for m in &g.pricing.models {
            if !m.match_key.is_empty() && (m.input > 0.0 || m.output > 0.0) {
                let blended = ((m.input * 3.0 + m.output) / 4.0) * factor;
                candidate_models.push(json!({
                    "model": m.match_key,
                    "group": g.label,
                    "blendedCnyPerM": round2(blended)
                }));
            }
        }
    }
    candidate_models.sort_by(|a, b| {
        a.get("blendedCnyPerM")
            .and_then(|x| x.as_f64())
            .partial_cmp(&b.get("blendedCnyPerM").and_then(|x| x.as_f64()))
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut efficiency_diagnostics: Vec<Value> = Vec::new();
    for (tname, rec) in &by_tool {
        let tot = rec.input + rec.output + rec.cache_read + rec.cache_write;
        if tot <= 0 {
            continue;
        }
        let tracked_in = rec.tracked_input + rec.tracked_read + rec.tracked_write;
        let cache_tracked = tracked_in > 0;
        let hit = if cache_tracked {
            round1(100.0 * rec.tracked_read as f64 / tracked_in as f64)
        } else {
            0.0
        };
        let (status, advice) = if !cache_tracked {
            ("info", "该工具或模型未上报缓存读取字段")
        } else if hit < 40.0 {
            ("warn", "缓存命中率偏低，建议减少频繁新建会话或保持固定前缀提示词")
        } else {
            ("pass", "缓存复用效率良好")
        };
        efficiency_diagnostics.push(json!({
            "kind": "tool",
            "name": tname,
            "totalTokens": tot,
            "cacheHitRate": hit,
            "cacheTracked": cache_tracked,
            "requests": rec.requests,
            "status": status,
            "advice": advice
        }));
    }
    for (pname, rec) in &by_project {
        let tot = rec.input + rec.output + rec.cache_read + rec.cache_write;
        if tot < 50_000 || pname.is_empty() {
            continue;
        }
        let tracked_in = rec.tracked_input + rec.tracked_read + rec.tracked_write;
        let cache_tracked = tracked_in > 0;
        let hit = if cache_tracked {
            round1(100.0 * rec.tracked_read as f64 / tracked_in as f64)
        } else {
            0.0
        };
        let (status, advice) = if !cache_tracked {
            ("info", "未追踪缓存命中")
        } else if hit < 45.0 {
            ("warn", "该项目缓存命中偏低，长对话建议适时 /compact 避免重复全量计费")
        } else {
            ("pass", "项目上下文复用健康")
        };
        efficiency_diagnostics.push(json!({
            "kind": "project",
            "name": pname,
            "totalTokens": tot,
            "cacheHitRate": hit,
            "cacheTracked": cache_tracked,
            "requests": rec.requests,
            "status": status,
            "advice": advice
        }));
    }
    efficiency_diagnostics.sort_by(|a, b| {
        let sa = a.get("status").and_then(|x| x.as_str()) == Some("warn");
        let sb = b.get("status").and_then(|x| x.as_str()) == Some("warn");
        sb.cmp(&sa).then_with(|| {
            b.get("totalTokens")
                .and_then(|x| x.as_i64())
                .cmp(&a.get("totalTokens").and_then(|x| x.as_i64()))
        })
    });
    efficiency_diagnostics.truncate(10);

    let build_win_report = |win_days: i64| -> Value {
        let cutoff = (today_date - Duration::days(win_days - 1)).format("%Y-%m-%d").to_string();
        let end_day = today_date.format("%Y-%m-%d").to_string();
        let mut w_tok = 0i64;
        let mut w_req = 0i64;
        let mut w_cost = 0.0f64;
        let mut w_saved = 0.0f64;
        let mut w_models: HashMap<String, i64> = HashMap::new();
        let mut w_projs: HashMap<String, f64> = HashMap::new();
        let mut w_day_tok: HashMap<String, i64> = HashMap::new();
        let mut w_day_cost: HashMap<String, f64> = HashMap::new();
        for (idx, r) in records.iter().enumerate() {
            if r.day.is_empty() || r.day < cutoff {
                continue;
            }
            let (cny, cache_saving) = record_costs.get(idx).copied().unwrap_or((0.0, 0.0));
            let t = r.input + r.output + r.cache_read + r.cache_write;
            w_tok += t;
            w_req += 1;
            w_cost += cny;
            w_saved += cache_saving;
            *w_models.entry(r.model.clone()).or_insert(0) += t;
            if !r.project.is_empty() {
                *w_projs.entry(r.project.clone()).or_insert(0.0) += cny;
            }
            *w_day_tok.entry(r.day.clone()).or_insert(0) += t;
            *w_day_cost.entry(r.day.clone()).or_insert(0.0) += cny;
        }
        let mut top_models: Vec<(String, i64)> = w_models.into_iter().collect();
        top_models.sort_by(|a, b| b.1.cmp(&a.1));
        top_models.truncate(3);
        let mut top_projs: Vec<(String, f64)> = w_projs.into_iter().collect();
        top_projs.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        top_projs.truncate(3);
        let peak = w_day_cost
            .iter()
            .max_by(|a, b| a.1.partial_cmp(b.1).unwrap_or(std::cmp::Ordering::Equal))
            .map(|(d, &c)| json!({ "day": d, "costCny": round2(c), "total": w_day_tok.get(d).copied().unwrap_or(0) }));
        json!({
            "range": format!("{cutoff} ~ {end_day}"),
            "totalTokens": w_tok,
            "requests": w_req,
            "costCny": round2(w_cost),
            "avgCostCny": round2(w_cost / win_days as f64),
            "cacheSavingsCny": round2(w_saved),
            "peakDay": peak,
            "topModels": top_models.into_iter().map(|(m, t)| json!({ "model": m, "totalTokens": t })).collect::<Vec<_>>(),
            "topProjects": top_projs.into_iter().map(|(p, c)| json!({ "name": p, "costCny": round2(c) })).collect::<Vec<_>>(),
        })
    };

    json!({
        "generatedAt": now.format("%Y-%m-%d %H:%M:%S").to_string(),
        "today": today,
        "totals": total.to_json(),
        "todayTotals": today_rec.to_json(),
        "estimatedCostCny": round2(total_value_cny),
        "estimatedCostCurrentCny": round2(current_cost_cny),
        "estimatedCostFirstCny": round2(first_estimate_cny),
        "cacheSavingsCny": round2(cache_saving_cny),
        "anomaly": anomaly,
        "providerPlugins": cfg.provider_plugins,
        "pricing": {
            "updatedAt": cfg.price_updated_at,
            "effectiveFrom": cfg.price_effective_from,
            "version": cfg.pricing_version,
            "mode": cfg.pricing_history_mode
        },
        "usdToCny": cfg.usd_to_cny,
        "costByGroup": cost_by_group,
        "diagnostics": {
            "engine": "rust-native-v4",
            "sourceFiles": files_seen_count,
            "records": records.len(),
            "sources": diagnostics,
            "rebuiltFiles": rebuilt_files,
            "reusedFiles": reused_files,
            "tieredTurnCount": tiered_turn_count
        },
        "device": {
            "id": cfg.device_id,
            "name": cfg.device_name
        },
        "budgetRules": {
            "dailyBudgetCny": cfg.anomaly.daily_budget_cny,
            "projectBudgetCny": cfg.anomaly.project_budget_cny,
            "sessionTokenLimit": cfg.anomaly.session_token_limit,
            "contextWarnTokens": cfg.anomaly.context_warn_tokens
        },
        "quotaEngine": quota_engine,
        "byTool": by_tool_obj,
        "byModel": by_model_obj,
        "bySession": by_sess_obj,
        "maxSessionTokens": max_session_tokens,
        "byProject": by_proj_obj,
        "byDayAll": by_day_obj,
        "days": days,
        "periodReports": {
            "7d": build_win_report(7),
            "30d": build_win_report(30),
        },
        "heatmap": {
            "days": heat_days,
            "hours": heat_hours,
            "hourDays": 28,
            "dayDays": 182
        },
        "notes": notes,
        "todayHours": today_hours,
        "quota": quota,
        "router": router,
        "projectInsights": project_insights,
        "anomalySessions": anomaly_sessions,
        "sessionMeta": enriched_session_meta,
        "quality": quality,
        "finops": {
            "lastTurn": last_turn_json,
            "contextAlerts": context_alerts,
            "candidateModels": candidate_models,
            "efficiencyDiagnostics": efficiency_diagnostics
        }
    })
}

fn build_project_insights(
    records: &[UsageRecord],
    project_day_cost: &HashMap<String, HashMap<String, f64>>,
) -> Vec<Value> {
    struct PAcc {
        tokens: i64,
        requests: i64,
        sessions: BTreeSet<String>,
        models: BTreeSet<String>,
        last_day: String,
    }
    let mut map: HashMap<String, PAcc> = HashMap::new();
    for r in records {
        let pname = if r.project.is_empty() {
            "(未关联项目)".to_string()
        } else {
            r.project.clone()
        };
        let e = map.entry(pname).or_insert_with(|| PAcc {
            tokens: 0,
            requests: 0,
            sessions: BTreeSet::new(),
            models: BTreeSet::new(),
            last_day: String::new(),
        });
        e.tokens += r.input + r.output + r.cache_read + r.cache_write;
        e.requests += 1;
        if !r.session.is_empty() {
            e.sessions.insert(r.session.clone());
        }
        if !r.model.is_empty() {
            e.models.insert(r.model.clone());
        }
        if r.day > e.last_day {
            e.last_day = r.day.clone();
        }
    }
    let mut out: Vec<Value> = map
        .into_iter()
        .map(|(name, v)| {
            let cost: f64 = project_day_cost
                .get(&name)
                .map(|m| m.values().sum())
                .unwrap_or(0.0);
                json!({
                "name": name,
                "tokens": v.tokens,
                "requests": v.requests,
                "costCny": round2(cost),
                "sessions": v.sessions.len(),
                "models": v.models.len(),
                "lastDay": v.last_day
            })
        })
        .collect();
    out.sort_by(|a, b| {
        b.get("tokens")
            .and_then(|x| x.as_i64())
            .cmp(&a.get("tokens").and_then(|x| x.as_i64()))
    });
    out
}

fn build_anomaly_sessions(
    records: &[UsageRecord],
    cfg: &MonitorConfig,
    session_meta: &HashMap<String, SessionMetaEntry>,
) -> Vec<Value> {
    struct SAcc<'a> {
        total: i64,
        requests: i64,
        max_tokens: i64,
        max_model: String,
        turns: Vec<&'a UsageRecord>,
    }
    let mut map: HashMap<&str, SAcc> = HashMap::new();
    for r in records {
        if r.session.is_empty() {
            continue;
        }
        let tokens = r.input + r.output + r.cache_read + r.cache_write;
        let e = map.entry(r.session.as_str()).or_insert_with(|| SAcc {
            total: 0,
            requests: 0,
            max_tokens: 0,
            max_model: String::new(),
            turns: Vec::new(),
        });
        e.total += tokens;
        e.requests += 1;
        if tokens > e.max_tokens {
            e.max_tokens = tokens;
            e.max_model = r.model.clone();
        }
        e.turns.push(r);
    }

    let mut out: Vec<Value> = Vec::new();
    for (sess, mut e) in map {
        if e.requests <= 0 {
            continue;
        }
        e.turns.sort_by_key(|r| r.ts);
        let mut had_cached_turn = false;
        let mut cache_drop = false;
        for r in &e.turns {
            let g = get_record_group(cfg, &r.model);
            let supports_cache = g.track_cache && g.id != cfg.fallback_group.id;
            if !supports_cache {
                continue;
            }
            let tokens = r.input + r.output + r.cache_read + r.cache_write;
            if r.cache_read > 0 {
                had_cached_turn = true;
            } else if had_cached_turn && tokens >= 100_000 {
                cache_drop = true;
                break;
            }
        }
        let avg = e.total as f64 / e.requests as f64;
        let ratio = if avg > 0.0 { e.max_tokens as f64 / avg } else { 0.0 };
        let mut reasons = Vec::new();
        if ratio >= 3.0 && e.max_tokens >= 100_000 {
            reasons.push(format!("单次请求达到会话平均值的 {:.1} 倍", round1(ratio)));
        }
        if cache_drop {
            reasons.push("大上下文请求缓存突然失效".to_string());
        }
        if reasons.is_empty() {
            continue;
        }
        let sev = if ratio >= 4.0 || e.max_tokens >= 500_000 {
            "critical"
        } else {
            "warning"
        };
        let meta = session_meta.get(sess);
        let title = meta.map(|m| m.title.as_str()).unwrap_or("");
        let project = meta
            .map(|m| m.project.as_str())
            .filter(|p| !p.is_empty())
            .or_else(|| e.turns.last().map(|t| t.project.as_str()))
            .unwrap_or("");
        let tool = meta
            .map(|m| m.tool.as_str())
            .filter(|t| !t.is_empty())
            .or_else(|| e.turns.last().map(|t| t.tool.as_str()))
            .unwrap_or("");
        let last_active = meta.map(|m| m.last_active.as_str()).unwrap_or("");
        out.push(json!({
            "session": sess,
            "title": title,
            "project": project,
            "tool": tool,
            "lastActive": last_active,
            "requests": e.requests,
            "totalTokens": e.total,
            "maxTokens": e.max_tokens,
            "maxModel": e.max_model,
            "ratio": round1(ratio),
            "severity": sev,
            "reasons": reasons
        }));
    }
    out.sort_by(|a, b| {
        let sc_b = if b.get("severity").and_then(|x| x.as_str()) == Some("critical") { 1 } else { 0 };
        let sc_a = if a.get("severity").and_then(|x| x.as_str()) == Some("critical") { 1 } else { 0 };
        sc_b.cmp(&sc_a).then_with(|| {
            b.get("maxTokens")
                .and_then(|x| x.as_i64())
                .cmp(&a.get("maxTokens").and_then(|x| x.as_i64()))
        })
    });
    out.truncate(10);
    out
}

pub fn build_day_detail(
    cfg: &MonitorConfig,
    records: &[UsageRecord],
    date: &str,
    note: &str,
    first_cost_map: &HashMap<String, f64>,
) -> Value {
    let mut inp = 0i64;
    let mut outp = 0i64;
    let mut cr = 0i64;
    let mut cw = 0i64;
    let mut reqs = 0i64;
    let mut cost_cny = 0.0f64;
    let mut by_model: HashMap<String, (i64, i64, f64)> = HashMap::new();

    for r in records {
        if r.day != date {
            continue;
        }
        let tokens = r.input + r.output + r.cache_read + r.cache_write;
        inp += r.input;
        outp += r.output;
        cr += r.cache_read;
        cw += r.cache_write;
        reqs += 1;
        let g = get_record_group(cfg, &r.model);
        let mut cny = calculate_pricing(cfg, g, &r.model, r.ts, r.input, r.output, r.cache_read, r.cache_write).cny;
        if cfg.pricing_history_mode == "preserve-first" {
            let h = hash_record(r);
            if let Some(&saved) = first_cost_map.get(&h) {
                cny = saved;
            }
        }
        cost_cny += cny;
        let mk = if r.model.is_empty() { "(unknown)".into() } else { r.model.clone() };
        let e = by_model.entry(mk).or_insert((0, 0, 0.0));
        e.0 += tokens;
        e.1 += 1;
        e.2 += cny;
    }

    let mut models: Vec<Value> = by_model
        .into_iter()
        .map(|(m, (t, req, c))| json!({ "model": m, "tokens": t, "requests": req, "costCny": round2(c) }))
        .collect();
    models.sort_by(|a, b| {
        b.get("tokens")
            .and_then(|x| x.as_i64())
            .cmp(&a.get("tokens").and_then(|x| x.as_i64()))
    });

        json!({
        "ok": true,
        "date": date,
        "totals": {
            "input": inp,
            "output": outp,
            "cacheRead": cr,
            "cacheWrite": cw,
            "totalTokens": inp + outp + cr + cw,
            "requests": reqs,
            "costCny": round2(cost_cny)
        },
        "models": models,
        "note": note
    })
}

pub fn export_csv(snapshot: &Value, dimension: &str, redact: bool) -> String {
    let (field, header) = match dimension {
        "model" => ("byModel", "model"),
        "project" => ("byProject", "project"),
        "tool" => ("byTool", "tool"),
        _ => ("byDayAll", "date"),
    };
    let mut lines = vec![format!("{header},input,output,cacheRead,cacheWrite,totalTokens,requests,costCny")];
    if let Some(map) = snapshot.get(field).and_then(|x| x.as_object()) {
        let mut keys: Vec<&String> = map.keys().collect();
        keys.sort();
        for k in keys {
            let v = &map[k];
            let mut label = if redact && dimension == "project" && k != "(未关联项目)" {
                let mut h = Sha256::new();
                h.update(k.as_bytes());
                format!("project-{}", &hex::encode(h.finalize())[..16])
            } else {
                k.clone()
            };
            label = label.replace('"', "\"\"");
            if label.contains([',', '"', '\r', '\n']) {
                label = format!("\"{label}\"");
            }
            lines.push(format!(
                "{},{},{},{},{},{},{},{}",
                label,
                v.get("input").and_then(|x| x.as_i64()).unwrap_or(0),
                v.get("output").and_then(|x| x.as_i64()).unwrap_or(0),
                v.get("cacheRead").and_then(|x| x.as_i64()).unwrap_or(0),
                v.get("cacheWrite").and_then(|x| x.as_i64()).unwrap_or(0),
                v.get("totalTokens").and_then(|x| x.as_i64()).unwrap_or(0),
                v.get("requests").and_then(|x| x.as_i64()).unwrap_or(0),
                v.get("costCny").and_then(|x| x.as_f64()).unwrap_or(0.0),
            ));
        }
    }
    format!("\u{feff}{}\r\n", lines.join("\r\n"))
}

pub fn export_json(snapshot: &Value, redact: bool) -> String {
    if !redact {
        return serde_json::to_string_pretty(snapshot).unwrap_or_default();
    }
    let mut clone = snapshot.clone();
    let short_hash = |s: &str| -> String {
        let mut h = Sha256::new();
        h.update(s.as_bytes());
        hex::encode(h.finalize())[..16].to_string()
    };
    let redact_proj = |name: &str| -> String {
        if name == "(未关联项目)" || name.is_empty() {
            name.to_string()
        } else {
            format!("project-{}", short_hash(name))
        }
    };
    if let Some(obj) = clone.get_mut("byProject").and_then(|x| x.as_object_mut()) {
        let old = std::mem::take(obj);
        for (k, v) in old {
            obj.insert(redact_proj(&k), v);
        }
    }
    if let Some(arr) = clone.get_mut("projectInsights").and_then(|x| x.as_array_mut()) {
        for item in arr {
            if let Some(n) = item.get("name").and_then(|x| x.as_str()).map(|s| redact_proj(s)) {
                item["name"] = json!(n);
            }
        }
    }
    if let Some(pr) = clone.get_mut("periodReports").and_then(|x| x.as_object_mut()) {
        for (_wk, rep) in pr {
            if let Some(arr) = rep.get_mut("topProjects").and_then(|x| x.as_array_mut()) {
                for item in arr {
                    if let Some(n) = item.get("name").and_then(|x| x.as_str()).map(|s| redact_proj(s)) {
                        item["name"] = json!(n);
                    }
                }
            }
        }
    }
    if let Some(obj) = clone.get_mut("bySession").and_then(|x| x.as_object_mut()) {
        let old = std::mem::take(obj);
        for (k, v) in old {
            obj.insert(format!("session-{}", short_hash(&k)), v);
        }
    }
    if let Some(arr) = clone.get_mut("anomalySessions").and_then(|x| x.as_array_mut()) {
        for item in arr {
            if let Some(s) = item.get("session").and_then(|x| x.as_str()).map(|x| format!("session-{}", short_hash(x))) {
                item["session"] = json!(s);
            }
            if let Some(obj) = item.as_object_mut() {
                obj.insert("title".into(), json!(""));
            }
        }
    }
    if let Some(lt) = clone.pointer_mut("/finops/lastTurn") {
        if let Some(s) = lt.get("session").and_then(|x| x.as_str()).map(|x| format!("session-{}", short_hash(x))) {
            lt["session"] = json!(s);
        }
    }
    if let Some(arr) = clone.pointer_mut("/heatmap/days").and_then(|x| x.as_array_mut()) {
        for item in arr {
            if item.get("note").is_some() {
                item["note"] = json!("");
            }
        }
    }
    if let Some(o) = clone.as_object_mut() {
        o.insert("sessionMeta".into(), json!({}));
        o.insert("notes".into(), json!({}));
    }
    serde_json::to_string_pretty(&clone).unwrap_or_default()
}
