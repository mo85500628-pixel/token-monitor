use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, IsTerminal, Read};
use std::path::PathBuf;
use std::time::Instant;
use token_monitor_core::aggregator::aggregate_snapshot;
use token_monitor_core::balance::{compute_balance_calibrations, load_cached_balances};
use token_monitor_core::config::{load_monitor_config, write_json_atomic};
use token_monitor_core::finops_shield::get_offload_stats;
use token_monitor_core::gateway::{load_gateway_config, GatewayHandle};
use token_monitor_core::platform::unprotect_secret;
use token_monitor_core::git_roi::compute_git_roi;
use token_monitor_core::hooks::evaluate_hook;
use token_monitor_core::ledger::{hash_record, load_first_cost_map, search_blackbox, sync_ledger_incremental};
use token_monitor_core::mcp::run_mcp_stdio;
use token_monitor_core::optimizer::generate_project_optimization;
use token_monitor_core::plugins::{builtin_adapter_presets, list_declarative_adapters};
use token_monitor_core::pricing::{calculate_pricing, get_record_group};
use token_monitor_core::pricing_sync::fetch_and_preview_online_pricing;
use token_monitor_core::sources::{read_router_usage, scan_all_sources};
use token_monitor_core::statusline::render_statusline;
use token_monitor_core::sync::{get_sync_status, load_synced_remote_records, run_sync_now};
use token_monitor_core::wrapped::build_wrapped_report;
use token_monitor_core::wsl::discover_wsl_sources;
use token_monitor_core::xray::{analyze_global_xray, analyze_session_xray};
use token_monitor_core::{format_tokens, resolve_app_root, APP_VERSION};

fn query_gateway_status_cli(root: &PathBuf, gw: &GatewayHandle) -> Value {
    let cfg = load_gateway_config(root);
    let connect_host = match cfg.host.trim() {
        "" | "0.0.0.0" | "::" => "127.0.0.1".to_string(),
        other => other.to_string(),
    };
    let port = cfg.port;
    let agent = ureq::AgentBuilder::new()
        .try_proxy_from_env(false)
        .timeout(std::time::Duration::from_secs(2))
        .build();
    let health_url = format!("http://{connect_host}:{port}/_tm/health");
    let live_healthy = agent
        .get(&health_url)
        .call()
        .ok()
        .filter(|r| r.status() == 200)
        .and_then(|r| r.into_json::<Value>().ok())
        .and_then(|j| j.get("ok").and_then(|x| x.as_bool()))
        == Some(true);
    if live_healthy {
        let status_url = format!("http://{connect_host}:{port}/_tm/status");
        let mut req = agent.get(&status_url);
        if cfg.require_local_auth && !cfg.local_auth_token_enc.is_empty() {
            if let Ok(tok) = unprotect_secret(&cfg.local_auth_token_enc) {
                let trimmed = tok.trim();
                if !trimmed.is_empty() {
                    req = req.set("x-tm-auth", trimmed);
                }
            }
        }
        if let Ok(resp) = req.call() {
            if resp.status() == 200 {
                if let Ok(mut sj) = resp.into_json::<Value>() {
                    if sj.get("metrics").and_then(|x| x.as_object()).is_some() {
                        if let Some(obj) = sj.as_object_mut() {
                            obj.insert("source".into(), json!("live-gateway"));
                        }
                        return sj;
                    }
                }
            }
        }
    }
    gw.query_live_or_offline_status()
}

fn read_snapshot(root: &PathBuf) -> Option<Value> {
    let path = root.join("data").join("snapshot.json");
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok())
}

