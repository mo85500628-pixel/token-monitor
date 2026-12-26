use crate::config::{ContextTier, MonitorConfig, MonitorGroup, PriceRate};
use chrono::{Datelike, TimeZone, Timelike, Utc, Weekday};

pub fn round_half_to_even(n: f64, digits: i32) -> f64 {
    if !n.is_finite() {
        return 0.0;
    }
    let factor = 10_f64.powi(digits);
    let scaled = n * factor;
    let floored = scaled.floor();
    let diff = scaled - floored;
    let eps = 1e-12;
    let rounded = if (diff - 0.5).abs() <= eps {
        if (floored as i64) % 2 == 0 {
            floored
        } else {
            floored + 1.0
        }
    } else {
        scaled.round()
    };
    rounded / factor
}

pub fn round1(n: f64) -> f64 {
    round_half_to_even(n, 1)
}
pub fn round2(n: f64) -> f64 {
    round_half_to_even(n, 2)
}
pub fn round4(n: f64) -> f64 {
    round_half_to_even(n, 4)
}

pub fn get_record_group<'a>(cfg: &'a MonitorConfig, model: &str) -> &'a MonitorGroup {
    let lower = model.to_lowercase();
    let mut best: Option<&'a MonitorGroup> = None;
    let mut best_len: isize = -1;
    for g in &cfg.groups {
        if !g.enabled {
            continue;
        }
        for pat in &g.match_patterns {
            let plen = pat.len() as isize;
            if plen > 0 && plen > best_len && lower.contains(&pat.to_lowercase()) {
                best = Some(g);
                best_len = plen;
            }
        }
    }
    best.unwrap_or(&cfg.fallback_group)
}

#[derive(Debug, Clone)]
pub enum ResolvedPrice<'a> {
    Fixed(&'a PriceRate),
    TimeOfDay,
}

pub fn get_group_price<'a>(group: &'a MonitorGroup, model: &str) -> Option<ResolvedPrice<'a>> {
    let lower = model.to_lowercase();
    let mut best: Option<&'a PriceRate> = None;
    let mut best_len: isize = -1;
    for entry in &group.pricing.models {
        let plen = entry.match_key.len() as isize;
        if plen > 0 && plen > best_len && lower.contains(&entry.match_key.to_lowercase()) {
            best = Some(entry);
            best_len = plen;
        }
    }
    if let Some(b) = best {
        return Some(ResolvedPrice::Fixed(b));
    }
    if let Some(ref def) = group.pricing.default_rate {
        return Some(ResolvedPrice::Fixed(def));
    }
    if group.pricing.peak.is_some() || group.pricing.offpeak.is_some() {
        return Some(ResolvedPrice::TimeOfDay);
    }
    None
}

