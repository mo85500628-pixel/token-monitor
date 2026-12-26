use super::config::{sanitize_gateway_config, GatewayConfig, GatewayEvent};
use crate::config::MonitorConfig;
use crate::finops_shield::SessionPrefixState;
use crate::pricing::{calculate_pricing, get_record_group, round2};
use chrono::{Local, TimeZone};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};

pub(crate) const SESSION_TRACK_MAX: usize = 2000;
pub(crate) const GATEWAY_LOG_MAX_BYTES: u64 = 20 * 1024 * 1024;
pub(crate) const SEEN_REREAD_MAX: usize = 2048;

#[derive(Default)]
pub(crate) struct ChannelModelStats {
    pub requests: u64,
    pub success_count: u64,
    pub error_429_5xx_count: u64,
    pub ttft_samples: VecDeque<u64>,
    pub tps_samples: VecDeque<f64>,
    pub total_tokens: i64,
    pub total_cost_cny: f64,
}

#[derive(Default)]
pub(crate) struct GatewayRuntimeState {
    pub total_requests: u64,
    pub blocked_requests: u64,
    pub failover_count: u64,
    pub auto_routed_count: u64,
    pub budget_downgraded_count: u64,
    pub aux_routed_count: u64,
    pub estimated_savings_cny: f64,
    pub offload_count: u64,
    pub offload_replayed_count: u64,
    pub offload_reread_count: u64,
    pub offload_tokens_saved: i64,
    pub offload_fresh_tokens_saved: i64,
    pub offload_replay_tokens_saved: i64,
    pub offload_savings_cny: f64,
    pub offload_fresh_savings_cny: f64,
    pub offload_replay_savings_cny: f64,
    pub cache_stabilized_count: u64,
    pub tools_checked_count: u64,
    pub tools_stabilized_count: u64,
    pub anthropic_breakpoints_count: u64,
    pub cache_drift_count: u64,
    pub drift_system_count: u64,
    pub drift_tools_count: u64,
    pub drift_history_count: u64,
    pub seen_reread_call_ids: HashSet<String>,
    pub seen_reread_order: VecDeque<String>,
    pub prefix_tracker: HashMap<String, SessionPrefixState>,
    pub error_429_5xx_count: u64,
    pub total_cost_cny: f64,
    pub session_cost_cny: HashMap<String, f64>,
    pub daily_cost_cny: HashMap<String, f64>,
    pub recent_fingerprints: HashMap<String, VecDeque<(i64, String)>>,
    pub recent_events: VecDeque<GatewayEvent>,
    pub ttft_samples: VecDeque<u64>,
    pub tps_samples: VecDeque<f64>,
    pub channel_model_stats: HashMap<(String, String), ChannelModelStats>,
}

pub(crate) fn hydrate_today_state(app_dir: &Path) -> GatewayRuntimeState {
    let mut st = GatewayRuntimeState::default();
    let log_path = app_dir.join("data").join("gateway-events.jsonl");
    let today = Local::now().format("%Y-%m-%d").to_string();
    if let Ok(content) = fs::read_to_string(&log_path) {
        for line in content.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(ev) = serde_json::from_str::<GatewayEvent>(trimmed) {
                let ev_day = Local
                    .timestamp_millis_opt(ev.timestamp_ms)
                    .single()
                    .map(|dt| dt.format("%Y-%m-%d").to_string())
                    .unwrap_or_default();
                if ev_day == today {
                    apply_event_to_state(&mut st, &ev, &ev_day);
                }
            }
        }
    }
    st
}

pub(crate) fn estimate_cost_cny(
    mon_cfg: &Option<MonitorConfig>,
    model: &str,
    inp: i64,
    outp: i64,
    cr: i64,
    cw: i64,
    ts_ms: i64,
) -> f64 {
    let Some(cfg) = mon_cfg.as_ref() else {
        return 0.0;
    };
    let g = get_record_group(cfg, model);
    calculate_pricing(cfg, g, model, ts_ms, inp, outp, cr, cw).cny
}

