use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use token_monitor_core::gateway::{
    AutoRoutingConfig, CircuitBreakerConfig, GatewayConfig, GatewayHandle, GatewayUpstream,
};

static TMP_SEQ: AtomicUsize = AtomicUsize::new(1);

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "tm-proto-e2e-{tag}-{}-{seq}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp test dir");
        Self { path }
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct GatewayGuard {
    handle: GatewayHandle,
    addr: String,
}

impl Drop for GatewayGuard {
    fn drop(&mut self) {
        self.handle.stop();
        thread::sleep(Duration::from_millis(40));
    }
}

#[derive(Clone, Debug)]
struct RecordedRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body_json: Value,
}

struct MockResponse {
    status: u16,
    reason: &'static str,
    content_type: &'static str,
    body: Vec<u8>,
}

impl MockResponse {
    fn json(status: u16, reason: &'static str, value: Value) -> Self {
        Self {
            status,
            reason,
            content_type: "application/json; charset=utf-8",
            body: serde_json::to_vec(&value).unwrap_or_default(),
        }
    }

    fn sse(body: String) -> Self {
        Self {
            status: 200,
            reason: "OK",
            content_type: "text/event-stream; charset=utf-8",
            body: body.into_bytes(),
        }
    }
}

struct MockUpstream {
    port: u16,
    running: Arc<AtomicBool>,
    recorded: Arc<Mutex<Vec<RecordedRequest>>>,
    join: Option<JoinHandle<()>>,
}

impl MockUpstream {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(usize, &RecordedRequest) -> MockResponse + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock upstream");
        let port = listener.local_addr().expect("mock local_addr").port();
        let _ = listener.set_nonblocking(true);

        let running = Arc::new(AtomicBool::new(true));
        let recorded: Arc<Mutex<Vec<RecordedRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let running_c = running.clone();
        let recorded_c = recorded.clone();
        let handler = Arc::new(handler);

        let join = thread::spawn(move || {
            let mut count = 0usize;
            while running_c.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_nodelay(true);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
                        match read_http_req(&mut stream) {
                            Ok(req) => {
                                let idx = count;
                                count += 1;
                                if let Ok(mut g) = recorded_c.lock() {
                                    g.push(req.clone());
                                }
                                let resp = handler(idx, &req);
                                let head = format!(
                                    "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    resp.status,
                                    resp.reason,
                                    resp.content_type,
                                    resp.body.len()
                                );
                                let mut out = Vec::with_capacity(head.len() + resp.body.len());
                                out.extend_from_slice(head.as_bytes());
                                out.extend_from_slice(&resp.body);
                                let _ = stream.write_all(&out);
                                let _ = stream.flush();
                                // Drain briefly so Windows Winsock2 sends FIN instead of RST on close
                                let deadline = std::time::Instant::now() + Duration::from_millis(250);
                                let mut drain = [0u8; 64];
                                while std::time::Instant::now() < deadline {
                                    let rem = deadline.saturating_duration_since(std::time::Instant::now());
                                    let _ = stream.set_read_timeout(Some(rem));
                                    match stream.read(&mut drain) {
                                        Ok(0) | Err(_) => break,
                                        Ok(_) => continue,
                                    }
                                }
                            }
                            Err(e) => {
                                eprintln!("MockUpstream read_http_req error: {e}");
                            }
                        }
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => {
                        thread::sleep(Duration::from_millis(15));
                    }
                }
            }
        });

        Self {
            port,
            running,
            recorded,
            join: Some(join),
        }
    }

    fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.recorded.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

