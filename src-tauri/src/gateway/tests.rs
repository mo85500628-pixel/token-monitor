use super::config::{
    mask_secret_token, CircuitBreakerConfig, GatewayConfig, GatewayUpstream,
};
use super::proxy::GatewayHandle;
use super::security::{
    constant_time_eq, is_allowed_origin, validate_host_header, validate_origin_header,
    validate_request_origin, validate_sec_fetch_site, verify_local_auth,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("tm-gw-sec-{tag}-{nanos}"));
    let _ = fs::create_dir_all(&dir);
    dir
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn raw_http(port: u16, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> (u16, String, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect gateway");
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let mut req = format!("{method} {path} HTTP/1.1\r\n");
    let has_host = headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host"));
    if !has_host {
        req.push_str(&format!("Host: 127.0.0.1:{port}\r\n"));
    }
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if !body.is_empty() {
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    req.push_str("Connection: close\r\n\r\n");
    req.push_str(body);
    stream.write_all(req.as_bytes()).expect("write request");
    stream.flush().expect("flush request");

    let mut raw = String::new();
    let _ = stream.read_to_string(&mut raw);
    let (head, resp_body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    (status, head.to_string(), resp_body.to_string())
}

fn spawn_mock_openai(captured_headers: Arc<Mutex<HashMap<String, String>>>) -> (u16, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = thread::spawn(move || {
        for _ in 0..8 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
            let mut reader = BufReader::new(&mut stream);
            let mut req_line = String::new();
            if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                continue;
            }
            let mut hdrs = HashMap::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" || line == "\n" {
                    break;
                }
                if let Some((k, v)) = line.split_once(':') {
                    hdrs.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                }
            }
            if let Some(cl) = hdrs.get("content-length").and_then(|s| s.parse::<usize>().ok()) {
                let mut buf = vec![0u8; cl];
                let _ = reader.read_exact(&mut buf);
            }
            if let Ok(mut g) = captured_headers.lock() {
                *g = hdrs;
            }
            let body = serde_json::to_string(&json!({
                "id": "chatcmpl-mock",
                "model": "gpt-4o-mini",
                "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12}
            }))
            .unwrap();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
            super::protocol::graceful_finish(&mut stream);
        }
    });
    (port, handle)
}

#[test]
fn host_validation_accepts_loopback_and_empty_and_rejects_rebinding() {
    for ok_host in ["", "127.0.0.1", "127.0.0.1:8641", "localhost", "localhost:8641", "[::1]", "[::1]:8641", "::1"] {
        let mut h = HashMap::new();
        h.insert("host".into(), ok_host.into());
        assert!(validate_host_header(&h).is_ok(), "expected ok for Host={ok_host}");
    }
    assert!(validate_host_header(&HashMap::new()).is_ok());

    for bad_host in ["evil.com", "evil.com:8641", "127.0.0.1.evil.com", "localhost.evil.com", "localhost:evil", "192.168.1.10:8641", "0.0.0.0:8641", "[::2]:8641"] {
        let mut h = HashMap::new();
        h.insert("host".into(), bad_host.into());
        assert!(validate_host_header(&h).is_err(), "expected err for Host={bad_host}");
    }
}

#[test]
fn origin_and_sec_fetch_site_validation() {
    for ok_origin in [
        "http://127.0.0.1",
        "http://127.0.0.1:8641",
        "http://localhost:1420",
        "http://[::1]:8641",
        "tauri://localhost",
        "https://tauri.localhost",
        "https://tauri.localhost:443",
    ] {
        assert!(is_allowed_origin(ok_origin), "expected allowed Origin={ok_origin}");
    }
    for bad_origin in [
        "https://evil.com",
        "http://evil.com:8641",
        "http://localhost.evil.com",
        "http://127.0.0.1.evil.com",
        "http://127.0.0.1@evil.com",
        "tauri://@evil.com",
        "null",
    ] {
        assert!(!is_allowed_origin(bad_origin), "expected rejected Origin={bad_origin}");
    }

    let mut h = HashMap::new();
    h.insert("origin".into(), "https://evil.com".into());
    assert!(validate_origin_header(&h).is_err());

    let mut sfs = HashMap::new();
    sfs.insert("sec-fetch-site".into(), "cross-site".into());
    assert!(validate_sec_fetch_site(&sfs).is_err());

    let mut sfs_ok = HashMap::new();
    sfs_ok.insert("sec-fetch-site".into(), "same-origin".into());
    assert!(validate_request_origin(&sfs_ok).is_ok());
}