pub(crate) fn apply_event_to_state(st: &mut GatewayRuntimeState, ev: &GatewayEvent, day: &str) {
    st.total_requests += 1;
    if ev.blocked {
        st.blocked_requests += 1;
    }
    if ev.failover_used {
        st.failover_count += 1;
    }
    if !ev.routed_from.is_empty() {
        st.auto_routed_count += 1;
        if ev.route_reason == "budget_downgrade" {
            st.budget_downgraded_count += 1;
        } else if ev.route_reason == "aux_intent" {
            st.aux_routed_count += 1;
        }
        st.estimated_savings_cny += ev.saved_cost_cny;
    }
    if ev.offload_replayed_count > 0 {
        st.offload_replayed_count += ev.offload_replayed_count as u64;
    }
    if ev.offload_reread_count > 0 {
        st.offload_reread_count += ev.offload_reread_count as u64;
    }
    if ev.tokens_saved_offload > 0 {
        let has_split = ev.offload_fresh_tokens_saved > 0
            || ev.offload_replay_tokens_saved > 0
            || ev.offload_fresh_savings_cny > 0.0
            || ev.offload_replay_savings_cny > 0.0;
        let (f_tok, r_tok, f_cny, r_cny) = if has_split {
            (
                ev.offload_fresh_tokens_saved,
                ev.offload_replay_tokens_saved,
                ev.offload_fresh_savings_cny,
                ev.offload_replay_savings_cny,
            )
        } else if ev.offload_replayed_count == 0 {
            (ev.tokens_saved_offload, 0, ev.offload_savings_cny, 0.0)
        } else {
            (0, ev.tokens_saved_offload, 0.0, ev.offload_savings_cny)
        };
        if f_tok > 0 || ev.offload_replayed_count == 0 {
            st.offload_count += 1;
        }
        st.offload_tokens_saved += ev.tokens_saved_offload;
        st.offload_fresh_tokens_saved += f_tok;
        st.offload_replay_tokens_saved += r_tok;
        st.offload_fresh_savings_cny += f_cny;
        st.offload_replay_savings_cny += r_cny;
        st.offload_savings_cny += ev.offload_savings_cny;
    }
    if ev.tools_checked {
        st.tools_checked_count += 1;
    }
    if ev.tools_stabilized {
        st.tools_stabilized_count += 1;
    }
    if ev.cache_breakpoints_injected > 0 {
        st.cache_stabilized_count += 1;
        if ev.protocol.eq_ignore_ascii_case("anthropic") {
            st.anthropic_breakpoints_count += ev.cache_breakpoints_injected as u64;
        }
    }
    if ev.cache_drift_detected {
        st.cache_drift_count += 1;
        if ev.cache_drift_reason.contains("system_prompt_changed") {
            st.drift_system_count += 1;
        }
        if ev.cache_drift_reason.contains("tools_schema_changed") {
            st.drift_tools_count += 1;
        }
        if ev.cache_drift_reason.contains("history_mutated") {
            st.drift_history_count += 1;
        }
    }
    if ev.status == 429 || ev.status >= 500 {
        st.error_429_5xx_count += 1;
    }
    st.total_cost_cny += ev.cost_cny;
    if st.session_cost_cny.len() >= SESSION_TRACK_MAX && !st.session_cost_cny.contains_key(&ev.session)
    {
        if let Some(k) = st.session_cost_cny.keys().next().cloned() {
            st.session_cost_cny.remove(&k);
        }
    }
    *st.session_cost_cny.entry(ev.session.clone()).or_insert(0.0) += ev.cost_cny;
    if st.daily_cost_cny.len() >= 90 && !st.daily_cost_cny.contains_key(day) {
        if let Some(oldest_day) = st.daily_cost_cny.keys().min().cloned() {
            st.daily_cost_cny.remove(&oldest_day);
        }
    }
    *st.daily_cost_cny.entry(day.to_string()).or_insert(0.0) += ev.cost_cny;
    if ev.ttft_ms > 0 && !ev.blocked {
        st.ttft_samples.push_back(ev.ttft_ms);
        if st.ttft_samples.len() > 200 {
            st.ttft_samples.pop_front();
        }
    }
    if ev.tps > 0.0 && !ev.blocked {
        st.tps_samples.push_back(ev.tps);
        if st.tps_samples.len() > 200 {
            st.tps_samples.pop_front();
        }
    }
    if !ev.blocked && ev.upstream != "circuit-breaker" {
        let key = (ev.upstream.clone(), ev.model.clone());
        let entry = st.channel_model_stats.entry(key).or_default();
        entry.requests += 1;
        if (200..300).contains(&ev.status) {
            entry.success_count += 1;
        }
        if ev.status == 429 || ev.status >= 500 {
            entry.error_429_5xx_count += 1;
        }
        if ev.ttft_ms > 0 {
            entry.ttft_samples.push_back(ev.ttft_ms);
            if entry.ttft_samples.len() > 100 {
                entry.ttft_samples.pop_front();
            }
        }
        if ev.tps > 0.0 {
            entry.tps_samples.push_back(ev.tps);
            if entry.tps_samples.len() > 100 {
                entry.tps_samples.pop_front();
            }
        }
        entry.total_tokens +=
            ev.input_tokens + ev.output_tokens + ev.cache_read_tokens + ev.cache_write_tokens;
        entry.total_cost_cny += ev.cost_cny;
    }
    st.recent_events.push_back(ev.clone());
    if st.recent_events.len() > 120 {
        st.recent_events.pop_front();
    }
}