impl Drop for MockUpstream {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

fn read_http_req(stream: &mut TcpStream) -> Result<RecordedRequest, String> {
    let mut reader = BufReader::new(&mut *stream);
    let mut req_line = String::new();
    let n = reader.read_line(&mut req_line).map_err(|e| e.to_string())?;
    if n == 0 {
        return Err("EOF".into());
    }
    let parts: Vec<&str> = req_line.trim().split_whitespace().collect();
    if parts.len() < 2 {
        return Err("bad request line".into());
    }
    let method = parts[0].to_uppercase();
    let path = parts[1].to_string();

    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line).map_err(|e| e.to_string())?;
        if read == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let mut body = Vec::new();
    let is_chunked = headers
        .get("transfer-encoding")
        .map(|v| v.to_ascii_lowercase().contains("chunked"))
        .unwrap_or(false);
    if is_chunked {
        loop {
            let mut sz_line = String::new();
            if reader.read_line(&mut sz_line).unwrap_or(0) == 0 {
                break;
            }
            let sz = usize::from_str_radix(sz_line.split(';').next().unwrap_or("").trim(), 16)
                .unwrap_or(0);
            if sz == 0 {
                let mut trailer = String::new();
                let _ = reader.read_line(&mut trailer);
                break;
            }
            let mut chunk = vec![0u8; sz];
            reader.read_exact(&mut chunk).map_err(|e| e.to_string())?;
            body.extend_from_slice(&chunk);
            let mut crlf = [0u8; 2];
            let _ = reader.read_exact(&mut crlf);
        }
    } else if let Some(cl) = headers.get("content-length").and_then(|s| s.parse::<usize>().ok()) {
        body.resize(cl, 0);
        reader.read_exact(&mut body).map_err(|e| e.to_string())?;
    }

    let body_json = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body).unwrap_or(Value::Null)
    };

    Ok(RecordedRequest {
        method,
        path,
        headers,
        body_json,
    })
}

struct ClientResponse {
    status: u16,
    headers: HashMap<String, String>,
    body: String,
    was_chunked: bool,
}

fn send_http(
    addr: &str,
    method: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
    json_body: Option<&Value>,
) -> ClientResponse {
    let mut stream = TcpStream::connect(addr).expect("connect to gateway");
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

    let payload = json_body
        .map(|v| serde_json::to_vec(v).expect("serialize request"))
        .unwrap_or_default();

    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n"
    );
    if !payload.is_empty() {
        req.push_str("Content-Type: application/json\r\n");
        req.push_str(&format!("Content-Length: {}\r\n", payload.len()));
    }
    for (k, v) in extra_headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");

    stream.write_all(req.as_bytes()).expect("write request head");
    if !payload.is_empty() {
        stream.write_all(&payload).expect("write request body");
    }
    stream.flush().expect("flush request");

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read gateway response");

    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP header separator");
    let head_str = String::from_utf8_lossy(&raw[..header_end]);
    let mut lines = head_str.lines();
    let status_line = lines.next().expect("status line");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .expect("HTTP status code");

    let mut headers = HashMap::new();
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let body_slice = &raw[header_end + 4..];
    let was_chunked = headers
        .get("transfer-encoding")
        .map(|v| v.to_ascii_lowercase().contains("chunked"))
        .unwrap_or(false);
    let body_bytes = if was_chunked {
        decode_chunked(body_slice)
    } else {
        body_slice.to_vec()
    };

    ClientResponse {
        status,
        headers,
        body: String::from_utf8_lossy(&body_bytes).to_string(),
        was_chunked,
    }
}

fn decode_chunked(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < data.len() {
        let Some(rel_end) = data[pos..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let sz_str = String::from_utf8_lossy(&data[pos..pos + rel_end]);
        let sz = usize::from_str_radix(sz_str.split(';').next().unwrap_or("").trim(), 16)
            .unwrap_or(0);
        pos += rel_end + 2;
        if sz == 0 || pos + sz > data.len() {
            break;
        }
        out.extend_from_slice(&data[pos..pos + sz]);
        pos += sz;
        if pos + 2 <= data.len() && &data[pos..pos + 2] == b"\r\n" {
            pos += 2;
        }
    }
    out
}

fn pick_free_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    l.local_addr().expect("ephemeral local_addr").port()
}

fn start_gateway(tmp: &TempDirGuard, mut cfg: GatewayConfig) -> GatewayGuard {
    cfg.host = "127.0.0.1".into();
    let mut last_err = String::new();
    for _ in 0..5 {
        cfg.port = pick_free_port();
        let handle = GatewayHandle::new(tmp.path.clone(), None);
        handle
            .save_config(cfg.clone())
            .expect("save gateway config");
        match handle.start() {
            Ok(addr) => {
                thread::sleep(Duration::from_millis(25));
                return GatewayGuard { handle, addr };
            }
            Err(e) => last_err = e,
        }
    }
    panic!("failed to start GatewayHandle on loopback: {last_err}");
}