#[test]
fn constant_time_token_helpers() {
    assert!(constant_time_eq(b"secret-123", b"secret-123"));
    assert!(!constant_time_eq(b"secret-123", b"secret-124"));
    assert!(!constant_time_eq(b"short", b"longer-secret"));
    assert_eq!(mask_secret_token(""), "");
    assert_eq!(mask_secret_token("short"), "••••••••");
    assert_eq!(mask_secret_token("tm-tok-12345678"), "tm-t••••5678");

    let mut h = HashMap::new();
    h.insert("authorization".into(), "Bearer tok-xyz-999".into());
    assert!(verify_local_auth(&h, "tok-xyz-999"));
    assert!(!verify_local_auth(&h, "wrong-token"));

    let mut h2 = HashMap::new();
    h2.insert("x-goog-api-key".into(), "tok-xyz-999".into());
    assert!(verify_local_auth(&h2, "tok-xyz-999"));
}

#[test]
fn loopback_gateway_blocks_dns_rebinding_and_cross_origin() {
    let dir = temp_dir("cors");
    let port = free_port();
    let gw = GatewayHandle::new(dir.clone(), None);
    gw.save_config(GatewayConfig {
        host: "127.0.0.1".into(),
        port,
        ..Default::default()
    })
    .unwrap();
    gw.start().unwrap();
    thread::sleep(Duration::from_millis(60));

    let (st_host, _, body_host) = raw_http(port, "GET", "/_tm/health", &[("Host", "evil.com")], "");
    assert_eq!(st_host, 403, "body={body_host}");

    let (st_origin, _, _) = raw_http(port, "GET", "/_tm/status", &[("Origin", "https://evil.com")], "");
    assert_eq!(st_origin, 403);

    let (st_sfs, _, _) = raw_http(port, "GET", "/_tm/status", &[("Sec-Fetch-Site", "cross-site")], "");
    assert_eq!(st_sfs, 403);

    let (st_opt_bad, _, _) = raw_http(port, "OPTIONS", "/v1/chat/completions", &[("Origin", "https://evil.com")], "");
    assert_eq!(st_opt_bad, 403);

    let (st_opt_ok, head_opt_ok, _) = raw_http(
        port,
        "OPTIONS",
        "/v1/chat/completions",
        &[("Origin", "https://tauri.localhost")],
        "",
    );
    assert_eq!(st_opt_ok, 204);
    assert!(
        head_opt_ok.to_ascii_lowercase().contains("access-control-allow-origin: https://tauri.localhost"),
        "head={head_opt_ok}"
    );
    assert!(!head_opt_ok.contains("Access-Control-Allow-Origin: *"));

    let (st_opt_no_orig, head_opt_no_orig, _) = raw_http(port, "OPTIONS", "/v1/chat/completions", &[], "");
    assert_eq!(st_opt_no_orig, 204);
    assert!(!head_opt_no_orig.to_ascii_lowercase().contains("access-control-allow-origin"));

    let (st_health, _, body_health) = raw_http(port, "GET", "/_tm/health", &[], "");
    assert_eq!(st_health, 200);
    let hj: Value = serde_json::from_str(&body_health).unwrap();
    assert_eq!(hj, json!({"ok": true}));

    gw.stop();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn loopback_gateway_enforces_local_auth_and_never_exposes_raw_token() {
    let dir = temp_dir("auth");
    let gw_port = free_port();
    let captured = Arc::new(Mutex::new(HashMap::new()));
    let (up_port, _up_handle) = spawn_mock_openai(captured.clone());

    let raw_token = "tm-local-auth-test-token-9f8e7d6c";
    let gw = GatewayHandle::new(dir.clone(), None);
    let saved = gw
        .save_config(GatewayConfig {
            host: "127.0.0.1".into(),
            port: gw_port,
            require_local_auth: true,
            local_auth_token: raw_token.into(),
            upstreams: vec![GatewayUpstream {
                id: "up-1".into(),
                name: "Mock-OpenAI".into(),
                protocol: "openai".into(),
                base_url: format!("http://127.0.0.1:{up_port}/v1"),
                api_key: String::new(),
                api_key_enc: String::new(),
                model_match: String::new(),
                priority: 1,
                enabled: true,
            }],
            circuit_breaker: CircuitBreakerConfig {
                enabled: false,
                ..Default::default()
            },
            ..Default::default()
        })
        .unwrap();

    assert_eq!(saved.get("requireLocalAuth"), Some(&json!(true)));
    assert_eq!(saved.get("hasLocalAuthToken"), Some(&json!(true)));
    assert!(!saved.to_string().contains(raw_token), "raw token leaked in sanitized config");

    // Plaintext token must not be stored in gateway-config.json
    let disk_cfg = fs::read_to_string(dir.join("data").join("gateway-config.json")).unwrap();
    assert!(!disk_cfg.contains(raw_token), "raw token leaked on disk");

    gw.start().unwrap();
    thread::sleep(Duration::from_millis(60));

    // Health stays open and minimal
    let (st_health, _, body_health) = raw_http(gw_port, "GET", "/_tm/health", &[], "");
    assert_eq!(st_health, 200);
    assert_eq!(serde_json::from_str::<Value>(&body_health).unwrap(), json!({"ok": true}));

    // Missing or wrong token rejected with 401 on status, metrics, and proxy routes
    let req_body = json!({"model": "gpt-4o-mini", "messages": [{"role": "user", "content": "hi"}]}).to_string();
    for path in ["/_tm/status", "/_tm/metrics"] {
        let (st_miss, _, _) = raw_http(gw_port, "GET", path, &[], "");
        assert_eq!(st_miss, 401, "missing auth on {path}");
        let (st_bad, _, _) = raw_http(gw_port, "GET", path, &[("x-tm-auth", "wrong-token")], "");
        assert_eq!(st_bad, 401, "wrong auth on {path}");
    }
    let (st_proxy_miss, _, _) = raw_http(
        gw_port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json")],
        &req_body,
    );
    assert_eq!(st_proxy_miss, 401);
    let (st_proxy_bad, _, _) = raw_http(
        gw_port,
        "POST",
        "/v1/chat/completions",
        &[("Content-Type", "application/json"), ("Authorization", "Bearer wrong")],
        &req_body,
    );
    assert_eq!(st_proxy_bad, 401);

    // Valid tokens via Bearer, x-api-key, x-tm-auth, and x-goog-api-key succeed
    let bearer_val = format!("Bearer {raw_token}");
    let (st_status, _, body_status) = raw_http(gw_port, "GET", "/_tm/status", &[("x-tm-auth", raw_token)], "");
    assert_eq!(st_status, 200);
    assert!(!body_status.contains(raw_token), "raw token leaked in /_tm/status");
    let sj: Value = serde_json::from_str(&body_status).unwrap();
    assert_eq!(sj.get("requireLocalAuth"), Some(&json!(true)));
    assert_eq!(sj.get("hasLocalAuthToken"), Some(&json!(true)));
    assert_eq!(sj.get("localAuthTokenMasked"), Some(&json!("tm-l••••7d6c")));

    let (st_metrics, _, _) = raw_http(gw_port, "GET", "/_tm/metrics", &[("Authorization", &bearer_val)], "");
    assert_eq!(st_metrics, 200);

    for (hdr, val) in [
        ("Authorization", bearer_val.as_str()),
        ("x-api-key", raw_token),
        ("x-tm-auth", raw_token),
        ("x-goog-api-key", raw_token),
    ] {
        let (st, _, _) = raw_http(
            gw_port,
            "POST",
            "/v1/chat/completions",
            &[("Content-Type", "application/json"), (hdr, val)],
            &req_body,
        );
        assert_eq!(st, 200, "failed proxy auth with header {hdr}");
        if hdr == "x-tm-auth" {
            let cap = captured.lock().unwrap();
            assert!(!cap.contains_key("x-tm-auth"), "x-tm-auth leaked upstream");
        }
    }

    // Separate offline handle queries live auth-protected gateway via encrypted config token
    let cli_gw = GatewayHandle::new(dir.clone(), None);
    let live_st = cli_gw.query_live_or_offline_status();
    assert_eq!(live_st.get("source"), Some(&json!("live-gateway")));
    assert_eq!(live_st.get("running"), Some(&json!(true)));
    assert!(!live_st.to_string().contains(raw_token));

    gw.stop();
    let _ = fs::remove_dir_all(&dir);
}
