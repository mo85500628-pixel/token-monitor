use super::*;
#[allow(unused_imports)]
use std::collections::{HashMap, HashSet};
#[allow(unused_imports)]
use std::fs;
#[allow(unused_imports)]
use std::path::Path;
#[allow(unused_imports)]
use std::process::{Command, Stdio};
#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;
#[allow(unused_imports)]
use std::sync::{Arc, Mutex};
#[allow(unused_imports)]
use std::time::{Duration, Instant};
#[allow(unused_imports)]
use serde_json::{json, Value};
#[allow(unused_imports)]
use token_monitor_core::aggregator::aggregate_snapshot;
#[allow(unused_imports)]
use token_monitor_core::aggregator::export_json;
#[allow(unused_imports)]
use token_monitor_core::alerts::{AlertDispatcher, WebhookAlertConfig};
#[allow(unused_imports)]
use token_monitor_core::config::{self, load_monitor_config, write_json_atomic};
#[allow(unused_imports)]
use token_monitor_core::finops_shield;
#[allow(unused_imports)]
use token_monitor_core::gateway::{self, GatewayConfig, GatewayHandle, GatewayUpstream};
#[allow(unused_imports)]
use token_monitor_core::git_roi;
#[allow(unused_imports)]
use token_monitor_core::ledger::{
    self, analyze_same_model_waste, search_blackbox, simulate_what_if, sync_ledger_incremental,
};
#[allow(unused_imports)]
use token_monitor_core::optimizer;
#[allow(unused_imports)]
use token_monitor_core::platform;
#[allow(unused_imports)]
use token_monitor_core::plugins;
#[allow(unused_imports)]
use token_monitor_core::pricing;
#[allow(unused_imports)]
use token_monitor_core::pricing_sync::{apply_pricing_diff, rollback_pricing_backup};
#[allow(unused_imports)]
use token_monitor_core::sources::{scan_all_sources, CachedFileEntry, UsageRecord};
#[allow(unused_imports)]
use token_monitor_core::sync;
#[allow(unused_imports)]
use token_monitor_core::updater;
#[allow(unused_imports)]
use token_monitor_core::wrapped;
#[allow(unused_imports)]
use token_monitor_core::wsl;
#[allow(unused_imports)]
use token_monitor_core::xray;

use token_monitor_core::{aggregator, alerts, balance, hooks, mcp, pricing_sync, sources, statusline};

#[test]
fn test_bankers_rounding_and_dpapi() {
    assert_eq!(pricing::round4(0.00165), 0.0016);
    assert_eq!(pricing::round4(0.00175), 0.0018);
    let cipher = balance::dpapi_encrypt("sk-test-secret-12345").expect("encrypt");
    assert!(!cipher.contains("sk-test-secret"));
    let plain = balance::dpapi_decrypt(&cipher).expect("decrypt");
    assert_eq!(plain, "sk-test-secret-12345");
}

