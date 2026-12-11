use crate::config::{MonitorConfig, MonitorGroup, PriceRate};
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
}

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
    let Some(resolved) = get_group_price(group, model) else {
        return PricedRecord {
            cost: 0.0,
            cny: 0.0,
            current_cost_cny: 0.0,
            first_cost_cny: 0.0,
            priced: false,
            cache_saving_cny: 0.0,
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
        };
    };
    let cost = ((input as f64 * rate.input)
        + (cache_write as f64 * rate.cache_write)
        + (cache_read as f64 * rate.cache_read)
        + (output as f64 * rate.output))
        / 1e6;
    let cny = if group.currency == "USD" {
        cost * cfg.usd_to_cny
    } else {
        cost
    };
    let mut cache_saving_cny = 0.0;
    if cache_read > 0 && rate.input > rate.cache_read {
        cache_saving_cny = (cache_read as f64 * (rate.input - rate.cache_read)) / 1e6;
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
    }
}
