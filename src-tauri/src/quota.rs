use crate::config::{MonitorConfig, MonitorGroup, QuotaWindowDef};
use crate::pricing::{calculate_pricing, get_record_group, round1, round2};
use crate::sources::UsageRecord;
use chrono::{Datelike, Local, TimeZone};
use serde_json::{json, Value};
use std::collections::HashMap;

struct EventSample {
    ts: i64,
    tokens: i64,
    cost_cny: f64,
    cost_usd: f64,
}

fn format_ts_local(ts_ms: i64) -> String {
    Local
        .timestamp_millis_opt(ts_ms)
        .single()
        .map(|dt| dt.format("%H:%M").to_string())
        .unwrap_or_default()
}

fn format_eta_text(eta_mins: f64) -> String {
    if !eta_mins.is_finite() || eta_mins <= 0.0 {
        return "即将触顶".into();
    }
    let mins = eta_mins.round() as i64;
    if mins < 60 {
        format!("约 {mins} 分钟后触顶")
    } else if mins < 24 * 60 {
        let h = mins / 60;
        let m = mins % 60;
        if m == 0 {
            format!("约 {h} 小时后触顶")
        } else {
            format!("约 {h}h{m}m 后触顶")
        }
    } else {
        let d = mins / (24 * 60);
        format!("约 {d} 天后触顶")
    }
}

fn metric_value(ev: &EventSample, metric: &str) -> f64 {
    match metric {
        "requests" => 1.0,
        "cost_cny" => ev.cost_cny,
        "cost_usd" => ev.cost_usd,
        _ => ev.tokens as f64,
    }
}

fn effective_windows(g: &MonitorGroup) -> Vec<QuotaWindowDef> {
    let mut list = g.quota_windows.clone();
    let has_month = list.iter().any(|w| w.kind == "calendar_month");
    if !has_month && g.quota_monthly_tokens > 0 {
        list.push(QuotaWindowDef {
            id: format!("{}-monthly", g.id),
            label: "自然月额度".into(),
            kind: "calendar_month".into(),
            window_value: 1,
            metric: "tokens".into(),
            limit: g.quota_monthly_tokens as f64,
            warn_fraction: g.warn_fraction,
        });
    }
    list
}

