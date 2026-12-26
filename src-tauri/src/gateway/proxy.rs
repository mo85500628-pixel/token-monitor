use super::config::{
    load_gateway_config, local_auth_token_masked, resolve_local_auth_token,
    sanitize_gateway_config, save_gateway_config_file, GatewayConfig, GatewayEvent,
    GatewayUpstream, MASKED_SECRET,
};
use super::protocol::{
    build_gateway_agent, build_upstream_url, detect_protocol, extract_prompt_chars_and_tools,
    extract_usage_from_json, graceful_finish, is_local_url, matches_model_pattern,
    read_http_request, select_candidate_upstreams, write_json_response_with_cors,
};
use super::security::{
    format_cors_headers, validate_request_origin, verify_local_auth,
};
use super::state::{
    apply_event_to_state, build_metrics_json, build_status_json, estimate_cost_cny,
    hydrate_today_state, record_event_and_persist, GatewayRuntimeState, SEEN_REREAD_MAX,
    SESSION_TRACK_MAX,
};
use crate::alerts::AlertDispatcher;
use crate::config::MonitorConfig;
use crate::finops_shield::{
    apply_cache_guard, apply_local_offload, derive_session_id, detect_offload_reread_call_ids,
    matches_aux_intent, offload_dir, OffloadReplayStore,
};
use crate::platform::{protect_secret, unprotect_secret};
use crate::pricing::round2;
use chrono::{Local, TimeZone};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub struct GatewayHandle {
    pub app_dir: PathBuf,
    running: Arc<AtomicBool>,
    config: Arc<Mutex<GatewayConfig>>,
    monitor_cfg: Arc<Mutex<Option<MonitorConfig>>>,
    alerts: Arc<Mutex<Option<Arc<AlertDispatcher>>>>,
    replay_store: Arc<Mutex<OffloadReplayStore>>,
    state: Arc<Mutex<GatewayRuntimeState>>,
    bound_addr: Arc<Mutex<String>>,
}

impl GatewayHandle {
    pub fn new(app_dir: PathBuf, mon_cfg: Option<MonitorConfig>) -> Self {
        let gw_cfg = load_gateway_config(&app_dir);
        let replay = OffloadReplayStore::load(&offload_dir(&app_dir));
        let initial_state = hydrate_today_state(&app_dir);
        Self {
            app_dir,
            running: Arc::new(AtomicBool::new(false)),
            config: Arc::new(Mutex::new(gw_cfg)),
            monitor_cfg: Arc::new(Mutex::new(mon_cfg)),
            alerts: Arc::new(Mutex::new(None)),
            replay_store: Arc::new(Mutex::new(replay)),
            state: Arc::new(Mutex::new(initial_state)),
            bound_addr: Arc::new(Mutex::new(String::new())),
        }
    }

    pub fn clear_offload_replay(&self) {
        if let Ok(mut r) = self.replay_store.lock() {
            r.clear();
        }
    }

    pub fn set_alert_dispatcher(&self, dispatcher: Arc<AlertDispatcher>) {
        if let Ok(mut g) = self.alerts.lock() {
            *g = Some(dispatcher);
        }
    }