fn get_status(addr: &str) -> Value {
    let resp = send_http(addr, "GET", "/_tm/status", &[], None);
    assert_eq!(resp.status, 200, "/_tm/status returned {}: {}", resp.status, resp.body);
    serde_json::from_str(&resp.body).expect("parse /_tm/status json")
}

fn make_verbose_test_log(lines: usize, failure_line: &str) -> String {
    let mut out = String::with_capacity(lines * 64);
    out.push_str("running test suite (unit + integration)\n");
    for i in 0..lines {
        if i == lines / 2 {
            out.push_str(&format!("FAILED: {failure_line}\n"));
        } else {
            out.push_str(&format!(
                "test module::case_{i:04} ... ok (0.{:02}ms) [worker-pool stdout heartbeat]\n",
                i % 90
            ));
        }
    }
    out.push_str("test result: FAILED. 1 failed.\n");
    out
}

fn upstream(id: &str, name: &str, protocol: &str, base_url: String, priority: i32) -> GatewayUpstream {
    GatewayUpstream {
        id: id.into(),
        name: name.into(),
        protocol: protocol.into(),
        base_url,
        api_key: String::new(),
        api_key_enc: String::new(),
        model_match: String::new(),
        priority,
        enabled: true,
    }
}

#[test]
fn e2e_anthropic_messages_cache_guard_offload_replay_and_sse_usage() {
    let tmp = TempDirGuard::new("anthropic");
    let mock = MockUpstream::start(|idx, _req| {
        let (inp, cr, cw, outp, text) = if idx == 0 {
            (410, 0, 1850, 95, "Investigating the pricing failure.")
        } else {
            (220, 1850, 0, 64, "Root cause confirmed in calc_discount.")
        };
        let sse = format!(
            concat!(
                "event: message_start\n",
                "data: {{\"type\":\"message_start\",\"message\":{{\"id\":\"msg_{idx}\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-20250514\",\"usage\":{{\"input_tokens\":{inp},\"cache_creation_input_tokens\":{cw},\"cache_read_input_tokens\":{cr},\"output_tokens\":1}}}}}}\n\n",
                "event: content_block_delta\n",
                "data: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":\"{text}\"}}}}\n\n",
                "event: message_delta\n",
                "data: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\"}},\"usage\":{{\"output_tokens\":{outp}}}}}\n\n",
                "event: message_stop\n",
                "data: {{\"type\":\"message_stop\"}}\n\n"
            ),
            idx = idx,
            inp = inp,
            cw = cw,
            cr = cr,
            outp = outp,
            text = text
        );
        MockResponse::sse(sse)
    });

    let cfg = GatewayConfig {
        upstreams: vec![upstream("anth-1", "Mock Anthropic", "anthropic", mock.base_url(), 1)],
        circuit_breaker: CircuitBreakerConfig {
            enabled: false,
            ..Default::default()
        },
        ..Default::default()
    };
    let gw = start_gateway(&tmp, cfg);

    let system_prompt = "You are a careful systems engineer auditing production billing logic. Always inspect failing assertions, preserve exact currency rounding, avoid speculative edits, keep tool outputs concise, and cite concrete file paths and line numbers when diagnosing regressions.".repeat(2);
    assert!(system_prompt.len() >= 256);

    let tools = json!([
        {
            "name": "zeta_search",
            "description": "Search workspace text",
            "input_schema": { "type": "object", "properties": { "query": { "type": "string" } } }
        },
        {
            "name": "alpha_read",
            "description": "Read a file",
            "input_schema": { "type": "object", "properties": { "path": { "type": "string" } } }
        }
    ]);

    let raw_log = make_verbose_test_log(140, "pricing::discount_rounding expected 9.99 got 10.00");
    assert!(raw_log.len() > 8000);

    let turn1_body = json!({
        "model": "claude-sonnet-4-20250514",
        "max_tokens": 256,
        "stream": true,
        "system": system_prompt,
        "tools": tools,
        "messages": [
            { "role": "user", "content": "Run the test suite and locate the failing case." },
            {
                "role": "assistant",
                "content": [
                    {
                        "type": "tool_use",
                        "id": "toolu_01",
                        "name": "Bash",
                        "input": { "command": "cargo test --lib pricing" }
                    }
                ]
            },
            {
                "role": "user",
                "content": [
                    {
                        "type": "tool_result",
                        "tool_use_id": "toolu_01",
                        "content": raw_log
                    }
                ]
            }
        ]
    });

    let r1 = send_http(
        &gw.addr,
        "POST",
        "/v1/messages",
        &[("x-tm-session", "sess-anth-e2e"), ("anthropic-version", "2023-06-01")],
        Some(&turn1_body),
    );
    assert_eq!(r1.status, 200, "turn1 failed: {}", r1.body);
    assert!(r1.was_chunked, "expected chunked SSE passthrough");
    assert!(
        r1.headers
            .get("content-type")
            .map(|v| v.contains("text/event-stream"))
            .unwrap_or(false),
        "expected text/event-stream content-type"
    );
    assert!(r1.body.contains("event: message_start"));
    assert!(r1.body.contains("event: content_block_delta"));
    assert!(r1.body.contains("event: message_delta"));
    assert!(r1.body.contains("Investigating the pricing failure."));

    let turn2_body = json!({
        "model": "claude-sonnet-4-20250514",
        "max_tokens": 256,
        "stream": true,
        "system": system_prompt,
        "tools": tools,
        "messages": [
            { "role": "user", "content": "Run the test suite and locate the failing case." },
            {
                "role": "assistant",
                "content": [
                    {
                        "type": "tool_use",
                        "id": "toolu_01",
                        "name": "Bash",
                        "input": { "command": "cargo test --lib pricing" }
                    }
                ]
            },
            {
                "role": "user",
                "content": [
                    {
                        "type": "tool_result",
                        "tool_use_id": "toolu_01",
                        "content": raw_log
                    }
                ]
            },
            {
                "role": "assistant",
                "content": [{ "type": "text", "text": "Investigating the pricing failure." }]
            },
            { "role": "user", "content": "Summarize the exact assertion mismatch." }
        ]
    });

    let r2 = send_http(
        &gw.addr,
        "POST",
        "/v1/messages",
        &[("x-tm-session", "sess-anth-e2e"), ("anthropic-version", "2023-06-01")],
        Some(&turn2_body),
    );
    assert_eq!(r2.status, 200, "turn2 failed: {}", r2.body);
    assert!(r2.body.contains("Root cause confirmed in calc_discount."));

    let reqs = mock.requests();
    assert_eq!(reqs.len(), 2, "upstream should receive both turns");
    assert_eq!(reqs[0].method, "POST");
    assert_eq!(
        reqs[0].headers.get("anthropic-version").map(|s| s.as_str()),
        Some("2023-06-01"),
        "expected anthropic-version header forwarded upstream"
    );

    // 1. Deterministic tool sorting
    let t0_tools = reqs[0].body_json["tools"].as_array().expect("tools array");
    assert_eq!(t0_tools[0]["name"].as_str(), Some("alpha_read"));
    assert_eq!(t0_tools[1]["name"].as_str(), Some("zeta_search"));

    // 2. Anthropic cache_control breakpoint injection on system
    let sys0 = reqs[0].body_json["system"].as_array().expect("system rewritten to array");
    assert_eq!(sys0[0]["cache_control"]["type"].as_str(), Some("ephemeral"));

    // 3. Large tool_result offloaded on turn 1 and replayed verbatim on turn 2
    let t1_tool_out = reqs[0].body_json["messages"][2]["content"][0]["content"]
        .as_str()
        .expect("turn1 tool_result content");
    let t2_tool_out = reqs[1].body_json["messages"][2]["content"][0]["content"]
        .as_str()
        .expect("turn2 tool_result content");
    assert!(
        t1_tool_out.contains("[Token Monitor Offload:"),
        "expected offload marker on turn 1"
    );
    assert!(
        t1_tool_out.contains("pricing::discount_rounding"),
        "expected buried failure preserved in summary"
    );
    assert!(t1_tool_out.len() < raw_log.len() / 2);
    assert_eq!(
        t1_tool_out, t2_tool_out,
        "turn 2 must replay turn 1 offloaded summary verbatim"
    );

    // 4. Metrics & SSE usage accounting
    let status = get_status(&gw.addr);
    let m = &status["metrics"];
    assert_eq!(m["cacheDriftCount"].as_u64(), Some(0), "expected zero cache drift: {m}");
    assert!(m["toolsStabilizedCount"].as_u64().unwrap_or(0) >= 1);
    assert!(m["anthropicBreakpointsCount"].as_u64().unwrap_or(0) >= 1);
    assert!(m["offloadCount"].as_u64().unwrap_or(0) >= 1);
    assert!(m["offloadReplayedCount"].as_u64().unwrap_or(0) >= 1);

    let events = status["recentEvents"].as_array().expect("recentEvents");
    assert_eq!(events.len(), 2);
    // recentEvents is newest-first
    let ev2 = &events[0];
    let ev1 = &events[1];
    assert_eq!(ev1["protocol"].as_str(), Some("anthropic"));
    assert_eq!(ev1["inputTokens"].as_i64(), Some(410));
    assert_eq!(ev1["cacheWriteTokens"].as_i64(), Some(1850));
    assert_eq!(ev1["cacheReadTokens"].as_i64(), Some(0));
    assert_eq!(ev1["outputTokens"].as_i64(), Some(95));

    assert_eq!(ev2["inputTokens"].as_i64(), Some(220));
    assert_eq!(ev2["cacheReadTokens"].as_i64(), Some(1850));
    assert_eq!(ev2["cacheWriteTokens"].as_i64(), Some(0));
    assert_eq!(ev2["outputTokens"].as_i64(), Some(64));
}