/// Computes multi-dimensional rolling-window quotas (5h / 7d / monthly), burn-rate ETA countdowns,
/// rolling window release forecasts, subscription payback ROI, and channel switch recommendations.
pub fn compute_quota_engine(
    cfg: &MonitorConfig,
    records: &[UsageRecord],
    record_costs: &[(f64, f64)], // (cny, cache_saving_cny) aligned with records
    now_ms: i64,
) -> Value {
    let now_dt = Local
        .timestamp_millis_opt(now_ms)
        .single()
        .unwrap_or_else(Local::now);
    let month_start_ms = Local
        .with_ymd_and_hms(now_dt.year(), now_dt.month(), 1, 0, 0, 0)
        .single()
        .map(|d| d.timestamp_millis())
        .unwrap_or(0);

    let mut by_group: HashMap<String, Vec<EventSample>> = HashMap::new();
    for (idx, r) in records.iter().enumerate() {
        let g = get_record_group(cfg, &r.model);
        let cny = record_costs
            .get(idx)
            .map(|x| x.0)
            .unwrap_or_else(|| {
                calculate_pricing(cfg, g, &r.model, r.ts, r.input, r.output, r.cache_read, r.cache_write).cny
            });
        let usd = if cfg.usd_to_cny > 0.0 {
            cny / cfg.usd_to_cny
        } else {
            0.0
        };
        by_group.entry(g.id.clone()).or_default().push(EventSample {
            ts: r.ts,
            tokens: r.input + r.output + r.cache_read + r.cache_write,
            cost_cny: cny,
            cost_usd: usd,
        });
    }
    for list in by_group.values_mut() {
        list.sort_by_key(|e| e.ts);
    }

    let mut provider_windows: HashMap<String, Vec<Value>> = HashMap::new();
    let mut alerts: Vec<Value> = Vec::new();
    let mut headroom_candidates: Vec<(String, String, f64, f64)> = Vec::new(); // (id, label, min_free_pct, month_cny)
    let mut payback_cards: Vec<Value> = Vec::new();

    for g in &cfg.groups {
        if !g.enabled {
            continue;
        }
        let samples = by_group.get(&g.id).map(|v| v.as_slice()).unwrap_or(&[]);
        let windows = effective_windows(g);

        // Monthly value for subscription payback
        let month_cny: f64 = samples
            .iter()
            .filter(|e| e.ts >= month_start_ms)
            .map(|e| e.cost_cny)
            .sum();
        if g.member_fee_cny > 0.0 {
            let ratio = round2(month_cny / g.member_fee_cny);
            payback_cards.push(json!({
                "groupId": g.id,
                "label": g.label,
                "plan": g.plan,
                "memberFeeCny": round2(g.member_fee_cny),
                "equivalentValueCny": round2(month_cny),
                "paybackRatio": ratio,
                "netSavingsCny": round2(month_cny - g.member_fee_cny),
                "brokenEven": month_cny >= g.member_fee_cny
            }));
        }

        let mut evaluated_windows = Vec::new();
        let mut worst_used_pct = 0.0f64;

        for w in windows {
            if w.limit <= 0.0 {
                continue;
            }
            let (win_start_ms, window_ms, is_rolling) = match w.kind.as_str() {
                "rolling_hours" => {
                    let hrs = w.window_value.max(1);
                    let dur = hrs * 3_600_000;
                    (now_ms - dur, dur, true)
                }
                "rolling_days" => {
                    let days = w.window_value.max(1);
                    let dur = days * 86_400_000;
                    (now_ms - dur, dur, true)
                }
                _ => (month_start_ms, (now_ms - month_start_ms).max(3_600_000), false),
            };

            let in_window: Vec<&EventSample> = samples
                .iter()
                .filter(|e| e.ts >= win_start_ms && e.ts <= now_ms + 60_000)
                .collect();

            let used: f64 = in_window.iter().map(|e| metric_value(e, &w.metric)).sum();
            let remaining = (w.limit - used).max(0.0);
            let used_pct = round1((used / w.limit) * 100.0);
            if used_pct > worst_used_pct {
                worst_used_pct = used_pct;
            }

            // Blended burn rate (per hour): 60% weight on recent 30m + 40% weight on recent 2h
            let cut_30m = now_ms - 1_800_000;
            let cut_2h = now_ms - 7_200_000;
            let used_30m: f64 = in_window
                .iter()
                .filter(|e| e.ts >= cut_30m)
                .map(|e| metric_value(e, &w.metric))
                .sum();
            let used_2h: f64 = in_window
                .iter()
                .filter(|e| e.ts >= cut_2h)
                .map(|e| metric_value(e, &w.metric))
                .sum();
            let rate_30m_hr = used_30m * 2.0;
            let rate_2h_hr = used_2h / 2.0;
            let burn_rate_per_hour = if used_30m > 0.0 && used_2h > 0.0 {
                rate_30m_hr * 0.6 + rate_2h_hr * 0.4
            } else if used_2h > 0.0 {
                rate_2h_hr
            } else {
                0.0
            };

            let eta_minutes: Option<f64> = if remaining <= 0.0 {
                Some(0.0)
            } else if burn_rate_per_hour > 0.0 {
                let mins = (remaining / burn_rate_per_hour) * 60.0;
                if mins <= 7.0 * 24.0 * 60.0 {
                    Some(round1(mins))
                } else {
                    None
                }
            } else {
                None
            };
            let eta_at = eta_minutes.map(|m| format_ts_local(now_ms + (m * 60_000.0) as i64));
            let eta_text = eta_minutes.map(format_eta_text).unwrap_or_else(|| "当前空闲".into());

            // Rolling window next release forecast: aggregate earliest 30-min bucket inside window
            let (next_release_at, next_release_amount, next_release_pct) = if is_rolling {
                if let Some(first) = in_window.first() {
                    let bucket_end = first.ts + 1_800_000;
                    let rel_amt: f64 = in_window
                        .iter()
                        .filter(|e| e.ts <= bucket_end)
                        .map(|e| metric_value(e, &w.metric))
                        .sum();
                    let rel_ts = first.ts + window_ms;
                    (
                        Some(format_ts_local(rel_ts)),
                        round2(rel_amt),
                        round1((rel_amt / w.limit) * 100.0),
                    )
                } else {
                    (None, 0.0, 0.0)
                }
            } else {
                (None, 0.0, 0.0)
            };

            let warn_pct = (w.warn_fraction.clamp(0.1, 0.99)) * 100.0;
            let status = if used_pct >= 100.0 {
                "exceeded"
            } else if used_pct >= 90.0 || eta_minutes.map(|m| m <= 45.0).unwrap_or(false) {
                "critical"
            } else if used_pct >= warn_pct || eta_minutes.map(|m| m <= 120.0).unwrap_or(false) {
                "warn"
            } else {
                "ok"
            };

            let win_label = if w.label.is_empty() {
                match w.kind.as_str() {
                    "rolling_hours" => format!("{}h 滚动窗口", w.window_value.max(1)),
                    "rolling_days" => format!("{}天滚动限额", w.window_value.max(1)),
                    _ => "自然月额度".into(),
                }
            } else {
                w.label.clone()
            };

            let win_json = json!({
                "id": w.id,
                "label": win_label,
                "kind": w.kind,
                "windowValue": w.window_value,
                "metric": w.metric,
                "used": round2(used),
                "limit": round2(w.limit),
                "remaining": round2(remaining),
                "usedPercent": used_pct,
                "burnRatePerHour": round2(burn_rate_per_hour),
                "etaMinutes": eta_minutes,
                "etaAt": eta_at,
                "etaText": eta_text,
                "nextReleaseAt": next_release_at,
                "nextReleaseAmount": next_release_amount,
                "nextReleasePercent": next_release_pct,
                "status": status
            });

            if status == "exceeded" || status == "critical" || status == "warn" {
                alerts.push(json!({
                    "groupId": g.id,
                    "label": g.label,
                    "windowLabel": win_label,
                    "usedPercent": used_pct,
                    "etaMinutes": eta_minutes,
                    "etaText": eta_text,
                    "nextReleaseAt": next_release_at,
                    "nextReleasePercent": next_release_pct,
                    "status": status
                }));
            }
            evaluated_windows.push(win_json);
        }

        let free_pct = (100.0 - worst_used_pct).max(0.0);
        if free_pct >= 35.0 {
            headroom_candidates.push((g.id.clone(), g.label.clone(), round1(free_pct), round2(month_cny)));
        }
        if !evaluated_windows.is_empty() {
            provider_windows.insert(g.id.clone(), evaluated_windows);
        }
    }

    alerts.sort_by(|a, b| {
        let rank = |v: &Value| match v.get("status").and_then(|x| x.as_str()) {
            Some("exceeded") => 3,
            Some("critical") => 2,
            Some("warn") => 1,
            _ => 0,
        };
        rank(b).cmp(&rank(a)).then_with(|| {
            b.get("usedPercent")
                .and_then(|x| x.as_f64())
                .partial_cmp(&a.get("usedPercent").and_then(|x| x.as_f64()))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
    });

    headroom_candidates.sort_by(|a, b| {
        b.2.partial_cmp(&a.2)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.3.partial_cmp(&a.3).unwrap_or(std::cmp::Ordering::Equal))
    });

    let hot_ids: std::collections::HashSet<&str> = alerts
        .iter()
        .filter_map(|a| a.get("groupId").and_then(|x| x.as_str()))
        .collect();
    let recommended_channels: Vec<Value> = headroom_candidates
        .into_iter()
        .filter(|(id, _, _, _)| !hot_ids.contains(id.as_str()))
        .take(3)
        .map(|(id, label, free_pct, _)| {
            json!({
                "groupId": id,
                "label": label,
                "freePercent": free_pct
            })
        })
        .collect();

    json!({
        "byProvider": provider_windows,
        "alerts": alerts,
        "payback": payback_cards,
        "recommendedChannels": recommended_channels
    })
}