pub fn select_rate<'a>(group: &'a MonitorGroup, resolved: &ResolvedPrice<'a>, ts_ms: i64) -> Option<&'a PriceRate> {
    match resolved {
        ResolvedPrice::Fixed(r) => Some(*r),
        ResolvedPrice::TimeOfDay => {
            let mut is_peak = true;
            if ts_ms > 0 {
                if let Some(dt) = Utc.timestamp_millis_opt(ts_ms).single() {
                    let wd = dt.weekday();
                    let is_weekday = wd != Weekday::Sat && wd != Weekday::Sun;
                    is_peak = false;
                    if !group.pricing.weekdays_only || is_weekday {
                        let h = dt.hour();
                        for &(start, end) in &group.pricing.peak_hours_utc {
                            if h >= start && h < end {
                                is_peak = true;
                                break;
                            }
                        }
                    }
                }
            }
            if is_peak {
                group.pricing.peak.as_ref().or(group.pricing.offpeak.as_ref())
            } else {
                group.pricing.offpeak.as_ref().or(group.pricing.peak.as_ref())
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct PricedRecord {
    pub cost: f64,
    pub cny: f64,
    pub current_cost_cny: f64,
    pub first_cost_cny: f64,
    pub priced: bool,
    pub cache_saving_cny: f64,
    /// `0` means standard base tier; `> 0` means context exceeded this threshold (e.g. `200_000`).
    pub tier_threshold: i64,
}

pub fn format_tier_label(threshold: i64) -> String {
    if threshold <= 0 {
        String::new()
    } else if threshold >= 1_000_000 {
        format!(">{}M", threshold / 1_000_000)
    } else if threshold >= 1_000 {
        format!(">{}K", threshold / 1_000)
    } else {
        format!(">{threshold}")
    }
}

fn pick_active_tier<'a>(rate: &'a PriceRate, context_tokens: i64) -> Option<&'a ContextTier> {
    if rate.tiers.is_empty() || context_tokens <= 0 {
        return None;
    }
    let mut best: Option<&'a ContextTier> = None;
    for t in &rate.tiers {
        if t.min_context_tokens > 0 && context_tokens > t.min_context_tokens {
            if best.map(|b| t.min_context_tokens > b.min_context_tokens).unwrap_or(true) {
                best = Some(t);
            }
        }
    }
    best
}

fn effective_cw_cost(
    cache_write: i64,
    cache_write_5m: i64,
    cache_write_1h: i64,
    rate_cw: f64,
    rate_cw_5m: f64,
    rate_cw_1h: f64,
) -> f64 {
    if cache_write_5m > 0 || cache_write_1h > 0 {
        let r5 = if rate_cw_5m > 0.0 { rate_cw_5m } else { rate_cw };
        let r1 = if rate_cw_1h > 0.0 {
            rate_cw_1h
        } else if rate_cw > 0.0 {
            rate_cw * 1.6
        } else {
            0.0
        };
        let rem = (cache_write - cache_write_5m - cache_write_1h).max(0);
        (cache_write_5m as f64 * r5) + (cache_write_1h as f64 * r1) + (rem as f64 * rate_cw)
    } else {
        cache_write as f64 * rate_cw
    }
}

fn effective_output_cost(output: i64, reasoning: i64, rate_out: f64, rate_reason: f64) -> f64 {
    if reasoning > 0 && rate_reason > 0.0 {
        let visible = (output - reasoning).max(0);
        (visible as f64 * rate_out) + (reasoning as f64 * rate_reason)
    } else {
        output as f64 * rate_out
    }
}

/// Full v4 pricing engine supporting:
/// - Tiered long-context pricing (`whole_turn` and `marginal` modes)
/// - 5-minute / 1-hour cache write sub-rates
/// - Reasoning/thinking token sub-rates
/// - Time-of-day peak/offpeak pricing
/// - Per-group balance calibration factor
#[allow(clippy::too_many_arguments)]
pub fn calculate_pricing_detailed(
    cfg: &MonitorConfig,
    group: &MonitorGroup,
    model: &str,
    ts_ms: i64,
    input: i64,
    output: i64,
    cache_read: i64,
    cache_write: i64,
    cache_write_5m: i64,
    cache_write_1h: i64,
    reasoning: i64,
) -> PricedRecord {
    let Some(resolved) = get_group_price(group, model) else {
        return PricedRecord {
            cost: 0.0,
            cny: 0.0,
            current_cost_cny: 0.0,
            first_cost_cny: 0.0,
            priced: false,
            cache_saving_cny: 0.0,
            tier_threshold: 0,
        };
    };
    let Some(rate) = select_rate(group, &resolved, ts_ms) else {
        return PricedRecord {
            cost: 0.0,
            cny: 0.0,
            current_cost_cny: 0.0,
            first_cost_cny: 0.0,
            priced: false,
            cache_saving_cny: 0.0,
            tier_threshold: 0,
        };
    };

    let ctx_tokens = input + cache_read + cache_write;
    let active_tier = pick_active_tier(rate, ctx_tokens);
    let tier_threshold = active_tier.map(|t| t.min_context_tokens).unwrap_or(0);

    let (eff_in_rate, raw_cost) = if let Some(tier) = active_tier {
        let t_in = if tier.input > 0.0 { tier.input } else { rate.input };
        let t_out = if tier.output > 0.0 { tier.output } else { rate.output };
        let t_cr = if tier.cache_read > 0.0 { tier.cache_read } else { rate.cache_read };
        let t_cw = if tier.cache_write > 0.0 { tier.cache_write } else { rate.cache_write };
        let t_cw5 = if tier.cache_write_5m > 0.0 { tier.cache_write_5m } else { rate.cache_write_5m };
        let t_cw1 = if tier.cache_write_1h > 0.0 { tier.cache_write_1h } else { rate.cache_write_1h };
        let t_rsn = if tier.reasoning > 0.0 { tier.reasoning } else { rate.reasoning };

        if tier.mode.eq_ignore_ascii_case("marginal") && ctx_tokens > 0 {
            let base_share = (tier.min_context_tokens as f64 / ctx_tokens as f64).clamp(0.0, 1.0);
            let over_share = 1.0 - base_share;
            let base_in_cost = (input as f64 * rate.input)
                + (cache_read as f64 * rate.cache_read)
                + effective_cw_cost(cache_write, cache_write_5m, cache_write_1h, rate.cache_write, rate.cache_write_5m, rate.cache_write_1h);
            let over_in_cost = (input as f64 * t_in)
                + (cache_read as f64 * t_cr)
                + effective_cw_cost(cache_write, cache_write_5m, cache_write_1h, t_cw, t_cw5, t_cw1);
            let out_cost = effective_output_cost(output, reasoning, t_out, t_rsn);
            let blended_in_rate = rate.input * base_share + t_in * over_share;
            (blended_in_rate, (base_in_cost * base_share + over_in_cost * over_share + out_cost) / 1e6)
        } else {
            // Default `whole_turn` (Anthropic / Gemini official behavior: entire turn uses high tier)
            let c = ((input as f64 * t_in)
                + effective_cw_cost(cache_write, cache_write_5m, cache_write_1h, t_cw, t_cw5, t_cw1)
                + (cache_read as f64 * t_cr)
                + effective_output_cost(output, reasoning, t_out, t_rsn))
                / 1e6;
            (t_in, c)
        }
    } else {
        let c = ((input as f64 * rate.input)
            + effective_cw_cost(cache_write, cache_write_5m, cache_write_1h, rate.cache_write, rate.cache_write_5m, rate.cache_write_1h)
            + (cache_read as f64 * rate.cache_read)
            + effective_output_cost(output, reasoning, rate.output, rate.reasoning))
            / 1e6;
        (rate.input, c)
    };

    let cal = if group.calibration_factor.is_finite() && group.calibration_factor > 0.0 {
        group.calibration_factor
    } else {
        1.0
    };
    let cost = raw_cost * cal;
    let cny = if group.currency == "USD" {
        cost * cfg.usd_to_cny
    } else {
        cost
    };
    let eff_cr_rate = active_tier
        .map(|t| if t.cache_read > 0.0 { t.cache_read } else { rate.cache_read })
        .unwrap_or(rate.cache_read);
    let mut cache_saving_cny = 0.0;
    if cache_read > 0 && eff_in_rate > eff_cr_rate {
        cache_saving_cny = ((cache_read as f64 * (eff_in_rate - eff_cr_rate)) / 1e6) * cal;
        if group.currency == "USD" {
            cache_saving_cny *= cfg.usd_to_cny;
        }
    }
    PricedRecord {
        cost,
        cny,
        current_cost_cny: cny,
        first_cost_cny: cny,
        priced: true,
        cache_saving_cny,
        tier_threshold,
    }
}

#[allow(clippy::too_many_arguments)]
pub fn calculate_pricing(
    cfg: &MonitorConfig,
    group: &MonitorGroup,
    model: &str,
    ts_ms: i64,
    input: i64,
    output: i64,
    cache_read: i64,
    cache_write: i64,
) -> PricedRecord {
    calculate_pricing_detailed(cfg, group, model, ts_ms, input, output, cache_read, cache_write, 0, 0, 0)
}