#[test]
fn e2e_openai_codex_responses_offload_replay_json_and_sse_accounting() {
    let tmp = TempDirGuard::new("responses");
    let mock = MockUpstream::start(|idx, _req| {
        if idx == 0 {
            MockResponse::json(
                200,
                "OK",
                json!({
                    "id": "resp_1",
                    "object": "response",
                    "model": "gpt-5-codex",
                    "output": [{ "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": "Checking log." }] }],
                    "usage": {
                        "input_tokens": 1100,
                        "output_tokens": 120,
                        "cached_tokens": 300
                    }
                }),
            )
        } else {
            let sse = concat!(
                "event: response.output_text.delta\n",
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Fixed.\"}\n\n",
                "event: response.completed\n",
                "data: {\"type\":\"response.completed\",\"model\":\"gpt-5-codex\",\"usage\":{\"input_tokens\":620,\"output_tokens\":88,\"cached_tokens\":450}}\n\n"
            )
            .to_string();
            MockResponse::sse(sse)
        }
    });

    let cfg = GatewayConfig {
        upstreams: vec![upstream("codex-1", "Mock Codex", "openai", mock.base_url(), 1)],
        circuit_breaker: CircuitBreakerConfig {
            enabled: false,
            ..Default::default()
        },
        ..Default::default()
    };
    let gw = start_gateway(&tmp, cfg);

    let raw_log = make_verbose_test_log(140, "codex::parser unexpected EOF at line 42");
    let turn1_body = json!({
        "model": "gpt-5-codex",
        "input": [
            { "role": "user", "content": "Check why parser test failed." },
            {
                "type": "function_call",
                "call_id": "call_r1",
                "name": "shell",
                "arguments": "{\"command\":\"pytest tests/parser.py\"}"
            },
            {
                "type": "function_call_output",
                "call_id": "call_r1",
                "output": raw_log
            }
        ]
    });

    let r1 = send_http(
        &gw.addr,
        "POST",
        "/v1/responses",
        &[("x-tm-session", "sess-codex-e2e")],
        Some(&turn1_body),
    );
    assert_eq!(r1.status, 200, "responses turn1 failed: {}", r1.body);
    assert!(r1.body.contains("resp_1"));

    let turn2_body = json!({
        "model": "gpt-5-codex",
        "stream": true,
        "input": [
            { "role": "user", "content": "Check why parser test failed." },
            {
                "type": "function_call",
                "call_id": "call_r1",
                "name": "shell",
                "arguments": "{\"command\":\"pytest tests/parser.py\"}"
            },
            {
                "type": "function_call_output",
                "call_id": "call_r1",
                "output": raw_log
            },
            { "role": "assistant", "content": "Checking log." },
            { "role": "user", "content": "Provide the final patch summary." }
        ]
    });

    let r2 = send_http(
        &gw.addr,
        "POST",
        "/v1/responses",
        &[("x-tm-session", "sess-codex-e2e")],
        Some(&turn2_body),
    );
    assert_eq!(r2.status, 200, "responses turn2 failed: {}", r2.body);
    assert!(r2.was_chunked);
    assert!(r2.body.contains("response.completed"));

    let reqs = mock.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].path, "/v1/responses");
    let out1 = reqs[0].body_json["input"][2]["output"].as_str().expect("turn1 output");
    let out2 = reqs[1].body_json["input"][2]["output"].as_str().expect("turn2 output");
    assert!(out1.contains("[Token Monitor Offload:"));
    assert!(out1.contains("codex::parser unexpected EOF"));
    assert_eq!(out1, out2, "turn 2 function_call_output must replay verbatim");

    let status = get_status(&gw.addr);
    assert!(status["metrics"]["offloadCount"].as_u64().unwrap_or(0) >= 1);
    assert!(status["metrics"]["offloadReplayedCount"].as_u64().unwrap_or(0) >= 1);
    let events = status["recentEvents"].as_array().expect("recentEvents");
    assert_eq!(events.len(), 2);
    // ev1 (JSON)
    assert_eq!(events[1]["inputTokens"].as_i64(), Some(1100));
    assert_eq!(events[1]["outputTokens"].as_i64(), Some(120));
    assert_eq!(events[1]["cacheReadTokens"].as_i64(), Some(300));
    // ev2 (SSE)
    assert_eq!(events[0]["inputTokens"].as_i64(), Some(620));
    assert_eq!(events[0]["outputTokens"].as_i64(), Some(88));
    assert_eq!(events[0]["cacheReadTokens"].as_i64(), Some(450));
}