fn print_help() {
    println!(
        "Token Monitor CLI (tm) v{APP_VERSION}\n\
         \n\
         Usage:\n\
         \x20 tm --version                 Show version and app root\n\
         \x20 tm scan [--json]             Re-scan all AI logs, update SQLite ledger & snapshot.json\n\
         \x20 tm status [--json]           Show today's spend, tokens, cache hit rate & active alerts\n\
         \x20 tm statusline [--format ...] Ultra-fast (<20ms) statusline for Claude Code / Shell\n\
         \x20 tm mcp                       Start stdio JSON-RPC 2.0 MCP Server (6 FinOps/X-Ray tools)\n\
         \x20 tm hook <post-tool|stop|prompt> Evaluate Agent Hook guardrails from stdin JSON\n\
         \x20 tm quota [--json]            Show rolling quota windows, burn-rate ETA & payback ROI\n\
         \x20 tm search <query> [--errors] Full-text FTS5 blackbox search across all AI logs\n\
         \x20 tm xray [session] [--json]   Global or session Context Bloat X-Ray\n\
         \x20 tm roi [--refresh] [--json]  Git Cost-per-Outcome ROI metrics\n\
         \x20 tm optimize [project]        Generate .claudeignore, MCP diet & /compact template\n\
         \x20 tm sync [--status] [--json]  Run E2EE multi-device sync (folder / WebDAV / Gist)\n\
         \x20 tm wsl-discover [--json]     Auto-discover WSL2 AI coding log directories\n\
         \x20 tm pricing-sync [source]     Preview online pricing sync (openrouter | litellm | <url>)\n\
         \x20 tm gateway [start|status|probe|shield] Run, inspect, probe or check shield stats for local Gateway\n\
         \x20 tm wrapped [--period ...]    Generate shareable AI Coding Wrapped summary (week|month|year|all)\n\
         \x20 tm plugins [--presets] [--json] List installed plugins or builtin adapter presets\n"
    );
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let root = resolve_app_root();

    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print_help();
        return;
    }

    let wants_json = args.iter().any(|a| a == "--json");

    match args[0].as_str() {
        "-V" | "--version" | "version" => {
            if wants_json {
                println!(
                    "{}",
                    json!({
                        "version": APP_VERSION,
                        "appRoot": root.to_string_lossy()
                    })
                );
            } else {
                println!("tm v{APP_VERSION} ({})", root.display());
            }
        }
        "scan" | "refresh" => {
            let t0 = Instant::now();
            let cfg_path = root.join("monitor-config.json");
            let data_dir = root.join("data");
            let _ = fs::create_dir_all(&data_dir);
            let db_path = data_dir.join("usage-ledger.sqlite");
            let snap_path = data_dir.join("snapshot.json");
            let notes_path = data_dir.join("notes.json");
            let secrets_path = data_dir.join("provider-secrets.json");
            let cal_path = data_dir.join("balance-calibrations.json");
            let sync_sec_path = data_dir.join("sync-secrets.json");

            let Ok(cfg) = load_monitor_config(&cfg_path, &root) else {
                eprintln!("Failed to load config at {}", cfg_path.display());
                std::process::exit(1);
            };
            let mut file_state = HashMap::new();
            let scan_out = scan_all_sources(&cfg, &mut file_state);
            let mut first_cost_map = load_first_cost_map(&db_path);
            let gen_at = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
            let ledger_info = sync_ledger_incremental(
                &db_path,
                &cfg,
                &scan_out.changed_files,
                &scan_out.removed_files,
                &scan_out.records,
                &file_state,
                &scan_out.project_roots,
                &mut first_cost_map,
                &gen_at,
            );
            let remote_recs = load_synced_remote_records(&db_path, &cfg.device_id);
            let mut combined = scan_out.records.clone();
            if !remote_recs.is_empty() {
                let local_hashes: HashSet<String> = scan_out.records.iter().map(hash_record).collect();
                for (_dev, r) in remote_recs {
                    if !local_hashes.contains(&r.event_id) {
                        combined.push(r);
                    }
                }
            }
            let balances = load_cached_balances(&secrets_path, &cfg);
            let mut group_total_cny: HashMap<String, f64> = HashMap::new();
            for r in &combined {
                let grp = get_record_group(&cfg, &r.model);
                let mut cny = calculate_pricing(&cfg, grp, &r.model, r.ts, r.input, r.output, r.cache_read, r.cache_write).cny;
                if cfg.pricing_history_mode == "preserve-first" {
                    if let Some(&saved) = first_cost_map.get(&hash_record(r)) {
                        cny = saved;
                    }
                }
                *group_total_cny.entry(grp.id.clone()).or_insert(0.0) += cny;
            }
            let calibrations = compute_balance_calibrations(&cal_path, &cfg, &balances, &group_total_cny);
            let notes: HashMap<String, String> = fs::read_to_string(&notes_path)
                .ok()
                .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok())
                .unwrap_or_default();
            let router_val = read_router_usage();
            let mut data = aggregate_snapshot(
                &cfg,
                &combined,
                &scan_out.diagnostics,
                &scan_out.session_meta,
                scan_out.files_seen_count,
                scan_out.reused_files,
                scan_out.rebuilt_files,
                &notes,
                &first_cost_map,
                router_val,
                &balances,
                &calibrations,
            );
            let sync_status = get_sync_status(&sync_sec_path, &db_path, &cfg);
            let elapsed_ms = (t0.elapsed().as_secs_f64() * 10000.0).round() / 10.0;
            if let Some(obj) = data.as_object_mut() {
                obj.insert("ledger".into(), ledger_info.clone());
                obj.insert("syncDevices".into(), sync_status.get("devices").cloned().unwrap_or_else(|| json!([])));
                obj.insert("scanDurationMs".into(), json!(elapsed_ms));
                obj.insert("scanPending".into(), json!(false));
                obj.insert("scanError".into(), json!(false));
            }
            let _ = write_json_atomic(&snap_path, &data);
            let proj_count = data.get("byProject").and_then(|x| x.as_object()).map(|m| m.len()).unwrap_or(0);
            if wants_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "elapsedMs": elapsed_ms,
                        "files": scan_out.files_seen_count,
                        "records": combined.len(),
                        "projects": proj_count,
                        "ledger": ledger_info
                    }))
                    .unwrap_or_default()
                );
            } else {
                println!(
                    "Scan complete in {:.1}ms | {} files | {} records | {} projects",
                    elapsed_ms,
                    scan_out.files_seen_count,
                    combined.len(),
                    proj_count
                );
            }
        }
        "mcp" => {
            let stdin = io::stdin();
            let stdout = io::stdout();
            if let Err(e) = run_mcp_stdio(&root, stdin.lock(), stdout.lock()) {
                eprintln!("MCP server error: {e}");
                std::process::exit(1);
            }
        }
        "statusline" => {
            let mut format = if wants_json { "json" } else { "compact" };
            let mut color = args.iter().any(|a| a == "--color");
            if args.iter().any(|a| a == "--no-color") {
                color = false;
            }
            for w in args.windows(2) {
                if w[0] == "--format" {
                    format = w[1].as_str();
                }
            }
            // Read optional Claude Code stdin JSON only when piped, with a strict 25ms guard so
            // non-interactive shells with an open inherited stdin handle NEVER block.
            let stdin_buf = if !io::stdin().is_terminal() {
                let (tx, rx) = std::sync::mpsc::channel::<String>();
                std::thread::spawn(move || {
                    let mut s = String::new();
                    if io::stdin().read_to_string(&mut s).is_ok() {
                        let _ = tx.send(s);
                    }
                });
                rx.recv_timeout(std::time::Duration::from_millis(25))
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            } else {
                None
            };
            let line = render_statusline(&root, stdin_buf.as_deref(), format, color);
            println!("{line}");
        }
        "hook" => {
            let ev = args.get(1).map(|s| s.as_str()).unwrap_or("stop");
            let stdin_buf = if !io::stdin().is_terminal() {
                let (tx, rx) = std::sync::mpsc::channel::<String>();
                std::thread::spawn(move || {
                    let mut s = String::new();
                    if io::stdin().read_to_string(&mut s).is_ok() {
                        let _ = tx.send(s);
                    }
                });
                rx.recv_timeout(std::time::Duration::from_millis(50)).unwrap_or_default()
            } else {
                String::new()
            };
            let res = evaluate_hook(&root, ev, &stdin_buf);
            println!("{}", res);
        }
        "optimize" => {
            let db_path = root.join("data").join("usage-ledger.sqlite");
            let proj = args.iter().skip(1).find(|a| !a.starts_with('-')).map(|s| s.as_str()).unwrap_or("");
            let res = generate_project_optimization(&db_path, proj, 30);
            if wants_json {
                println!("{}", serde_json::to_string_pretty(&res).unwrap_or_default());
            } else {
                println!("{}", res.get("claudeignore").and_then(|x| x.as_str()).unwrap_or(""));
            }
        }
        "status" => {
            let Some(snap) = read_snapshot(&root) else {
                eprintln!("No snapshot found at {}", root.join("data").join("snapshot.json").display());
                std::process::exit(1);
            };
            let today_cny = snap.pointer("/anomaly/todayCostCny").and_then(|x| x.as_f64()).unwrap_or(0.0);
            let today_tok = snap.pointer("/todayTotals/totalTokens").and_then(|x| x.as_i64()).unwrap_or(0);
            let month_cny = snap.pointer("/quota/valueCny").and_then(|x| x.as_f64()).unwrap_or(0.0);
            let hit_rate = snap.pointer("/totals/cacheHitRate").and_then(|x| x.as_f64()).unwrap_or(0.0);
            let alerts = snap
                .pointer("/finops/contextAlerts")
                .and_then(|x| x.as_array())
                .map(|a| a.len())
                .unwrap_or(0);
            if wants_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "today": snap.get("today"),
                        "todayCostCny": today_cny,
                        "todayTokens": today_tok,
                        "monthCostCny": month_cny,
                        "cacheHitRate": hit_rate,
                        "contextAlerts": alerts,
                        "lastTurn": snap.pointer("/finops/lastTurn"),
                        "quotaAlerts": snap.pointer("/quotaEngine/alerts")
                    }))
                    .unwrap_or_default()
                );
            } else {
                println!(
                    "Token Monitor v{APP_VERSION} | 今日 ¥{today_cny:.2} ({}) | 本月 ¥{month_cny:.2} | 缓存命中 {hit_rate:.1}% | 上下文告警 {alerts}",
                    format_tokens(today_tok)
                );
            }
        }
        "quota" => {
            let Some(snap) = read_snapshot(&root) else {
                eprintln!("No snapshot found at {}", root.join("data").join("snapshot.json").display());
                std::process::exit(1);
            };
            let qe = snap.get("quotaEngine").cloned().unwrap_or_else(|| json!({}));
            if wants_json {
                println!("{}", serde_json::to_string_pretty(&qe).unwrap_or_default());
            } else {
                if let Some(alerts) = qe.get("alerts").and_then(|x| x.as_array()) {
                    if alerts.is_empty() {
                        println!("所有已配置配额窗口均处于健康区间。");
                    } else {
                        for a in alerts {
                            println!(
                                "[{}] {} · {}：已用 {}% ({})",
                                a.get("status").and_then(|x| x.as_str()).unwrap_or("warn"),
                                a.get("label").and_then(|x| x.as_str()).unwrap_or("-"),
                                a.get("windowLabel").and_then(|x| x.as_str()).unwrap_or("-"),
                                a.get("usedPercent").and_then(|x| x.as_f64()).unwrap_or(0.0),
                                a.get("etaText").and_then(|x| x.as_str()).unwrap_or("-")
                            );
                        }
                    }
                }
                if let Some(paybacks) = qe.get("payback").and_then(|x| x.as_array()) {
                    for p in paybacks {
                        println!(
                            "订阅回本 {}：等效 ¥{:.2} / 月费 ¥{:.2} ({:.2}x)",
                            p.get("label").and_then(|x| x.as_str()).unwrap_or("-"),
                            p.get("equivalentValueCny").and_then(|x| x.as_f64()).unwrap_or(0.0),
                            p.get("memberFeeCny").and_then(|x| x.as_f64()).unwrap_or(0.0),
                            p.get("paybackRatio").and_then(|x| x.as_f64()).unwrap_or(0.0),
                        );
                    }
                }
            }
        }
        "search" => {
            let db_path = root.join("data").join("usage-ledger.sqlite");
            let only_errors = args.iter().any(|a| a == "--errors" || a == "-e");
            let query_parts: Vec<&str> = args
                .iter()
                .skip(1)
                .filter(|a| !a.starts_with('-'))
                .map(|s| s.as_str())
                .collect();
            let q = query_parts.join(" ");
            let res = search_blackbox(&db_path, &q, "", "", only_errors, 90, 25);
            if wants_json {
                println!("{}", serde_json::to_string_pretty(&res).unwrap_or_default());
            } else {
                println!(
                    "FTS5 命中 {} 条（库内 {} 条 · {:.1}ms）",
                    res.get("count").and_then(|x| x.as_u64()).unwrap_or(0),
                    res.get("totalIndexed").and_then(|x| x.as_i64()).unwrap_or(0),
                    res.get("elapsedMs").and_then(|x| x.as_f64()).unwrap_or(0.0)
                );
                if let Some(hits) = res.get("hits").and_then(|x| x.as_array()) {
                    for h in hits {
                        println!(
                            "[{} | {} | {}] {}\n  {}",
                            h.get("timeLabel").and_then(|x| x.as_str()).unwrap_or("-"),
                            h.get("tool").and_then(|x| x.as_str()).unwrap_or("-"),
                            h.get("role").and_then(|x| x.as_str()).unwrap_or("-"),
                            h.get("project").and_then(|x| x.as_str()).unwrap_or("-"),
                            h.get("snippet").and_then(|x| x.as_str()).unwrap_or("").replace('\n', " ")
                        );
                    }
                }
            }
        }
        "xray" => {
            let db_path = root.join("data").join("usage-ledger.sqlite");
            let sess = args.iter().skip(1).find(|a| !a.starts_with('-'));
            let res = if let Some(sid) = sess {
                let Ok(cfg) = load_monitor_config(&root.join("monitor-config.json"), &root) else {
                    eprintln!("Failed to load config");
                    std::process::exit(1);
                };
                analyze_session_xray(&db_path, &cfg, sid)
            } else {
                analyze_global_xray(&db_path, 30)
            };
            println!("{}", serde_json::to_string_pretty(&res).unwrap_or_default());
        }
        "roi" => {
            let db_path = root.join("data").join("usage-ledger.sqlite");
            let refresh = args.iter().any(|a| a == "--refresh" || a == "-r");
            let res = compute_git_roi(&db_path, 30, refresh);
            println!("{}", serde_json::to_string_pretty(&res).unwrap_or_default());
        }
        "sync" => {
            let db_path = root.join("data").join("usage-ledger.sqlite");
            let sync_sec = root.join("data").join("sync-secrets.json");
            let Ok(cfg) = load_monitor_config(&root.join("monitor-config.json"), &root) else {
                eprintln!("Failed to load config");
                std::process::exit(1);
            };
            if args.iter().any(|a| a == "--status") {
                let st = get_sync_status(&sync_sec, &db_path, &cfg);
                println!("{}", serde_json::to_string_pretty(&st).unwrap_or_default());
            } else {
                match run_sync_now(&sync_sec, &db_path, &cfg) {
                    Ok(v) => println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default()),
                    Err(e) => {
                        eprintln!("Sync failed: {e}");
                        std::process::exit(1);
                    }
                }
            }
        }
        "wsl-discover" => {
            let existing: Vec<String> = load_monitor_config(&root.join("monitor-config.json"), &root)
                .map(|c| c.sources.into_iter().map(|s| s.root.to_string_lossy().to_string()).collect())
                .unwrap_or_default();
            let res = discover_wsl_sources(&existing);
            println!("{}", serde_json::to_string_pretty(&res).unwrap_or_default());
        }
        "pricing-sync" => {
            let source = args.get(1).map(|s| s.as_str()).unwrap_or("openrouter");
            let cfg_path = root.join("monitor-config.json");
            let Ok(cfg) = load_monitor_config(&cfg_path, &root) else {
                eprintln!("Failed to load config at {}", cfg_path.display());
                std::process::exit(1);
            };
            let preview = fetch_and_preview_online_pricing(&cfg, source, "", false);
            if wants_json {
                println!("{}", serde_json::to_string_pretty(&preview).unwrap_or_default());
            } else if preview.ok {
                println!(
                    "Source: {} | Fetched: {} | +{} added, ~{} updated, {} pinned skipped",
                    preview.source,
                    preview.fetched_count,
                    preview.added_count,
                    preview.updated_count,
                    preview.skipped_pinned_count
                );
            } else {
                eprintln!("Pricing sync preview failed: {}", preview.error);
                std::process::exit(1);
            }
        }
        "gateway" => {
            let sub = args.get(1).map(|s| s.as_str()).unwrap_or("status");
            let mon_cfg = load_monitor_config(&root.join("monitor-config.json"), &root).ok();
            let gw = GatewayHandle::new(root.clone(), mon_cfg);
            if sub == "start" || sub == "serve" {
                match gw.start() {
                    Ok(addr) => {
                        println!("Token Monitor FinOps Gateway listening on http://{addr}");
                        println!("  OpenAI Base URL:    http://{addr}/v1");
                        println!("  Anthropic Base URL: http://{addr}");
                        println!("  Gemini Base URL:    http://{addr}/v1beta");
                        println!("  Health Check:       http://{addr}/_tm/health");
                        println!("Press Ctrl+C to stop.");
                        loop {
                            std::thread::sleep(std::time::Duration::from_secs(1));
                        }
                    }
                    Err(e) => {
                        eprintln!("Failed to start gateway: {e}");
                        std::process::exit(1);
                    }
                }
            } else if sub == "probe" {
                let results = gw.probe_all_enabled();
                println!("{}", serde_json::to_string_pretty(&results).unwrap_or_default());
            } else if sub == "shield" {
                let st = query_gateway_status_cli(&root, &gw);
                let out = json!({
                    "running": st.get("running").cloned().unwrap_or(json!(false)),
                    "address": st.get("address").cloned().unwrap_or(json!("")),
                    "source": st.get("source").cloned().unwrap_or(json!("offline-jsonl")),
                    "shield": st.pointer("/config/shield").cloned().unwrap_or(Value::Null),
                    "offloadStorage": get_offload_stats(&root),
                    "metrics": {
                        "offloadCount": st.pointer("/metrics/offloadCount").cloned().unwrap_or(json!(0)),
                        "offloadReplayedCount": st.pointer("/metrics/offloadReplayedCount").cloned().unwrap_or(json!(0)),
                        "offloadReReadCount": st.pointer("/metrics/offloadReReadCount").cloned().unwrap_or(json!(0)),
                        "offloadReReadRatePct": st.pointer("/metrics/offloadReReadRatePct").cloned().unwrap_or(json!(0.0)),
                        "offloadTokensSaved": st.pointer("/metrics/offloadTokensSaved").cloned().unwrap_or(json!(0)),
                        "offloadFreshTokensSaved": st.pointer("/metrics/offloadFreshTokensSaved").cloned().unwrap_or(json!(0)),
                        "offloadReplayTokensSaved": st.pointer("/metrics/offloadReplayTokensSaved").cloned().unwrap_or(json!(0)),
                        "offloadSavingsCny": st.pointer("/metrics/offloadSavingsCny").cloned().unwrap_or(json!(0.0)),
                        "offloadFreshSavingsCny": st.pointer("/metrics/offloadFreshSavingsCny").cloned().unwrap_or(json!(0.0)),
                        "offloadReplaySavingsCny": st.pointer("/metrics/offloadReplaySavingsCny").cloned().unwrap_or(json!(0.0)),
                        "cacheStabilizedCount": st.pointer("/metrics/cacheStabilizedCount").cloned().unwrap_or(json!(0)),
                        "toolsCheckedCount": st.pointer("/metrics/toolsCheckedCount").cloned().unwrap_or(json!(0)),
                        "toolsStabilizedCount": st.pointer("/metrics/toolsStabilizedCount").cloned().unwrap_or(json!(0)),
                        "anthropicBreakpointsCount": st.pointer("/metrics/anthropicBreakpointsCount").cloned().unwrap_or(json!(0)),
                        "cacheDriftCount": st.pointer("/metrics/cacheDriftCount").cloned().unwrap_or(json!(0)),
                        "driftSystemCount": st.pointer("/metrics/driftSystemCount").cloned().unwrap_or(json!(0)),
                        "driftToolsCount": st.pointer("/metrics/driftToolsCount").cloned().unwrap_or(json!(0)),
                        "driftHistoryCount": st.pointer("/metrics/driftHistoryCount").cloned().unwrap_or(json!(0)),
                        "auxRoutedCount": st.pointer("/metrics/auxRoutedCount").cloned().unwrap_or(json!(0)),
                        "totalCombinedSavingsCny": st.pointer("/metrics/totalCombinedSavingsCny").cloned().unwrap_or(json!(0.0)),
                    }
                });
                println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
            } else {
                println!("{}", serde_json::to_string_pretty(&query_gateway_status_cli(&root, &gw)).unwrap_or_default());
            }
        }
        "wrapped" => {
            let mut period = "month".to_string();
            let mut i = 1;
            while i < args.len() {
                if args[i] == "--period" {
                    if let Some(p) = args.get(i + 1) {
                        period = p.clone();
                        i += 1;
                    }
                }
                i += 1;
            }
            let redact = args.iter().any(|a| a == "--redact");
            let Ok(cfg) = load_monitor_config(&root.join("monitor-config.json"), &root) else {
                eprintln!("Failed to load config");
                std::process::exit(1);
            };
            let mut fstate = HashMap::new();
            let scan_out = scan_all_sources(&cfg, &mut fstate);
            let db_path = root.join("data").join("usage-ledger.sqlite");
            let report = build_wrapped_report(&scan_out.records, &cfg, &db_path, &period, redact);
            println!("{}", serde_json::to_string_pretty(&report).unwrap_or_default());
        }
        "plugins" => {
            let show_presets = args.iter().any(|a| a == "--presets" || a == "presets");
            if show_presets {
                let presets = builtin_adapter_presets();
                if wants_json {
                    println!("{}", serde_json::to_string_pretty(&presets).unwrap_or_default());
                } else {
                    for p in &presets {
                        println!("- [{}] {} ({}) root={}", p.id, p.name, p.tool, p.root);
                    }
                }
            } else {
                let list = list_declarative_adapters(&root);
                if wants_json {
                    println!("{}", serde_json::to_string_pretty(&list).unwrap_or_default());
                } else if list.is_empty() {
                    println!("No declarative adapter plugins found in {}", root.join("adapters").display());
                } else {
                    for p in &list {
                        println!("- [{}] {} ({}) root={} enabled={}", p.id, p.name, p.tool, p.root, p.enabled);
                    }
                }
            }
        }
        other => {
            eprintln!("Unknown subcommand: {other}");
            print_help();
            std::process::exit(2);
        }
    }
}