    pub fn update_monitor_config(&self, cfg: MonitorConfig) {
        if let Ok(mut g) = self.monitor_cfg.lock() {
            *g = Some(cfg);
        }
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    pub fn get_config_sanitized(&self) -> Value {
        let cfg = self.config.lock().map(|g| g.clone()).unwrap_or_default();
        sanitize_gateway_config(&cfg)
    }

    pub fn save_config(&self, mut next: GatewayConfig) -> Result<Value, String> {
        let prev = self.config.lock().map(|g| g.clone()).unwrap_or_default();
        let (_, prev_local_masked) = local_auth_token_masked(&prev);
        let prev_map: HashMap<String, String> = prev
            .upstreams
            .into_iter()
            .map(|u| (u.id, u.api_key_enc))
            .collect();

        if next.host.trim().is_empty() {
            next.host = "127.0.0.1".into();
        }
        if next.port == 0 {
            next.port = 8641;
        }
        next.auto_routing.budget_downgrade_threshold_pct = next
            .auto_routing
            .budget_downgrade_threshold_pct
            .clamp(1.0, 100.0);

        let local_plain = next.local_auth_token.trim().to_string();
        if !local_plain.is_empty()
            && local_plain != MASKED_SECRET
            && local_plain != prev_local_masked
        {
            next.local_auth_token_enc = protect_secret(&local_plain)?;
        } else if next.local_auth_token_enc.is_empty() {
            next.local_auth_token_enc = prev.local_auth_token_enc.clone();
        }
        next.local_auth_token.clear();

        for (idx, u) in next.upstreams.iter_mut().enumerate() {
            if u.id.trim().is_empty() {
                u.id = format!("up-{}", idx + 1);
            }
            u.base_url = u.base_url.trim().trim_end_matches('/').to_string();
            let plain = u.api_key.trim().to_string();
            if !plain.is_empty() && plain != MASKED_SECRET {
                u.api_key_enc = protect_secret(&plain)?;
            } else if u.api_key_enc.is_empty() {
                if let Some(old_enc) = prev_map.get(&u.id) {
                    u.api_key_enc = old_enc.clone();
                }
            }
            u.api_key.clear();
        }
        save_gateway_config_file(&self.app_dir, &next)?;
        if let Ok(mut g) = self.config.lock() {
            *g = next.clone();
        }
        Ok(sanitize_gateway_config(&next))
    }

    pub fn reset_circuit_breaker(&self) {
        if let Ok(mut st) = self.state.lock() {
            st.session_cost_cny.clear();
            st.recent_fingerprints.clear();
        }
    }

    pub fn start(&self) -> Result<String, String> {
        if self.running.load(Ordering::SeqCst) {
            let addr = self.bound_addr.lock().map(|g| g.clone()).unwrap_or_default();
            return Ok(addr);
        }
        let (host, port) = {
            let g = self.config.lock().map_err(|_| "锁繁忙".to_string())?;
            (g.host.clone(), g.port)
        };
        let bind_str = format!("{host}:{port}");
        let listener = TcpListener::bind(&bind_str)
            .map_err(|e| format!("无法绑定本地网关地址 {bind_str}: {e}"))?;
        let actual_addr = listener
            .local_addr()
            .map(|a| a.to_string())
            .unwrap_or(bind_str);
        let _ = listener.set_nonblocking(true);

        self.running.store(true, Ordering::SeqCst);
        if let Ok(mut a) = self.bound_addr.lock() {
            *a = actual_addr.clone();
        }

        let running = self.running.clone();
        let config = self.config.clone();
        let monitor_cfg = self.monitor_cfg.clone();
        let alerts_arc = self.alerts.clone();
        let replay_arc = self.replay_store.clone();
        let state = self.state.clone();
        let bound_addr_arc = self.bound_addr.clone();
        let app_dir = self.app_dir.clone();
        let log_path = self.app_dir.join("data").join("gateway-events.jsonl");

        thread::spawn(move || {
            while running.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _peer)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_nodelay(true);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(120)));
                        let cfg_arc = config.clone();
                        let mon_arc = monitor_cfg.clone();
                        let al_arc = alerts_arc.clone();
                        let rp_arc = replay_arc.clone();
                        let st_arc = state.clone();
                        let ba_arc = bound_addr_arc.clone();
                        let ad = app_dir.clone();
                        let lp = log_path.clone();
                        thread::spawn(move || {
                            handle_connection(
                                stream, cfg_arc, mon_arc, al_arc, rp_arc, st_arc, ba_arc, ad, lp,
                            );
                        });
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(25));
                    }
                    Err(_) => {
                        thread::sleep(Duration::from_millis(50));
                    }
                }
            }
        });

        Ok(actual_addr)
    }

    pub fn stop(&self) {
        self.running.store(false, Ordering::SeqCst);
        if let Ok(mut a) = self.bound_addr.lock() {
            a.clear();
        }
    }

    pub fn probe_upstream(&self, upstream: GatewayUpstream) -> Value {
        let base = upstream.base_url.trim().trim_end_matches('/').to_string();
        if !base.to_ascii_lowercase().starts_with("http://")
            && !base.to_ascii_lowercase().starts_with("https://")
        {
            return json!({
                "ok": false,
                "reachable": false,
                "id": upstream.id,
                "name": upstream.name,
                "protocol": upstream.protocol,
                "status": 0,
                "latencyMs": 0,
                "modelCount": 0,
                "error": "Base URL 必须以 http:// 或 https:// 开头",
            });
        }

        let resolved_key = {
            let plain = upstream.api_key.trim();
            if !plain.is_empty() && plain != MASKED_SECRET {
                plain.to_string()
            } else {
                let saved_enc = self
                    .config
                    .lock()
                    .ok()
                    .and_then(|g| {
                        g.upstreams
                            .iter()
                            .find(|u| !upstream.id.is_empty() && u.id == upstream.id)
                            .map(|u| u.api_key_enc.clone())
                    })
                    .unwrap_or_else(|| upstream.api_key_enc.clone());
                if !saved_enc.is_empty() {
                    unprotect_secret(&saved_enc).unwrap_or_default()
                } else {
                    String::new()
                }
            }
        };

        let proto = upstream.protocol.trim().to_ascii_lowercase();
        let probe_path = if proto == "gemini" {
            "/v1beta/models"
        } else {
            "/v1/models"
        };
        let target_url = build_upstream_url(&base, probe_path);
        let is_local = is_local_url(&target_url);
        let agent = build_gateway_agent(is_local, 8);
        let mut req = agent.get(&target_url);
        if !resolved_key.is_empty() {
            if proto == "anthropic" {
                req = req
                    .set("x-api-key", &resolved_key)
                    .set("anthropic-version", "2023-06-01");
            } else if proto == "gemini" {
                req = req.set("x-goog-api-key", &resolved_key);
            } else {
                req = req.set("authorization", &format!("Bearer {resolved_key}"));
            }
        } else if proto == "anthropic" {
            req = req.set("anthropic-version", "2023-06-01");
        }

        let t0 = Instant::now();
        match req.call() {
            Ok(resp) => {
                let status = resp.status();
                let latency_ms = t0.elapsed().as_millis() as u64;
                let body_val = resp.into_json::<Value>().unwrap_or(Value::Null);
                let model_count = body_val
                    .get("data")
                    .and_then(|x| x.as_array())
                    .map(|a| a.len())
                    .or_else(|| {
                        body_val
                            .get("models")
                            .and_then(|x| x.as_array())
                            .map(|a| a.len())
                    })
                    .unwrap_or(0);
                json!({
                    "ok": true,
                    "reachable": true,
                    "id": upstream.id,
                    "name": upstream.name,
                    "protocol": upstream.protocol,
                    "status": status,
                    "latencyMs": latency_ms,
                    "modelCount": model_count,
                    "probeUrl": target_url,
                })
            }
            Err(ureq::Error::Status(code, _resp)) => {
                let latency_ms = t0.elapsed().as_millis() as u64;
                if code == 401 || code == 403 {
                    json!({
                        "ok": false,
                        "reachable": true,
                        "authError": true,
                        "id": upstream.id,
                        "name": upstream.name,
                        "protocol": upstream.protocol,
                        "status": code,
                        "latencyMs": latency_ms,
                        "modelCount": 0,
                        "probeUrl": target_url,
                        "error": format!("鉴权失败 (HTTP {code})，请检查 API Key"),
                    })
                } else if code == 404 || code == 405 {
                    json!({
                        "ok": true,
                        "reachable": true,
                        "id": upstream.id,
                        "name": upstream.name,
                        "protocol": upstream.protocol,
                        "status": code,
                        "latencyMs": latency_ms,
                        "modelCount": 0,
                        "probeUrl": target_url,
                        "note": "服务可达（上游未开放 /models 接口）",
                    })
                } else {
                    json!({
                        "ok": false,
                        "reachable": false,
                        "id": upstream.id,
                        "name": upstream.name,
                        "protocol": upstream.protocol,
                        "status": code,
                        "latencyMs": latency_ms,
                        "modelCount": 0,
                        "probeUrl": target_url,
                        "error": format!("上游返回 HTTP {code}"),
                    })
                }
            }
            Err(ureq::Error::Transport(t)) => {
                let latency_ms = t0.elapsed().as_millis() as u64;
                json!({
                    "ok": false,
                    "reachable": false,
                    "id": upstream.id,
                    "name": upstream.name,
                    "protocol": upstream.protocol,
                    "status": 0,
                    "latencyMs": latency_ms,
                    "modelCount": 0,
                    "probeUrl": target_url,
                    "error": format!("连接失败: {t}"),
                })
            }
        }
    }

    pub fn probe_all_enabled(&self) -> Vec<Value> {
        let ups: Vec<GatewayUpstream> = self
            .config
            .lock()
            .map(|g| {
                g.upstreams
                    .iter()
                    .filter(|u| u.enabled && !u.base_url.trim().is_empty())
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        ups.into_iter().map(|u| self.probe_upstream(u)).collect()
    }

    pub fn status_json(&self) -> Value {
        let running = self.running.load(Ordering::SeqCst);
        let addr = self.bound_addr.lock().map(|g| g.clone()).unwrap_or_default();
        let cfg = self.config.lock().map(|g| g.clone()).unwrap_or_default();
        let display_addr = if addr.is_empty() {
            format!("{}:{}", cfg.host, cfg.port)
        } else {
            addr
        };
        if let Ok(st) = self.state.lock() {
            build_status_json(running, &display_addr, &cfg, &st)
        } else {
            build_status_json(running, &display_addr, &cfg, &GatewayRuntimeState::default())
        }
    }

    pub fn query_live_or_offline_status(&self) -> Value {
        if self.is_running() {
            let mut v = self.status_json();
            if let Some(obj) = v.as_object_mut() {
                obj.insert("source".into(), json!("in-process"));
            }
            return v;
        }
        let cfg = self.config.lock().map(|g| g.clone()).unwrap_or_default();
        let connect_host = match cfg.host.trim() {
            "" | "0.0.0.0" | "::" => "127.0.0.1".to_string(),
            other => other.to_string(),
        };
        let port = cfg.port;
        let display_addr = format!("{}:{port}", cfg.host);
        let agent = build_gateway_agent(true, 2);

        let mut live_healthy = false;
        let health_url = format!("http://{connect_host}:{port}/_tm/health");
        if let Ok(resp) = agent.get(&health_url).call() {
            if resp.status() == 200 {
                if let Ok(hj) = resp.into_json::<Value>() {
                    if hj.get("ok").and_then(|x| x.as_bool()) == Some(true) {
                        live_healthy = true;
                    }
                }
            }
        }

        if live_healthy {
            let status_url = format!("http://{connect_host}:{port}/_tm/status");
            let mut req = agent.get(&status_url);
            if let Some(tok) = resolve_local_auth_token(&cfg) {
                req = req.set("x-tm-auth", &tok);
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

        // Offline fallback (or running gateway unreachable for status): hydrate from gateway-events.jsonl
        let mut st = GatewayRuntimeState::default();
        let log_path = self.app_dir.join("data").join("gateway-events.jsonl");
        let fallback_day = Local::now().format("%Y-%m-%d").to_string();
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
                        .unwrap_or_else(|| fallback_day.clone());
                    apply_event_to_state(&mut st, &ev, &ev_day);
                }
            }
        }
        let mut v = build_status_json(live_healthy, &display_addr, &cfg, &st);
        if let Some(obj) = v.as_object_mut() {
            obj.insert(
                "source".into(),
                json!(if live_healthy {
                    "live-jsonl-fallback"
                } else {
                    "offline-jsonl"
                }),
            );
        }
        v
    }
}