#[test]
fn e2e_openai_chat_completions_tools_sort_offload_and_cached_usage() {
    let tmp = TempDirGuard::new("openai-chat");
    let mock = MockUpstream::start(|idx, _req| {
        MockResponse::json(
            200,
            "OK",
            json!({
                "id": format!("chatcmpl-{idx}"),
                "object": "chat.completion",
                "model": "gpt-4.1",
                "choices": [{ "index": 0, "message": { "role": "assistant", "content": "OK" }, "finish_reason": "stop" }],
                "usage": {
                    "prompt_tokens": if idx == 0 { 2000 } else { 1800 },
                    "completion_tokens": 110,
                    "prompt_tokens_details": { "cached_tokens": if idx == 0 { 500 } else { 1400 } }
                }
            }),
        )
    });

    let cfg = GatewayConfig {
        upstreams: vec![upstream("oa-1", "Mock OpenAI", "openai", mock.base_url(), 1)],
        circuit_breaker: CircuitBreakerConfig {
            enabled: false,
            ..Default::default()
        },
        ..Default::default()
    };
    let gw = start_gateway(&tmp, cfg);

    let tools = json!([
        { "type": "function", "function": { "name": "write_patch", "parameters": { "type": "object" } } },
        { "type": "function", "function": { "name": "apply_check", "parameters": { "type": "object" } } }
    ]);
    let raw_log = make_verbose_test_log(135, "billing::tax_rate mismatch expected 0.08 got 0.80");

    let turn1 = json!({
        "model": "gpt-4.1",
        "tools": tools,
        "messages": [
            { "role": "user", "content": "Run billing tests." },
            {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call_oa_1",
                    "type": "function",
                    "function": { "name": "bash", "arguments": "{\"command\":\"cargo test billing\"}" }
                }]
            },
            { "role": "tool", "tool_call_id": "call_oa_1", "content": raw_log }
        ]
    });
    let r1 = send_http(&gw.addr, "POST", "/v1/chat/completions", &[("x-tm-session", "sess-oa-e2e")], Some(&turn1));
    assert_eq!(r1.status, 200, "openai turn1 failed: {}", r1.body);

    let turn2 = json!({
        "model": "gpt-4.1",
        "tools": tools,
        "messages": [
            { "role": "user", "content": "Run billing tests." },
            {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call_oa_1",
                    "type": "function",
                    "function": { "name": "bash", "arguments": "{\"command\":\"cargo test billing\"}" }
                }]
            },
            { "role": "tool", "tool_call_id": "call_oa_1", "content": raw_log },
            { "role": "assistant", "content": "Checking tax rate." },
            { "role": "user", "content": "Confirm root cause." }
        ]
    });
    let r2 = send_http(&gw.addr, "POST", "/v1/chat/completions", &[("x-tm-session", "sess-oa-e2e")], Some(&turn2));
    assert_eq!(r2.status, 200, "openai turn2 failed: {}", r2.body);

    let reqs = mock.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].body_json["tools"][0]["function"]["name"].as_str(), Some("apply_check"));
    assert_eq!(reqs[0].body_json["tools"][1]["function"]["name"].as_str(), Some("write_patch"));

    let c1 = reqs[0].body_json["messages"][2]["content"].as_str().expect("turn1 tool content");
    let c2 = reqs[1].body_json["messages"][2]["content"].as_str().expect("turn2 tool content");
    assert!(c1.contains("[Token Monitor Offload:"));
    assert_eq!(c1, c2);

    let status = get_status(&gw.addr);
    assert_eq!(status["metrics"]["cacheDriftCount"].as_u64(), Some(0));
    let events = status["recentEvents"].as_array().expect("recentEvents");
    // OpenAI prompt_tokens includes cached_tokens -> gateway subtracts cached_tokens
    assert_eq!(events[1]["inputTokens"].as_i64(), Some(1500));
    assert_eq!(events[1]["cacheReadTokens"].as_i64(), Some(500));
    assert_eq!(events[0]["inputTokens"].as_i64(), Some(400));
    assert_eq!(events[0]["cacheReadTokens"].as_i64(), Some(1400));
}