pub(crate) fn record_event_and_persist(
    state: &Arc<Mutex<GatewayRuntimeState>>,
    log_path: &Path,
    ev: GatewayEvent,
) {
    let day = Local::now().format("%Y-%m-%d").to_string();
    if let Ok(mut st) = state.lock() {
        apply_event_to_state(&mut st, &ev, &day);
    }
    if !ev.blocked && (ev.input_tokens > 0 || ev.output_tokens > 0 || ev.cache_read_tokens > 0) {
        if let Some(parent) = log_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(meta) = fs::metadata(log_path) {
            if meta.len() >= GATEWAY_LOG_MAX_BYTES {
                let rotated = log_path.with_file_name("gateway-events.1.jsonl");
                let _ = fs::remove_file(&rotated);
                let _ = fs::rename(log_path, &rotated);
            }
        }
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(log_path) {
            if let Ok(line) = serde_json::to_string(&ev) {
                let _ = writeln!(f, "{line}");
            }
        }
    }
}

pub(crate) fn build_metrics_json(s: &GatewayRuntimeState) -> Value {
    let est_sav = round2(s.estimated_savings_cny);
    let off_sav = round2(s.offload_savings_cny);
    let reread_rate_pct = if s.offload_count > 0 {
        ((s.offload_reread_count as f64 / s.offload_count as f64) * 1000.0).round() / 10.0
    } else {
        0.0
    };
    json!({
        "totalRequests": s.total_requests,
        "blockedRequests": s.blocked_requests,
        "failoverCount": s.failover_count,
        "autoRoutedCount": s.auto_routed_count,
        "budgetDowngradedCount": s.budget_downgraded_count,
        "auxRoutedCount": s.aux_routed_count,
        "estimatedSavingsCny": est_sav,
        "offloadCount": s.offload_count,
        "offloadReplayedCount": s.offload_replayed_count,
        "offloadReReadCount": s.offload_reread_count,
        "offloadReReadRatePct": reread_rate_pct,
        "offloadTokensSaved": s.offload_tokens_saved,
        "offloadFreshTokensSaved": s.offload_fresh_tokens_saved,
        "offloadReplayTokensSaved": s.offload_replay_tokens_saved,
        "offloadSavingsCny": off_sav,
        "offloadFreshSavingsCny": round2(s.offload_fresh_savings_cny),
        "offloadReplaySavingsCny": round2(s.offload_replay_savings_cny),
        "cacheStabilizedCount": s.cache_stabilized_count,
        "toolsCheckedCount": s.tools_checked_count,
        "toolsStabilizedCount": s.tools_stabilized_count,
        "anthropicBreakpointsCount": s.anthropic_breakpoints_count,
        "cacheDriftCount": s.cache_drift_count,
        "driftSystemCount": s.drift_system_count,
        "driftToolsCount": s.drift_tools_count,
        "driftHistoryCount": s.drift_history_count,
        "totalCombinedSavingsCny": round2(est_sav + off_sav),
        "totalCostCny": round2(s.total_cost_cny),
    })
}