pub(crate) fn handle_connection(
    mut stream: TcpStream,
    cfg_arc: Arc<Mutex<GatewayConfig>>,
    mon_arc: Arc<Mutex<Option<MonitorConfig>>>,
    alerts_arc: Arc<Mutex<Option<Arc<AlertDispatcher>>>>,
    replay_arc: Arc<Mutex<OffloadReplayStore>>,
    state: Arc<Mutex<GatewayRuntimeState>>,
    bound_addr_arc: Arc<Mutex<String>>,
    app_dir: PathBuf,
    log_path: PathBuf,
) {
    let Ok(req) = read_http_request(&mut stream) else {
        return;
    };

    // 0a. DNS rebinding & cross-origin protection on ALL requests (including OPTIONS)
    let allowed_origin = match validate_request_origin(&req.headers) {
        Ok(orig) => orig,
        Err(msg) => {
            write_json_response_with_cors(
                &mut stream,
                403,
                "Forbidden",
                &json!({
                    "error": {
                        "type": "forbidden_origin",
                        "message": msg,
                    }
                }),
                None,
            );
            return;
        }
    };
    let cors_headers = format_cors_headers(allowed_origin.as_deref());

    // Handle CORS preflight (only echoing validated loopback/Tauri Origin, never `*`)
    if req.method == "OPTIONS" {
        let resp = format!(
            "HTTP/1.1 204 No Content\r\n{cors_headers}Access-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: authorization, content-type, x-api-key, x-goog-api-key, x-tm-auth, x-tm-session, x-tm-project, x-tm-tool, anthropic-version, anthropic-beta\r\nConnection: close\r\n\r\n"
        );
        let _ = stream.write_all(resp.as_bytes());
        let _ = stream.flush();
        graceful_finish(&mut stream);
        return;
    }

    // Minimal health probe — no sensitive stats, no local auth required
    if req.path == "/_tm/health" {
        write_json_response_with_cors(
            &mut stream,
            200,
            "OK",
            &json!({ "ok": true }),
            allowed_origin.as_deref(),
        );
        return;
    }

    let gw_cfg = cfg_arc.lock().map(|g| g.clone()).unwrap_or_default();

    // 0b. Optional constant-time local gateway authentication
    if let Some(expected_token) = resolve_local_auth_token(&gw_cfg) {
        if !verify_local_auth(&req.headers, &expected_token) {
            write_json_response_with_cors(
                &mut stream,
                401,
                "Unauthorized",
                &json!({
                    "error": {
                        "type": "unauthorized",
                        "message": "Local gateway authentication required (provide Bearer, x-api-key, x-goog-api-key, or x-tm-auth token)",
                    }
                }),
                allowed_origin.as_deref(),
            );
            return;
        }
    }

    // Built-in authenticated metrics / status endpoints
    if req.path == "/_tm/metrics" {
        let payload = state
            .lock()
            .map(|s| build_metrics_json(&s))
            .unwrap_or_else(|_| json!({}));
        write_json_response_with_cors(
            &mut stream,
            200,
            "OK",
            &payload,
            allowed_origin.as_deref(),
        );
        return;
    }
    if req.path == "/_tm/status" {
        let addr = bound_addr_arc.lock().map(|g| g.clone()).unwrap_or_default();
        let display_addr = if addr.is_empty() {
            format!("{}:{}", gw_cfg.host, gw_cfg.port)
        } else {
            addr
        };
        let payload = if let Ok(st) = state.lock() {
            build_status_json(true, &display_addr, &gw_cfg, &st)
        } else {
            build_status_json(true, &display_addr, &gw_cfg, &GatewayRuntimeState::default())
        };
        write_json_response_with_cors(
            &mut stream,
            200,
            "OK",
            &payload,
            allowed_origin.as_deref(),
        );
        return;
    }

    let protocol = detect_protocol(&req.path).to_string();
    let mut body_json: Option<Value> = if !req.body.is_empty() {
        serde_json::from_slice::<Value>(&req.body).ok()
    } else {
        None
    };
    let explicit_sess = req
        .headers
        .get("x-tm-session")
        .or_else(|| req.headers.get("x-session-id"))
        .map(|s| s.as_str());
    let session = derive_session_id(explicit_sess, body_json.as_ref(), &protocol);
    let project = req
        .headers
        .get("x-tm-project")
        .cloned()
        .unwrap_or_default();
    let tool = req
        .headers
        .get("x-tm-tool")
        .cloned()
        .unwrap_or_else(|| "FinOps Gateway".into());

    let mut model = body_json
        .as_ref()
        .and_then(|v| v.get("model"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    if model.is_empty() && protocol == "gemini" {
        // Extract from /v1beta/models/<model>:generateContent
        if let Some(after) = req.path.split("/models/").nth(1) {
            model = after.split(':').next().unwrap_or("").to_string();
        }
    }

    let now_ms = Local::now().timestamp_millis();
    let req_id = format!("{}-{}", now_ms, &hex::encode(Sha256::digest(&req.body))[..8]);

    // 1. Circuit Breaker checks
    if gw_cfg.circuit_breaker.enabled && req.method == "POST" {
        let cb = &gw_cfg.circuit_breaker;
        let today = Local::now().format("%Y-%m-%d").to_string();
        let fp = hex::encode(Sha256::digest(&req.body));
        let mut block_reason = String::new();

        if let Ok(mut st) = state.lock() {
            if cb.max_session_cost_cny > 0.0 {
                let sc = *st.session_cost_cny.get(&session).unwrap_or(&0.0);
                if sc >= cb.max_session_cost_cny {
                    block_reason = format!(
                        "单会话费用已达上限 (¥{:.2} / ¥{:.2})",
                        sc, cb.max_session_cost_cny
                    );
                }
            }
            if block_reason.is_empty() && cb.max_daily_cost_cny > 0.0 {
                let dc = *st.daily_cost_cny.get(&today).unwrap_or(&0.0);
                if dc >= cb.max_daily_cost_cny {
                    block_reason = format!(
                        "今日网关总预算已耗尽 (¥{:.2} / ¥{:.2})",
                        dc, cb.max_daily_cost_cny
                    );
                }
            }
            if block_reason.is_empty() && cb.max_repeat_requests > 0 {
                if st.recent_fingerprints.len() >= SESSION_TRACK_MAX
                    && !st.recent_fingerprints.contains_key(&session)
                {
                    st.recent_fingerprints.retain(|_, v| {
                        v.back()
                            .map(|(ts, _)| now_ms - *ts <= 60_000)
                            .unwrap_or(false)
                    });
                    if st.recent_fingerprints.len() >= SESSION_TRACK_MAX {
                        if let Some(k) = st.recent_fingerprints.keys().next().cloned() {
                            st.recent_fingerprints.remove(&k);
                        }
                    }
                }
                let q = st.recent_fingerprints.entry(session.clone()).or_default();
                while let Some((ts, _)) = q.front() {
                    if now_ms - *ts > 60_000 {
                        q.pop_front();
                    } else {
                        break;
                    }
                }
                q.push_back((now_ms, fp.clone()));
                let same_cnt = q.iter().filter(|(_, h)| h == &fp).count();
                if same_cnt >= cb.max_repeat_requests {
                    block_reason = format!(
                        "检测到 Agent 死循环：60 秒内重复发送相同请求 {} 次（阈值 {}）",
                        same_cnt, cb.max_repeat_requests
                    );
                }
            }
        }
        if block_reason.is_empty() && cb.max_context_tokens > 0 {
            if let Some(ref bj) = body_json {
                let (chars, _) = extract_prompt_chars_and_tools(bj);
                let est_tok = (chars as f64 / 3.2).ceil() as i64;
                if est_tok > cb.max_context_tokens {
                    block_reason = format!(
                        "上下文估算 {} tokens 超过熔断上限 {}，请先 /compact",
                        est_tok, cb.max_context_tokens
                    );
                }
            }
        }

        if !block_reason.is_empty() {
            let model_label = if model.is_empty() {
                "(unknown)".into()
            } else {
                model.clone()
            };
            let ev = GatewayEvent {
                id: req_id,
                timestamp_ms: now_ms,
                tool,
                protocol,
                upstream: "circuit-breaker".into(),
                model: model_label.clone(),
                routed_from: String::new(),
                session: session.clone(),
                project,
                status: 429,
                ttft_ms: 0,
                latency_ms: 0,
                tps: 0.0,
                input_tokens: 0,
                output_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
                cost_cny: 0.0,
                failover_used: false,
                blocked: true,
                block_reason: block_reason.clone(),
                route_reason: String::new(),
                saved_cost_cny: 0.0,
                tokens_saved_offload: 0,
                offload_fresh_tokens_saved: 0,
                offload_replay_tokens_saved: 0,
                offload_savings_cny: 0.0,
                offload_fresh_savings_cny: 0.0,
                offload_replay_savings_cny: 0.0,
                offload_replayed_count: 0,
                offload_reread_count: 0,
                tools_checked: false,
                tools_stabilized: false,
                offload_details: Vec::new(),
                cache_drift_detected: false,
                cache_drift_reason: String::new(),
                cache_breakpoints_injected: 0,
            };
            record_event_and_persist(&state, &log_path, ev);
            if let Some(dispatcher) = alerts_arc.lock().ok().and_then(|g| g.clone()) {
                dispatcher.dispatch_async(
                    "gateway_breaker",
                    &format!("gw-cb|{session}|{block_reason}"),
                    "本地网关触发主动熔断".into(),
                    format!("会话 {session} | 模型 {model_label} | {block_reason}"),
                    "critical",
                    json!({ "session": session, "model": model_label, "reason": block_reason }),
                );
            }
            write_json_response_with_cors(
                &mut stream,
                429,
                "Too Many Requests",
                &json!({
                    "error": {
                        "type": "token_monitor_circuit_breaker",
                        "message": format!("[Token Monitor 主动熔断] {block_reason}"),
                    }
                }),
                allowed_origin.as_deref(),
            );
            return;
        }
    }

    // 2. Three-Layer Zero-Degradation Shield (Cache Guard + Local Offloading) & Smart Auto-Routing
    let mut routed_from = String::new();
    let mut route_reason = String::new();
    let mut forward_path = req.path.clone();
    let mut forward_body = req.body.clone();
    let mut body_dirty = false;
    let mut offload_tokens_saved = 0i64;
    let mut offload_fresh_tokens_saved = 0i64;
    let mut offload_replay_tokens_saved = 0i64;
    let mut offload_replayed_count = 0u32;
    let mut offload_reread_count = 0u32;
    let mut offload_details: Vec<String> = Vec::new();
    let mut tools_checked = false;
    let mut tools_stabilized = false;
    let mut cache_drift_detected = false;
    let mut cache_drift_reason = String::new();
    let mut cache_breakpoints_injected = 0u32;
    let mon_opt = mon_arc.lock().ok().and_then(|g| g.clone());

    if req.method == "POST" {
        if let Some(ref mut bj) = body_json {
            // Re-read detection: count unique assistant tool_calls referencing concrete `offload-*.txt`
            let reread_ids = detect_offload_reread_call_ids(bj, &protocol);
            if !reread_ids.is_empty() {
                if let Ok(mut st) = state.lock() {
                    for cid in reread_ids {
                        let key = format!("{session}|{cid}");
                        if st.seen_reread_call_ids.insert(key.clone()) {
                            offload_reread_count += 1;
                            st.seen_reread_order.push_back(key);
                            while st.seen_reread_order.len() > SEEN_REREAD_MAX {
                                if let Some(old) = st.seen_reread_order.pop_front() {
                                    st.seen_reread_call_ids.remove(&old);
                                }
                            }
                        }
                    }
                }
            }

            // Layer 2 FIRST: Deterministic Multi-Turn Local Offloading (replays prior summaries identically
            // so history prefix stays byte-stable; compresses trailing non-code tool outputs).
            let off_dir = offload_dir(&app_dir);
            let off_res = if let Ok(mut replay) = replay_arc.lock() {
                apply_local_offload(bj, &protocol, &gw_cfg.shield.offload, &off_dir, &mut replay)
            } else {
                Default::default()
            };
            offload_details = off_res.details;
            if off_res.offloaded_count > 0 || off_res.replayed_count > 0 {
                body_dirty = true;
                offload_tokens_saved = off_res.est_tokens_saved;
                offload_fresh_tokens_saved = off_res.fresh_tokens_saved;
                offload_replay_tokens_saved = off_res.replay_tokens_saved;
                offload_replayed_count = off_res.replayed_count;
            }

            // Layer 1 SECOND: Cache Guard runs on the exact post-offload wire payload sent upstream.
            let cg_res = if let Ok(mut st) = state.lock() {
                apply_cache_guard(
                    bj,
                    &protocol,
                    &session,
                    &gw_cfg.shield.cache_guard,
                    &mut st.prefix_tracker,
                )
            } else {
                Default::default()
            };
            if cg_res.body_modified {
                body_dirty = true;
            }
            tools_checked = cg_res.tools_checked;
            tools_stabilized = cg_res.tools_stabilized;
            if cg_res.tools_stabilized && cg_res.breakpoints_injected == 0 {
                cache_breakpoints_injected = 1;
            } else {
                cache_breakpoints_injected = cg_res.breakpoints_injected;
            }
            cache_drift_detected = cg_res.drift_detected;
            cache_drift_reason = cg_res.drift_reason;
        }

        let ar = &gw_cfg.auto_routing;
        let budget_target = ar.budget_downgrade_target_model.trim().to_string();
        let mut downgraded = false;

        if ar.budget_downgrade_enabled
            && !budget_target.is_empty()
            && !model.is_empty()
            && model != budget_target
        {
            let eff_daily_budget = if gw_cfg.circuit_breaker.max_daily_cost_cny > 0.0 {
                gw_cfg.circuit_breaker.max_daily_cost_cny
            } else {
                mon_opt
                    .as_ref()
                    .map(|m| m.anomaly.daily_budget_cny)
                    .unwrap_or(0.0)
            };
            let pct = ar.budget_downgrade_threshold_pct.clamp(1.0, 100.0);
            let today = Local::now().format("%Y-%m-%d").to_string();
            let today_cost = state
                .lock()
                .ok()
                .and_then(|st| st.daily_cost_cny.get(&today).copied())
                .unwrap_or(0.0);
            let match_ok = ar.budget_downgrade_source_match.trim().is_empty()
                || matches_model_pattern(&ar.budget_downgrade_source_match, &model);
            if eff_daily_budget > 0.0 && match_ok && today_cost >= eff_daily_budget * (pct / 100.0)
            {
                routed_from = model.clone();
                route_reason = "budget_downgrade".into();
                if protocol == "gemini" {
                    let from_seg = format!("/models/{}:", model);
                    let to_seg = format!("/models/{}:", budget_target);
                    if forward_path.contains(&from_seg) {
                        forward_path = forward_path.replace(&from_seg, &to_seg);
                    }
                }
                model = budget_target.clone();
                if let Some(ref mut bj) = body_json {
                    if let Some(obj) = bj.as_object_mut() {
                        obj.insert("model".into(), Value::String(budget_target.clone()));
                    }
                    body_dirty = true;
                }
                downgraded = true;
            }
        }

        // Layer 3: Auxiliary Intent Routing (locks flagship whenever tools are present)
        if !downgraded
            && gw_cfg.shield.aux_routing.enabled
            && !gw_cfg.shield.aux_routing.target_model.trim().is_empty()
        {
            if let Some(ref mut bj) = body_json {
                let (chars, has_tools) = extract_prompt_chars_and_tools(bj);
                let target = gw_cfg.shield.aux_routing.target_model.trim().to_string();
                if !model.is_empty()
                    && model != target
                    && matches_aux_intent(bj, &gw_cfg.shield.aux_routing, chars, has_tools)
                {
                    routed_from = model.clone();
                    route_reason = "aux_intent".into();
                    if protocol == "gemini" {
                        let from_seg = format!("/models/{}:", model);
                        let to_seg = format!("/models/{}:", target);
                        if forward_path.contains(&from_seg) {
                            forward_path = forward_path.replace(&from_seg, &to_seg);
                        }
                    }
                    model = target.clone();
                    if let Some(obj) = bj.as_object_mut() {
                        obj.insert("model".into(), Value::String(target));
                    }
                    body_dirty = true;
                    downgraded = true;
                }
            }
        }

        if !downgraded && ar.enabled && !ar.short_prompt_target_model.trim().is_empty() {
            if let Some(ref mut bj) = body_json {
                let (chars, has_tools) = extract_prompt_chars_and_tools(bj);
                let target = ar.short_prompt_target_model.trim().to_string();
                if !has_tools
                    && chars > 0
                    && chars <= ar.short_prompt_max_chars
                    && !model.is_empty()
                    && model != target
                {
                    routed_from = model.clone();
                    route_reason = "short_prompt".into();
                    if protocol == "gemini" {
                        let from_seg = format!("/models/{}:", model);
                        let to_seg = format!("/models/{}:", target);
                        if forward_path.contains(&from_seg) {
                            forward_path = forward_path.replace(&from_seg, &to_seg);
                        }
                    }
                    model = target.clone();
                    if let Some(obj) = bj.as_object_mut() {
                        obj.insert("model".into(), Value::String(target));
                    }
                    body_dirty = true;
                }
            }
        }

        if body_dirty {
            if let Some(ref bj) = body_json {
                if let Ok(bytes) = serde_json::to_vec(bj) {
                    forward_body = bytes;
                }
            }
        }
    }

    // 3. Select candidate upstreams (optional Headroom bridge first, then matched model_match, then wildcards)
    let mut candidates = select_candidate_upstreams(&gw_cfg.upstreams, &protocol, &model);
    let headroom_prepended =
        gw_cfg.shield.headroom.enabled && !gw_cfg.shield.headroom.base_url.trim().is_empty();
    if headroom_prepended {
        let hr_up = GatewayUpstream {
            id: "headroom-bridge".into(),
            name: "Headroom Proxy".into(),
            protocol: protocol.clone(),
            base_url: gw_cfg
                .shield
                .headroom
                .base_url
                .trim()
                .trim_end_matches('/')
                .to_string(),
            api_key: String::new(),
            api_key_enc: String::new(),
            model_match: String::new(),
            priority: -100,
            enabled: true,
        };
        if gw_cfg.shield.headroom.fail_open {
            candidates.insert(0, hr_up);
        } else {
            candidates = vec![hr_up];
        }
    }

    if candidates.is_empty() {
        write_json_response_with_cors(
            &mut stream,
            502,
            "Bad Gateway",
            &json!({
                "error": {
                    "type": "no_upstream_configured",
                    "message": format!("Token Monitor 网关未配置协议 `{protocol}` 的上游渠道，请在「本地网关」页面添加上游地址。")
                }
            }),
            allowed_origin.as_deref(),
        );
        return;
    }

    // 4. Forward with optional 429/5xx failover
    let t_start = Instant::now();
    let mut chosen_upstream = candidates[0].name.clone();
    let mut failover_used = false;
    let mut final_resp: Option<ureq::Response> = None;
    let mut last_err_status: u16 = 502;
    let mut last_err_body = String::new();

    for (idx, up) in candidates.iter().enumerate() {
        if idx > 0 {
            failover_used = true;
        }
        chosen_upstream = up.name.clone();
        let target_url = build_upstream_url(&up.base_url, &forward_path);
        let is_local = is_local_url(&target_url);
        let agent = build_gateway_agent(is_local, 180);
        let mut ureq_req = match req.method.as_str() {
            "GET" => agent.get(&target_url),
            "POST" => agent.post(&target_url),
            "PUT" => agent.put(&target_url),
            "DELETE" => agent.delete(&target_url),
            _ => agent.post(&target_url),
        };

        // Copy safe request headers (never forward local gateway auth header `x-tm-auth`)
        for (k, v) in &req.headers {
            if matches!(
                k.as_str(),
                "host"
                    | "content-length"
                    | "transfer-encoding"
                    | "connection"
                    | "expect"
                    | "accept-encoding"
                    | "origin"
                    | "sec-fetch-site"
                    | "x-tm-auth"
                    | "x-tm-session"
                    | "x-tm-project"
                    | "x-tm-tool"
            ) {
                continue;
            }
            ureq_req = ureq_req.set(k, v);
        }

        // Inject stored upstream API key if configured
        let resolved_key = if !up.api_key_enc.is_empty() {
            unprotect_secret(&up.api_key_enc).unwrap_or_default()
        } else {
            up.api_key.clone()
        };
        if !resolved_key.is_empty() {
            if protocol == "anthropic" {
                ureq_req = ureq_req.set("x-api-key", &resolved_key);
            } else if protocol == "gemini" {
                ureq_req = ureq_req.set("x-goog-api-key", &resolved_key);
            } else {
                ureq_req = ureq_req.set("authorization", &format!("Bearer {resolved_key}"));
            }
        }

        let res = if forward_body.is_empty() {
            ureq_req.call()
        } else {
            ureq_req.send_bytes(&forward_body)
        };

        match res {
            Ok(resp) => {
                final_resp = Some(resp);
                break;
            }
            Err(ureq::Error::Status(code, resp)) => {
                last_err_status = code;
                last_err_body = resp.into_string().unwrap_or_default();
                let hr_fail_open =
                    headroom_prepended && idx == 0 && gw_cfg.shield.headroom.fail_open;
                let should_failover = (gw_cfg.auto_routing.failover_on_429_5xx || hr_fail_open)
                    && (code == 429 || code >= 500)
                    && idx + 1 < candidates.len();
                if should_failover {
                    continue;
                }
                break;
            }
            Err(ureq::Error::Transport(t)) => {
                last_err_status = 502;
                last_err_body =
                    json!({ "error": { "message": format!("上游连接失败: {t}") } }).to_string();
                let hr_fail_open =
                    headroom_prepended && idx == 0 && gw_cfg.shield.headroom.fail_open;
                if (gw_cfg.auto_routing.failover_on_429_5xx || hr_fail_open)
                    && idx + 1 < candidates.len()
                {
                    continue;
                }
                break;
            }
        }
    }

    let Some(resp) = final_resp else {
        let latency_ms = t_start.elapsed().as_millis() as u64;
        let ev = GatewayEvent {
            id: req_id,
            timestamp_ms: now_ms,
            tool,
            protocol,
            upstream: chosen_upstream,
            model: if model.is_empty() {
                "(unknown)".into()
            } else {
                model
            },
            routed_from,
            session,
            project,
            status: last_err_status,
            ttft_ms: latency_ms,
            latency_ms,
            tps: 0.0,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
            cost_cny: 0.0,
            failover_used,
            blocked: false,
            block_reason: String::new(),
            route_reason,
            saved_cost_cny: 0.0,
            tokens_saved_offload: 0,
            offload_fresh_tokens_saved: 0,
            offload_replay_tokens_saved: 0,
            offload_savings_cny: 0.0,
            offload_fresh_savings_cny: 0.0,
            offload_replay_savings_cny: 0.0,
            offload_replayed_count: 0,
            offload_reread_count,
            tools_checked,
            tools_stabilized,
            offload_details,
            cache_drift_detected,
            cache_drift_reason,
            cache_breakpoints_injected,
        };
        record_event_and_persist(&state, &log_path, ev);
        let body_bytes = last_err_body.as_bytes();
        let head = format!(
            "HTTP/1.1 {} Error\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\n{cors_headers}Connection: close\r\n\r\n",
            last_err_status,
            body_bytes.len()
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(body_bytes);
        graceful_finish(&mut stream);
        return;
    };

    let status = resp.status();
    let content_type = resp
        .header("content-type")
        .unwrap_or("application/json")
        .to_string();
    let is_sse = content_type.to_lowercase().contains("text/event-stream");

    let mut inp = 0i64;
    let mut outp = 0i64;
    let mut cr = 0i64;
    let mut cw = 0i64;
    let mut rsn = 0i64;
    let mut ttft_ms = 0u64;

    if is_sse {
        let head = format!(
            "HTTP/1.1 {status} OK\r\nContent-Type: {content_type}\r\nTransfer-Encoding: chunked\r\nCache-Control: no-cache\r\n{cors_headers}Connection: close\r\n\r\n"
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.flush();

        let mut reader = BufReader::new(resp.into_reader());
        let mut line = String::new();
        while let Ok(n) = reader.read_line(&mut line) {
            if n == 0 {
                break;
            }
            if ttft_ms == 0 {
                ttft_ms = t_start.elapsed().as_millis() as u64;
            }
            let chunk_head = format!("{:x}\r\n", line.len());
            let _ = stream.write_all(chunk_head.as_bytes());
            let _ = stream.write_all(line.as_bytes());
            let _ = stream.write_all(b"\r\n");
            let _ = stream.flush();

            let trimmed = line.trim();
            if let Some(data) = trimmed.strip_prefix("data:") {
                let d = data.trim();
                if !d.is_empty() && d != "[DONE]" && d.starts_with('{') {
                    if let Ok(v) = serde_json::from_str::<Value>(d) {
                        let (i, o, r, w, rs) = extract_usage_from_json(&v);
                        if i > 0 {
                            inp = i;
                        }
                        if o > 0 {
                            outp = o;
                        }
                        if r > 0 {
                            cr = r;
                        }
                        if w > 0 {
                            cw = w;
                        }
                        if rs > 0 {
                            rsn = rs;
                        }
                        if model.is_empty() {
                            if let Some(m) = v.get("model").and_then(|x| x.as_str()) {
                                model = m.to_string();
                            }
                        }
                    }
                }
            }
            line.clear();
        }
        let _ = stream.write_all(b"0\r\n\r\n");
        let _ = stream.flush();
    } else {
        let mut resp_bytes = Vec::new();
        let _ = resp.into_reader().read_to_end(&mut resp_bytes);
        ttft_ms = t_start.elapsed().as_millis() as u64;
        if let Ok(v) = serde_json::from_slice::<Value>(&resp_bytes) {
            let (i, o, r, w, rs) = extract_usage_from_json(&v);
            inp = i;
            outp = o;
            cr = r;
            cw = w;
            rsn = rs;
            if model.is_empty() {
                if let Some(m) = v.get("model").and_then(|x| x.as_str()) {
                    model = m.to_string();
                }
            }
        }
        let head = format!(
            "HTTP/1.1 {status} OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n{cors_headers}Connection: close\r\n\r\n",
            resp_bytes.len()
        );
        let mut out = Vec::with_capacity(head.len() + resp_bytes.len());
        out.extend_from_slice(head.as_bytes());
        out.extend_from_slice(&resp_bytes);
        let _ = stream.write_all(&out);
        let _ = stream.flush();
    }

    let latency_ms = t_start.elapsed().as_millis() as u64;
    let tps = if outp > 0 {
        let gen_ms = if is_sse {
            let delta = latency_ms.saturating_sub(ttft_ms);
            if delta >= 20 {
                delta
            } else {
                latency_ms.max(1)
            }
        } else {
            latency_ms.max(1)
        };
        ((outp as f64 / (gen_ms as f64 / 1000.0)) * 10.0).round() / 10.0
    } else {
        0.0
    };
    let final_model = if model.is_empty() {
        "(unknown)".into()
    } else {
        model
    };
    let round4 = |v: f64| (v * 10_000.0).round() / 10_000.0;
    let cost_cny = round2(estimate_cost_cny(
        &mon_opt,
        &final_model,
        inp,
        outp,
        cr,
        cw,
        now_ms,
    ));
    let saved_cost_cny = if !routed_from.is_empty() {
        let orig_cost = estimate_cost_cny(&mon_opt, &routed_from, inp, outp, cr, cw, now_ms);
        round4((orig_cost - cost_cny).max(0.0))
    } else {
        0.0
    };

    let offload_fresh_savings_cny = if offload_fresh_tokens_saved > 0 {
        round4(estimate_cost_cny(
            &mon_opt,
            &final_model,
            offload_fresh_tokens_saved,
            0,
            0,
            0,
            now_ms,
        ))
    } else {
        0.0
    };
    let offload_replay_savings_cny = if offload_replay_tokens_saved > 0 {
        round4(estimate_cost_cny(
            &mon_opt,
            &final_model,
            0,
            0,
            offload_replay_tokens_saved,
            0,
            now_ms,
        ))
    } else {
        0.0
    };
    let offload_savings_cny = round4(offload_fresh_savings_cny + offload_replay_savings_cny);

    let ev = GatewayEvent {
        id: req_id,
        timestamp_ms: now_ms,
        tool,
        protocol,
        upstream: chosen_upstream,
        model: final_model,
        routed_from,
        session,
        project,
        status,
        ttft_ms,
        latency_ms,
        tps,
        input_tokens: inp,
        output_tokens: outp,
        cache_read_tokens: cr,
        cache_write_tokens: cw,
        reasoning_tokens: rsn,
        cost_cny,
        failover_used,
        blocked: false,
        block_reason: String::new(),
        route_reason,
        saved_cost_cny,
        tokens_saved_offload: offload_tokens_saved,
        offload_fresh_tokens_saved,
        offload_replay_tokens_saved,
        offload_savings_cny,
        offload_fresh_savings_cny,
        offload_replay_savings_cny,
        offload_replayed_count,
        offload_reread_count,
        tools_checked,
        tools_stabilized,
        offload_details,
        cache_drift_detected,
        cache_drift_reason,
        cache_breakpoints_injected,
    };
    record_event_and_persist(&state, &log_path, ev);
    graceful_finish(&mut stream);
}