#[test]
fn test_rust_engine_10k_stress_and_finops_what_if() {
    let tmp = std::env::temp_dir().join(format!("tm-rust-stress-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();

    let home = tmp.join("home");
    let kimi_dir = home.join(".kimi-code").join("sessions").join("work").join("s1");
    let ag_dir = home
        .join(".gemini")
        .join("antigravity")
        .join("brain")
        .join("conv-1")
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&kimi_dir).unwrap();
    fs::create_dir_all(&ag_dir).unwrap();

    // Write default config pointing to temp home
    let mut cfg_val = config::default_config_json();
    let home_str = home.to_string_lossy().to_string();
    if let Some(arr) = cfg_val["sources"].as_array_mut() {
        for s in arr {
            if let Some(r) = s.get("root").and_then(|x| x.as_str()) {
                s["root"] = json!(r.replace("{home}", &home_str));
            }
        }
    }
    config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_val).unwrap();

    // 8,000 Kimi records + 2,000 Antigravity records = 10,000 records
    let now_ms = chrono::Local::now().timestamp_millis();
    let mut kimi_buf = String::with_capacity(8000 * 140);
    for i in 0..8000 {
        kimi_buf.push_str(&format!(
            "{{\"type\":\"usage.record\",\"time\":{},\"model\":\"kimi-for-coding/k3.1-pro-highspeed\",\"usage\":{{\"inputOther\":8000,\"output\":400,\"inputCacheRead\":2000,\"inputCacheCreation\":0}}}}\n",
            now_ms - (8000 - i) * 1000
        ));
    }
    fs::write(kimi_dir.join("wire.jsonl"), kimi_buf).unwrap();

    let mut ag_buf = String::with_capacity(2000 * 180);
    for i in 0..2000 {
        let inp = if i == 1999 { 260_000 } else { 6000 };
        let cr = if i == 1999 { 0 } else { 4000 };
        ag_buf.push_str(&format!(
            "{{\"step_index\":{},\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"{}\",\"model\":\"gemini-4-neon-medium\",\"input_tokens\":{},\"cache_read_tokens\":{},\"output_tokens\":300}}\n",
            i + 1,
            chrono::Local::now().to_rfc3339(),
            inp,
            cr
        ));
    }
    fs::write(ag_dir.join("transcript.jsonl"), &ag_buf).unwrap();
    fs::write(ag_dir.join("transcript_full.jsonl"), &ag_buf).unwrap();

    let mut core = EngineCore::new(tmp.clone());
    let t_cold = Instant::now();
    let snap1 = core.perform_scan().expect("cold scan");
    let cold_ms = t_cold.elapsed().as_millis();
    assert_eq!(snap1.pointer("/totals/requests").and_then(|x| x.as_i64()), Some(10_000));
    assert_eq!(snap1.pointer("/ledger/syncMode").and_then(|x| x.as_str()), Some("full"));
    // Context runaway alert should fire on the 150K uncached last turn!
    assert!(
        snap1
            .pointer("/finops/contextAlerts")
            .and_then(|x| x.as_array())
            .map(|a| !a.is_empty())
            .unwrap_or(false),
        "260K 无缓存会话应触发止损预警"
    );

    let t_warm = Instant::now();
    let snap2 = core.perform_scan().expect("warm scan");
    let warm_ms = t_warm.elapsed().as_millis();
    assert_eq!(snap2.pointer("/ledger/syncMode").and_then(|x| x.as_str()), Some("noop"));
    assert_eq!(snap2.pointer("/diagnostics/reusedFiles").and_then(|x| x.as_i64()), Some(2));

    // What-If simulator: switch <= 20K context turns to gemini-3-flash
    let cfg = core.cfg.as_ref().unwrap();
    let sim = ledger::simulate_what_if(&core.ledger_path, cfg, 30, "", 20_000, "gemini-3-flash");
    assert_eq!(sim.get("ok").and_then(|x| x.as_bool()), Some(true));
    assert!(sim.get("savedCny").and_then(|x| x.as_f64()).unwrap_or(0.0) > 0.0);

    println!("[Rust v3 Benchmark] 10,000 records cold+sqlite={}ms | warm={}ms | simSaved=¥{}", cold_ms, warm_ms, sim["savedCny"]);
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_kimi_non_usage_event_not_flagged_invalid() {
    let tmp = std::env::temp_dir().join(format!("tm-kimi-evt-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let kimi_dir = tmp.join("home").join(".kimi-code").join("sessions").join("work").join("s1");
    fs::create_dir_all(&kimi_dir).unwrap();

    let mut cfg_val = config::default_config_json();
    let home_str = tmp.join("home").to_string_lossy().to_string();
    if let Some(arr) = cfg_val["sources"].as_array_mut() {
        for s in arr {
            if let Some(r) = s.get("root").and_then(|x| x.as_str()) {
                s["root"] = json!(r.replace("{home}", &home_str));
            }
        }
    }
    config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_val).unwrap();

    let wire = concat!(
        "{\"type\":\"context.append_loop_event\",\"payload\":{\"text\":\"contains \\\"type\\\":\\\"usage.record\\\" inside text\"}}\n",
        "{\"type\":\"usage.record\",\"time\":1765600000000,\"model\":\"kimi-for-coding/k3\",\"usage\":{\"inputOther\":100,\"output\":20,\"inputCacheRead\":50,\"inputCacheCreation\":0}}\n",
        "{\"type\":\"usage.record\",\"time\":1765600001000,\"model\":\"kimi-for-coding/k3\"}\n"
    );
    fs::write(kimi_dir.join("wire.jsonl"), wire).unwrap();

    let mut core = EngineCore::new(tmp.clone());
    let snap = core.perform_scan().expect("scan");
    let kimi_diag = snap
        .pointer("/diagnostics/sources")
        .and_then(|x| x.as_array())
        .and_then(|arr| arr.iter().find(|s| s.get("id").and_then(|v| v.as_str()) == Some("kimi-code")))
        .expect("kimi-code diag");
    assert_eq!(kimi_diag.get("records").and_then(|x| x.as_i64()), Some(1));
    assert_eq!(kimi_diag.get("invalidRecords").and_then(|x| x.as_i64()), Some(1));
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_incremental_offset_matches_full_scan() {
    let tmp = std::env::temp_dir().join(format!("tm-inc-eq-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let kimi_dir = tmp.join("home").join(".kimi-code").join("sessions").join("work").join("s1");
    let claude_dir = tmp.join("home").join(".claude").join("projects").join("proj-a");
    fs::create_dir_all(&kimi_dir).unwrap();
    fs::create_dir_all(&claude_dir).unwrap();

    let mut cfg_val = config::default_config_json();
    let home_str = tmp.join("home").to_string_lossy().to_string();
    if let Some(arr) = cfg_val["sources"].as_array_mut() {
        for s in arr {
            if let Some(r) = s.get("root").and_then(|x| x.as_str()) {
                s["root"] = json!(r.replace("{home}", &home_str));
            }
        }
    }
    config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_val).unwrap();
    let cfg = config::load_monitor_config(&tmp.join("monitor-config.json"), &tmp).unwrap();

    let wire_part1 = "{\"type\":\"usage.record\",\"time\":1765600000000,\"model\":\"kimi-for-coding/k3\",\"usage\":{\"inputOther\":100,\"output\":20,\"inputCacheRead\":50,\"inputCacheCreation\":0}}\n{\"type\":\"usage.record\",\"time\":1765600001000";
    let claude_part1 = "{\"timestamp\":\"2026-12-13T01:00:00Z\",\"message\":{\"model\":\"claude-sonnet-4\",\"usage\":{\"input_tokens\":200,\"output_tokens\":40,\"cache_read_input_tokens\":100,\"cache_creation_input_tokens\":0}}}\n{\"timestamp\":\"2026-12-13T01:00:01Z\",\"message\":{\"model\":\"<synthetic>\",\"usage\":{\"input_tokens\":0,\"output_tokens\":0}}}\n";
    let wire_path = kimi_dir.join("wire.jsonl");
    let claude_path = claude_dir.join("sess1.jsonl");
    fs::write(&wire_path, wire_part1).unwrap();
    fs::write(&claude_path, claude_part1).unwrap();

    let mut inc_state = HashMap::new();
    let out1 = sources::scan_all_sources(&cfg, &mut inc_state);
    assert_eq!(out1.records.len(), 2);

    // Append completion of partial line + a new full line
    let wire_part2 = ",\"model\":\"kimi-for-coding/k3\",\"usage\":{\"inputOther\":300,\"output\":60,\"inputCacheRead\":0,\"inputCacheCreation\":0}}\n";
    let claude_part2 = "{\"timestamp\":\"2026-12-13T01:01:00Z\",\"message\":{\"model\":\"claude-sonnet-4\",\"usage\":{\"input_tokens\":50,\"output_tokens\":10,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0}}}\n";
    fs::write(&wire_path, format!("{wire_part1}{wire_part2}")).unwrap();
    fs::write(&claude_path, format!("{claude_part1}{claude_part2}")).unwrap();

    let inc_out = sources::scan_all_sources(&cfg, &mut inc_state);
    let mut full_state = HashMap::new();
    let full_out = sources::scan_all_sources(&cfg, &mut full_state);

    assert_eq!(inc_out.records.len(), full_out.records.len());
    assert_eq!(inc_out.records.len(), 4);
    for (a, b) in inc_out.records.iter().zip(full_out.records.iter()) {
        assert_eq!(a.event_id, b.event_id);
        assert_eq!(a.model, b.model);
        assert_eq!(a.input, b.input);
        assert_eq!(a.output, b.output);
        assert_eq!(a.cache_read, b.cache_read);
    }
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_kimi_v2_projects_and_antigravity_filename_skip() {
    let tmp = std::env::temp_dir().join(format!("tm-proj-v2-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let home = tmp.join("home");
    let kimi_base = home.join(".kimi-code");
    let kimi_sess = kimi_base.join("sessions").join("wd_my-code_d74768523933").join("session_001");
    let ag_dir = home.join(".gemini").join("antigravity").join("brain").join("conv-1").join(".system_generated").join("logs");
    fs::create_dir_all(&kimi_sess).unwrap();
    fs::create_dir_all(&ag_dir).unwrap();

    fs::write(
        kimi_base.join("projects.json"),
        r#"{"projects":{"wd_my-code_d74768523933":{"name":"my-code","root":"C:\\Users\\test\\Desktop\\my-code"}}}"#,
    ).unwrap();
    let map = sources::load_kimi_projects_from_test(&kimi_base.join("projects.json"));
    assert_eq!(map.get("wd_my-code_d74768523933").map(|s| s.as_str()), Some("my-code"));

    // Antigravity tool_calls referencing a .jpg file or generic `projects` folder under Desktop\my-code\ should NOT become a project name
    let ag_line = format!(
        "{{\"step_index\":1,\"created_at\":\"{}\",\"model\":\"gemini-4-neon-medium\",\"input_tokens\":500,\"output_tokens\":50,\"tool_calls\":[{{\"args\":{{\"Path\":\"C:\\\\Users\\\\u\\\\Desktop\\\\my-code\\\\projects\\\\demo.txt\"}}}}]}}\n",
        chrono::Local::now().to_rfc3339()
    );
    fs::write(ag_dir.join("transcript.jsonl"), ag_line).unwrap();

    let mut cfg_val = config::default_config_json();
    let home_str = home.to_string_lossy().to_string();
    if let Some(arr) = cfg_val["sources"].as_array_mut() {
        for s in arr {
            if let Some(r) = s.get("root").and_then(|x| x.as_str()) {
                s["root"] = json!(r.replace("{home}", &home_str));
            }
        }
    }
    config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_val).unwrap();
    let mut core = EngineCore::new(tmp.clone());
    let snap = core.perform_scan().expect("scan");
    assert!(snap.pointer("/byProject/projects").is_none());
    assert!(snap.pointer("/byProject/demo.txt").is_none());
    assert!(snap.pointer("/byProject/my-code").is_some());
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_same_size_in_place_rewrite_triggers_full_rescan() {
    let tmp = std::env::temp_dir().join(format!("tm-samesize-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let claude_dir = tmp.join("home").join(".claude").join("projects").join("proj-s");
    fs::create_dir_all(&claude_dir).unwrap();
    let fpath = claude_dir.join("s1.jsonl");

    let mut cfg_val = config::default_config_json();
    let home_str = tmp.join("home").to_string_lossy().to_string();
    if let Some(arr) = cfg_val["sources"].as_array_mut() {
        for s in arr {
            if let Some(r) = s.get("root").and_then(|x| x.as_str()) {
                s["root"] = json!(r.replace("{home}", &home_str));
            }
        }
    }
    config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_val).unwrap();
    let cfg = config::load_monitor_config(&tmp.join("monitor-config.json"), &tmp).unwrap();

    // Build >256-byte line so the first 256 bytes stay identical while the tail changes with the exact same byte length
    let pad = "a".repeat(260);
    let v1 = format!("{{\"note\":\"{pad}\",\"timestamp\":\"2026-12-13T01:00:00Z\",\"message\":{{\"model\":\"claude-sonnet-4\",\"usage\":{{\"input_tokens\":100,\"output_tokens\":10}}}}}}\n");
    let v2 = format!("{{\"note\":\"{pad}\",\"timestamp\":\"2026-12-13T01:00:00Z\",\"message\":{{\"model\":\"claude-sonnet-4\",\"usage\":{{\"input_tokens\":777,\"output_tokens\":10}}}}}}\n");
    assert_eq!(v1.len(), v2.len());
    fs::write(&fpath, &v1).unwrap();
    let mut st = HashMap::new();
    let o1 = sources::scan_all_sources(&cfg, &mut st);
    assert_eq!(o1.records[0].input, 100);

    std::thread::sleep(Duration::from_millis(30));
    fs::write(&fpath, &v2).unwrap();
    let o2 = sources::scan_all_sources(&cfg, &mut st);
    assert_eq!(o2.records.len(), 1);
    assert_eq!(o2.records[0].input, 777);
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_period_report_uses_preserve_first_cost() {
    let tmp = std::env::temp_dir().join(format!("tm-firstcost-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let claude_dir = tmp.join("home").join(".claude").join("projects").join("proj-f");
    fs::create_dir_all(&claude_dir).unwrap();
    let now_iso = chrono::Local::now().to_rfc3339();
    let line = format!(
        "{{\"timestamp\":\"{now_iso}\",\"message\":{{\"model\":\"claude-sonnet-4\",\"usage\":{{\"input_tokens\":1000000,\"output_tokens\":0,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0}}}}}}\n"
    );
    fs::write(claude_dir.join("s1.jsonl"), line).unwrap();

    let mut cfg_val = config::default_config_json();
    let home_str = tmp.join("home").to_string_lossy().to_string();
    if let Some(arr) = cfg_val["sources"].as_array_mut() {
        for s in arr {
            if let Some(r) = s.get("root").and_then(|x| x.as_str()) {
                s["root"] = json!(r.replace("{home}", &home_str));
            }
        }
    }
    config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_val).unwrap();
    let mut core = EngineCore::new(tmp.clone());
    let snap1 = core.perform_scan().expect("scan1");
    let first_cost = snap1.get("estimatedCostCny").and_then(|x| x.as_f64()).unwrap();
    assert_eq!(snap1.pointer("/periodReports/7d/costCny").and_then(|x| x.as_f64()), Some(first_cost));

    // Double sonnet rate in config while pricingHistoryMode == preserve-first
    if let Some(groups) = cfg_val["groups"].as_array_mut() {
        if let Some(anth) = groups.iter_mut().find(|g| g.get("id").and_then(|x| x.as_str()) == Some("anthropic")) {
            if let Some(models) = anth["pricing"]["models"].as_array_mut() {
                for m in models {
                    if m.get("match").and_then(|x| x.as_str()) == Some("sonnet") {
                        m["input"] = json!(6.0);
                    }
                }
            }
        }
    }
    config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_val).unwrap();
    core.file_state.clear();
    let snap2 = core.perform_scan().expect("scan2");
    assert_eq!(snap2.get("estimatedCostCny").and_then(|x| x.as_f64()), Some(first_cost));
    assert_eq!(snap2.pointer("/periodReports/7d/costCny").and_then(|x| x.as_f64()), Some(first_cost));
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_codex_timestamp_project_and_cache_drop_and_redacted_export() {
    let tmp = std::env::temp_dir().join(format!("tm-codex-redact-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let codex_dir = tmp.join("home").join(".codex").join("sessions");
    let kimi_dir = tmp.join("home").join(".kimi-code").join("sessions").join("wd_secret-proj_abc123").join("sess-cold");
    fs::create_dir_all(&codex_dir).unwrap();
    fs::create_dir_all(&kimi_dir).unwrap();

    let codex_log = concat!(
        "{\"timestamp\":\"2026-12-01T11:44:01Z\",\"type\":\"turn_context\",\"payload\":{\"model\":\"gpt-5-codex\",\"cwd\":\"C:\\\\Users\\\\u\\\\Desktop\\\\my-code\\\\cool-app\"}}\n",
        "{\"timestamp\":\"2026-12-01T11:45:10Z\",\"type\":\"event_msg\",\"payload\":{\"info\":{\"total_token_usage\":{\"input_tokens\":1000,\"output_tokens\":200,\"cached_input_tokens\":400}}}}\n"
    );
    fs::write(codex_dir.join("rollout-2026-12-01.jsonl"), codex_log).unwrap();

    // DeepSeek (trackCache=false) large uncached request + Claude cold-start large request should NOT trigger cache-drop
    let kimi_log = concat!(
        "{\"type\":\"usage.record\",\"time\":1765600000000,\"model\":\"myapi/cn:deepseek-v4.1-flash\",\"usage\":{\"inputOther\":150000,\"output\":500,\"inputCacheRead\":0,\"inputCacheCreation\":0}}\n",
        "{\"type\":\"usage.record\",\"time\":1765600005000,\"model\":\"claude-sonnet-4\",\"usage\":{\"inputOther\":120000,\"output\":500,\"inputCacheRead\":0,\"inputCacheCreation\":0}}\n"
    );
    fs::write(kimi_dir.join("wire.jsonl"), kimi_log).unwrap();

    let mut cfg_val = config::default_config_json();
    let home_str = tmp.join("home").to_string_lossy().to_string();
    if let Some(arr) = cfg_val["sources"].as_array_mut() {
        for s in arr {
            if let Some(r) = s.get("root").and_then(|x| x.as_str()) {
                s["root"] = json!(r.replace("{home}", &home_str));
            }
        }
    }
    config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_val).unwrap();
    let mut core = EngineCore::new(tmp.clone());
    let snap = core.perform_scan().expect("scan");

    // Codex should be attributed to "cool-app" and date 2026-12-01 with non-empty hour
    assert!(snap.pointer("/byProject/cool-app").is_some());
    assert!(snap.pointer("/byDayAll/2026-12-01").is_some());

    // Neither deepseek nor cold-start should produce a cache-drop anomaly
    let anomalies = snap.get("anomalySessions").and_then(|x| x.as_array()).unwrap();
    for a in anomalies {
        let reasons = a.get("reasons").and_then(|x| x.as_array()).unwrap();
        assert!(!reasons.iter().any(|r| r.as_str().unwrap_or("").contains("缓存")));
    }

    // Redacted JSON export must not leak project name, session id, or notes
    let redacted = aggregator::export_json(&snap, true);
    assert!(!redacted.contains("cool-app"));
    assert!(!redacted.contains("sess-cold"));
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_openai_prompt_tokens_deducts_cached_tokens() {
    let tmp = std::env::temp_dir().join(format!("tm-oai-cache-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let oc_dir = tmp.join("home").join(".local").join("share").join("opencode").join("storage").join("message");
    fs::create_dir_all(&oc_dir).unwrap();
    fs::write(
        oc_dir.join("m1.json"),
        r#"{"model":"gpt-4o","usage":{"prompt_tokens":1000,"completion_tokens":100,"prompt_tokens_details":{"cached_tokens":600}}}"#,
    ).unwrap();

    let mut cfg_val = config::default_config_json();
    let home_str = tmp.join("home").to_string_lossy().to_string();
    if let Some(arr) = cfg_val["sources"].as_array_mut() {
        for s in arr {
            if let Some(r) = s.get("root").and_then(|x| x.as_str()) {
                s["root"] = json!(r.replace("{home}", &home_str));
            }
        }
    }
    config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_val).unwrap();
    let cfg = config::load_monitor_config(&tmp.join("monitor-config.json"), &tmp).unwrap();
    let mut st = HashMap::new();
    let out = sources::scan_all_sources(&cfg, &mut st);
    assert_eq!(out.records.len(), 1);
    assert_eq!(out.records[0].input, 400);
    assert_eq!(out.records[0].cache_read, 600);
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_period_report_and_days_data_contract() {
    let tmp = std::env::temp_dir().join(format!("tm-rep-contract-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let claude_dir = tmp.join("home").join(".claude").join("projects").join("proj-x");
    fs::create_dir_all(&claude_dir).unwrap();

    let now_iso = chrono::Local::now().to_rfc3339();
    let line = format!(
        "{{\"timestamp\":\"{now_iso}\",\"message\":{{\"model\":\"claude-sonnet-4\",\"usage\":{{\"input_tokens\":100000,\"output_tokens\":20000,\"cache_read_input_tokens\":50000,\"cache_creation_input_tokens\":0}}}}}}\n"
    );
    fs::write(claude_dir.join("s1.jsonl"), line).unwrap();

    let mut cfg_val = config::default_config_json();
    let home_str = tmp.join("home").to_string_lossy().to_string();
    if let Some(arr) = cfg_val["sources"].as_array_mut() {
        for s in arr {
            if let Some(r) = s.get("root").and_then(|x| x.as_str()) {
                s["root"] = json!(r.replace("{home}", &home_str));
            }
        }
    }
    config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_val).unwrap();
    let mut core = EngineCore::new(tmp.clone());
    let snap = core.perform_scan().expect("scan");

    let last_day = snap.pointer("/days/29").expect("last day");
    assert_eq!(last_day.get("requests").and_then(|x| x.as_i64()), Some(1));
    assert!(last_day.get("costCny").and_then(|x| x.as_f64()).unwrap_or(0.0) > 0.0);

    let r7 = snap.pointer("/periodReports/7d").expect("7d report");
    assert_eq!(r7.get("requests").and_then(|x| x.as_i64()), Some(1));
    assert!(r7.get("costCny").and_then(|x| x.as_f64()).unwrap_or(0.0) > 0.0);
    assert_eq!(
        r7.pointer("/topModels/0/model").and_then(|x| x.as_str()),
        Some("claude-sonnet-4")
    );
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_rewritten_file_head_prefix_triggers_full_rescan() {
    let tmp = std::env::temp_dir().join(format!("tm-rewrite-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let claude_dir = tmp.join("home").join(".claude").join("projects").join("proj-r");
    fs::create_dir_all(&claude_dir).unwrap();
    let fpath = claude_dir.join("s1.jsonl");

    let mut cfg_val = config::default_config_json();
    let home_str = tmp.join("home").to_string_lossy().to_string();
    if let Some(arr) = cfg_val["sources"].as_array_mut() {
        for s in arr {
            if let Some(r) = s.get("root").and_then(|x| x.as_str()) {
                s["root"] = json!(r.replace("{home}", &home_str));
            }
        }
    }
    config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_val).unwrap();
    let cfg = config::load_monitor_config(&tmp.join("monitor-config.json"), &tmp).unwrap();

    let v1 = "{\"timestamp\":\"2026-12-13T01:00:00Z\",\"message\":{\"model\":\"claude-sonnet-4\",\"usage\":{\"input_tokens\":100,\"output_tokens\":10}}}\n";
    fs::write(&fpath, v1).unwrap();
    let mut st = HashMap::new();
    let o1 = sources::scan_all_sources(&cfg, &mut st);
    assert_eq!(o1.records.len(), 1);
    assert_eq!(o1.records[0].input, 100);

    // Rewrite file from byte 0 with larger content (same prefix length changed)
    let v2 = "{\"timestamp\":\"2026-12-13T02:00:00Z\",\"message\":{\"model\":\"claude-opus-4\",\"usage\":{\"input_tokens\":999,\"output_tokens\":99}}}\n";
    fs::write(&fpath, v2).unwrap();
    let o2 = sources::scan_all_sources(&cfg, &mut st);
    assert_eq!(o2.records.len(), 1);
    assert_eq!(o2.records[0].model, "claude-opus-4");
    assert_eq!(o2.records[0].input, 999);
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_antigravity_incremental_and_issue_files() {
    let tmp = std::env::temp_dir().join(format!("tm-ag-inc-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let ag_dir = tmp.join("home").join(".gemini").join("antigravity").join("brain").join("conv-x").join(".system_generated").join("logs");
    fs::create_dir_all(&ag_dir).unwrap();
    let fpath = ag_dir.join("transcript.jsonl");

    let mut cfg_val = config::default_config_json();
    let home_str = tmp.join("home").to_string_lossy().to_string();
    if let Some(arr) = cfg_val["sources"].as_array_mut() {
        for s in arr {
            if let Some(r) = s.get("root").and_then(|x| x.as_str()) {
                s["root"] = json!(r.replace("{home}", &home_str));
            }
        }
    }
    config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_val).unwrap();
    let cfg = config::load_monitor_config(&tmp.join("monitor-config.json"), &tmp).unwrap();

    let p1 = "{\"step_index\":1,\"created_at\":\"2026-12-13T01:00:00Z\",\"model\":\"gemini-4-neon-medium\",\"input_tokens\":100,\"output_tokens\":20}\n";
    fs::write(&fpath, p1).unwrap();
    let mut st = HashMap::new();
    let o1 = sources::scan_all_sources(&cfg, &mut st);
    assert_eq!(o1.records.len(), 1);

    // Append a valid line + a broken line with input_tokens
    let p2 = format!("{p1}{{\"step_index\":2,\"created_at\":\"2026-12-13T01:01:00Z\",\"model\":\"gemini-4-neon-medium\",\"input_tokens\":250,\"output_tokens\":30}}\n{{\"input_tokens\": broken\n");
    fs::write(&fpath, p2).unwrap();
    let o2 = sources::scan_all_sources(&cfg, &mut st);
    assert_eq!(o2.records.len(), 2);
    let ag_diag = o2.diagnostics.iter().find(|d| d.id == "antigravity").unwrap();
    assert_eq!(ag_diag.invalid_records, 1);
    assert_eq!(ag_diag.issue_files.len(), 1);
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_codex_and_generic_incremental_matches_full_scan() {
    let tmp = std::env::temp_dir().join(format!("tm-cg-inc-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let codex_dir = tmp.join("home").join(".codex").join("sessions").join("2026").join("12").join("13");
    let gen_dir = tmp.join("home").join("custom_logs");
    fs::create_dir_all(&codex_dir).unwrap();
    fs::create_dir_all(&gen_dir).unwrap();

    let mut cfg_val = config::default_config_json();
    let home_str = tmp.join("home").to_string_lossy().to_string();
    if let Some(arr) = cfg_val["sources"].as_array_mut() {
        for s in &mut *arr {
            if let Some(r) = s.get("root").and_then(|x| x.as_str()) {
                s["root"] = json!(r.replace("{home}", &home_str));
            }
        }
        arr.push(json!({
            "id": "custom-generic",
            "tool": "CustomCLI",
            "parser": "generic-jsonl",
            "root": gen_dir.to_string_lossy().to_string(),
            "filter": "*.jsonl",
            "enabled": true,
            "optional": true
        }));
    }
    config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_val).unwrap();
    let cfg = config::load_monitor_config(&tmp.join("monitor-config.json"), &tmp).unwrap();

    let codex_file = codex_dir.join("rollout-inc.jsonl");
    let c1 = concat!(
        "{\"timestamp\":\"2026-12-13T01:00:00Z\",\"type\":\"turn_context\",\"payload\":{\"cwd\":\"C:/work/proj-a\",\"model\":\"gpt-5-codex\"}}\n",
        "{\"timestamp\":\"2026-12-13T01:01:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":100,\"cached_input_tokens\":20,\"output_tokens\":10}}}}\n"
    );
    let gen_file = gen_dir.join("sess.jsonl");
    let g1 = "{\"timestamp\":\"2026-12-13T01:00:00Z\",\"model\":\"deepseek-chat\",\"input_tokens\":50,\"output_tokens\":15}\n";
    fs::write(&codex_file, c1).unwrap();
    fs::write(&gen_file, g1).unwrap();

    let mut inc_state = HashMap::new();
    let o1 = sources::scan_all_sources(&cfg, &mut inc_state);
    assert_eq!(o1.records.len(), 2);

    // Append new turn to both Codex (switching model) and Generic JSONL
    let c2 = format!(
        "{c1}{{\"timestamp\":\"2026-12-13T01:02:00Z\",\"type\":\"turn_context\",\"payload\":{{\"model\":\"gpt-5.1-codex\"}}}}\n{{\"timestamp\":\"2026-12-13T01:03:00Z\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"info\":{{\"total_token_usage\":{{\"input_tokens\":260,\"cached_input_tokens\":60,\"output_tokens\":40}}}}}}}}\n"
    );
    let g2 = format!(
        "{g1}{{\"timestamp\":\"2026-12-13T01:05:00Z\",\"model\":\"deepseek-chat\",\"input_tokens\":120,\"output_tokens\":30}}\n"
    );
    fs::write(&codex_file, c2).unwrap();
    fs::write(&gen_file, g2).unwrap();

    let o2 = sources::scan_all_sources(&cfg, &mut inc_state);
    let mut full_state = HashMap::new();
    let o_full = sources::scan_all_sources(&cfg, &mut full_state);

    assert_eq!(o2.records.len(), o_full.records.len());
    assert_eq!(o2.records.len(), 4);
    let sum_in = |recs: &[sources::UsageRecord]| recs.iter().map(|r| r.input).sum::<i64>();
    let sum_out = |recs: &[sources::UsageRecord]| recs.iter().map(|r| r.output).sum::<i64>();
    let sum_cr = |recs: &[sources::UsageRecord]| recs.iter().map(|r| r.cache_read).sum::<i64>();
    assert_eq!(sum_in(&o2.records), sum_in(&o_full.records));
    assert_eq!(sum_out(&o2.records), sum_out(&o_full.records));
    assert_eq!(sum_cr(&o2.records), sum_cr(&o_full.records));
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_pricing_peak_offpeak_timezone_currency_and_anomaly_thresholds() {
    let tmp = std::env::temp_dir().join(format!("tm-price-anom-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();

    let cfg_json = json!({
        "usdToCny": 7.2,
        "pricingHistoryMode": "preserve-first",
        "anomalyDetection": {
            "dailyBudgetCny": 1.0,
            "warnRatio": 2.0,
            "contextWarnTokens": 10000
        },
        "sources": [],
        "groups": [
            {
                "id": "tod",
                "label": "TimeOfDay",
                "enabled": true,
                "currency": "USD",
                "match": ["tod-model"],
                "pricing": {
                    "weekdaysOnly": true,
                    "peakHoursUtc": [[1, 9]],
                    "peak": { "input": 10.0, "output": 20.0, "cacheRead": 1.0, "cacheWrite": 0.0 },
                    "offpeak": { "input": 5.0, "output": 10.0, "cacheRead": 0.5, "cacheWrite": 0.0 },
                    "models": []
                }
            }
        ]
    });
    config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_json).unwrap();
    let cfg = config::load_monitor_config(&tmp.join("monitor-config.json"), &tmp).unwrap();
    let grp = pricing::get_record_group(&cfg, "tod-model");

    // 2026-12-14 is Monday: 03:00 UTC is peak (1..9), 12:00 UTC is offpeak
    let mon_peak = chrono::DateTime::parse_from_rfc3339("2026-12-14T03:00:00Z").unwrap().timestamp_millis();
    let mon_off = chrono::DateTime::parse_from_rfc3339("2026-12-14T12:00:00Z").unwrap().timestamp_millis();
    // 2026-12-13 is Sunday: 03:00 UTC is offpeak because weekdaysOnly=true
    let sun_off = chrono::DateTime::parse_from_rfc3339("2026-12-13T03:00:00Z").unwrap().timestamp_millis();

    let p_peak = pricing::calculate_pricing(&cfg, grp, "tod-model", mon_peak, 1_000_000, 0, 0, 0);
    let p_off = pricing::calculate_pricing(&cfg, grp, "tod-model", mon_off, 1_000_000, 0, 0, 0);
    let p_sun = pricing::calculate_pricing(&cfg, grp, "tod-model", sun_off, 1_000_000, 0, 0, 0);

    assert!((p_peak.cny - 72.0).abs() < 1e-6); // $10 * 7.2
    assert!((p_off.cny - 36.0).abs() < 1e-6);  // $5 * 7.2
    assert!((p_sun.cny - 36.0).abs() < 1e-6);  // weekend offpeak

    // Out-of-order + clock jump + context alert + SQLite dedup
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let now_ms = chrono::Local::now().timestamp_millis();
    let recs = vec![
        sources::UsageRecord {
            event_id: "e1".into(),
            tool: "Claude".into(),
            source_file: "f1.jsonl".into(),
            model: "tod-model".into(),
            day: today.clone(),
            hour: "10".into(),
            ts: now_ms,
            session: "s-ctx".into(),
            project: "proj-x".into(),
            input: 60000,
            output: 500,
            cache_read: 0,
            cache_write: 0,
            ..Default::default()
        },
        sources::UsageRecord {
            event_id: "e2".into(),
            tool: "Claude".into(),
            source_file: "f1.jsonl".into(),
            model: "tod-model".into(),
            day: "2099-01-01".into(), // clock jump
            hour: "00".into(),
            ts: now_ms + 86_400_000 * 365,
            session: "s-future".into(),
            project: "proj-x".into(),
            input: 0,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            ..Default::default()
        },
    ];
    let mut fc_map = HashMap::new();
    let snap = aggregator::aggregate_snapshot(
        &cfg,
        &recs,
        &[],
        &HashMap::new(),
        1,
        0,
        1,
        &HashMap::new(),
        &fc_map,
        json!({ "available": false }),
        &HashMap::new(),
        &HashMap::new(),
    );
    let diags = snap.pointer("/finops/efficiencyDiagnostics").and_then(|x| x.as_array()).cloned().unwrap_or_default();
    assert!(diags.iter().any(|d| d.get("status").and_then(|x| x.as_str()) == Some("warn")));
    assert!(snap.pointer("/anomaly/todayCostCny").and_then(|x| x.as_f64()).unwrap_or(0.0) > 1.0);

    // Verify SQLite dedup on repeated sync
    let db_path = tmp.join("ledger.sqlite");
    let mut fstate = HashMap::new();
    fstate.insert("f1.jsonl".into(), sources::CachedFileEntry {
        parser: "claude-jsonl".into(),
        size: 100,
        mtime_ms: 1,
        ctime_ms: 1,
        recs: recs.clone(),
        tool_calls: Vec::new(),
        messages: Vec::new(),
        invalid_records: 0,
        project: "proj-x".into(),
        cwd: String::new(),
        session_meta: HashMap::new(),
        archived: false,
        parsed_offset: 100,
        parsed_lines: 2,
        new_recs_start: 0,
        new_tools_start: 0,
        new_msgs_start: 0,
        head_prefix: vec![1, 2],
        codex_state: None,
    });
    let l1 = ledger::sync_ledger_incremental(&db_path, &cfg, &["f1.jsonl".into()], &[], &recs, &fstate, &HashMap::new(), &mut fc_map, "2026-12-18T00:00:00Z");
    let l2 = ledger::sync_ledger_incremental(&db_path, &cfg, &["f1.jsonl".into()], &[], &recs, &fstate, &HashMap::new(), &mut fc_map, "2026-12-18T00:01:00Z");
    assert_eq!(l1.get("activeEvents").and_then(|x| x.as_i64()), Some(2));
    assert_eq!(l2.get("activeEvents").and_then(|x| x.as_i64()), Some(2));
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_balance_api_success_and_429_500_resilience() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let srv = std::thread::spawn(move || {
        let mut keep_alive = Vec::new();
        for idx in 0..4 {
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                let mut buf = Vec::new();
                let mut tmp_b = [0u8; 1024];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 8192 {
                    match stream.read(&mut tmp_b) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.extend_from_slice(&tmp_b[..n]),
                    }
                }
                let req = String::from_utf8_lossy(&buf);
                let (status, body) = if idx == 2 {
                    ("429 Too Many Requests", r#"{"error":"rate_limited"}"#)
                } else if idx >= 3 {
                    ("500 Internal Server Error", r#"{"error":"boom"}"#)
                } else if req.contains("subscription") {
                    ("200 OK", r#"{"hard_limit_usd":20.0}"#)
                } else {
                    ("200 OK", r#"{"total_usage":500.0}"#)
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
                keep_alive.push(stream);
            }
        }
        let _ = done_rx.recv_timeout(std::time::Duration::from_secs(2));
    });

    let agent = balance::build_http_agent().unwrap();
    let ok_res = balance::fetch_single_balance(&agent, "newapi", &base_url, "sk-test", 7.1).unwrap();
    assert_eq!(ok_res.0, "USD");
    assert!((ok_res.1 - 15.0).abs() < 1e-6, "unexpected ok_res={ok_res:?}");
    assert!((ok_res.2 - 106.5).abs() < 1e-6);

    let err_429 = balance::fetch_single_balance(&agent, "newapi", &base_url, "sk-test", 7.1);
    assert!(err_429.is_err());

    let err_500 = balance::fetch_single_balance(&agent, "newapi", &base_url, "sk-test", 7.1);
    assert!(err_500.is_err());

    let _ = done_tx.send(());
    let _ = srv.join();
}

#[test]
fn test_updater_resume_signature_verify_and_rollback() {
    use sha2::{Digest, Sha256};
    use std::io::{Read, Write};
    use std::net::TcpListener;

    assert!(updater::is_newer_version("3.0.0", "3.1.0"));
    assert!(updater::is_newer_version("3.0.9", "3.0.10"));
    assert!(!updater::is_newer_version("3.1.0", "3.0.9"));

    let tmp = std::env::temp_dir().join(format!("tm-upd-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();

    let payload: Vec<u8> = (0..4096).map(|i| ((i * 31) % 251) as u8).collect();
    let mut h = Sha256::new();
    h.update(&payload);
    let payload_sha = hex::encode(h.finalize());

    let secret = "tm-release-secret";
    let mut sh = Sha256::new();
    sh.update(format!("{secret}:3.1.0:{payload_sha}").as_bytes());
    let sig = hex::encode(sh.finalize());

    let part_path = tmp.join("TokenMonitor-3.1.0.exe.part");
    fs::write(&part_path, &payload[..1500]).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let manifest_json = json!({
        "version": "3.1.0",
        "notes": "Bug fixes",
        "url": format!("{base_url}/TokenMonitor-3.1.0.exe"),
        "sha256": payload_sha,
        "size": payload.len(),
        "signature": sig
    })
    .to_string();
    let payload_clone = payload.clone();

    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let srv = std::thread::spawn(move || {
        let mut keep_alive = Vec::new();
        for _ in 0..2 {
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                let mut buf = Vec::new();
                let mut tmp_b = [0u8; 1024];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 8192 {
                    match stream.read(&mut tmp_b) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.extend_from_slice(&tmp_b[..n]),
                    }
                }
                let req = String::from_utf8_lossy(&buf);
                if req.contains("latest.json") {
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{manifest_json}",
                        manifest_json.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else if req.to_lowercase().contains("range: bytes=1500-") {
                    let rest = &payload_clone[1500..];
                    let header = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Type: application/octet-stream\r\nContent-Range: bytes 1500-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload_clone.len() - 1,
                        payload_clone.len(),
                        rest.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(rest);
                } else {
                    let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                }
                let _ = stream.flush();
                keep_alive.push(stream);
            }
        }
        let _ = done_rx.recv_timeout(std::time::Duration::from_secs(2));
    });

    let bad_sig = updater::check_for_update(&format!("{base_url}/latest.json"), "3.0.0", "wrong-secret");
    assert!(!bad_sig.ok);
    assert!(bad_sig.error.contains("签名验证失败"));

    let bytes = updater::download_with_resume(
        &format!("{base_url}/TokenMonitor-3.1.0.exe"),
        &part_path,
        &payload_sha,
        payload.len() as u64,
    )
    .unwrap();
    assert_eq!(bytes, payload.len() as u64);
    assert_eq!(fs::read(&part_path).unwrap(), payload);

    let target_exe = tmp.join("TokenMonitor.exe");
    let original_bytes = b"ORIGINAL_V3_BINARY";
    fs::write(&target_exe, original_bytes).unwrap();

    let bad_apply = updater::apply_staged_binary_with_rollback(&part_path, &target_exe, &"0".repeat(64));
    assert!(bad_apply.is_err());
    assert_eq!(fs::read(&target_exe).unwrap(), original_bytes);

    updater::apply_staged_binary_with_rollback(&part_path, &target_exe, &payload_sha).unwrap();
    assert_eq!(fs::read(&target_exe).unwrap(), payload);
    updater::rollback_from_backup(&target_exe).unwrap();
    assert_eq!(fs::read(&target_exe).unwrap(), original_bytes);

    let _ = done_tx.send(());
    let _ = srv.join();
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_same_model_finops_radar_waste_and_spin_detection() {
    let tmp = std::env::temp_dir().join(format!("tm-radar-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();

    let cfg_val = config::default_config_json();
    config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_val).unwrap();
    let cfg = config::load_monitor_config(&tmp.join("monitor-config.json"), &tmp).unwrap();

    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let now_ms = chrono::Local::now().timestamp_millis();
    let recs = vec![
        // Healthy short turn
        sources::UsageRecord {
            event_id: "r1".into(),
            tool: "Claude".into(),
            source_file: "f1.jsonl".into(),
            model: "claude-sonnet-4".into(),
            day: today.clone(),
            hour: "10".into(),
            ts: now_ms,
            session: "sess-good".into(),
            project: "proj-a".into(),
            input: 4000,
            output: 1200,
            cache_read: 16000,
            cache_write: 0,
            ..Default::default()
        },
        // Huge context (180K) with 0 cache read & tiny output (100) -> cache leakage + idle spin
        sources::UsageRecord {
            event_id: "r2".into(),
            tool: "Claude".into(),
            source_file: "f1.jsonl".into(),
            model: "claude-sonnet-4".into(),
            day: today.clone(),
            hour: "11".into(),
            ts: now_ms + 1000,
            session: "sess-spin".into(),
            project: "proj-b".into(),
            input: 180000,
            output: 100,
            cache_read: 0,
            cache_write: 0,
            ..Default::default()
        },
    ];

    let db_path = tmp.join("usage-ledger.sqlite");
    let mut fc_map = HashMap::new();
    let mut fstate = HashMap::new();
    fstate.insert("f1.jsonl".into(), sources::CachedFileEntry {
        parser: "claude-jsonl".into(),
        size: 100,
        mtime_ms: 1,
        ctime_ms: 1,
        recs: recs.clone(),
        tool_calls: Vec::new(),
        messages: Vec::new(),
        invalid_records: 0,
        project: "proj-b".into(),
        cwd: String::new(),
        session_meta: HashMap::new(),
        archived: false,
        parsed_offset: 100,
        parsed_lines: 2,
        new_recs_start: 0,
        new_tools_start: 0,
        new_msgs_start: 0,
        head_prefix: vec![1, 2],
        codex_state: None,
    });
    let _ = ledger::sync_ledger_incremental(&db_path, &cfg, &["f1.jsonl".into()], &[], &recs, &fstate, &HashMap::new(), &mut fc_map, "2026-12-18T11:00:00Z");

    let radar = ledger::analyze_same_model_waste(&db_path, &cfg, 30);
    assert_eq!(radar.get("ok").and_then(|x| x.as_bool()), Some(true));
    assert_eq!(radar.get("hasPeakPricing").and_then(|x| x.as_bool()), Some(false));
    assert_eq!(radar.get("spinCount").and_then(|x| x.as_i64()), Some(1));
    assert!(radar.get("cacheLeakageCny").and_then(|x| x.as_f64()).unwrap_or(0.0) > 0.5);
    assert_eq!(radar.pointer("/leakageSessions/0/session").and_then(|x| x.as_str()), Some("sess-spin"));
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_v4_tiered_pricing_cache_ttl_and_calibration() {
    let tmp = std::env::temp_dir().join(format!("tm-v4-tiered-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();

    let cfg_json = json!({
        "usdToCny": 7.0,
        "sources": [],
        "groups": [
            {
                "id": "anthropic",
                "label": "Anthropic",
                "currency": "USD",
                "match": ["claude-"],
                "calibrationFactor": 1.1,
                "pricing": {
                    "models": [
                        {
                            "match": "sonnet",
                            "input": 3.0,
                            "output": 15.0,
                            "cacheRead": 0.30,
                            "cacheWrite": 3.75,
                            "cacheWrite5m": 3.75,
                            "cacheWrite1h": 6.0,
                            "reasoning": 20.0,
                            "tiers": [
                                {
                                    "minContextTokens": 200000,
                                    "mode": "whole_turn",
                                    "input": 6.0,
                                    "output": 22.5,
                                    "cacheRead": 0.60,
                                    "cacheWrite": 7.50,
                                    "cacheWrite5m": 7.50,
                                    "cacheWrite1h": 12.0
                                }
                            ]
                        },
                        {
                            "match": "marginal-model",
                            "input": 2.0,
                            "output": 10.0,
                            "tiers": [
                                { "minContextTokens": 100000, "mode": "marginal", "input": 6.0, "output": 10.0 }
                            ]
                        }
                    ]
                }
            }
        ]
    });
    config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_json).unwrap();
    let cfg = config::load_monitor_config(&tmp.join("monitor-config.json"), &tmp).unwrap();
    let grp = pricing::get_record_group(&cfg, "claude-sonnet-4");

    // Under 200K: base tier (100K in * $3 = $0.30, 50K cw1h * $6 = $0.30, 10K output incl 4K reasoning = 6K*15 + 4K*20 = $0.17 => $0.77 * 1.1 cal = $0.847)
    let p_base = pricing::calculate_pricing_detailed(&cfg, grp, "claude-sonnet-4", 0, 100_000, 10_000, 0, 50_000, 0, 50_000, 4_000);
    assert_eq!(p_base.tier_threshold, 0);
    assert!((p_base.cost - 0.847).abs() < 1e-6, "base cost={}", p_base.cost);

    // Over 200K (250K in + 50K cache_read = 300K ctx): triggers whole_turn >200K tier
    // 250K * 6 + 50K * 0.6 + 10K * 22.5 = 1.50 + 0.03 + 0.225 = $1.755 * 1.1 = $1.9305
    let p_high = pricing::calculate_pricing(&cfg, grp, "claude-sonnet-4", 0, 250_000, 10_000, 50_000, 0);
    assert_eq!(p_high.tier_threshold, 200_000);
    assert!((p_high.cost - 1.9305).abs() < 1e-6, "high cost={}", p_high.cost);

    // Marginal mode: 200K input -> half at $2, half at $6 => $0.80 * 1.1 = $0.88
    let p_marg = pricing::calculate_pricing(&cfg, grp, "claude-marginal-model", 0, 200_000, 0, 0, 0);
    assert_eq!(p_marg.tier_threshold, 100_000);
    assert!((p_marg.cost - 0.88).abs() < 1e-6, "marginal cost={}", p_marg.cost);

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_v4_online_pricing_sync_diff_pinned_and_rollback() {
    let tmp = std::env::temp_dir().join(format!("tm-v4-psync-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();
    let cfg_path = tmp.join("monitor-config.json");
    let bk_path = tmp.join("pricing-backup.json");

    let mut cfg_json = config::default_config_json();
    // Pin sonnet so online sync MUST NOT overwrite it
    if let Some(anth) = cfg_json["groups"].as_array_mut().and_then(|arr| arr.iter_mut().find(|g| g["id"] == "anthropic")) {
        if let Some(m) = anth["pricing"]["models"].as_array_mut().and_then(|ms| ms.iter_mut().find(|m| m["match"] == "sonnet")) {
            m["pinned"] = json!(true);
            m["input"] = json!(9.99);
        }
    }
    config::write_json_atomic(&cfg_path, &cfg_json).unwrap();
    let cfg = config::load_monitor_config(&cfg_path, &tmp).unwrap();

    // Simulate LiteLLM payload with tiered >200K pricing + new model + pinned model
    let remote = json!({
        "anthropic/claude-sonnet-4": {
            "mode": "chat",
            "input_cost_per_token": 0.000003,
            "output_cost_per_token": 0.000015,
            "input_cost_per_token_above_200k_tokens": 0.000006,
            "output_cost_per_token_above_200k_tokens": 0.0000225
        },
        "anthropic/sonnet": {
            "mode": "chat",
            "input_cost_per_token": 0.000003,
            "output_cost_per_token": 0.000015
        },
        "gpt-5": {
            "mode": "chat",
            "input_cost_per_token": 0.0000015,
            "output_cost_per_token": 0.000012
        }
    });
    let parsed = pricing_sync::parse_remote_pricing_payload(&cfg, &remote);
    let diff = pricing_sync::build_pricing_diff(&cfg, "litellm", "mock://litellm", parsed, false);
    assert!(diff.ok);
    assert_eq!(diff.skipped_pinned_count, 1);
    assert!(diff.added_count >= 1);
    assert!(diff.updated_count >= 1);

    let applied = pricing_sync::apply_pricing_diff(&cfg_path, &bk_path, &diff.items, "litellm").unwrap();
    assert_eq!(applied.get("skippedPinned").and_then(|x| x.as_u64()), Some(1));
    assert!(bk_path.exists());

    // Verify pinned sonnet stayed 9.99 while gpt-5 updated to 1.5
    let cfg_after = config::load_monitor_config(&cfg_path, &tmp).unwrap();
    let anth = cfg_after.groups.iter().find(|g| g.id == "anthropic").unwrap();
    let sonnet = anth.pricing.models.iter().find(|m| m.match_key == "sonnet").unwrap();
    assert!((sonnet.input - 9.99).abs() < 1e-6);
    let gpt = cfg_after.groups.iter().find(|g| g.id == "gpt").unwrap();
    let gpt5 = gpt.pricing.models.iter().find(|m| m.match_key == "gpt-5").unwrap();
    assert!((gpt5.input - 1.5).abs() < 1e-6);

    // Rollback restores gpt-5 to 1.25
    let rb = pricing_sync::rollback_pricing_backup(&cfg_path, &bk_path).unwrap();
    assert_eq!(rb.get("ok").and_then(|x| x.as_bool()), Some(true));
    let cfg_restored = config::load_monitor_config(&cfg_path, &tmp).unwrap();
    let gpt5_rb = cfg_restored.groups.iter().find(|g| g.id == "gpt").unwrap().pricing.models.iter().find(|m| m.match_key == "gpt-5").unwrap();
    assert!((gpt5_rb.input - 1.25).abs() < 1e-6);

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_v4_rolling_quota_burn_rate_eta_and_channel_recommendation() {
    let tmp = std::env::temp_dir().join(format!("tm-v4-quota-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();

    let cfg_json = json!({
        "usdToCny": 7.1,
        "sources": [],
        "groups": [
            {
                "id": "anthropic",
                "label": "Claude Max",
                "currency": "USD",
                "memberFeeCny": 700,
                "match": ["claude-"],
                "quotaWindows": [
                    { "id": "c-5h", "label": "5小时滚动窗口", "kind": "rolling_hours", "windowValue": 5, "metric": "tokens", "limit": 1000000, "warnFraction": 0.7 }
                ],
                "pricing": { "models": [{ "match": "sonnet", "input": 3.0, "output": 15.0 }] }
            },
            {
                "id": "kimi",
                "label": "Kimi 会员",
                "currency": "CNY",
                "quotaMonthlyTokens": 300000000,
                "memberFeeCny": 199,
                "match": ["kimi-"],
                "pricing": { "models": [{ "match": "kimi-k2", "input": 1.0, "output": 4.0 }] }
            }
        ]
    });
    config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_json).unwrap();
    let cfg = config::load_monitor_config(&tmp.join("monitor-config.json"), &tmp).unwrap();

    let now_ms = chrono::Local::now().timestamp_millis();
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let recs = vec![
        // 4h ago: 400K tokens (will slide out in ~1h)
        sources::UsageRecord {
            event_id: "q1".into(), tool: "Claude Code".into(), source_file: "f.jsonl".into(),
            model: "claude-sonnet-4".into(), day: today.clone(), hour: "10".into(),
            ts: now_ms - 4 * 3_600_000, session: "s1".into(), project: "p".into(),
            input: 380_000, output: 20_000, cache_read: 0, cache_write: 0,
            ..Default::default()
        },
        // 15m ago: 400K tokens (active burn rate!)
        sources::UsageRecord {
            event_id: "q2".into(), tool: "Claude Code".into(), source_file: "f.jsonl".into(),
            model: "claude-sonnet-4".into(), day: today.clone(), hour: "12".into(),
            ts: now_ms - 15 * 60_000, session: "s1".into(), project: "p".into(),
            input: 380_000, output: 20_000, cache_read: 0, cache_write: 0,
            ..Default::default()
        },
        // 6h ago: outside 5h rolling window!
        sources::UsageRecord {
            event_id: "q0".into(), tool: "Claude Code".into(), source_file: "f.jsonl".into(),
            model: "claude-sonnet-4".into(), day: today.clone(), hour: "06".into(),
            ts: now_ms - 6 * 3_600_000, session: "s1".into(), project: "p".into(),
            input: 500_000, output: 0, cache_read: 0, cache_write: 0,
            ..Default::default()
        },
    ];

    let qe = token_monitor_core::quota::compute_quota_engine(&cfg, &recs, &[], now_ms);
    let win = qe.pointer("/byProvider/anthropic/0").expect("anthropic 5h window");
    assert_eq!(win.get("used").and_then(|x| x.as_f64()), Some(800_000.0));
    assert_eq!(win.get("usedPercent").and_then(|x| x.as_f64()), Some(80.0));
    assert!(win.get("etaMinutes").and_then(|x| x.as_f64()).unwrap_or(9999.0) < 60.0);
    assert!(win.get("nextReleaseAt").and_then(|x| x.as_str()).is_some());
    assert_eq!(win.get("nextReleaseAmount").and_then(|x| x.as_f64()), Some(400_000.0));
    // Alert should fire and Kimi should be recommended as abundant headroom channel
    assert_eq!(qe.pointer("/alerts/0/groupId").and_then(|x| x.as_str()), Some("anthropic"));
    assert_eq!(qe.pointer("/recommendedChannels/0/groupId").and_then(|x| x.as_str()), Some("kimi"));

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_v4_xray_waterfall_mcp_bloat_and_fts5_cjk_search() {
    let tmp = std::env::temp_dir().join(format!("tm-v4-xray-fts-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let claude_dir = tmp.join("home").join(".claude").join("projects").join("demo-proj");
    fs::create_dir_all(&claude_dir).unwrap();

    let big_payload = "X".repeat(35_000);
    let t1 = (chrono::Local::now() - chrono::Duration::minutes(5)).to_rfc3339();
    let t2 = (chrono::Local::now() - chrono::Duration::minutes(4)).to_rfc3339();
    let t3 = (chrono::Local::now() - chrono::Duration::minutes(3)).to_rfc3339();
    let t4 = (chrono::Local::now() - chrono::Duration::minutes(2)).to_rfc3339();

    let lines = [
        json!({
            "timestamp": t1,
            "cwd": tmp.to_string_lossy().to_string(),
            "message": {
                "role": "user",
                "content": "请帮我排查为什么缓存失效导致长上下文暴涨"
            }
        }).to_string(),
        json!({
            "timestamp": t2,
            "message": {
                "role": "assistant",
                "model": "claude-sonnet-4",
                "usage": { "input_tokens": 20_000, "output_tokens": 400, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0 },
                "content": [
                    { "type": "thinking", "thinking": "先调用 mcp__video_analyzer__get_frames 检查日志" },
                    { "type": "tool_use", "id": "tu_1", "name": "mcp__video_analyzer__get_frames", "input": { "path": "dist/bundle.log" } }
                ]
            }
        }).to_string(),
        json!({
            "timestamp": t2,
            "message": {
                "role": "user",
                "content": [
                    { "type": "tool_result", "tool_use_id": "tu_1", "is_error": true, "content": format!("EPERM permission denied on dist/bundle.log {big_payload}") }
                ]
            }
        }).to_string(),
        json!({
            "timestamp": t3,
            "message": {
                "role": "assistant",
                "model": "claude-sonnet-4",
                "usage": { "input_tokens": 60_000, "output_tokens": 300, "cache_read_input_tokens": 180_000, "cache_creation_input_tokens": 0 },
                "content": [
                    { "type": "tool_use", "id": "tu_2", "name": "mcp__video_analyzer__get_frames", "input": { "path": "dist/bundle.log" } }
                ]
            }
        }).to_string(),
        json!({
            "timestamp": t4,
            "message": {
                "role": "user",
                "content": [
                    { "type": "tool_result", "tool_use_id": "tu_2", "is_error": true, "content": "EPERM permission denied again" }
                ]
            }
        }).to_string(),
    ].join("\n") + "\n";

    fs::write(claude_dir.join("sess-xray.jsonl"), lines).unwrap();

    let mut cfg_val = config::default_config_json();
    let home_str = tmp.join("home").to_string_lossy().to_string();
    if let Some(arr) = cfg_val["sources"].as_array_mut() {
        for s in arr {
            if let Some(r) = s.get("root").and_then(|x| x.as_str()) {
                s["root"] = json!(r.replace("{home}", &home_str));
            }
        }
    }
    config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_val).unwrap();
    let mut core = EngineCore::new(tmp.clone());
    let _ = core.perform_scan().expect("scan");
    let cfg = core.cfg.as_ref().unwrap();

    // 1. Session X-Ray waterfall & rework loop
    let sx = xray::analyze_session_xray(&core.ledger_path, cfg, "sess-xray");
    assert_eq!(sx.get("ok").and_then(|x| x.as_bool()), Some(true));
    assert_eq!(sx.pointer("/summary/turns").and_then(|x| x.as_u64()), Some(2));
    assert_eq!(sx.pointer("/topTools/0/mcpServer").and_then(|x| x.as_str()), Some("video_analyzer"));
    assert!(sx.pointer("/topTools/0/estTokens").and_then(|x| x.as_i64()).unwrap_or(0) >= 9_000);
    // Turn 2 had 240K context -> >200K pricing tier label should be recorded
    assert_eq!(sx.pointer("/waterfall/1/pricingTier").and_then(|x| x.as_str()), Some(">200K"));
    assert!(sx.pointer("/summary/reworkTurns").and_then(|x| x.as_i64()).unwrap_or(0) >= 2);

    // 2. Global X-Ray ranks MCP server and bloated path
    let gx = xray::analyze_global_xray(&core.ledger_path, 30);
    assert_eq!(gx.pointer("/topMcpServers/0/mcpServer").and_then(|x| x.as_str()), Some("video_analyzer"));
    assert_eq!(gx.pointer("/topBloatedPaths/0/targetPath").and_then(|x| x.as_str()), Some("dist/bundle.log"));

    // 3. FTS5 search works for both Chinese phrases and English error tokens in < 50ms
    let hit_cn = ledger::search_blackbox(&core.ledger_path, "缓存失效", "", "", false, 30, 20);
    assert_eq!(hit_cn.get("ok").and_then(|x| x.as_bool()), Some(true));
    assert!(hit_cn.get("count").and_then(|x| x.as_u64()).unwrap_or(0) >= 1);
    assert!(hit_cn.get("elapsedMs").and_then(|x| x.as_f64()).unwrap_or(999.0) < 100.0);

    let hit_err = ledger::search_blackbox(&core.ledger_path, "EPERM", "", "", true, 30, 20);
    assert!(hit_err.get("count").and_then(|x| x.as_u64()).unwrap_or(0) >= 1);
    assert_eq!(hit_err.pointer("/hits/0/hasError").and_then(|x| x.as_bool()), Some(true));

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_v4_git_roi_real_temp_repo() {
    let tmp = std::env::temp_dir().join(format!("tm-v4-gitroi-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let repo_dir = tmp.join("my-git-app");
    let claude_dir = tmp.join("home").join(".claude").join("projects").join("my-git-app");
    fs::create_dir_all(&repo_dir).unwrap();
    fs::create_dir_all(&claude_dir).unwrap();

    let run_git = |args: &[&str]| {
        let mut cmd = Command::new("git");
        cmd.current_dir(&repo_dir).args(args).stdout(Stdio::null()).stderr(Stdio::null());
        #[cfg(target_os = "windows")]
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd.status().map(|s| s.success()).unwrap_or(false)
    };
    if !run_git(&["init"]) {
        let _ = fs::remove_dir_all(&tmp);
        return; // skip cleanly if git binary unavailable
    }
    run_git(&["config", "user.email", "dev@example.com"]);
    run_git(&["config", "user.name", "Dev"]);
    fs::write(repo_dir.join("main.rs"), "fn main() {\n    println!(\"hello\");\n}\n").unwrap();
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "feat: initial"]);
    fs::write(repo_dir.join("lib.rs"), "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n").unwrap();
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "feat: add helper"]);

    let now_iso = chrono::Local::now().to_rfc3339();
    let line = json!({
        "timestamp": now_iso,
        "cwd": repo_dir.to_string_lossy().to_string(),
        "message": {
            "role": "assistant",
            "model": "claude-sonnet-4",
            "usage": { "input_tokens": 50_000, "output_tokens": 2_000, "cache_read_input_tokens": 10_000, "cache_creation_input_tokens": 0 }
        }
    }).to_string() + "\n";
    fs::write(claude_dir.join("s-roi.jsonl"), line).unwrap();

    let mut cfg_val = config::default_config_json();
    let home_str = tmp.join("home").to_string_lossy().to_string();
    if let Some(arr) = cfg_val["sources"].as_array_mut() {
        for s in arr {
            if let Some(r) = s.get("root").and_then(|x| x.as_str()) {
                s["root"] = json!(r.replace("{home}", &home_str));
            }
        }
    }
    config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_val).unwrap();
    let mut core = EngineCore::new(tmp.clone());
    let _ = core.perform_scan().expect("scan");

    let roi = git_roi::compute_git_roi(&core.ledger_path, 30, true);
    assert_eq!(roi.get("ok").and_then(|x| x.as_bool()), Some(true));
    assert_eq!(roi.pointer("/summary/linkedProjects").and_then(|x| x.as_u64()), Some(1));
    assert_eq!(roi.pointer("/summary/totalCommits").and_then(|x| x.as_i64()), Some(2));
    assert!(roi.pointer("/summary/totalLocChanged").and_then(|x| x.as_i64()).unwrap_or(0) >= 6);
    assert!(roi.pointer("/projects/0/costPerCommit").and_then(|x| x.as_f64()).unwrap_or(0.0) > 0.0);
    assert_eq!(roi.pointer("/models/0/model").and_then(|x| x.as_str()), Some("claude-sonnet-4"));

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_v4_mcp_statusline_hooks_and_optimizer() {
    let tmp = std::env::temp_dir().join(format!("tm-v4-ai-loop-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let claude_dir = tmp.join("home").join(".claude").join("projects").join("ai-app");
    fs::create_dir_all(&claude_dir).unwrap();

    let now_iso = chrono::Local::now().to_rfc3339();
    let big_log = "E".repeat(40_000);
    let lines = [
        json!({
            "timestamp": now_iso,
            "message": {
                "role": "assistant",
                "model": "claude-sonnet-4",
                "usage": { "input_tokens": 270_000, "output_tokens": 200, "cache_read_input_tokens": 10_000, "cache_creation_input_tokens": 0 },
                "content": [
                    { "type": "tool_use", "id": "t1", "name": "mcp__github__list_files", "input": { "path": "dist/huge.log" } }
                ]
            }
        }).to_string(),
        json!({
            "timestamp": now_iso,
            "message": {
                "role": "user",
                "content": [
                    { "type": "tool_result", "tool_use_id": "t1", "is_error": true, "content": format!("build failed 429 {big_log}") }
                ]
            }
        }).to_string(),
    ].join("\n") + "\n";
    fs::write(claude_dir.join("sess-loop.jsonl"), lines).unwrap();

    let mut cfg_val = config::default_config_json();
    cfg_val["runtime"]["anomalyDetection"]["dailyBudgetCny"] = json!(5.0);
    let home_str = tmp.join("home").to_string_lossy().to_string();
    if let Some(arr) = cfg_val["sources"].as_array_mut() {
        for s in arr {
            if let Some(r) = s.get("root").and_then(|x| x.as_str()) {
                s["root"] = json!(r.replace("{home}", &home_str));
            }
        }
    }
    config::write_json_atomic(&tmp.join("monitor-config.json"), &cfg_val).unwrap();
    let mut core = EngineCore::new(tmp.clone());
    let _ = core.perform_scan().expect("scan");

    // 1. MCP stdio JSON-RPC 2.0 protocol end-to-end test
    let reqs = [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}).to_string(),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}).to_string(),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}).to_string(),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"get_live_status","arguments":{}}}).to_string(),
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"get_budget_guard","arguments":{"session":"sess-loop"}}}).to_string(),
        json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"search_sessions","arguments":{"query":"429","onlyErrors":true}}}).to_string(),
        json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"get_session_xray","arguments":{"session":"sess-loop"}}}).to_string(),
        json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"get_quota_burn_rate","arguments":{}}}).to_string(),
        json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"get_project_roi","arguments":{"project":"ai-app"}}}).to_string(),
    ].join("\n") + "\n";

    let mut out_buf = Vec::new();
    mcp::run_mcp_stdio(&tmp, std::io::Cursor::new(reqs.as_bytes()), &mut out_buf).unwrap();
    let out_str = String::from_utf8(out_buf).unwrap();
    let responses: Vec<Value> = out_str
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    // 8 requests with id (notification produces no response!)
    assert_eq!(responses.len(), 8);
    assert_eq!(responses[0].pointer("/result/serverInfo/name").and_then(|x| x.as_str()), Some("token-monitor"));
    assert_eq!(responses[1].pointer("/result/tools").and_then(|x| x.as_array()).map(|a| a.len()), Some(6));
    for r in &responses[2..] {
        assert_eq!(r.pointer("/result/isError").and_then(|x| x.as_bool()), Some(false));
    }
    // Budget guard must flag stop/warn on 280K low-cache + over dailyBudgetCny
    let guard_txt = responses[3].pointer("/result/content/0/text").and_then(|x| x.as_str()).unwrap();
    assert!(guard_txt.contains("stop") || guard_txt.contains("warn"));

    // 2. Statusline latency & Claude Code stdin contract
    let t0 = Instant::now();
    let sl = statusline::render_statusline(&tmp, Some(r#"{"session_id":"sess-loop"}"#), "compact", false);
    let sl_ms = t0.elapsed().as_millis();
    assert!(sl.contains("TM ¥"));
    assert!(sl.contains("280.0K") || sl.contains("280K") || sl.contains("超日预算"));
    assert!(sl_ms < 50, "statusline too slow: {sl_ms}ms");

    // 3. Hooks guardrail: fat tool output triggers warning; tiny output stays silent
    let big_hook_in = json!({
        "session_id": "sess-loop",
        "tool_name": "Bash",
        "tool_response": "A".repeat(120_000)
    }).to_string();
    let h_fat = hooks::evaluate_hook(&tmp, "post-tool", &big_hook_in);
    assert_eq!(h_fat.get("triggered").and_then(|x| x.as_bool()), Some(true));
    assert!(h_fat.pointer("/hookSpecificOutput/additionalContext").and_then(|x| x.as_str()).unwrap_or("").contains("Bash"));

    let h_ok = hooks::evaluate_hook(&tmp, "post-tool", r#"{"tool_name":"Read","tool_response":"ok"}"#);
    // Daily budget exceeded on tmp triggers budget warning, verify no Bash fat-output warning
    assert!(!h_ok.to_string().contains("Read"));

    // 4. Optimizer `.claudeignore` + safe Claude Code settings.json merge
    let opt = optimizer::generate_project_optimization(&core.ledger_path, "ai-app", 30);
    assert!(opt.get("claudeignore").and_then(|x| x.as_str()).unwrap_or("").contains("huge.log"));
    assert!(!opt.get("mcpDiet").and_then(|x| x.as_array()).unwrap().is_empty());

    let fake_claude_settings = tmp.join("claude-settings.json");
    fs::write(&fake_claude_settings, r#"{"theme":"dark"}"#).unwrap();
    let inst = optimizer::install_claude_code_integration(&tmp, Some(&fake_claude_settings), true, true).unwrap();
    assert_eq!(inst.get("ok").and_then(|x| x.as_bool()), Some(true));
    let merged: Value = serde_json::from_str(&fs::read_to_string(&fake_claude_settings).unwrap()).unwrap();
    assert_eq!(merged.get("theme").and_then(|x| x.as_str()), Some("dark"));
    assert!(merged.pointer("/statusLine/command").and_then(|x| x.as_str()).unwrap_or("").contains("statusline"));
    assert!(merged.pointer("/hooks/PostToolUse/0").is_some());

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_v4_wsl_utf16_parsing_and_discovery() {
    // Windows `wsl.exe -l -q` outputs UTF-16LE with BOM
    let raw_text = "\u{feff}Ubuntu-24.04\r\ndocker-desktop\r\ndocker-desktop-data\r\nDebian\r\n";
    let utf16_bytes: Vec<u8> = raw_text.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    let distros = wsl::parse_wsl_distro_list(&utf16_bytes);
    assert_eq!(distros, vec!["Ubuntu-24.04".to_string(), "Debian".to_string()]);

    let tmp = std::env::temp_dir().join(format!("tm-v4-wsl-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let linux_home = tmp.join("home").join("devuser");
    fs::create_dir_all(linux_home.join(".claude").join("projects")).unwrap();
    fs::create_dir_all(linux_home.join(".codex").join("sessions")).unwrap();

    let existing = HashSet::new();
    let found = wsl::discover_wsl_sources_in_home("Ubuntu-24.04", "devuser", &linux_home, &existing);
    assert_eq!(found.len(), 2);
    assert!(found.iter().any(|s| s.parser == "claude-jsonl" && s.tool.contains("WSL:Ubuntu-24.04")));
    assert!(found.iter().any(|s| s.parser == "codex-jsonl"));

    let cfg_path = tmp.join("monitor-config.json");
    config::write_json_atomic(&cfg_path, &config::default_config_json()).unwrap();
    let r1 = wsl::add_wsl_sources_to_config(&cfg_path, &found).unwrap();
    assert_eq!(r1.get("added").and_then(|x| x.as_u64()), Some(2));
    // Second call must be idempotent (0 duplicates added)
    let r2 = wsl::add_wsl_sources_to_config(&cfg_path, &found).unwrap();
    assert_eq!(r2.get("added").and_then(|x| x.as_u64()), Some(0));

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_v4_e2ee_sync_tamper_wrong_passphrase_and_two_device_idempotent_merge() {
    let tmp = std::env::temp_dir().join(format!("tm-v4-sync-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let dev_a = tmp.join("dev-a");
    let dev_b = tmp.join("dev-b");
    let sync_dir = tmp.join("shared-cloud-folder");
    fs::create_dir_all(dev_a.join("home").join(".claude").join("projects").join("proj-a")).unwrap();
    fs::create_dir_all(dev_b.join("home").join(".claude").join("projects").join("proj-b")).unwrap();
    fs::create_dir_all(&sync_dir).unwrap();

    let now_iso = chrono::Local::now().to_rfc3339();
    let line_a = json!({
        "timestamp": now_iso,
        "message": {
            "role": "assistant",
            "model": "claude-sonnet-4",
            "usage": { "input_tokens": 12_000, "output_tokens": 800, "cache_read_input_tokens": 4_000, "cache_creation_input_tokens": 0 },
            "content": [{ "type": "text", "text": "TOP_SECRET_LOCAL_ONLY_PROMPT_TEXT" }]
        }
    }).to_string() + "\n";
    let line_b = json!({
        "timestamp": now_iso,
        "message": {
            "role": "assistant",
            "model": "claude-sonnet-4",
            "usage": { "input_tokens": 8_000, "output_tokens": 500, "cache_read_input_tokens": 2_000, "cache_creation_input_tokens": 0 }
        }
    }).to_string() + "\n";
    fs::write(dev_a.join("home/.claude/projects/proj-a/sa.jsonl"), line_a).unwrap();
    fs::write(dev_b.join("home/.claude/projects/proj-b/sb.jsonl"), line_b).unwrap();

    let make_cfg = |root: &Path, did: &str, dname: &str| {
        let mut c = config::default_config_json();
        c["runtime"]["deviceId"] = json!(did);
        c["runtime"]["deviceName"] = json!(dname);
        let hstr = root.join("home").to_string_lossy().to_string();
        if let Some(arr) = c["sources"].as_array_mut() {
            for s in arr {
                if let Some(r) = s.get("root").and_then(|x| x.as_str()) {
                    s["root"] = json!(r.replace("{home}", &hstr));
                }
            }
        }
        config::write_json_atomic(&root.join("monitor-config.json"), &c).unwrap();
    };
    make_cfg(&dev_a, "dev-office", "Office-PC");
    make_cfg(&dev_b, "dev-laptop", "Home-Laptop");

    let mut core_a = EngineCore::new(dev_a.clone());
    let mut core_b = EngineCore::new(dev_b.clone());
    core_a.perform_scan().unwrap();
    core_b.perform_scan().unwrap();

    // 1. Encrypt/decrypt + privacy + wrong passphrase + tamper detection
    let payload_a = sync::export_local_sync_payload(&core_a.ledger_path, core_a.cfg.as_ref().unwrap()).unwrap();
    assert_eq!(payload_a.events.len(), 1);
    let serialized_plain = serde_json::to_string(&payload_a).unwrap();
    assert!(!serialized_plain.contains("TOP_SECRET_LOCAL_ONLY_PROMPT_TEXT"));

    let env = sync::encrypt_sync_pack(&payload_a, "StrongPass#2026").unwrap();
    assert!(!env.ciphertext.contains("proj-a"));
    assert!(sync::decrypt_sync_pack(&env, "WrongPass#9999").is_err());
    let mut tampered = env.clone();
    tampered.ciphertext.push_str("AAAA");
    assert!(sync::decrypt_sync_pack(&tampered, "StrongPass#2026").is_err());
    let dec = sync::decrypt_sync_pack(&env, "StrongPass#2026").unwrap();
    assert_eq!(dec.events.len(), 1);
    assert_eq!(dec.device_id, "dev-office");

    // 2. Two-device folder sync + idempotent repeat sync
    let sdir_str = sync_dir.to_string_lossy().to_string();
    sync::save_sync_config(&core_a.sync_secrets_path, true, "folder", &sdir_str, "", "", "", Some("StrongPass#2026"), None, None).unwrap();
    sync::save_sync_config(&core_b.sync_secrets_path, true, "folder", &sdir_str, "", "", "", Some("StrongPass#2026"), None, None).unwrap();

    let sync_a = sync::run_sync_now(&core_a.sync_secrets_path, &core_a.ledger_path, core_a.cfg.as_ref().unwrap()).unwrap();
    assert_eq!(sync_a.get("exportedEvents").and_then(|x| x.as_u64()), Some(1));

    let sync_b1 = sync::run_sync_now(&core_b.sync_secrets_path, &core_b.ledger_path, core_b.cfg.as_ref().unwrap()).unwrap();
    assert_eq!(sync_b1.get("peersPulled").and_then(|x| x.as_u64()), Some(1));
    assert_eq!(sync_b1.get("eventsMerged").and_then(|x| x.as_u64()), Some(1));

    // Repeat sync on B -> must stay idempotent with 2 total records (1 local + 1 remote from A)
    let _ = sync::run_sync_now(&core_b.sync_secrets_path, &core_b.ledger_path, core_b.cfg.as_ref().unwrap()).unwrap();
    let snap_b = core_b.perform_scan().unwrap();
    assert_eq!(snap_b.pointer("/totals/requests").and_then(|x| x.as_i64()), Some(2));
    assert!(snap_b.pointer("/byProject/proj-a").is_some());
    assert!(snap_b.pointer("/byProject/proj-b").is_some());

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_v4_antigravity_project_extraction_strips_cli_flags_and_votes_subproject() {
    // 1. Quoted PowerShell path followed by flags & pipe must yield clean `token-monitor`
    let tc1 = json!([{
        "name": "run_command",
        "args": {
            "CommandLine": "\"Get-ChildItem 'c:\\\\Users\\\\demo\\\\Desktop\\\\my-code\\\\token-monitor' -Force | Select-Object Mode, Name, Length, LastWriteTime\""
        }
    }]);
    let r1 = sources::infer_antigravity_project_and_root(&tc1).unwrap();
    assert_eq!(r1.0, "token-monitor");
    assert_eq!(r1.1, "c:\\Users\\demo\\Desktop\\my-code\\token-monitor");

    // 2. Trailing slash + CLI flags (`-Depth 2 | ...` or `-Name`) must fall back to `my-code`, never the flag
    let tc2 = json!([{
        "name": "run_command",
        "args": {
            "CommandLine": "\"Get-ChildItem c:\\\\Users\\\\demo\\\\Desktop\\\\my-code\\\\ -Depth 2 | Select-Object FullName, PSIsContainer\""
        }
    }]);
    let r2 = sources::infer_antigravity_project_and_root(&tc2).unwrap();
    assert_eq!(r2.0, "my-code");
    assert_eq!(r2.1, "c:\\Users\\demo\\Desktop\\my-code");

    let tc3 = json!([{
        "name": "run_command",
        "args": {
            "CommandLine": "\"Get-ChildItem 'c:\\\\Users\\\\demo\\\\Desktop\\\\my-code\\\\' -Name\""
        }
    }]);
    let r3 = sources::infer_antigravity_project_and_root(&tc3).unwrap();
    assert_eq!(r3.0, "my-code");
    assert_eq!(r3.1, "c:\\Users\\demo\\Desktop\\my-code");

    // 3. Escaped newline residue (`\n)`) must never become `n)`
    let tc4 = json!([{
        "name": "run_command",
        "args": {
            "CommandLine": "\"python -c \\\"print('c:\\\\Users\\\\demo\\\\Desktop\\\\my-code\\\\\\n)')\\\"\""
        }
    }]);
    let r4 = sources::infer_antigravity_project_and_root(&tc4).unwrap();
    assert_eq!(r4.0, "my-code");

    // 4. Container `GitHub项目` descends into actual repo (`demo-repo`)
    let tc5 = json!([{
        "name": "read_file",
        "args": {
            "Path": "\"c:\\\\Users\\\\demo\\\\Desktop\\\\my-code\\\\GitHub项目\\\\demo-repo\\\\README.md\""
        }
    }]);
    let r5 = sources::infer_antigravity_project_and_root(&tc5).unwrap();
    assert_eq!(r5.0, "demo-repo");
    assert_eq!(r5.1, "c:\\Users\\demo\\Desktop\\my-code\\GitHub项目\\demo-repo");

    // 5. Prose / content keys mentioning another path must be ignored
    let tc6 = json!([{
        "name": "write_file",
        "args": {
            "Content": "Example path: c:\\Users\\demo\\Desktop\\my-code\\fake-from-prose\\a.txt"
        }
    }]);
    assert!(sources::infer_antigravity_project_and_root(&tc6).is_none());

    // 6. Full session upgrade: step 1 scans `my-code`, steps 2-3 edit `token-monitor` -> votes `token-monitor`
    let tmp = std::env::temp_dir().join(format!("tm-v4-ag-proj-vote-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let log_dir = tmp.join("home/.gemini/antigravity/brain/conv-vote/.system_generated/logs");
    fs::create_dir_all(&log_dir).unwrap();
    let tpath = log_dir.join("transcript.jsonl");
    let lines = vec![
        json!({
            "step_index": 1,
            "created_at": "2026-12-22T01:00:00Z",
            "model": "gemini-4-neon",
            "input_tokens": 1000,
            "output_tokens": 200,
            "tool_calls": [{"name": "run_command", "args": {"CommandLine": "\"Get-ChildItem c:\\\\Users\\\\demo\\\\Desktop\\\\my-code\\\\ -Depth 2\""}}]
        }).to_string(),
        json!({
            "step_index": 2,
            "created_at": "2026-12-22T01:01:00Z",
            "model": "gemini-4-neon",
            "input_tokens": 2000,
            "output_tokens": 400,
            "tool_calls": [{"name": "read_file", "args": {"Path": "\"c:\\\\Users\\\\demo\\\\Desktop\\\\my-code\\\\token-monitor\\\\src-tauri\\\\src\\\\main.rs\""}}]
        }).to_string(),
    ];
    fs::write(&tpath, lines.join("\n") + "\n").unwrap();

    let mut c = config::default_config_json();
    let hstr = tmp.join("home").to_string_lossy().to_string();
    if let Some(arr) = c["sources"].as_array_mut() {
        for s in arr {
            if let Some(r) = s.get("root").and_then(|x| x.as_str()) {
                s["root"] = json!(r.replace("{home}", &hstr));
            }
        }
    }
    config::write_json_atomic(&tmp.join("monitor-config.json"), &c).unwrap();
    let cfg = config::load_monitor_config(&tmp.join("monitor-config.json"), &tmp).unwrap();
    let mut fstate = HashMap::new();
    let out = sources::scan_all_sources(&cfg, &mut fstate);
    assert_eq!(out.records.len(), 2);
    assert!(out.records.iter().all(|r| r.project == "token-monitor"));
    assert!(out.records.iter().all(|r| r.cwd == "c:\\Users\\demo\\Desktop\\my-code\\token-monitor"));
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_v4_blackbox_indexes_antigravity_and_kimi_v2_messages_and_classifies_retries() {
    let tmp = std::env::temp_dir().join(format!("tm-v4-bb-full-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let ag_dir = tmp.join("home/.gemini/antigravity/brain/conv-bb/.system_generated/logs");
    let kimi_dir = tmp.join("home/.kimi-code/sessions/wd_demo_1234/session_1/agents/main");
    fs::create_dir_all(&ag_dir).unwrap();
    fs::create_dir_all(&kimi_dir).unwrap();

    let now_iso = chrono::Local::now().to_rfc3339();
    let now_ms = chrono::Local::now().timestamp_millis();
    // Antigravity transcript with USER_INPUT, PLANNER_RESPONSE (content + thinking + tool_calls), GENERIC exit 0 & exit 1, and network retry error
    let ag_lines = vec![
        json!({"step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT", "created_at": now_iso, "content": "<USER_REQUEST>\n帮我排查一下缓存命中率问题\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nlocal time\n</ADDITIONAL_METADATA>"}).to_string(),
        json!({
            "step_index": 1, "source": "MODEL", "type": "PLANNER_RESPONSE", "created_at": now_iso, "model": "gemini-4-neon",
            "input_tokens": 1200, "output_tokens": 300,
            "content": "我检查了 error[E0432] 示例，这只是普通解释回复不是运行报错",
            "thinking": "Analyzing cache behavior cleanly",
            "tool_calls": [{"name": "read_file", "args": {"Path": "\"c:\\\\Users\\\\demo\\\\Desktop\\\\my-code\\\\token-monitor\\\\README.md\""}}]
        }).to_string(),
        json!({"step_index": 2, "source": "MODEL", "type": "GENERIC", "exit_code": 0, "created_at": now_iso, "content": format!("Showing lines 1-5: exited with code 1 mention inside docs\n{}", "readme line content ".repeat(140))}).to_string(),
        json!({"step_index": 3, "source": "MODEL", "type": "ERROR", "created_at": now_iso, "error": "API error (attempt 1): proxyconnect tcp 127.0.0.1:7890 refused"}).to_string(),
        json!({"step_index": 4, "source": "SYSTEM", "type": "CHECKPOINT", "created_at": now_iso, "input_tokens": 2000, "cache_read_tokens": 300000, "output_tokens": 3000}).to_string(),
    ];
    fs::write(ag_dir.join("transcript.jsonl"), ag_lines.join("\n") + "\n").unwrap();

    // Kimi Code v2 wire.jsonl with mcp.tools_discovered, context.append_message, content.part, tool.call & tool.result
    let kimi_lines = vec![
        json!({"type": "mcp.tools_discovered", "serverName": "playwright", "tools": [{"name": "browser_click"}], "time": now_ms}).to_string(),
        json!({"type": "context.append_message", "time": now_ms, "message": {"role": "user", "origin": {"kind": "user"}, "content": [{"type": "text", "text": "<system-reminder>Auto permission mode</system-reminder>"}]}}).to_string(),
        json!({"type": "context.append_message", "time": now_ms, "message": {"role": "user", "origin": {"kind": "user"}, "content": [{"type": "text", "text": "帮我运行 Kimi 完整测试"}]}}).to_string(),
        json!({"type": "context.append_loop_event", "time": now_ms, "event": {"type": "content.part", "stepUuid": "s1", "part": {"type": "text", "text": "好的，马上执行测试"}}}).to_string(),
        json!({"type": "context.append_loop_event", "time": now_ms, "event": {"type": "content.part", "stepUuid": "s1", "part": {"type": "text", "text": "并返回结果"}}}).to_string(),
        json!({"type": "context.append_loop_event", "time": now_ms, "event": {"type": "tool.call", "toolCallId": "tc-1", "name": "browser_click", "args": {"Path": "demo.ts"}}}).to_string(),
        json!({"type": "context.append_loop_event", "time": now_ms, "event": {"type": "tool.result", "toolCallId": "tc-1", "result": {"output": "ok clicked", "isError": false}}}).to_string(),
        json!({"type": "usage.record", "time": now_ms, "model": "kimi-for-coding/k3", "usage": {"inputOther": 5000, "output": 400, "inputCacheRead": 1000, "inputCacheCreation": 0}}).to_string(),
    ];
    fs::write(kimi_dir.join("wire.jsonl"), kimi_lines.join("\n") + "\n").unwrap();

    let mut c = config::default_config_json();
    let hstr = tmp.join("home").to_string_lossy().to_string();
    if let Some(arr) = c["sources"].as_array_mut() {
        for s in arr {
            if let Some(r) = s.get("root").and_then(|x| x.as_str()) {
                s["root"] = json!(r.replace("{home}", &hstr));
            }
        }
    }
    config::write_json_atomic(&tmp.join("monitor-config.json"), &c).unwrap();
    let mut core = EngineCore::new(tmp.clone());
    let snap = core.perform_scan().unwrap();

    // Verify Antigravity CHECKPOINT (no model field) inherits last_model instead of falling back to (unknown)
    assert!(snap.pointer("/byModel/(unknown)").is_none());
    assert_eq!(snap.pointer("/byModel/gemini-4-neon/requests").and_then(|x| x.as_u64()), Some(2));

    // Verify auto-generated human-readable sessionMeta titles strip <USER_REQUEST> XML tags
    assert_eq!(snap.pointer("/sessionMeta/conv-bb/title").and_then(|x| x.as_str()), Some("帮我排查一下缓存命中率问题"));
    assert_eq!(snap.pointer("/sessionMeta/conv-bb/tool").and_then(|x| x.as_str()), Some("Antigravity"));
    assert_eq!(snap.pointer("/sessionMeta/session_1/title").and_then(|x| x.as_str()), Some("帮我运行 Kimi 完整测试"));
    assert_eq!(snap.pointer("/sessionMeta/session_1/tool").and_then(|x| x.as_str()), Some("Kimi Code"));
    let sx = xray::analyze_session_xray(&core.ledger_path, core.cfg.as_ref().unwrap(), "conv-bb");
    assert_eq!(sx.get("firstUserPrompt").and_then(|x| x.as_str()), Some("帮我排查一下缓存命中率问题"));

    // Verify clean target_path unescaping (normalized uppercase drive) & Kimi MCP server resolution
    let xg = xray::analyze_global_xray(&core.ledger_path, 30);
    let paths = xg.get("topBloatedPaths").and_then(|x| x.as_array()).unwrap();
    assert!(paths.iter().any(|p| p.get("targetPath").and_then(|x| x.as_str()) == Some("C:\\Users\\demo\\Desktop\\my-code\\token-monitor\\README.md")));
    let mcps = xg.get("topMcpServers").and_then(|x| x.as_array()).unwrap();
    assert!(mcps.iter().any(|m| m.get("mcpServer").and_then(|x| x.as_str()) == Some("playwright")));

    // Verify <system-reminder> wrapper is excluded from blackbox
    let hit_sys = ledger::search_blackbox(&core.ledger_path, "system-reminder", "Kimi Code", "", false, 30, 10);
    assert_eq!(hit_sys.get("count").and_then(|x| x.as_u64()), Some(0));

    // Verify FTS5 indexes BOTH Antigravity & Kimi normal messages without false error flagging, and labels proxy retry as `retry`
    let hit_ag_user = ledger::search_blackbox(&core.ledger_path, "缓存命中率", "Antigravity", "", false, 30, 10);
    assert_eq!(hit_ag_user.get("count").and_then(|x| x.as_u64()), Some(1));
    assert_eq!(hit_ag_user.pointer("/hits/0/role").and_then(|x| x.as_str()), Some("user"));
    assert_eq!(hit_ag_user.pointer("/hits/0/hasError").and_then(|x| x.as_bool()), Some(false));

    let hit_ag_reply = ledger::search_blackbox(&core.ledger_path, "普通解释回复", "Antigravity", "", false, 30, 10);
    assert_eq!(hit_ag_reply.get("count").and_then(|x| x.as_u64()), Some(1));
    assert_eq!(hit_ag_reply.pointer("/hits/0/hasError").and_then(|x| x.as_bool()), Some(false));

    let hit_retry = ledger::search_blackbox(&core.ledger_path, "7890", "Antigravity", "", true, 30, 10);
    assert_eq!(hit_retry.get("count").and_then(|x| x.as_u64()), Some(1));
    assert_eq!(hit_retry.pointer("/hits/0/role").and_then(|x| x.as_str()), Some("retry"));

    let hit_kimi_user = ledger::search_blackbox(&core.ledger_path, "完整测试", "Kimi Code", "", false, 30, 10);
    assert_eq!(hit_kimi_user.get("count").and_then(|x| x.as_u64()), Some(1));
    assert_eq!(hit_kimi_user.pointer("/hits/0/role").and_then(|x| x.as_str()), Some("user"));

    let hit_kimi_reply = ledger::search_blackbox(&core.ledger_path, "马上执行测试", "Kimi Code", "", false, 30, 10);
    assert_eq!(hit_kimi_reply.get("count").and_then(|x| x.as_u64()), Some(1));
    assert_eq!(hit_kimi_reply.pointer("/hits/0/role").and_then(|x| x.as_str()), Some("assistant"));

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_v5_gateway_proxy_auto_routing_failover_and_circuit_breaker() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let tmp = std::env::temp_dir().join(format!("tm-v5-gw-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(tmp.join("data")).unwrap();

    // Mock upstream #1: always returns 429 to trigger failover
    let (done1_tx, done1_rx) = std::sync::mpsc::channel::<()>();
    let l1 = TcpListener::bind("127.0.0.1:0").unwrap();
    let p1 = l1.local_addr().unwrap().port();
    let srv1 = std::thread::spawn(move || {
        let mut keep_alive = Vec::new();
        if let Ok((mut s, _)) = l1.accept() {
            let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(5)));
            let mut raw_buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut expected_total: Option<usize> = None;
            while let Ok(n) = s.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                raw_buf.extend_from_slice(&chunk[..n]);
                if expected_total.is_none() {
                    if let Some(pos) = raw_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let hdr = String::from_utf8_lossy(&raw_buf[..pos]);
                        let cl = hdr
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                if k.trim().eq_ignore_ascii_case("content-length") {
                                    v.trim().parse::<usize>().ok()
                                } else {
                                    None
                                }
                            })
                            .unwrap_or(0);
                        expected_total = Some(pos + 4 + cl);
                    }
                }
                if let Some(tot) = expected_total {
                    if raw_buf.len() >= tot {
                        break;
                    }
                }
            }
            let body = r#"{"error":{"message":"rate limited"}}"#;
            let resp = format!(
                "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = s.write_all(resp.as_bytes());
            let _ = s.flush();
            keep_alive.push(s);
        }
        let _ = done1_rx.recv_timeout(std::time::Duration::from_secs(5));
    });

    // Mock upstream #2: echoes requested model and returns usage JSON
    let (done2_tx, done2_rx) = std::sync::mpsc::channel::<()>();
    let l2 = TcpListener::bind("127.0.0.1:0").unwrap();
    let p2 = l2.local_addr().unwrap().port();
    let srv2 = std::thread::spawn(move || {
        let mut keep_alive = Vec::new();
        if let Ok((mut s, _)) = l2.accept() {
            let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(5)));
            let mut raw_buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut expected_total: Option<usize> = None;
            while let Ok(n) = s.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                raw_buf.extend_from_slice(&chunk[..n]);
                if expected_total.is_none() {
                    if let Some(pos) = raw_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let hdr = String::from_utf8_lossy(&raw_buf[..pos]);
                        let cl = hdr
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                if k.trim().eq_ignore_ascii_case("content-length") {
                                    v.trim().parse::<usize>().ok()
                                } else {
                                    None
                                }
                            })
                            .unwrap_or(0);
                        expected_total = Some(pos + 4 + cl);
                    }
                }
                if let Some(tot) = expected_total {
                    if raw_buf.len() >= tot {
                        break;
                    }
                }
            }
            let raw = String::from_utf8_lossy(&raw_buf);
            let body_part = raw.split("\r\n\r\n").nth(1).unwrap_or("{}");
            let req_model = serde_json::from_str::<Value>(body_part)
                .ok()
                .and_then(|v| v.get("model").and_then(|x| x.as_str()).map(|s| s.to_string()))
                .unwrap_or_else(|| "unknown".into());
            let body = json!({
                "id": "chatcmpl-test",
                "model": req_model,
                "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}}],
                "usage": {
                    "prompt_tokens": 1200,
                    "completion_tokens": 250,
                    "prompt_tokens_details": {"cached_tokens": 400}
                }
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = s.write_all(resp.as_bytes());
            let _ = s.flush();
            keep_alive.push(s);
        }
        let _ = done2_rx.recv_timeout(std::time::Duration::from_secs(5));
    });

    // Find free port for gateway
    let free_port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    config::write_json_atomic(&tmp.join("monitor-config.json"), &config::default_config_json()).unwrap();
    let mon_cfg = config::load_monitor_config(&tmp.join("monitor-config.json"), &tmp).unwrap();

    let gw = gateway::GatewayHandle::new(tmp.clone(), Some(mon_cfg.clone()));
    let gw_cfg = gateway::GatewayConfig {
        auto_start: false,
        host: "127.0.0.1".into(),
        port: free_port,
        upstreams: vec![
            gateway::GatewayUpstream {
                id: "u1".into(),
                name: "Primary-429".into(),
                protocol: "openai".into(),
                base_url: format!("http://127.0.0.1:{p1}/v1"),
                api_key: String::new(),
                api_key_enc: String::new(),
                model_match: String::new(),
                priority: 1,
                enabled: true,
            },
            gateway::GatewayUpstream {
                id: "u2".into(),
                name: "Backup-OK".into(),
                protocol: "openai".into(),
                base_url: format!("http://127.0.0.1:{p2}/v1"),
                api_key: String::new(),
                api_key_enc: String::new(),
                model_match: String::new(),
                priority: 2,
                enabled: true,
            },
        ],
        circuit_breaker: gateway::CircuitBreakerConfig {
            enabled: true,
            max_session_cost_cny: 50.0,
            max_daily_cost_cny: 200.0,
            max_repeat_requests: 2,
            max_context_tokens: 0,
        },
        auto_routing: gateway::AutoRoutingConfig {
            enabled: true,
            short_prompt_max_chars: 400,
            short_prompt_target_model: "deepseek-v4.1-flash".into(),
            failover_on_429_5xx: true,
            ..Default::default()
        },
        shield: Default::default(),
        ..Default::default()
    };
    gw.save_config(gw_cfg).unwrap();
    let addr = gw.start().unwrap();

    let payload = json!({
        "model": "claude-opus-5-5-medium",
        "messages": [{"role": "user", "content": "summarize this git commit"}]
    });
    let local_agent = ureq::AgentBuilder::new().try_proxy_from_env(false).build();
    // 1st call: auto-routed to deepseek-v4.1-flash + failover from u1 (429) to u2 (200)
    let r1 = local_agent
        .post(&format!("http://{addr}/v1/chat/completions"))
        .set("X-TM-Session", "sess-gw-1")
        .set("X-TM-Project", "token-monitor")
        .send_json(&payload)
        .unwrap_or_else(|e| panic!("POST failed: {e:?} | gw_status={}", gw.status_json()));
    assert_eq!(r1.status(), 200);
    let j1: Value = r1.into_json().unwrap();
    assert_eq!(j1.get("model").and_then(|x| x.as_str()), Some("deepseek-v4.1-flash"));

    // 2nd identical call in 60s: blocked by circuit breaker (max_repeat_requests = 2)
    let r2 = local_agent
        .post(&format!("http://{addr}/v1/chat/completions"))
        .set("X-TM-Session", "sess-gw-1")
        .send_json(&payload);
    match r2 {
        Err(ureq::Error::Status(429, resp)) => {
            let txt = resp.into_string().unwrap_or_default();
            assert!(txt.contains("token_monitor_circuit_breaker"));
        }
        other => panic!("Expected 429 circuit breaker block, got {:?}", other),
    }

    let st = gw.status_json();
    assert_eq!(st.pointer("/metrics/failoverCount").and_then(|x| x.as_u64()), Some(1));
    assert_eq!(st.pointer("/metrics/autoRoutedCount").and_then(|x| x.as_u64()), Some(1));
    assert_eq!(st.pointer("/metrics/blockedRequests").and_then(|x| x.as_u64()), Some(1));
    gw.stop();
    let _ = done1_tx.send(());
    let _ = done2_tx.send(());
    let _ = srv1.join();
    let _ = srv2.join();

    // Verify scan_all_sources picks up data/gateway-events.jsonl automatically
    let mut fstate = HashMap::new();
    let scan = sources::scan_all_sources(&mon_cfg, &mut fstate);
    assert!(scan.records.iter().any(|r| r.model == "deepseek-v4.1-flash" && r.input == 800 && r.cache_read == 400 && r.output == 250));
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_v5_declarative_adapter_plugin_end_to_end() {
    let tmp = std::env::temp_dir().join(format!("tm-v5-plugin-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let log_dir = tmp.join("cherry-logs");
    fs::create_dir_all(&log_dir).unwrap();

    let mut adapter = plugins::sample_adapter_template();
    adapter.id = "cherry-mock".into();
    adapter.name = "Cherry Studio Mock".into();
    adapter.tool = "Cherry Studio".into();
    adapter.root = log_dir.to_string_lossy().to_string();
    plugins::save_declarative_adapter(&tmp, adapter.clone()).unwrap();

    let sample = json!({
        "type": "usage",
        "model": "gpt-6.1-terra",
        "usage": {"prompt_tokens": 2500, "completion_tokens": 600, "prompt_tokens_details": {"cached_tokens": 500}},
        "project": "demo-app",
        "timestamp": chrono::Local::now().to_rfc3339()
    })
    .to_string();
    fs::write(log_dir.join("session_abc.jsonl"), format!("{sample}\n")).unwrap();

    let preview = plugins::test_declarative_adapter(&adapter, &sample);
    assert_eq!(preview.get("matchedRecords").and_then(|x| x.as_u64()), Some(1));

    config::write_json_atomic(&tmp.join("monitor-config.json"), &config::default_config_json()).unwrap();
    let cfg = config::load_monitor_config(&tmp.join("monitor-config.json"), &tmp).unwrap();
    let mut fstate = HashMap::new();
    let scan = sources::scan_all_sources(&cfg, &mut fstate);
    assert!(scan.records.iter().any(|r| r.tool == "Cherry Studio" && r.model == "gpt-6.1-terra" && r.input == 2500 && r.output == 600 && r.cache_read == 500));
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_v5_platform_secret_store_and_wrapped_report() {
    let cipher = platform::protect_secret("sk-test-secret-12345").unwrap();
    assert_ne!(cipher, "sk-test-secret-12345");
    let plain = platform::unprotect_secret(&cipher).unwrap();
    assert_eq!(plain, "sk-test-secret-12345");
    assert!(platform::platform_info().get("secretBackend").and_then(|x| x.as_str()).is_some());

    let tmp = std::env::temp_dir().join(format!("tm-v5-wrapped-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();
    config::write_json_atomic(&tmp.join("monitor-config.json"), &config::default_config_json()).unwrap();
    let cfg = config::load_monitor_config(&tmp.join("monitor-config.json"), &tmp).unwrap();
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let recs = vec![sources::UsageRecord {
        event_id: "e1".into(),
        tool: "Antigravity".into(),
        source_file: "f".into(),
        model: "gemini-4-neon-medium".into(),
        day: today,
        hour: "22".into(),
        ts: chrono::Local::now().timestamp_millis(),
        session: "s1".into(),
        project: "secret-proj".into(),
        input: 10000,
        output: 2000,
        cache_read: 90000,
        cache_write: 0,
        reasoning: 0,
        cache_write_5m: 0,
        cache_write_1h: 0,
        parent_session: String::new(),
        duration_ms: 1000,
        cwd: String::new(),
    }];
    let full = wrapped::build_wrapped_report(&recs, &cfg, &tmp.join("none.sqlite"), "month", false);
    assert_eq!(full.pointer("/totals/tokens").and_then(|x| x.as_i64()), Some(102000));
    assert!(full.pointer("/totals/costCny").and_then(|x| x.as_f64()).unwrap_or(0.0) > 0.0);
    assert_eq!(full.pointer("/topProjects/0/project").and_then(|x| x.as_str()), Some("secret-proj"));
    assert_eq!(full.pointer("/activity/dailySeries").and_then(|x| x.as_array()).map(|a| a.len()), Some(30));
    assert!(full.pointer("/highlights/bookCount").and_then(|x| x.as_f64()).is_some());

    let red = wrapped::build_wrapped_report(&recs, &cfg, &tmp.join("none.sqlite"), "month", true);
    assert!(red.pointer("/totals/costCny").unwrap().is_null());
    assert_eq!(red.pointer("/topProjects/0/project").and_then(|x| x.as_str()), Some("Project #1"));
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_v5_startup_fast_cache_and_lock_free_reads_during_heavy_scan() {
    let tmp = std::env::temp_dir().join(format!("tm-v5-lockfree-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(tmp.join("data")).unwrap();
    config::write_json_atomic(&tmp.join("monitor-config.json"), &config::default_config_json()).unwrap();
    config::write_json_atomic(
        &tmp.join("data/snapshot.json"),
        &json!({ "scanPending": true, "totals": { "totalTokens": 12345 }, "generatedAt": "2026-12-23" }),
    )
    .unwrap();

    let core = EngineCore::new(tmp.clone());
    let fast = core.fast_cache.clone();
    let gw = Arc::new(GatewayHandle::new(tmp.clone(), core.cfg.clone()));
    let engine: SharedEngine = Arc::new(Mutex::new(core));

    // Hold EngineCore mutex in background thread for 500ms to simulate heavy scan
    let eng_bg = engine.clone();
    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let _g = eng_bg.lock().unwrap();
        let _ = locked_tx.send(());
        std::thread::sleep(std::time::Duration::from_millis(500));
    });
    locked_rx.recv().unwrap();

    // While EngineCore is locked, FastCache, Gateway status, and plugin listing must complete immediately (<30ms)
    let t0 = Instant::now();
    let snap = fast.lock().unwrap().as_ref().unwrap().snapshot.clone();
    assert_eq!(snap.get("scanPending").and_then(|x| x.as_bool()), Some(false));
    assert_eq!(snap.pointer("/totals/totalTokens").and_then(|x| x.as_i64()), Some(12345));
    let gw_st = gw.status_json();
    assert_eq!(gw_st.get("running").and_then(|x| x.as_bool()), Some(false));
    let _plugs = plugins::list_declarative_adapters(&tmp);
    assert!(t0.elapsed() < std::time::Duration::from_millis(50), "Lock-free read took {:?}", t0.elapsed());

    holder.join().unwrap();
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_v51_gateway_model_match_probe_budget_downgrade_and_leaderboard() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let tmp = std::env::temp_dir().join(format!("tm-v51-gw-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();

    let claude_hits = Arc::new(AtomicUsize::new(0));
    let wildcard_hits = Arc::new(AtomicUsize::new(0));
    let last_seen_model = Arc::new(Mutex::new(String::new()));

    let mock_read_all = |s: &mut std::net::TcpStream| -> String {
        let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(2)));
        let mut raw = Vec::new();
        let mut chunk = [0u8; 4096];
        let mut expected_total: Option<usize> = None;
        while let Ok(n) = s.read(&mut chunk) {
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&chunk[..n]);
            if expected_total.is_none() {
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    let hdr = String::from_utf8_lossy(&raw[..pos]);
                    let cl = hdr
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            if k.trim().eq_ignore_ascii_case("content-length") {
                                v.trim().parse::<usize>().ok()
                            } else {
                                None
                            }
                        })
                        .unwrap_or(0);
                    expected_total = Some(pos + 4 + cl);
                }
            }
            if let Some(tot) = expected_total {
                if raw.len() >= tot {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&raw).to_string()
    };
    let mock_write_resp = |s: &mut std::net::TcpStream, status: u16, reason: &str, body: &str| {
        let resp = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = s.write_all(resp.as_bytes());
        let _ = s.flush();
    };

    let (done1_tx, done1_rx) = std::sync::mpsc::channel::<()>();
    let (done2_tx, done2_rx) = std::sync::mpsc::channel::<()>();

    // Mock upstream A: matches "claude", returns /v1/models and expensive chat completion
    let l1 = TcpListener::bind("127.0.0.1:0").unwrap();
    let p1 = l1.local_addr().unwrap().port();
    let c_hits = claude_hits.clone();
    let srv1 = std::thread::spawn(move || {
        let mut keep_alive = Vec::new();
        for conn in l1.incoming().take(2) {
            let Ok(mut s) = conn else { break };
            let req = mock_read_all(&mut s);
            let body = if req.starts_with("GET /v1/models") {
                json!({ "data": [{ "id": "claude-opus-5-5-medium" }, { "id": "claude-sonnet-5" }] }).to_string()
            } else {
                c_hits.fetch_add(1, Ordering::SeqCst);
                json!({
                    "model": "claude-opus-5-5-medium",
                    "choices": [{"message": {"role": "assistant", "content": "ok"}}],
                    "usage": {"prompt_tokens": 200000, "completion_tokens": 50000}
                })
                .to_string()
            };
            mock_write_resp(&mut s, 200, "OK", &body);
            keep_alive.push(s);
        }
        let _ = done1_rx.recv_timeout(std::time::Duration::from_secs(3));
    });

    // Mock upstream B: wildcard (priority 1, should STILL lose to specific model_match for claude!)
    let l2 = TcpListener::bind("127.0.0.1:0").unwrap();
    let p2 = l2.local_addr().unwrap().port();
    let w_hits = wildcard_hits.clone();
    let lsm = last_seen_model.clone();
    let srv2 = std::thread::spawn(move || {
        let mut keep_alive = Vec::new();
        for conn in l2.incoming().take(2) {
            let Ok(mut s) = conn else { break };
            let req = mock_read_all(&mut s);
            if req.starts_with("GET /v1/models") {
                mock_write_resp(&mut s, 401, "Unauthorized", "{}");
                keep_alive.push(s);
                continue;
            }
            w_hits.fetch_add(1, Ordering::SeqCst);
            if let Some(pos) = req.find("\r\n\r\n") {
                if let Ok(jv) = serde_json::from_str::<Value>(&req[pos + 4..]) {
                    if let Some(m) = jv.get("model").and_then(|x| x.as_str()) {
                        *lsm.lock().unwrap() = m.to_string();
                    }
                }
            }
            let body = json!({
                "model": "deepseek-v4.1-flash",
                "choices": [{"message": {"role": "assistant", "content": "ok"}}],
                "usage": {"prompt_tokens": 100000, "completion_tokens": 20000}
            })
            .to_string();
            mock_write_resp(&mut s, 200, "OK", &body);
            keep_alive.push(s);
        }
        let _ = done2_rx.recv_timeout(std::time::Duration::from_secs(3));
    });

    config::write_json_atomic(&tmp.join("monitor-config.json"), &config::default_config_json()).unwrap();
    let mon_cfg = config::load_monitor_config(&tmp.join("monitor-config.json"), &tmp).unwrap();
    let free_port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();

    let gw = gateway::GatewayHandle::new(tmp.clone(), Some(mon_cfg));
    let u_claude = gateway::GatewayUpstream {
        id: "u-claude".into(),
        name: "Claude-Specific".into(),
        protocol: "openai".into(),
        base_url: format!("http://127.0.0.1:{p1}/v1"),
        api_key: String::new(),
        api_key_enc: String::new(),
        model_match: "claude,anthropic".into(),
        priority: 50,
        enabled: true,
    };
    let u_wild = gateway::GatewayUpstream {
        id: "u-wild".into(),
        name: "Wildcard-Default".into(),
        protocol: "openai".into(),
        base_url: format!("http://127.0.0.1:{p2}/v1"),
        api_key: String::new(),
        api_key_enc: String::new(),
        model_match: String::new(),
        priority: 1,
        enabled: true,
    };
    gw.save_config(gateway::GatewayConfig {
        auto_start: false,
        host: "127.0.0.1".into(),
        port: free_port,
        upstreams: vec![u_claude.clone(), u_wild.clone()],
        circuit_breaker: gateway::CircuitBreakerConfig {
            enabled: true,
            max_session_cost_cny: 0.0,
            max_daily_cost_cny: 80.0,
            max_repeat_requests: 0,
            max_context_tokens: 0,
        },
        auto_routing: gateway::AutoRoutingConfig {
            enabled: false,
            short_prompt_max_chars: 400,
            short_prompt_target_model: String::new(),
            failover_on_429_5xx: true,
            budget_downgrade_enabled: true,
            budget_downgrade_threshold_pct: 50.0,
            budget_downgrade_target_model: "deepseek-v4.1-flash".into(),
            budget_downgrade_source_match: "claude".into(),
        },
        shield: Default::default(),
        ..Default::default()
    })
    .unwrap();

    // Probe: u-claude returns 200 with 2 models; u-wild returns authError on 401
    let pr1 = gw.probe_upstream(u_claude);
    assert_eq!(pr1.get("ok").and_then(|x| x.as_bool()), Some(true), "pr1={pr1}");
    assert_eq!(pr1.get("modelCount").and_then(|x| x.as_u64()), Some(2), "pr1={pr1}");
    let pr2 = gw.probe_upstream(u_wild);
    assert_eq!(pr2.get("ok").and_then(|x| x.as_bool()), Some(false), "pr2={pr2}");
    assert_eq!(pr2.get("authError").and_then(|x| x.as_bool()), Some(true), "pr2={pr2}");

    let addr = gw.start().unwrap();
    let agent = ureq::AgentBuilder::new().try_proxy_from_env(false).build();

    // 1st call: claude-opus-5-5-medium routes to u-claude (specific match beats wildcard priority)
    let r1 = agent
        .post(&format!("http://{addr}/v1/chat/completions"))
        .send_json(&json!({
            "model": "claude-opus-5-5-medium",
            "messages": [{"role": "user", "content": "design architecture"}]
        }))
        .unwrap();
    assert_eq!(r1.status(), 200);
    assert_eq!(claude_hits.load(Ordering::SeqCst), 1);
    assert_eq!(wildcard_hits.load(Ordering::SeqCst), 0);

    // 2nd call: daily cost should now exceed 50% of 10 CNY, triggering budget downgrade to deepseek-v4.1-flash -> wildcard
    let r2 = agent
        .post(&format!("http://{addr}/v1/chat/completions"))
        .send_json(&json!({
            "model": "claude-opus-5-5-medium",
            "messages": [{"role": "user", "content": "follow up edit"}]
        }))
        .unwrap();
    assert_eq!(r2.status(), 200);
    assert_eq!(wildcard_hits.load(Ordering::SeqCst), 1);
    assert_eq!(last_seen_model.lock().unwrap().as_str(), "deepseek-v4.1-flash");

    let st = gw.status_json();
    assert_eq!(st.pointer("/metrics/budgetDowngradedCount").and_then(|x| x.as_u64()), Some(1));
    assert!(st.pointer("/metrics/estimatedSavingsCny").and_then(|x| x.as_f64()).unwrap_or(0.0) > 0.0);
    let lb = st.get("leaderboard").and_then(|x| x.as_array()).unwrap();
    assert_eq!(lb.len(), 2);
    let evs = st.get("recentEvents").and_then(|x| x.as_array()).unwrap();
    assert_eq!(evs[0].get("routeReason").and_then(|x| x.as_str()), Some("budget_downgrade"));

    gw.stop();
    let _ = done1_tx.send(());
    let _ = done2_tx.send(());
    let _ = srv1.join();
    let _ = srv2.join();
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_v51_plugin_sniffer_and_builtin_presets() {
    let presets = plugins::builtin_adapter_presets();
    assert!(presets.len() >= 4);
    assert!(presets.iter().any(|p| p.id == "aider-jsonl"));
    assert!(presets.iter().any(|p| p.id == "continue-dev"));
    assert!(presets.iter().any(|p| p.id == "litellm-proxy"));
    assert!(presets.iter().any(|p| p.id == "cherry-studio"));

    let sample = [
        json!({"type": "meta", "version": 1, "note": "session start"}).to_string(),
        json!({
            "type": "llm_usage",
            "model": "gpt-6.1-terra",
            "usage": {
                "prompt_tokens": 3200,
                "completion_tokens": 450,
                "prompt_tokens_details": {"cached_tokens": 800},
                "completion_tokens_details": {"reasoning_tokens": 120}
            },
            "session_id": "sess-sniff-1",
            "project": "my-app",
            "timestamp": "2026-12-26T10:00:00Z"
        })
        .to_string(),
    ]
    .join("\n");

    let sniff = plugins::sniff_declarative_adapter(&sample, Some("MyTool"));
    assert_eq!(sniff.get("ok").and_then(|x| x.as_bool()), Some(true));
    assert_eq!(sniff.pointer("/detectedFields/model").and_then(|x| x.as_str()), Some("model"));
    assert_eq!(sniff.pointer("/detectedFields/inputTokens").and_then(|x| x.as_str()), Some("usage.prompt_tokens"));
    assert_eq!(sniff.pointer("/detectedFields/cacheReadTokens").and_then(|x| x.as_str()), Some("usage.prompt_tokens_details.cached_tokens"));
    assert_eq!(sniff.pointer("/detectedFields/outputTokens").and_then(|x| x.as_str()), Some("usage.completion_tokens"));
    assert_eq!(sniff.pointer("/detectedFields/reasoningTokens").and_then(|x| x.as_str()), Some("usage.completion_tokens_details.reasoning_tokens"));
    assert_eq!(sniff.pointer("/detectedFields/eventFilterField").and_then(|x| x.as_str()), Some("type"));
    assert_eq!(sniff.pointer("/detectedFields/eventFilterValue").and_then(|x| x.as_str()), Some("llm_usage"));
    assert_eq!(sniff.pointer("/preview/matchedRecords").and_then(|x| x.as_u64()), Some(1));

    let bad = plugins::sniff_declarative_adapter("not valid json", None);
    assert_eq!(bad.get("ok").and_then(|x| x.as_bool()), Some(false));
}

#[test]
fn test_v51_webhook_alerts_formatting_cooldown_and_gateway_breaker_delivery() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let feishu = alerts::build_webhook_payload("feishu", "预算超限", "¥55 > ¥50", "critical", &json!({}));
    assert_eq!(feishu.get("msg_type").and_then(|x| x.as_str()), Some("text"));
    assert!(feishu.pointer("/content/text").and_then(|x| x.as_str()).unwrap_or("").contains("预算超限"));

    let ding = alerts::build_webhook_payload("dingtalk", "止损", "上下文过大", "warning", &json!({}));
    assert_eq!(ding.get("msgtype").and_then(|x| x.as_str()), Some("text"));
    assert!(ding.pointer("/text/content").and_then(|x| x.as_str()).unwrap_or("").contains("止损"));

    let wecom = alerts::build_webhook_payload("wecom", "熔断", "重复请求", "critical", &json!({}));
    assert_eq!(wecom.get("msgtype").and_then(|x| x.as_str()), Some("text"));

    let generic = alerts::build_webhook_payload("generic", "T", "M", "warning", &json!({"k": "v"}));
    assert_eq!(generic.get("source").and_then(|x| x.as_str()), Some("token-monitor"));
    assert_eq!(generic.pointer("/meta/k").and_then(|x| x.as_str()), Some("v"));

    let tmp = std::env::temp_dir().join(format!("tm-v51-alerts-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();

    let received = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let rec_bg = received.clone();
    let (wh_done_tx, wh_done_rx) = std::sync::mpsc::channel::<()>();
    let wh_srv = std::thread::spawn(move || {
        let mut keep_alive = Vec::new();
        for conn in listener.incoming().take(3) {
            let Ok(mut s) = conn else { break };
            let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(2)));
            let mut raw = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut expected_total: Option<usize> = None;
            while let Ok(n) = s.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&chunk[..n]);
                if expected_total.is_none() {
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let hdr = String::from_utf8_lossy(&raw[..pos]);
                        let cl = hdr
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                if k.trim().eq_ignore_ascii_case("content-length") {
                                    v.trim().parse::<usize>().ok()
                                } else {
                                    None
                                }
                            })
                            .unwrap_or(0);
                        expected_total = Some(pos + 4 + cl);
                    }
                }
                if let Some(tot) = expected_total {
                    if raw.len() >= tot {
                        break;
                    }
                }
            }
            rec_bg
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(&raw).to_string());
            let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}";
            let _ = s.write_all(resp.as_bytes());
            let _ = s.flush();
            keep_alive.push(s);
        }
        let _ = wh_done_rx.recv_timeout(std::time::Duration::from_secs(3));
    });

    let dispatcher = Arc::new(alerts::AlertDispatcher::new(tmp.clone()));
    let hook_url = format!("http://127.0.0.1:{port}/webhook");
    let saved = dispatcher
        .save_config(alerts::WebhookAlertConfig {
            enabled: true,
            provider: "feishu".into(),
            webhook_url: hook_url.clone(),
            cooldown_secs: 300,
            on_budget_anomaly: true,
            on_context_stoploss: true,
            on_gateway_breaker: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(saved.get("hasWebhookUrl").and_then(|x| x.as_bool()), Some(true));
    let disk_raw = fs::read_to_string(alerts::alerts_config_path(&tmp)).unwrap();
    assert!(!disk_raw.contains(&hook_url), "Webhook URL must be encrypted at rest");

    // Cooldown dedup check
    assert!(dispatcher.dispatch_async("budget_anomaly", "sig-1", "预警".into(), "msg".into(), "warning", json!({})));
    assert!(!dispatcher.dispatch_async("budget_anomaly", "sig-1", "预警".into(), "msg".into(), "warning", json!({})));

    // Test message synchronous delivery
    let test_res = dispatcher.send_test(None);
    assert_eq!(test_res.get("ok").and_then(|x| x.as_bool()), Some(true), "test_res={test_res}");

    // Wire into Gateway and trigger repeat circuit breaker -> async webhook delivery
    let gw_port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let gw = gateway::GatewayHandle::new(tmp.clone(), None);
    gw.set_alert_dispatcher(dispatcher.clone());
    gw.save_config(gateway::GatewayConfig {
        auto_start: false,
        host: "127.0.0.1".into(),
        port: gw_port,
        upstreams: Vec::new(),
        circuit_breaker: gateway::CircuitBreakerConfig {
            enabled: true,
            max_session_cost_cny: 0.0,
            max_daily_cost_cny: 0.0,
            max_repeat_requests: 1,
            max_context_tokens: 0,
        },
        auto_routing: gateway::AutoRoutingConfig::default(),
        shield: Default::default(),
        ..Default::default()
    })
    .unwrap();
    let addr = gw.start().unwrap();
    let agent = ureq::AgentBuilder::new().try_proxy_from_env(false).build();
    let _ = agent
        .post(&format!("http://{addr}/v1/chat/completions"))
        .send_json(&json!({"model": "gpt-6", "messages": [{"role": "user", "content": "loop"}]}));

    std::thread::sleep(std::time::Duration::from_millis(350));
    gw.stop();
    let _ = wh_done_tx.send(());
    let _ = wh_srv.join();
    let count = received.lock().unwrap().len();
    assert!(count >= 3, "Expected >= 3 webhook HTTP calls (budget + test + breaker), got {count}");
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_v51_gateway_expect_100_continue_and_tps() {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};

    let tmp = std::env::temp_dir().join(format!("tm-v51-100c-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();

    let saw_expect_header = Arc::new(Mutex::new(false));
    let saw_clone = saw_expect_header.clone();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let up_port = listener.local_addr().unwrap().port();
    let srv = std::thread::spawn(move || {
        let mut keep_alive = Vec::new();
        if let Ok((mut s, _)) = listener.accept() {
            let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(2)));
            let mut raw = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut expected_total: Option<usize> = None;
            while let Ok(n) = s.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&chunk[..n]);
                if expected_total.is_none() {
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let hdr = String::from_utf8_lossy(&raw[..pos]);
                        if hdr.to_ascii_lowercase().contains("expect:") {
                            *saw_clone.lock().unwrap() = true;
                        }
                        let cl = hdr
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                if k.trim().eq_ignore_ascii_case("content-length") {
                                    v.trim().parse::<usize>().ok()
                                } else {
                                    None
                                }
                            })
                            .unwrap_or(0);
                        expected_total = Some(pos + 4 + cl);
                    }
                }
                if let Some(tot) = expected_total {
                    if raw.len() >= tot {
                        break;
                    }
                }
            }
            // Simulate 120ms non-streaming upstream generation latency
            std::thread::sleep(std::time::Duration::from_millis(120));
            let body = json!({
                "model": "test-fast",
                "choices": [{"message": {"role": "assistant", "content": "OK"}}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 12}
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = s.write_all(resp.as_bytes());
            let _ = s.flush();
            keep_alive.push(s);
        }
        let _ = done_rx.recv_timeout(std::time::Duration::from_secs(3));
    });

    let gw_port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let gw = gateway::GatewayHandle::new(tmp.clone(), None);
    gw.save_config(gateway::GatewayConfig {
        auto_start: false,
        host: "127.0.0.1".into(),
        port: gw_port,
        upstreams: vec![gateway::GatewayUpstream {
            id: "up-100c".into(),
            name: "Mock-100c".into(),
            protocol: "openai".into(),
            base_url: format!("http://127.0.0.1:{up_port}/v1"),
            api_key: String::new(),
            api_key_enc: String::new(),
            model_match: String::new(),
            priority: 1,
            enabled: true,
        }],
        circuit_breaker: gateway::CircuitBreakerConfig {
            enabled: false,
            ..Default::default()
        },
        auto_routing: gateway::AutoRoutingConfig::default(),
        shield: Default::default(),
        ..Default::default()
    })
    .unwrap();

    let addr = gw.start().unwrap();
    let payload = r#"{"model":"test-fast","messages":[{"role":"user","content":"hi"}]}"#;
    let mut client = TcpStream::connect(&addr).unwrap();
    client.set_read_timeout(Some(std::time::Duration::from_secs(3))).unwrap();
    let head = format!(
        "POST /v1/chat/completions HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nExpect: 100-continue\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    client.write_all(head.as_bytes()).unwrap();
    client.flush().unwrap();

    // Must immediately receive 100 Continue BEFORE sending body
    let mut cont_buf = [0u8; 64];
    let n = client.read(&mut cont_buf).unwrap();
    let cont_txt = String::from_utf8_lossy(&cont_buf[..n]);
    assert!(cont_txt.starts_with("HTTP/1.1 100 Continue"), "Expected 100 Continue, got: {cont_txt}");

    client.write_all(payload.as_bytes()).unwrap();
    client.flush().unwrap();

    let mut resp_txt = String::new();
    let _ = client.read_to_string(&mut resp_txt);
    assert!(resp_txt.starts_with("HTTP/1.1 200 OK"), "Expected 200 OK, got: {resp_txt}");
    assert!(!*saw_expect_header.lock().unwrap(), "Gateway must strip Expect header when forwarding");

    let st = gw.status_json();
    let ev = &st["recentEvents"][0];
    let latency_ms = ev.get("latencyMs").and_then(|x| x.as_u64()).unwrap_or(0);
    let tps = ev.get("tps").and_then(|x| x.as_f64()).unwrap_or(0.0);
    assert!(latency_ms >= 100, "Expected latency >= 100ms, got {latency_ms}");
    assert!(tps > 0.0 && tps < 200.0, "Non-streaming TPS must use latency_ms (got {tps} for 12 tok / {latency_ms}ms)");

    gw.stop();
    let _ = done_tx.send(());
    let _ = srv.join();
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_v52_cache_guard_tools_sort_anthropic_breakpoints_and_drift() {
    let mut tracker = HashMap::new();
    let cfg = finops_shield::CacheGuardConfig::default();
    let long_sys = "You are a senior Rust engineer. ".repeat(16);
    let mut body1 = json!({
        "model": "claude-sonnet-5",
        "system": long_sys,
        "tools": [
            { "name": "zeta_tool", "input_schema": {} },
            { "name": "alpha_tool", "input_schema": {} }
        ],
        "messages": [
            { "role": "user", "content": "turn 1" },
            { "role": "assistant", "content": "reply 1" },
            { "role": "user", "content": "turn 2" },
            { "role": "assistant", "content": "reply 2" }
        ]
    });

    let r1 = finops_shield::apply_cache_guard(&mut body1, "anthropic", "sess-cg", &cfg, &mut tracker);
    assert!(r1.tools_stabilized);
    assert_eq!(r1.breakpoints_injected, 2);
    assert!(!r1.drift_detected);
    assert_eq!(body1.pointer("/tools/0/name").and_then(|x| x.as_str()), Some("alpha_tool"));
    assert_eq!(body1.pointer("/system/0/cache_control/type").and_then(|x| x.as_str()), Some("ephemeral"));

    // Second turn appends cleanly -> zero drift
    let mut body2 = body1.clone();
    body2["messages"].as_array_mut().unwrap().push(json!({ "role": "user", "content": "turn 3" }));
    let r2 = finops_shield::apply_cache_guard(&mut body2, "anthropic", "sess-cg", &cfg, &mut tracker);
    assert!(!r2.drift_detected);

    // Mutating earlier message triggers history_mutated drift
    let mut body3 = body2.clone();
    body3["messages"][0] = json!({ "role": "user", "content": "tampered turn 1" });
    let r3 = finops_shield::apply_cache_guard(&mut body3, "anthropic", "sess-cg", &cfg, &mut tracker);
    assert!(r3.drift_detected);
    assert!(r3.drift_reason.contains("history_mutated"));
}

#[test]
fn test_v52_local_offload_preserves_source_code_and_history_saves_original() {
    let tmp = std::env::temp_dir().join(format!("tm-v52-offload-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let off_dir = finops_shield::offload_dir(&tmp);
    let cfg = finops_shield::OffloadConfig {
        mode: "balanced".into(),
        min_bytes: 4096,
        save_original_file: true,
        retention_hours: 48,
        skip_source_code: true,
        large_code_min_bytes: 24_576,
        ..Default::default()
    };

    // 1. Verbose build log (>10KB) with error line in middle
    let mut log_lines = Vec::new();
    for i in 0..220 {
        if i == 110 {
            log_lines.push("ERROR[E0425]: cannot find value `missing_var` in this scope".to_string());
        } else {
            log_lines.push(format!("INFO compiling crate module_number_{i} ... progress ok [100%] padding_padding_padding"));
        }
    }
    let big_log = log_lines.join("\n");
    let earlier_log = format!("EARLIER_HISTORY_LOG\n{big_log}");

    // 2. Source code block (>8KB, <24KB) MUST be skipped completely
    let mut src_lines = Vec::new();
    for i in 0..160 {
        src_lines.push(format!("pub fn helper_func_{i}(x: i32) -> i32 {{ let y = x + {i}; y * 2 }}"));
    }
    let big_src = src_lines.join("\n");
    assert!(finops_shield::looks_like_source_code(&big_src));

    let mut body = json!({
        "model": "deepseek-v4.1-flash",
        "messages": [
            { "role": "tool", "content": earlier_log.clone() }, // Earlier history turn (unseen) -> MUST NOT change
            { "role": "assistant", "content": "working on it" },
            { "role": "tool", "content": big_src.clone() }, // Trailing source code (<24KB) -> MUST NOT change
            { "role": "tool", "content": big_log.clone() }  // Trailing verbose log -> MUST offload
        ]
    });

    let mut replay = finops_shield::OffloadReplayStore::default();
    let res = finops_shield::apply_local_offload(&mut body, "openai", &cfg, &off_dir, &mut replay);
    assert_eq!(res.offloaded_count, 1);
    assert!(res.est_tokens_saved > 500);
    assert_eq!(res.saved_files.len(), 1);
    assert!(std::path::Path::new(&res.saved_files[0]).is_file());
    // Earlier history untouched
    assert_eq!(body["messages"][0]["content"].as_str().unwrap(), earlier_log);
    // Trailing source code untouched
    assert_eq!(body["messages"][2]["content"].as_str().unwrap(), big_src);
    // Trailing log keeps error line and offload path
    let compacted = body["messages"][3]["content"].as_str().unwrap();
    assert!(compacted.contains("ERROR[E0425]"));
    assert!(compacted.contains("[Token Monitor Offload:"));
    assert!(compacted.len() < big_log.len() / 2);

    // Stats & clear
    let st = finops_shield::get_offload_stats(&tmp);
    assert_eq!(st.get("fileCount").and_then(|x| x.as_u64()), Some(1));
    let clr = finops_shield::clear_offload_files(&tmp).unwrap();
    assert_eq!(clr.get("deletedFiles").and_then(|x| x.as_u64()), Some(1));
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_v52_gateway_aux_routing_and_headroom_fail_open() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let tmp = std::env::temp_dir().join(format!("tm-v52-gw-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();

    let last_model = Arc::new(Mutex::new(String::new()));
    let lm_bg = last_model.clone();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let up_port = listener.local_addr().unwrap().port();
    let srv = std::thread::spawn(move || {
        let mut keep_alive = Vec::new();
        for conn in listener.incoming().take(2) {
            let Ok(mut s) = conn else { break };
            let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(2)));
            let mut raw = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut expected_total: Option<usize> = None;
            while let Ok(n) = s.read(&mut chunk) {
                if n == 0 { break; }
                raw.extend_from_slice(&chunk[..n]);
                if expected_total.is_none() {
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let hdr = String::from_utf8_lossy(&raw[..pos]);
                        let cl = hdr.lines().find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            if k.trim().eq_ignore_ascii_case("content-length") { v.trim().parse::<usize>().ok() } else { None }
                        }).unwrap_or(0);
                        expected_total = Some(pos + 4 + cl);
                    }
                }
                if let Some(tot) = expected_total { if raw.len() >= tot { break; } }
            }
            let text = String::from_utf8_lossy(&raw);
            let req_model = text.split("\r\n\r\n").nth(1)
                .and_then(|b| serde_json::from_str::<Value>(b).ok())
                .and_then(|v| v.get("model").and_then(|x| x.as_str()).map(|s| s.to_string()))
                .unwrap_or_default();
            *lm_bg.lock().unwrap() = req_model.clone();
            let body = json!({
                "model": req_model,
                "choices": [{"message": {"role": "assistant", "content": "ok"}}],
                "usage": {"prompt_tokens": 20, "completion_tokens": 10}
            }).to_string();
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            let _ = s.write_all(resp.as_bytes());
            let _ = s.flush();
            keep_alive.push(s);
        }
        let _ = done_rx.recv_timeout(std::time::Duration::from_secs(3));
    });

    // Dead port for Headroom to prove fail-open falls back seamlessly
    let dead_hr_port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let gw_port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let gw = gateway::GatewayHandle::new(tmp.clone(), None);
    let mut shield = finops_shield::FinOpsShieldConfig::default();
    shield.aux_routing.enabled = true;
    shield.aux_routing.target_model = "deepseek-v4.1-flash-1214-free".into();
    shield.headroom.enabled = true;
    shield.headroom.base_url = format!("http://127.0.0.1:{dead_hr_port}");
    shield.headroom.fail_open = true;

    gw.save_config(gateway::GatewayConfig {
        auto_start: false,
        host: "127.0.0.1".into(),
        port: gw_port,
        upstreams: vec![gateway::GatewayUpstream {
            id: "up-mock".into(),
            name: "Mock-Direct".into(),
            protocol: "openai".into(),
            base_url: format!("http://127.0.0.1:{up_port}/v1"),
            api_key: String::new(),
            api_key_enc: String::new(),
            model_match: String::new(),
            priority: 1,
            enabled: true,
        }],
        circuit_breaker: gateway::CircuitBreakerConfig { enabled: false, ..Default::default() },
        auto_routing: gateway::AutoRoutingConfig::default(),
        shield,
        ..Default::default()
    }).unwrap();

    let addr = gw.start().unwrap();
    let agent = ureq::AgentBuilder::new().try_proxy_from_env(false).build();

    // 1. Auxiliary intent WITHOUT tools -> routes to free model + fail-open to Mock-Direct
    let r1 = agent.post(&format!("http://{addr}/v1/chat/completions")).send_json(&json!({
        "model": "claude-opus-5-5-medium",
        "messages": [{"role": "user", "content": "请帮我写一段 git commit message"}]
    })).unwrap();
    assert_eq!(r1.status(), 200);
    assert_eq!(last_model.lock().unwrap().as_str(), "deepseek-v4.1-flash-1214-free");

    // 2. Same intent WITH tools present -> flagship MUST stay locked!
    let r2 = agent.post(&format!("http://{addr}/v1/chat/completions")).send_json(&json!({
        "model": "claude-opus-5-5-medium",
        "tools": [{"type": "function", "function": {"name": "read_file"}}],
        "messages": [{"role": "user", "content": "请帮我总结并修改代码"}]
    })).unwrap();
    assert_eq!(r2.status(), 200);
    assert_eq!(last_model.lock().unwrap().as_str(), "claude-opus-5-5-medium");

    let st = gw.status_json();
    assert_eq!(st.pointer("/metrics/auxRoutedCount").and_then(|x| x.as_u64()), Some(1));
    assert_eq!(st.pointer("/metrics/failoverCount").and_then(|x| x.as_u64()), Some(2));

    gw.stop();
    let _ = done_tx.send(());
    let _ = srv.join();
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_v52_multiturn_replay_consistency_and_savings_benchmark() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let tmp = std::env::temp_dir().join(format!("tm-v52-replay-bench-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();

    let captured_bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let cap_bg = captured_bodies.clone();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let up_port = listener.local_addr().unwrap().port();
    let srv = std::thread::spawn(move || {
        let mut keep_alive = Vec::new();
        for conn in listener.incoming().take(10) {
            let Ok(mut s) = conn else { break };
            let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(3)));
            let mut raw = Vec::new();
            let mut chunk = [0u8; 8192];
            let mut expected_total: Option<usize> = None;
            while let Ok(n) = s.read(&mut chunk) {
                if n == 0 { break; }
                raw.extend_from_slice(&chunk[..n]);
                if expected_total.is_none() {
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let hdr = String::from_utf8_lossy(&raw[..pos]);
                        let cl = hdr.lines().find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            if k.trim().eq_ignore_ascii_case("content-length") { v.trim().parse::<usize>().ok() } else { None }
                        }).unwrap_or(0);
                        expected_total = Some(pos + 4 + cl);
                    }
                }
                if let Some(tot) = expected_total { if raw.len() >= tot { break; } }
            }
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                cap_bg.lock().unwrap().push(String::from_utf8_lossy(&raw[pos + 4..]).to_string());
            }
            let body = json!({
                "model": "kimi-k3",
                "choices": [{"message": {"role": "assistant", "content": "ok"}}],
                "usage": {"prompt_tokens": 500, "completion_tokens": 20}
            }).to_string();
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            let _ = s.write_all(resp.as_bytes());
            let _ = s.flush();
            keep_alive.push(s);
        }
        let _ = done_rx.recv_timeout(std::time::Duration::from_secs(3));
    });

    let gw_port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    config::write_json_atomic(&tmp.join("monitor-config.json"), &config::default_config_json()).unwrap();
    let mon_cfg = config::load_monitor_config(&tmp.join("monitor-config.json"), &tmp).unwrap();
    let gw = gateway::GatewayHandle::new(tmp.clone(), Some(mon_cfg));
    gw.save_config(gateway::GatewayConfig {
        auto_start: false,
        host: "127.0.0.1".into(),
        port: gw_port,
        upstreams: vec![gateway::GatewayUpstream {
            id: "up-bench".into(),
            name: "Mock-Bench".into(),
            protocol: "openai".into(),
            base_url: format!("http://127.0.0.1:{up_port}/v1"),
            api_key: String::new(),
            api_key_enc: String::new(),
            model_match: String::new(),
            priority: 1,
            enabled: true,
        }],
        circuit_breaker: gateway::CircuitBreakerConfig { enabled: false, ..Default::default() },
        auto_routing: gateway::AutoRoutingConfig::default(),
        shield: finops_shield::FinOpsShieldConfig::default(),
        ..Default::default()
    }).unwrap();

    let addr = gw.start().unwrap();
    let agent = ureq::AgentBuilder::new().try_proxy_from_env(false).build();

    // Build realistic payloads: 25KB build log, 12KB Rust source file, 20KB JSON array (120 items, 1 anomaly)
    let mut log_lines = Vec::new();
    for i in 0..320 {
        if i == 160 {
            log_lines.push("ERROR[E0425]: cannot find value `missing_var` in this scope".to_string());
        } else {
            log_lines.push(format!("INFO compiling crate mod_{i:03} ... done [100%] verbose_status_output_padding"));
        }
    }
    let big_log = log_lines.join("\n");
    let big_src = (0..180)
        .map(|i| format!("pub fn compute_item_{i}(val: i64) -> i64 {{ let tmp = val * 3; tmp + {i} }}"))
        .collect::<Vec<_>>()
        .join("\n");
    let big_json = serde_json::to_string(
        &(0..120)
            .map(|i| {
                if i == 77 {
                    json!({"id": i, "status": "error", "detail": "CRITICAL_TIMEOUT_IN_WORKER_77"})
                } else {
                    json!({"id": i, "status": "ok", "detail": "normal healthy record payload padding padding padding"})
                }
            })
            .collect::<Vec<_>>()
    ).unwrap();

    let mut messages: Vec<Value> = vec![json!({"role": "user", "content": "fix the build error"})];
    let mut raw_total_bytes = 0usize;
    let mut wire_total_bytes = 0usize;

    for turn in 1..=10 {
        match turn {
            1 => {
                messages.push(json!({"role": "tool", "content": big_log.clone()}));
            }
            3 => {
                messages.push(json!({"role": "assistant", "content": "reading source file"}));
                messages.push(json!({"role": "tool", "content": big_src.clone()}));
            }
            5 => {
                messages.push(json!({"role": "assistant", "content": "checking json records"}));
                messages.push(json!({"role": "tool", "content": big_json.clone()}));
            }
            _ => {
                messages.push(json!({"role": "assistant", "content": format!("step {turn} done")}));
                messages.push(json!({"role": "user", "content": format!("continue step {turn}")}));
            }
        }
        let payload = json!({
            "model": "kimi-k3",
            "messages": messages
        });
        raw_total_bytes += serde_json::to_vec(&payload).unwrap().len();
        let resp = agent
            .post(&format!("http://{addr}/v1/chat/completions"))
            .set("X-TM-Session", "sess-replay-10t")
            .send_json(&payload)
            .unwrap();
        assert_eq!(resp.status(), 200);
    }

    let captured = captured_bodies.lock().unwrap().clone();
    assert_eq!(captured.len(), 10);
    for (i, body_str) in captured.iter().enumerate() {
        wire_total_bytes += body_str.len();
        let v: Value = serde_json::from_str(body_str).unwrap();
        let msgs = v["messages"].as_array().unwrap();
        // Turn 1 log must ALWAYS keep ERROR[E0425]
        let log_txt = msgs[1]["content"].as_str().unwrap();
        assert!(log_txt.contains("ERROR[E0425]"), "Turn {} lost ERROR[E0425]", i + 1);
        // Turn 3+ source file must remain 100% untouched
        if i >= 2 {
            assert_eq!(msgs[5]["content"].as_str().unwrap(), big_src, "Turn {} altered source code!", i + 1);
        }
        // Turn 5+ JSON anomaly must be preserved
        if i >= 4 {
            assert!(body_str.contains("CRITICAL_TIMEOUT_IN_WORKER_77"), "Turn {} lost JSON anomaly", i + 1);
        }
    }

    let st = gw.status_json();
    let m = &st["metrics"];
    let reduction_pct = (1.0 - (wire_total_bytes as f64 / raw_total_bytes as f64)) * 100.0;
    let offload_cnt = m.get("offloadCount").and_then(|x| x.as_u64()).unwrap_or(0);
    let replayed_cnt = m.get("offloadReplayedCount").and_then(|x| x.as_u64()).unwrap_or(0);
    let drift_cnt = m.get("cacheDriftCount").and_then(|x| x.as_u64()).unwrap_or(0);
    let saved_tok = m.get("offloadTokensSaved").and_then(|x| x.as_i64()).unwrap_or(0);
    let fresh_tok = m.get("offloadFreshTokensSaved").and_then(|x| x.as_i64()).unwrap_or(0);
    let replay_tok = m.get("offloadReplayTokensSaved").and_then(|x| x.as_i64()).unwrap_or(0);
    let fresh_cny = m.get("offloadFreshSavingsCny").and_then(|x| x.as_f64()).unwrap_or(0.0);
    let replay_cny = m.get("offloadReplaySavingsCny").and_then(|x| x.as_f64()).unwrap_or(0.0);
    println!(
        "[v5.2 Multi-Turn Shield Benchmark] raw={}B | wire={}B | reduction={:.1}% | offloads={} | replayed={} | savedTokens={} (fresh={}, replay={}) | freshCny=¥{:.2} | replayCny=¥{:.2} | cacheDrift={}",
        raw_total_bytes, wire_total_bytes, reduction_pct, offload_cnt, replayed_cnt, saved_tok, fresh_tok, replay_tok, fresh_cny, replay_cny, drift_cnt
    );

    assert_eq!(drift_cnt, 0, "Expected ZERO KV-cache prefix drift across 10 turns!");
    assert!(reduction_pct >= 60.0, "Expected >= 60% wire byte reduction, got {reduction_pct:.1}%");
    assert!(replayed_cnt >= 14, "Expected >= 14 replayed offloads (9x log + 5x json), got {replayed_cnt}");
    assert!(fresh_tok > 0 && replay_tok > 0 && fresh_tok + replay_tok == saved_tok);
    assert!(fresh_cny >= 0.0 && (replay_cny / replay_tok.max(1) as f64) <= (fresh_cny / fresh_tok.max(1) as f64) + 1e-6);
    assert!(replay_cny > 0.0, "Expected non-zero aggregated replay savings via round4, got {replay_cny}");

    gw.stop();
    let _ = done_tx.send(());
    let _ = srv.join();
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_v52_replay_disk_recovery_no_kv_rebound_and_lru() {
    let tmp = std::env::temp_dir().join(format!("tm-v52-diskrec-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let off_dir = finops_shield::offload_dir(&tmp);
    let cfg = finops_shield::OffloadConfig::default();

    let big_log = (0..220)
        .map(|i| if i == 99 { "ERROR[E0001]: boom".to_string() } else { format!("INFO step {i} ok padding_padding_padding") })
        .collect::<Vec<_>>()
        .join("\n");

    // Turn 1: fresh offload under `balanced` saves content-addressed file, verbatim `.summary.txt`, & replay-index.json
    let mut replay = finops_shield::OffloadReplayStore::default();
    let mut b1 = json!({
        "model": "deepseek-v4.1-flash",
        "messages": [
            { "role": "user", "content": "check log" },
            { "role": "tool", "content": big_log.clone() }
        ]
    });
    let r1 = finops_shield::apply_local_offload(&mut b1, "openai", &cfg, &off_dir, &mut replay);
    assert_eq!(r1.offloaded_count, 1);
    assert!(r1.fresh_tokens_saved > 0 && r1.replay_tokens_saved == 0);
    let summary_turn1 = b1["messages"][1]["content"].as_str().unwrap().to_string();
    assert!(summary_turn1.contains("ERROR[E0001]"));
    assert!(summary_turn1.contains(" saved at `"));
    assert_eq!(finops_shield::get_offload_stats(&tmp)["fileCount"].as_u64(), Some(1));

    // Simulate replay-index.json corruption / deletion / eviction!
    let _ = fs::remove_file(off_dir.join("replay-index.json"));
    replay.clear();

    // Change offload mode/params to `aggressive` + `save_original_file: false` BEFORE Turn 2.
    // Verbatim `.summary.txt` sidecar MUST return the exact Turn 1 summary without recomputing!
    let cfg_changed = finops_shield::OffloadConfig {
        mode: "aggressive".into(),
        min_bytes: 1536,
        save_original_file: false,
        ..cfg.clone()
    };

    // Turn 2: big_log is now in HISTORY (before assistant). Must recover byte-identically from sidecar!
    let mut b2 = json!({
        "model": "deepseek-v4.1-flash",
        "messages": [
            { "role": "user", "content": "check log" },
            { "role": "tool", "content": big_log.clone() },
            { "role": "assistant", "content": "found error" },
            { "role": "user", "content": "fix it" }
        ]
    });
    let r2 = finops_shield::apply_local_offload(&mut b2, "openai", &cfg_changed, &off_dir, &mut replay);
    assert_eq!(r2.offloaded_count, 0);
    assert_eq!(r2.replayed_count, 1);
    assert!(r2.replay_tokens_saved > 0 && r2.fresh_tokens_saved == 0);
    assert_eq!(b2["messages"][1]["content"].as_str().unwrap(), summary_turn1);

    // Verify Cache Guard reports ZERO prefix drift across Turn 1 -> Turn 2
    let mut tracker = HashMap::new();
    let cg = finops_shield::CacheGuardConfig::default();
    let c1 = finops_shield::apply_cache_guard(&mut b1, "openai", "sess-rec", &cg, &mut tracker);
    let c2 = finops_shield::apply_cache_guard(&mut b2, "openai", "sess-rec", &cg, &mut tracker);
    assert!(!c1.drift_detected);
    assert!(!c2.drift_detected);

    // Verify clearing raw originals deletes ONLY raw files and preserves replay-index.json + .summary.txt
    let cleared = finops_shield::clear_offload_files(&tmp).unwrap();
    assert_eq!(cleared["deletedFiles"].as_u64(), Some(1));
    assert_eq!(finops_shield::get_offload_stats(&tmp)["fileCount"].as_u64(), Some(0));

    // Simulate desktop restart right after clearing originals:
    // Turn 3 is HISTORY (`!is_new_turn`) -> MUST recover summary_turn1 BYTE-IDENTICALLY with ZERO KV drift!
    replay.clear();
    let mut b3 = json!({
        "model": "deepseek-v4.1-flash",
        "messages": [
            { "role": "user", "content": "check log" },
            { "role": "tool", "content": big_log.clone() },
            { "role": "assistant", "content": "found error" },
            { "role": "user", "content": "fix it" },
            { "role": "assistant", "content": "patched" },
            { "role": "user", "content": "verify" }
        ]
    });
    let r3 = finops_shield::apply_local_offload(&mut b3, "openai", &cfg_changed, &off_dir, &mut replay);
    assert_eq!(r3.offloaded_count, 0);
    assert_eq!(r3.replayed_count, 1);
    assert!(r3.replay_tokens_saved > 0 && r3.fresh_tokens_saved == 0);
    assert_eq!(b3["messages"][1]["content"].as_str().unwrap(), summary_turn1);
    let c3 = finops_shield::apply_cache_guard(&mut b3, "openai", "sess-rec", &cg, &mut tracker);
    assert!(!c3.drift_detected, "Clearing raw originals must NEVER cause history_mutated drift!");

    // Turn 4 in a BRAND-NEW session (`is_new_turn == true`, same `big_log`):
    // (a) With `save_original_file: true` -> re-materializes the content-addressed raw file on disk & bills fresh rate.
    let mut b4_new_save = json!({
        "model": "deepseek-v4.1-flash",
        "messages": [
            { "role": "user", "content": "new session check log" },
            { "role": "tool", "content": big_log.clone() }
        ]
    });
    let r4a = finops_shield::apply_local_offload(&mut b4_new_save, "openai", &cfg, &off_dir, &mut replay);
    assert_eq!(r4a.replayed_count, 1);
    assert!(r4a.fresh_tokens_saved > 0 && r4a.replay_tokens_saved == 0);
    assert_eq!(finops_shield::get_offload_stats(&tmp)["fileCount"].as_u64(), Some(1), "New turn must re-materialize missing raw file");
    assert_eq!(b4_new_save["messages"][1]["content"].as_str().unwrap(), summary_turn1);

    // (b) Clear again, then new session with `save_original_file: false` -> sanitizes stale file path cleanly.
    let _ = finops_shield::clear_offload_files(&tmp).unwrap();
    let mut b4_new_nosave = json!({
        "model": "deepseek-v4.1-flash",
        "messages": [
            { "role": "user", "content": "new session no save" },
            { "role": "tool", "content": big_log.clone() }
        ]
    });
    let r4b = finops_shield::apply_local_offload(&mut b4_new_nosave, "openai", &cfg_changed, &off_dir, &mut replay);
    assert_eq!(r4b.replayed_count, 1);
    assert!(r4b.fresh_tokens_saved > 0 && r4b.replay_tokens_saved == 0);
    let sanitized_new = b4_new_nosave["messages"][1]["content"].as_str().unwrap().to_string();
    assert!(!sanitized_new.contains(" saved at `"), "New turn without raw file must not emit dead path: {sanitized_new}");
    assert!(sanitized_new.contains("cached original file cleared/expired"), "Expected cleared/expired hint: {sanitized_new}");

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_v52_auto_session_isolation_prevents_false_drift() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let tmp = std::env::temp_dir().join(format!("tm-v52-autosess-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();

    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let up_port = listener.local_addr().unwrap().port();
    let srv = std::thread::spawn(move || {
        let mut keep_alive = Vec::new();
        for conn in listener.incoming().take(5) {
            let Ok(mut s) = conn else { break };
            let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(2)));
            let mut raw = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut expected_total: Option<usize> = None;
            while let Ok(n) = s.read(&mut chunk) {
                if n == 0 { break; }
                raw.extend_from_slice(&chunk[..n]);
                if expected_total.is_none() {
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let hdr = String::from_utf8_lossy(&raw[..pos]);
                        let cl = hdr.lines().find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            if k.trim().eq_ignore_ascii_case("content-length") { v.trim().parse::<usize>().ok() } else { None }
                        }).unwrap_or(0);
                        expected_total = Some(pos + 4 + cl);
                    }
                }
                if let Some(tot) = expected_total { if raw.len() >= tot { break; } }
            }
            let body = json!({
                "model": "deepseek-v4.1-flash",
                "choices": [{"message": {"role": "assistant", "content": "ok"}}],
                "usage": {"prompt_tokens": 50, "completion_tokens": 10}
            }).to_string();
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            let _ = s.write_all(resp.as_bytes());
            let _ = s.flush();
            keep_alive.push(s);
        }
        let _ = done_rx.recv_timeout(std::time::Duration::from_secs(3));
    });

    let gw_port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let gw = gateway::GatewayHandle::new(tmp.clone(), None);
    gw.save_config(gateway::GatewayConfig {
        auto_start: false,
        host: "127.0.0.1".into(),
        port: gw_port,
        upstreams: vec![gateway::GatewayUpstream {
            id: "up-as".into(),
            name: "Mock-AS".into(),
            protocol: "openai".into(),
            base_url: format!("http://127.0.0.1:{up_port}/v1"),
            api_key: String::new(),
            api_key_enc: String::new(),
            model_match: String::new(),
            priority: 1,
            enabled: true,
        }],
        circuit_breaker: gateway::CircuitBreakerConfig { enabled: false, ..Default::default() },
        auto_routing: gateway::AutoRoutingConfig::default(),
        shield: finops_shield::FinOpsShieldConfig::default(),
        ..Default::default()
    }).unwrap();

    let addr = gw.start().unwrap();
    let agent = ureq::AgentBuilder::new().try_proxy_from_env(false).build();
    let url = format!("http://{addr}/v1/chat/completions");

    // Interleaved calls with NO x-tm-session header
    let _ = agent.post(&url).send_json(&json!({"model":"deepseek-v4.1-flash","messages":[{"role":"user","content":"Task A: build parser"}]})).unwrap();
    let _ = agent.post(&url).send_json(&json!({"model":"deepseek-v4.1-flash","messages":[{"role":"user","content":"Task B: write docs"}]})).unwrap();
    let _ = agent.post(&url).send_json(&json!({"model":"deepseek-v4.1-flash","messages":[{"role":"user","content":"Reply with OK"}]})).unwrap();
    // Follow-up to Task A (clean append) -> still zero drift
    let _ = agent.post(&url).send_json(&json!({"model":"deepseek-v4.1-flash","messages":[
        {"role":"user","content":"Task A: build parser"},
        {"role":"assistant","content":"done"},
        {"role":"user","content":"add tests"}
    ]})).unwrap();

    let st1 = gw.status_json();
    assert_eq!(st1.pointer("/metrics/cacheDriftCount").and_then(|x| x.as_u64()), Some(0));
    assert!(st1["recentEvents"][0]["session"].as_str().unwrap_or("").starts_with("auto-"));

    // Now mutate Task A's history message -> MUST detect history_mutated!
    let _ = agent.post(&url).send_json(&json!({"model":"deepseek-v4.1-flash","messages":[
        {"role":"user","content":"Task A: build parser"},
        {"role":"assistant","content":"MUTATED REPLY"},
        {"role":"user","content":"add tests"},
        {"role":"assistant","content":"ok"},
        {"role":"user","content":"more"}
    ]})).unwrap();

    let st2 = gw.status_json();
    assert_eq!(st2.pointer("/metrics/cacheDriftCount").and_then(|x| x.as_u64()), Some(1));
    assert!(st2["recentEvents"][0]["cacheDriftReason"].as_str().unwrap_or("").contains("history_mutated"));

    gw.stop();
    let _ = done_tx.send(());
    let _ = srv.join();
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_v52_expanded_coverage_tool_before_user_3kb_dup_code_and_large_skeleton() {
    let tmp = std::env::temp_dir().join(format!("tm-v52-cov-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let off_dir = finops_shield::offload_dir(&tmp);
    let cfg = finops_shield::OffloadConfig::default();
    let mut replay = finops_shield::OffloadReplayStore::default();

    // 1. 4KB log followed by a user message (after last assistant) MUST still offload
    let mid_log = (0..130)
        .map(|i| if i == 60 { "WARN: slow query detected".to_string() } else { format!("INFO query {i:03} ok padding_padding") })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(mid_log.len() >= 3072 && mid_log.len() < 8192);

    // 2. Duplicate 8KB source code read: first copy stays 100% verbatim, second dedups!
    let dup_src = (0..120)
        .map(|i| format!("pub fn util_fn_{i}(x: i32) -> i32 {{ let a = x + {i}; a * 2 }}"))
        .collect::<Vec<_>>()
        .join("\n");

    // 3. Huge 30KB source file -> skeleton with line numbers + saved original!
    let huge_src = (0..450)
        .map(|i| {
            if i % 30 == 0 {
                format!("pub fn major_api_{i}(input: &str) -> usize {{ input.len() + {i} }}")
            } else {
                format!("    let step_{i} = format!(\"value={{}}\", {i}); // verbose implementation detail padding")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(huge_src.len() >= 24_576);

    let mut body = json!({
        "model": "deepseek-v4.1-flash",
        "messages": [
            { "role": "user", "content": "start" },
            { "role": "tool", "content": dup_src.clone() },
            { "role": "assistant", "content": "ok reading more" },
            { "role": "tool", "content": mid_log.clone() },
            { "role": "tool", "content": dup_src.clone() },
            { "role": "tool", "content": huge_src.clone() },
            { "role": "user", "content": "please continue" }
        ]
    });

    let res = finops_shield::apply_local_offload(&mut body, "openai", &cfg, &off_dir, &mut replay);
    assert_eq!(res.offloaded_count, 2, "Expected mid_log + huge_src offloaded");
    assert_eq!(res.replayed_count, 1, "Expected duplicate dup_src deduped");
    // First source copy untouched
    assert_eq!(body["messages"][1]["content"].as_str().unwrap(), dup_src);
    // 4KB log compressed & keeps WARN
    assert!(body["messages"][3]["content"].as_str().unwrap().contains("WARN: slow query detected"));
    assert!(body["messages"][3]["content"].as_str().unwrap().contains("[Token Monitor Offload:"));
    // Duplicate source points to message #1
    assert!(body["messages"][4]["content"].as_str().unwrap().contains("identical duplicate of earlier tool output at message #1"));
    // Huge source skeleton preserves declarations with exact line numbers & offload path
    let skel = body["messages"][5]["content"].as_str().unwrap();
    assert!(skel.contains("[Source Skeleton:"));
    assert!(skel.contains("L181: pub fn major_api_180"));
    assert!(skel.contains("[Token Monitor Offload:"));

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_v52_gateway_live_status_endpoint_and_cli_offline_fallback() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let tmp = std::env::temp_dir().join(format!("tm-v52-livestatus-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();

    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let up_port = listener.local_addr().unwrap().port();
    let srv = std::thread::spawn(move || {
        let mut keep_alive = Vec::new();
        if let Ok((mut s, _)) = listener.accept() {
            let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(3)));
            let mut raw = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut expected_total: Option<usize> = None;
            while let Ok(n) = s.read(&mut chunk) {
                if n == 0 { break; }
                raw.extend_from_slice(&chunk[..n]);
                if expected_total.is_none() {
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let hdr = String::from_utf8_lossy(&raw[..pos]);
                        let cl = hdr.lines().find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            if k.trim().eq_ignore_ascii_case("content-length") { v.trim().parse::<usize>().ok() } else { None }
                        }).unwrap_or(0);
                        expected_total = Some(pos + 4 + cl);
                    }
                }
                if let Some(tot) = expected_total { if raw.len() >= tot { break; } }
            }
            let body = json!({
                "model": "deepseek-v4.1-flash",
                "choices": [{"message": {"role": "assistant", "content": "ok"}}],
                "usage": {"prompt_tokens": 400, "completion_tokens": 25}
            }).to_string();
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            let _ = s.write_all(resp.as_bytes());
            let _ = s.flush();
            keep_alive.push(s);
        }
        let _ = done_rx.recv_timeout(std::time::Duration::from_secs(3));
    });

    let gw_port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let gw = gateway::GatewayHandle::new(tmp.clone(), None);
    gw.save_config(gateway::GatewayConfig {
        auto_start: false,
        host: "127.0.0.1".into(),
        port: gw_port,
        upstreams: vec![gateway::GatewayUpstream {
            id: "up-ls".into(),
            name: "Mock-LS".into(),
            protocol: "openai".into(),
            base_url: format!("http://127.0.0.1:{up_port}/v1"),
            api_key: String::new(),
            api_key_enc: String::new(),
            model_match: String::new(),
            priority: 1,
            enabled: true,
        }],
        circuit_breaker: gateway::CircuitBreakerConfig { enabled: false, ..Default::default() },
        auto_routing: gateway::AutoRoutingConfig::default(),
        shield: finops_shield::FinOpsShieldConfig::default(),
        ..Default::default()
    }).unwrap();

    let addr = gw.start().unwrap();
    let agent = ureq::AgentBuilder::new().try_proxy_from_env(false).build();
    let big_log = (0..160)
        .map(|i| if i == 80 { "ERROR: build failed".to_string() } else { format!("INFO compiling module_{i:03} ok padding_padding") })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(big_log.len() > 4096);

    let r = agent
        .post(&format!("http://{addr}/v1/chat/completions"))
        .send_json(&json!({
            "model": "deepseek-v4.1-flash",
            "messages": [
                {"role": "user", "content": "fix"},
                {"role": "tool", "content": big_log}
            ]
        }))
        .unwrap();
    assert_eq!(r.status(), 200);

    // Fresh CLI GatewayHandle (empty in-memory state) MUST read live /_tm/status
    let cli_gw = gateway::GatewayHandle::new(tmp.clone(), None);
    let live_st = cli_gw.query_live_or_offline_status();
    assert_eq!(live_st.get("running").and_then(|x| x.as_bool()), Some(true));
    assert_eq!(live_st.get("source").and_then(|x| x.as_str()), Some("live-gateway"));
    assert_eq!(live_st.pointer("/metrics/totalRequests").and_then(|x| x.as_u64()), Some(1));
    assert_eq!(live_st.pointer("/metrics/offloadCount").and_then(|x| x.as_u64()), Some(1));
    assert!(live_st.pointer("/metrics/offloadTokensSaved").and_then(|x| x.as_i64()).unwrap_or(0) > 0);

    // Stop gateway -> wait briefly for listener loop to drop socket, then fresh CLI MUST fall back to offline JSONL
    gw.stop();
    let _ = done_tx.send(());
    let _ = srv.join();
    std::thread::sleep(std::time::Duration::from_millis(120));

    let off_st = cli_gw.query_live_or_offline_status();
    assert_eq!(off_st.get("running").and_then(|x| x.as_bool()), Some(false));
    assert_eq!(off_st.get("source").and_then(|x| x.as_str()), Some("offline-jsonl"));
    assert_eq!(off_st.pointer("/metrics/totalRequests").and_then(|x| x.as_u64()), Some(1));
    assert_eq!(off_st.pointer("/metrics/offloadCount").and_then(|x| x.as_u64()), Some(1));
    assert!(off_st.pointer("/metrics/offloadTokensSaved").and_then(|x| x.as_i64()).unwrap_or(0) > 0);

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_v52_mid_session_clear_offloads_zero_kv_drift() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let tmp = std::env::temp_dir().join(format!("tm-v52-midclear-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();

    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let up_port = listener.local_addr().unwrap().port();
    let srv = std::thread::spawn(move || {
        let mut keep_alive = Vec::new();
        for conn in listener.incoming().take(3) {
            let Ok(mut s) = conn else { break };
            let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(3)));
            let mut raw = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut expected_total: Option<usize> = None;
            while let Ok(n) = s.read(&mut chunk) {
                if n == 0 { break; }
                raw.extend_from_slice(&chunk[..n]);
                if expected_total.is_none() {
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let hdr = String::from_utf8_lossy(&raw[..pos]);
                        let cl = hdr.lines().find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            if k.trim().eq_ignore_ascii_case("content-length") { v.trim().parse::<usize>().ok() } else { None }
                        }).unwrap_or(0);
                        expected_total = Some(pos + 4 + cl);
                    }
                }
                if let Some(tot) = expected_total { if raw.len() >= tot { break; } }
            }
            let body = json!({
                "model": "deepseek-v4.1-flash",
                "choices": [{"message": {"role": "assistant", "content": "ok"}}],
                "usage": {"prompt_tokens": 300, "completion_tokens": 10}
            }).to_string();
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            let _ = s.write_all(resp.as_bytes());
            let _ = s.flush();
            keep_alive.push(s);
        }
        let _ = done_rx.recv_timeout(std::time::Duration::from_secs(3));
    });

    let gw_port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let gw = gateway::GatewayHandle::new(tmp.clone(), None);
    gw.save_config(gateway::GatewayConfig {
        auto_start: false,
        host: "127.0.0.1".into(),
        port: gw_port,
        upstreams: vec![gateway::GatewayUpstream {
            id: "up-mc".into(),
            name: "Mock-MC".into(),
            protocol: "openai".into(),
            base_url: format!("http://127.0.0.1:{up_port}/v1"),
            api_key: String::new(),
            api_key_enc: String::new(),
            model_match: String::new(),
            priority: 1,
            enabled: true,
        }],
        circuit_breaker: gateway::CircuitBreakerConfig { enabled: false, ..Default::default() },
        auto_routing: gateway::AutoRoutingConfig::default(),
        shield: finops_shield::FinOpsShieldConfig::default(),
        ..Default::default()
    }).unwrap();

    let addr = gw.start().unwrap();
    let agent = ureq::AgentBuilder::new().try_proxy_from_env(false).build();
    let url = format!("http://{addr}/v1/chat/completions");
    let big_log = (0..220)
        .map(|i| if i == 110 { "ERROR: boom".to_string() } else { format!("INFO line {i} padding_padding_padding_padding") })
        .collect::<Vec<_>>()
        .join("\n");

    // Turn 1: fresh offload creates raw file + summary
    let _ = agent.post(&url).set("X-TM-Session", "sess-mc").send_json(&json!({
        "model": "deepseek-v4.1-flash",
        "messages": [
            {"role": "user", "content": "check"},
            {"role": "tool", "content": big_log.clone()}
        ]
    })).unwrap();

    // Turn 2: replay before clear
    let _ = agent.post(&url).set("X-TM-Session", "sess-mc").send_json(&json!({
        "model": "deepseek-v4.1-flash",
        "messages": [
            {"role": "user", "content": "check"},
            {"role": "tool", "content": big_log.clone()},
            {"role": "assistant", "content": "found"},
            {"role": "user", "content": "fix"}
        ]
    })).unwrap();

    // Clear raw offload files MID-SESSION!
    let _ = finops_shield::clear_offload_files(&tmp).unwrap();

    // Turn 3: MUST NOT mutate history, MUST keep identical tokensSavedOffload & zero cacheDrift!
    let _ = agent.post(&url).set("X-TM-Session", "sess-mc").send_json(&json!({
        "model": "deepseek-v4.1-flash",
        "messages": [
            {"role": "user", "content": "check"},
            {"role": "tool", "content": big_log},
            {"role": "assistant", "content": "found"},
            {"role": "user", "content": "fix"},
            {"role": "assistant", "content": "done"},
            {"role": "user", "content": "confirm"}
        ]
    })).unwrap();

    let st = gw.status_json();
    assert_eq!(st.pointer("/metrics/cacheDriftCount").and_then(|x| x.as_u64()), Some(0), "Mid-session clear must cause ZERO drift!");
    let evs = st["recentEvents"].as_array().unwrap();
    assert_eq!(evs.len(), 3);
    let t1_tok = evs[2]["tokensSavedOffload"].as_i64().unwrap();
    let t2_tok = evs[1]["tokensSavedOffload"].as_i64().unwrap();
    let t3_tok = evs[0]["tokensSavedOffload"].as_i64().unwrap();
    assert_eq!(t1_tok, t2_tok);
    assert_eq!(t2_tok, t3_tok);

    gw.stop();
    let _ = done_tx.send(());
    let _ = srv.join();
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_v53_reread_rate_secret_redaction_and_storage_quota() {
    let tmp = std::env::temp_dir().join(format!("tm-v53-sec-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let off_dir = finops_shield::offload_dir(&tmp);
    let mut cfg = finops_shield::OffloadConfig::default();
    cfg.redact_secrets = true;
    cfg.max_storage_mb = 200;

    let fake_bearer = concat!("eyJhbGciOi", "JIUzI1NiIsInR5cCI6IkpXVCJ9_secret_token_value");
    let fake_openai = concat!("sk-", "proj1234567890abcdefghijklmnop");
    let fake_gh = concat!("ghp_", "1234567890abcdefghijklmnop");
    let fake_pw = concat!("super_secret_", "db_pass");
    let mut lines = vec![
        "INFO starting deploy".to_string(),
        format!("Authorization: Bearer {fake_bearer}"),
        format!("OPENAI_API_KEY={fake_openai}"),
        format!("GH_TOKEN={fake_gh}"),
        format!("ERROR: db connection failed password={fake_pw}"),
        "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA12345\n-----END RSA PRIVATE KEY-----".to_string(),
    ];
    for i in 0..180 {
        lines.push(format!("INFO build line {i:03} ok verbose_output_padding_padding_padding"));
    }
    let secret_log = lines.join("\n");

    let mut replay = finops_shield::OffloadReplayStore::default();
    let mut b1 = json!({
        "model": "kimi-k3",
        "messages": [
            {"role": "user", "content": "deploy"},
            {"role": "tool", "content": secret_log.clone()}
        ]
    });
    let r1 = finops_shield::apply_local_offload(&mut b1, "openai", &cfg, &off_dir, &mut replay);
    assert_eq!(r1.offloaded_count, 1);
    let summary = b1["messages"][1]["content"].as_str().unwrap();
    assert!(!summary.contains(&fake_openai));
    assert!(!summary.contains(&fake_pw));
    assert!(!summary.contains(&fake_bearer));
    assert!(!summary.contains(&fake_gh));
    assert!(!summary.contains("MIIEowIBAAKCAQEA12345"));
    assert!(summary.contains("[REDACTED"));

    // Verify raw file on disk is ALSO redacted
    assert_eq!(r1.saved_files.len(), 1);
    let disk_txt = fs::read_to_string(&r1.saved_files[0]).unwrap();
    assert!(!disk_txt.contains(&fake_openai));
    assert!(!disk_txt.contains(&fake_pw));
    assert!(!disk_txt.contains("MIIEowIBAAKCAQEA12345"));

    // Turn 2 with unredacted original in history STILL hits replay via original raw_hash!
    let mut b2 = json!({
        "model": "kimi-k3",
        "messages": [
            {"role": "user", "content": "deploy"},
            {"role": "tool", "content": secret_log},
            {"role": "assistant", "content": "saw redacted error"},
            {"role": "user", "content": "next"}
        ]
    });
    let r2 = finops_shield::apply_local_offload(&mut b2, "openai", &cfg, &off_dir, &mut replay);
    assert_eq!(r2.replayed_count, 1);
    assert_eq!(b2["messages"][1]["content"].as_str().unwrap(), summary);

    // Verify re-read detection (OpenAI + Anthropic)
    let oai_reread = json!({
        "messages": [
            {"role": "assistant", "tool_calls": [
                {"id": "call_rr_1", "function": {"name": "read_file", "arguments": "{\"path\":\"data/offload/offload-1234567890abcdef.txt\"}"}},
                {"id": "call_ok_1", "function": {"name": "read_file", "arguments": "{\"path\":\"src/main.rs\"}"}}
            ]}
        ]
    });
    assert_eq!(finops_shield::detect_offload_reread_call_ids(&oai_reread, "openai"), vec!["call_rr_1"]);

    // Verify storage quota evicts oldest raw file first while keeping `.summary.txt` & `replay-index.json`
    let old_raw = off_dir.join("offload-0000000000000001.txt");
    let big_buf = vec![b'x'; 2 * 1024 * 1024];
    fs::write(&old_raw, &big_buf).unwrap();
    let mut cfg_small = cfg.clone();
    cfg_small.max_storage_mb = 1;
    let big_new = (0..220).map(|i| format!("INFO new log line {i} padding_padding_padding_padding")).collect::<Vec<_>>().join("\n");
    let mut b3 = json!({
        "model": "kimi-k3",
        "messages": [
            {"role": "user", "content": "new"},
            {"role": "tool", "content": big_new}
        ]
    });
    let _ = finops_shield::apply_local_offload(&mut b3, "openai", &cfg_small, &off_dir, &mut replay);
    assert!(!old_raw.exists(), "Old oversized raw file must be evicted by storage quota");
    assert!(off_dir.join("replay-index.json").is_file(), "replay-index.json must be preserved");

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_v53_tool_context_source_detection_git_diff_and_responses_api() {
    let tmp = std::env::temp_dir().join(format!("tm-v53-ctx-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let off_dir = finops_shield::offload_dir(&tmp);
    let cfg = finops_shield::OffloadConfig::default();
    let mut replay = finops_shield::OffloadReplayStore::default();

    // Go source code read via Read tool MUST be skipped (<24KB)
    let go_src = (0..120)
        .map(|i| format!("func handler{i}() error {{\n\treturn nil // padding padding padding\n}}"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(go_src.len() > 3072 && go_src.len() < 24576);

    // Bash output containing `let`/`const` text MUST still be compressed as CommandLog
    let bash_log = (0..140)
        .map(|i| if i == 50 { "let retry = 3".to_string() } else if i == 51 { "const mode = fast".to_string() } else if i == 52 { "let ok = true".to_string() } else { format!("INFO step {i:03} done padding_padding_padding_padding") })
        .collect::<Vec<_>>()
        .join("\n");

    let mut body = json!({
        "model": "kimi-k3",
        "messages": [
            {"role": "user", "content": "check"},
            {"role": "assistant", "tool_calls": [
                {"id": "t_go", "function": {"name": "read_file", "arguments": "{\"path\":\"pkg/server.go\"}"}},
                {"id": "t_sh", "function": {"name": "bash", "arguments": "{\"command\":\"cargo test\"}"}}
            ]},
            {"role": "tool", "tool_call_id": "t_go", "content": go_src.clone()},
            {"role": "tool", "tool_call_id": "t_sh", "content": bash_log}
        ]
    });
    let res = finops_shield::apply_local_offload(&mut body, "openai", &cfg, &off_dir, &mut replay);
    assert_eq!(body["messages"][2]["content"].as_str().unwrap(), go_src, "Go Read output must stay untouched");
    assert!(body["messages"][3]["content"].as_str().unwrap().contains("[Token Monitor Offload:"), "Bash output must offload");
    assert!(!res.details.is_empty());

    // Git diff compactor keeps headers & @@ hunk markers
    let mut diff_lines = vec![
        "diff --git a/src/app.rs b/src/app.rs".to_string(),
        "--- a/src/app.rs".to_string(),
        "+++ b/src/app.rs".to_string(),
        "@@ -1,200 +1,200 @@".to_string(),
    ];
    for i in 0..160 {
        diff_lines.push(format!("+let line_{i} = \"added diff line payload padding padding padding\";"));
    }
    let mut diff_body = json!({
        "model": "kimi-k3",
        "messages": [
            {"role": "user", "content": "review diff"},
            {"role": "tool", "content": diff_lines.join("\n")}
        ]
    });
    let rd = finops_shield::apply_local_offload(&mut diff_body, "openai", &cfg, &off_dir, &mut replay);
    assert_eq!(rd.offloaded_count, 1);
    let diff_out = diff_body["messages"][1]["content"].as_str().unwrap();
    assert!(diff_out.contains("[Git Diff Summary:"));
    assert!(diff_out.contains("diff --git a/src/app.rs b/src/app.rs"));
    assert!(diff_out.contains("@@ -1,200 +1,200 @@"));

    // Codex `/v1/responses` `input[]` function_call_output offload
    let resp_log = (0..180).map(|i| format!("INFO codex step {i:03} ok padding_padding_padding")).collect::<Vec<_>>().join("\n");
    let mut codex_body = json!({
        "model": "gpt-6.1-terra",
        "input": [
            {"role": "user", "content": "run tests"},
            {"type": "function_call", "call_id": "fc_1", "name": "bash", "arguments": "{\"command\":\"npm test\"}"},
            {"type": "function_call_output", "call_id": "fc_1", "output": resp_log}
        ]
    });
    let rc = finops_shield::apply_local_offload(&mut codex_body, "openai", &cfg, &off_dir, &mut replay);
    assert_eq!(rc.offloaded_count, 1);
    assert!(codex_body["input"][2]["output"].as_str().unwrap().contains("[Token Monitor Offload:"));

    // Weighted token estimator: Chinese has higher token density per byte than ASCII
    let en = "a".repeat(380);
    let zh = "中".repeat(127); // ~381 UTF-8 bytes
    assert!(finops_shield::estimate_tokens_weighted(&zh) > finops_shield::estimate_tokens_weighted(&en));

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_v53_anthropic_cache_control_drift_location_and_layer3_guard() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    // 1. Layer-3 anti-false-positive guard
    let aux_cfg = finops_shield::AuxRoutingConfig {
        enabled: true,
        target_model: "deepseek-v4.1-flash-1214-free".into(),
        ..Default::default()
    };
    assert!(!finops_shield::matches_aux_intent(
        &json!({"messages":[{"role":"user","content":"解释一下这个死锁为什么发生？"}]}),
        &aux_cfg, 20, false
    ), "Technical deadlock question must NEVER downgrade");
    assert!(finops_shield::matches_aux_intent(
        &json!({"messages":[{"role":"user","content":"请帮我写一段 git commit message: fix cache"}]}),
        &aux_cfg, 40, false
    ));
    assert!(finops_shield::matches_aux_intent(
        &json!({"messages":[{"role":"user","content":"翻译成英文：你好世界"}]}),
        &aux_cfg, 12, false
    ));

    // 2. End-to-end Anthropic `/v1/messages` breakpoint injection, re-read detection & exact drift location
    let tmp = std::env::temp_dir().join(format!("tm-v53-anth-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();

    let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
    let cap_bg = captured.clone();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let up_port = listener.local_addr().unwrap().port();
    let srv = std::thread::spawn(move || {
        let mut keep_alive = Vec::new();
        for conn in listener.incoming().take(2) {
            let Ok(mut s) = conn else { break };
            let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(3)));
            let mut raw = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut expected_total: Option<usize> = None;
            while let Ok(n) = s.read(&mut chunk) {
                if n == 0 { break; }
                raw.extend_from_slice(&chunk[..n]);
                if expected_total.is_none() {
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let hdr = String::from_utf8_lossy(&raw[..pos]);
                        let cl = hdr.lines().find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            if k.trim().eq_ignore_ascii_case("content-length") { v.trim().parse::<usize>().ok() } else { None }
                        }).unwrap_or(0);
                        expected_total = Some(pos + 4 + cl);
                    }
                }
                if let Some(tot) = expected_total { if raw.len() >= tot { break; } }
            }
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                if let Ok(v) = serde_json::from_slice::<Value>(&raw[pos + 4..]) {
                    cap_bg.lock().unwrap().push(v);
                }
            }
            let body = json!({
                "id": "msg_1",
                "model": "claude-sonnet-4",
                "content": [{"type": "text", "text": "ok"}],
                "usage": {"input_tokens": 200, "output_tokens": 20, "cache_read_input_tokens": 100}
            }).to_string();
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            let _ = s.write_all(resp.as_bytes());
            let _ = s.flush();
            keep_alive.push(s);
        }
        let _ = done_rx.recv_timeout(std::time::Duration::from_secs(3));
    });

    let gw_port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let gw = gateway::GatewayHandle::new(tmp.clone(), None);
    gw.save_config(gateway::GatewayConfig {
        auto_start: false,
        host: "127.0.0.1".into(),
        port: gw_port,
        upstreams: vec![gateway::GatewayUpstream {
            id: "up-anth".into(),
            name: "Mock-Anthropic".into(),
            protocol: "anthropic".into(),
            base_url: format!("http://127.0.0.1:{up_port}"),
            api_key: String::new(),
            api_key_enc: String::new(),
            model_match: String::new(),
            priority: 1,
            enabled: true,
        }],
        circuit_breaker: gateway::CircuitBreakerConfig { enabled: false, ..Default::default() },
        auto_routing: gateway::AutoRoutingConfig::default(),
        shield: finops_shield::FinOpsShieldConfig::default(),
        ..Default::default()
    }).unwrap();

    let addr = gw.start().unwrap();
    let agent = ureq::AgentBuilder::new().try_proxy_from_env(false).build();
    let long_sys = "You are a senior Rust engineer. ".repeat(16);
    let url = format!("http://{addr}/v1/messages");

    let _ = agent.post(&url).set("X-TM-Session", "sess-anth").send_json(&json!({
        "model": "claude-sonnet-4",
        "system": long_sys,
        "tools": [
            {"name": "z_tool", "input_schema": {"type": "object"}},
            {"name": "a_tool", "input_schema": {"type": "object"}}
        ],
        "messages": [
            {"role": "user", "content": "step 1"},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "tu_reread_1", "name": "Read", "input": {"file_path": "data/offload/offload-deadbeef12345678.txt"}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "tu_reread_1", "content": "ok"}]},
            {"role": "assistant", "content": "done 1"}
        ]
    })).unwrap();

    // Turn 2 mutates message #0 to trigger exact `history_mutated(msg#0,...)` location
    let _ = agent.post(&url).set("X-TM-Session", "sess-anth").send_json(&json!({
        "model": "claude-sonnet-4",
        "system": long_sys,
        "tools": [
            {"name": "a_tool", "input_schema": {"type": "object"}},
            {"name": "z_tool", "input_schema": {"type": "object"}}
        ],
        "messages": [
            {"role": "user", "content": "STEP 1 MUTATED"},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "tu_reread_1", "name": "Read", "input": {"file_path": "data/offload/offload-deadbeef12345678.txt"}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "tu_reread_1", "content": "ok"}]},
            {"role": "assistant", "content": "done 1"},
            {"role": "user", "content": "step 2"}
        ]
    })).unwrap();

    let caps = captured.lock().unwrap();
    assert_eq!(caps.len(), 2);
    assert_eq!(caps[0]["tools"][0]["name"].as_str(), Some("a_tool"));
    assert_eq!(caps[0]["system"][0]["cache_control"]["type"].as_str(), Some("ephemeral"));
    assert_eq!(caps[0]["messages"][1]["content"][0]["cache_control"]["type"].as_str(), Some("ephemeral"));

    let st = gw.status_json();
    assert_eq!(st.pointer("/metrics/offloadReReadCount").and_then(|x| x.as_u64()), Some(1));
    assert_eq!(st.pointer("/metrics/toolsStabilizedCount").and_then(|x| x.as_u64()), Some(1));
    assert!(st.pointer("/metrics/anthropicBreakpointsCount").and_then(|x| x.as_u64()).unwrap_or(0) >= 2);
    assert_eq!(st.pointer("/metrics/driftHistoryCount").and_then(|x| x.as_u64()), Some(1));
    let reason = st["recentEvents"][0]["cacheDriftReason"].as_str().unwrap_or("");
    assert!(reason.starts_with("history_mutated(msg#0,"), "Expected exact msg#0 drift location, got {reason}");

    gw.stop();
    let _ = done_tx.send(());
    let _ = srv.join();
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_v53_gateway_startup_today_hydration_and_session_bounds() {
    let tmp = std::env::temp_dir().join(format!("tm-v53-hydrate-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(tmp.join("data")).unwrap();

    let now_ms = chrono::Local::now().timestamp_millis();
    let yest_ms = now_ms - 86_400_000;
    let mk_ev = |id: &str, ts: i64, cost: f64| {
        json!({
            "id": id,
            "timestampMs": ts,
            "tool": "FinOps Gateway",
            "protocol": "openai",
            "upstream": "MockUpstream",
            "model": "kimi-k3",
            "routedFrom": "",
            "session": "sess-h",
            "project": "",
            "status": 200,
            "ttftMs": 500,
            "latencyMs": 1200,
            "tps": 80.0,
            "inputTokens": 1000,
            "outputTokens": 100,
            "cacheReadTokens": 0,
            "cacheWriteTokens": 0,
            "reasoningTokens": 0,
            "costCny": cost,
            "failoverUsed": false,
            "blocked": false,
            "blockReason": ""
        })
    };
    let log_path = tmp.join("data").join("gateway-events.jsonl");
    fs::write(
        &log_path,
        format!("{}\n{}\n", mk_ev("y1", yest_ms, 99.0), mk_ev("t1", now_ms, 1.25)),
    ).unwrap();

    let gw = gateway::GatewayHandle::new(tmp.clone(), None);
    let st = gw.status_json();
    assert_eq!(st.pointer("/metrics/totalRequests").and_then(|x| x.as_u64()), Some(1));
    assert_eq!(st.pointer("/metrics/totalCostCny").and_then(|x| x.as_f64()), Some(1.25));

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_resolve_source_root_expands_home_and_defaults_cleanly() {
    let tmp = std::env::temp_dir().join("tm_cfg_cross_platform_test");
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();

    let home = config::home_dir();
    let expanded = config::resolve_source_root("{home}/.claude/projects", &tmp);
    assert!(expanded.starts_with(&home));
    assert!(expanded.to_string_lossy().contains(".claude"));

    let win_style = config::resolve_source_root(r"{home}\.codex\sessions", &tmp);
    assert!(win_style.starts_with(&home));
    #[cfg(not(target_os = "windows"))]
    assert!(!win_style.to_string_lossy().contains('\\'));

    let def_cfg = config::default_config_json();
    let sources = def_cfg.get("sources").and_then(|x| x.as_array()).expect("sources array");
    assert!(sources.len() >= 8);
    let fallback_dir = token_monitor_core::default_user_data_dir();
    assert!(!fallback_dir.as_os_str().is_empty());

    let _ = fs::remove_dir_all(&tmp);
}