pub(crate) fn build_status_json(
    running: bool,
    display_addr: &str,
    cfg: &GatewayConfig,
    st: &GatewayRuntimeState,
) -> Value {
    let mut ttfts: Vec<u64> = st.ttft_samples.iter().copied().collect();
    ttfts.sort_unstable();
    let median_ttft = if ttfts.is_empty() {
        0
    } else {
        ttfts[ttfts.len() / 2]
    };
    let avg_tps = if st.tps_samples.is_empty() {
        0.0
    } else {
        let sum: f64 = st.tps_samples.iter().sum();
        (sum / st.tps_samples.len() as f64 * 10.0).round() / 10.0
    };
    let events: Vec<GatewayEvent> = st.recent_events.iter().rev().take(60).cloned().collect();
    let mut leaderboard: Vec<Value> = st
        .channel_model_stats
        .iter()
        .map(|((up, mdl), s)| {
            let mut st_ttfts: Vec<u64> = s.ttft_samples.iter().copied().collect();
            st_ttfts.sort_unstable();
            let med = if st_ttfts.is_empty() {
                0
            } else {
                st_ttfts[st_ttfts.len() / 2]
            };
            let p95 = if st_ttfts.is_empty() {
                0
            } else {
                let idx = ((st_ttfts.len() as f64 - 1.0) * 0.95).round() as usize;
                st_ttfts[idx.min(st_ttfts.len() - 1)]
            };
            let atps = if s.tps_samples.is_empty() {
                0.0
            } else {
                let sum: f64 = s.tps_samples.iter().sum();
                (sum / s.tps_samples.len() as f64 * 10.0).round() / 10.0
            };
            let reqs = s.requests.max(1) as f64;
            let succ_rate = ((s.success_count as f64 / reqs) * 1000.0).round() / 10.0;
            let err_rate = ((s.error_429_5xx_count as f64 / reqs) * 1000.0).round() / 10.0;
            json!({
                "upstream": up,
                "model": mdl,
                "requests": s.requests,
                "successRate": succ_rate,
                "error4295xxRate": err_rate,
                "medianTtftMs": med,
                "p95TtftMs": p95,
                "avgTps": atps,
                "totalTokens": s.total_tokens,
                "totalCostCny": round2(s.total_cost_cny),
            })
        })
        .collect();
    leaderboard.sort_by(|a, b| {
        let ra = a.get("requests").and_then(|x| x.as_u64()).unwrap_or(0);
        let rb = b.get("requests").and_then(|x| x.as_u64()).unwrap_or(0);
        rb.cmp(&ra)
    });

    let mut metrics = build_metrics_json(st);
    if let Some(m) = metrics.as_object_mut() {
        m.insert("error4295xxCount".into(), json!(st.error_429_5xx_count));
        m.insert("medianTtftMs".into(), json!(median_ttft));
        m.insert("avgTps".into(), json!(avg_tps));
    }

    let sanitized = sanitize_gateway_config(cfg);
    let require_local_auth = sanitized
        .get("requireLocalAuth")
        .cloned()
        .unwrap_or(json!(false));
    let has_local_auth_token = sanitized
        .get("hasLocalAuthToken")
        .cloned()
        .unwrap_or(json!(false));
    let local_auth_token_masked = sanitized
        .get("localAuthTokenMasked")
        .cloned()
        .unwrap_or(json!(""));

    json!({
        "running": running,
        "address": display_addr,
        "requireLocalAuth": require_local_auth,
        "hasLocalAuthToken": has_local_auth_token,
        "localAuthTokenMasked": local_auth_token_masked,
        "endpoints": {
            "openai": format!("http://{display_addr}/v1"),
            "anthropic": format!("http://{display_addr}"),
            "gemini": format!("http://{display_addr}/v1beta"),
            "health": format!("http://{display_addr}/_tm/health"),
        },
        "metrics": metrics,
        "config": sanitized,
        "leaderboard": leaderboard,
        "recentEvents": events,
    })
}