#[test]
fn e2e_gemini_generate_content_offload_and_usage_metadata() {
    let tmp = TempDirGuard::new("gemini");
    let mock = MockUpstream::start(|_idx, _req| {
        MockResponse::json(
            200,
            "OK",
            json!({
                "candidates": [{
                    "content": {
                        "role": "model",
                        "parts": [{ "text": "Found anomaly in worker log." }]
                    },
                    "finishReason": "STOP"
                }],
                "usageMetadata": {
                    "promptTokenCount": 1600,
                    "candidatesTokenCount": 210,
                    "cachedContentTokenCount": 950,
                    "thoughtsTokenCount": 175
                }
            }),
        )
    });

    let cfg = GatewayConfig {
        upstreams: vec![upstream("gem-1", "Mock Gemini", "gemini", mock.base_url(), 1)],
        circuit_breaker: CircuitBreakerConfig {
            enabled: false,
            ..Default::default()
        },
        ..Default::default()
    };
    let gw = start_gateway(&tmp, cfg);

    let raw_log = make_verbose_test_log(145, "gemini_worker::panic index out of bounds");
    let req_body = json!({
        "contents": [
            { "role": "user", "parts": [{ "text": "Analyze the worker test log." }] },
            {
                "role": "model",
                "parts": [{
                    "functionCall": { "name": "run_shell", "args": { "cmd": "cargo test worker" } }
                }]
            },
            {
                "role": "user",
                "parts": [{
                    "functionResponse": {
                        "name": "run_shell",
                        "response": { "output": raw_log }
                    }
                }]
            }
        ]
    });

    let resp = send_http(
        &gw.addr,
        "POST",
        "/v1beta/models/gemini-2.5-pro:generateContent",
        &[("x-tm-session", "sess-gemini-e2e")],
        Some(&req_body),
    );
    assert_eq!(resp.status, 200, "gemini failed: {}", resp.body);
    assert!(resp.body.contains("Found anomaly in worker log."));

    let reqs = mock.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].path, "/v1beta/models/gemini-2.5-pro:generateContent");
    let offloaded = reqs[0].body_json["contents"][2]["parts"][0]["functionResponse"]["response"]["output"]
        .as_str()
        .expect("gemini functionResponse output");
    assert!(offloaded.contains("[Token Monitor Offload:"));
    assert!(offloaded.contains("gemini_worker::panic"));
    assert!(offloaded.len() < raw_log.len() / 2);

    let status = get_status(&gw.addr);
    assert!(status["metrics"]["offloadCount"].as_u64().unwrap_or(0) >= 1);
    let ev = &status["recentEvents"][0];
    assert_eq!(ev["protocol"].as_str(), Some("gemini"));
    assert_eq!(ev["model"].as_str(), Some("gemini-2.5-pro"));
    // Gemini promptTokenCount includes cachedContentTokenCount -> 1600 - 950 = 650 uncached input
    assert_eq!(ev["inputTokens"].as_i64(), Some(650));
    assert_eq!(ev["cacheReadTokens"].as_i64(), Some(950));
    assert_eq!(ev["outputTokens"].as_i64(), Some(210));
    assert_eq!(ev["reasoningTokens"].as_i64(), Some(175));
}

#[test]
fn e2e_failover_on_429_and_repeat_loop_circuit_breaker() {
    let tmp = TempDirGuard::new("failover-cb");
    let p1 = MockUpstream::start(|_idx, _req| {
        MockResponse::json(
            429,
            "Too Many Requests",
            json!({ "error": { "message": "upstream rate limited" } }),
        )
    });
    let p2 = MockUpstream::start(|_idx, _req| {
        MockResponse::json(
            200,
            "OK",
            json!({
                "id": "chatcmpl-failover",
                "object": "chat.completion",
                "model": "gpt-4.1-mini",
                "choices": [{ "index": 0, "message": { "role": "assistant", "content": "served by backup" }, "finish_reason": "stop" }],
                "usage": { "prompt_tokens": 120, "completion_tokens": 20 }
            }),
        )
    });

    let cfg = GatewayConfig {
        upstreams: vec![
            upstream("up-p1", "Primary", "openai", p1.base_url(), 1),
            upstream("up-p2", "Backup", "openai", p2.base_url(), 2),
        ],
        auto_routing: AutoRoutingConfig {
            failover_on_429_5xx: true,
            ..Default::default()
        },
        circuit_breaker: CircuitBreakerConfig {
            enabled: true,
            max_session_cost_cny: 0.0,
            max_daily_cost_cny: 0.0,
            max_repeat_requests: 3,
            max_context_tokens: 0,
        },
        ..Default::default()
    };
    let gw = start_gateway(&tmp, cfg);

    let spam_body = json!({
        "model": "gpt-4.1-mini",
        "messages": [{ "role": "user", "content": "ping identical loop request" }]
    });

    // Request 1: priority-1 returns 429 -> fails over to priority-2 (200)
    let r1 = send_http(&gw.addr, "POST", "/v1/chat/completions", &[("x-tm-session", "sess-cb")], Some(&spam_body));
    assert_eq!(r1.status, 200, "expected failover to return 200: {}", r1.body);
    assert!(r1.body.contains("served by backup"));

    // Request 2: still below repeat threshold (2 < 3) -> fails over to priority-2 (200)
    let r2 = send_http(&gw.addr, "POST", "/v1/chat/completions", &[("x-tm-session", "sess-cb")], Some(&spam_body));
    assert_eq!(r2.status, 200, "expected 2nd request to succeed: {}", r2.body);

    // Request 3: identical fingerprint count reaches 3 >= max_repeat_requests -> blocked locally with 429
    let r3 = send_http(&gw.addr, "POST", "/v1/chat/completions", &[("x-tm-session", "sess-cb")], Some(&spam_body));
    assert_eq!(r3.status, 429, "expected circuit breaker 429: {}", r3.body);
    let err_json: Value = serde_json::from_str(&r3.body).expect("parse 429 json");
    assert_eq!(err_json["error"]["type"].as_str(), Some("token_monitor_circuit_breaker"));

    // Blocked request must never hit either upstream
    assert_eq!(p1.requests().len(), 2);
    assert_eq!(p2.requests().len(), 2);

    let status = get_status(&gw.addr);
    assert!(status["metrics"]["failoverCount"].as_u64().unwrap_or(0) >= 2);
    assert_eq!(status["metrics"]["blockedRequests"].as_u64(), Some(1));
    assert_eq!(status["recentEvents"][0]["blocked"].as_bool(), Some(true));
    assert_eq!(status["recentEvents"][1]["failoverUsed"].as_bool(), Some(true));
}
