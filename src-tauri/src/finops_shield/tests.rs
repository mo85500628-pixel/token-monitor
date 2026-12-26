use super::*;
use serde_json::json;
use std::collections::HashMap;
use std::fs;
use std::time::{Duration, SystemTime};

fn make_temp_dir(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "tm-shield-test-{label}-{}-{}",
        std::process::id(),
        chrono::Local::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    let _ = fs::remove_dir_all(&dir);
    dir
}

#[test]
fn default_retention_hours_is_24_and_clamps_to_at_least_1() {
    let cfg = OffloadConfig::default();
    assert_eq!(cfg.retention_hours, 24);
    assert_eq!(config::effective_retention_hours(0), 1);
    assert_eq!(config::effective_retention_hours(1), 1);
    assert_eq!(config::effective_retention_hours(12), 12);
    assert_eq!(config::effective_retention_hours(24), 24);
}

#[test]
fn reread_detection_rejects_directory_management_and_summary_files() {
    let concrete = "data/offload/offload-a1b2c3d4e5f60011.txt";
    let summary = "data/offload/offload-a1b2c3d4e5f60011.summary.txt";

    // Anthropic tool_use false positives
    let anth = json!({
        "messages": [{
            "role": "assistant",
            "content": [
                {"type": "tool_use", "id": "ls_1", "name": "Bash", "input": {"command": format!("ls -la {concrete}")}},
                {"type": "tool_use", "id": "glob_1", "name": "Glob", "input": {"pattern": "data/offload/offload-*.txt"}},
                {"type": "tool_use", "id": "rm_1", "name": "Bash", "input": {"command": format!("rm -f {concrete}")}},
                {"type": "tool_use", "id": "sum_1", "name": "Read", "input": {"file_path": summary}},
                {"type": "tool_use", "id": "stat_1", "name": "Bash", "input": {"command": format!("stat {concrete}")}},
                {"type": "tool_use", "id": "wc_1", "name": "Bash", "input": {"command": format!("wc -l {concrete}")}},
                {"type": "tool_use", "id": "du_1", "name": "Bash", "input": {"command": "du -sh data/offload"}},
                {"type": "tool_use", "id": "gci_1", "name": "Bash", "input": {"command": "Get-ChildItem data\\offload\\offload-a1b2c3d4e5f60011.txt"}},
                {"type": "tool_use", "id": "ri_1", "name": "Bash", "input": {"command": "Remove-Item data\\offload\\offload-a1b2c3d4e5f60011.txt"}},
                {"type": "tool_use", "id": "ls_pipe_grep", "name": "Bash", "input": {"command": "ls -la data/offload | grep offload-a1b2c3d4e5f60011.txt"}},
                {"type": "tool_use", "id": "find_1", "name": "Bash", "input": {"command": "find data/offload -name offload-a1b2c3d4e5f60011.txt"}},
                {"type": "tool_use", "id": "short_hex", "name": "Read", "input": {"file_path": "data/offload/offload-a1b2.txt"}},
                {"type": "tool_use", "id": "list_tool", "name": "list_dir", "input": {"path": concrete}},
                {"type": "tool_use", "id": "clean_tool", "name": "clean", "input": {"path": concrete}}
            ]
        }]
    });
    assert!(
        detect_offload_reread_call_ids(&anth, "anthropic").is_empty(),
        "Unexpected false positives in Anthropic protocol"
    );

    // OpenAI tool_calls false positives
    let oai = json!({
        "messages": [{
            "role": "assistant",
            "tool_calls": [
                {"id": "o_ls", "function": {"name": "ls", "arguments": serde_json::to_string(&json!({"path": concrete})).unwrap()}},
                {"id": "o_glob", "function": {"name": "glob", "arguments": "{\"pattern\":\"data/offload/offload-*.txt\"}"}},
                {"id": "o_rm", "function": {"name": "rm", "arguments": serde_json::to_string(&json!({"path": concrete})).unwrap()}},
                {"id": "o_sum", "function": {"name": "read_file", "arguments": serde_json::to_string(&json!({"path": summary})).unwrap()}},
                {"id": "o_bash_rm", "function": {"name": "shell", "arguments": serde_json::to_string(&json!({"command": format!("ls {concrete} && del {concrete}")})).unwrap()}},
                {"id": "o_grep_pat", "function": {"name": "grep", "arguments": "{\"pattern\":\"offload-a1b2c3d4e5f60011.txt\",\"path\":\"src/\"}"}}
            ]
        }]
    });
    assert!(
        detect_offload_reread_call_ids(&oai, "openai").is_empty(),
        "Unexpected false positives in OpenAI protocol"
    );

    // Codex Responses function_call false positives
    let codex = json!({
        "input": [
            {"type": "function_call", "call_id": "c_dir", "name": "run_command", "arguments": serde_json::to_string(&json!({"CommandLine": "dir data\\offload\\offload-a1b2c3d4e5f60011.txt"})).unwrap()},
            {"type": "function_call", "call_id": "c_clear", "name": "clear", "arguments": serde_json::to_string(&json!({"path": concrete})).unwrap()},
            {"type": "function_call", "call_id": "c_sum", "name": "view_file", "arguments": serde_json::to_string(&json!({"Path": summary})).unwrap()}
        ]
    });
    assert!(
        detect_offload_reread_call_ids(&codex, "openai").is_empty(),
        "Unexpected false positives in Codex Responses protocol"
    );
}

#[test]
fn reread_detection_catches_genuine_reads_across_all_3_protocols() {
    let concrete = "data/offload/offload-a1b2c3d4e5f60011.txt";
    let win_concrete = "data\\offload\\offload-a1b2c3d4e5f60011.txt";

    // Anthropic tool_use
    let anth = json!({
        "messages": [{
            "role": "assistant",
            "content": [
                {"type": "tool_use", "id": "a_read", "name": "Read", "input": {"file_path": concrete}},
                {"type": "tool_use", "id": "a_grep", "name": "Grep", "input": {"pattern": "ERROR", "path": concrete}},
                {"type": "tool_use", "id": "a_cat", "name": "Bash", "input": {"command": format!("cat {concrete} | head -n 20")}},
                {"type": "tool_use", "id": "a_gc", "name": "Bash", "input": {"command": format!("Get-Content -Raw \"{win_concrete}\"")}},
                {"type": "tool_use", "id": "a_sls", "name": "Bash", "input": {"command": format!("Select-String -Pattern fail -Path {win_concrete}")}},
                {"type": "tool_use", "id": "a_compound", "name": "Bash", "input": {"command": format!("ls data/offload && sed -n '1,20p' {concrete}")}},
                {"type": "tool_use", "id": "a_ls_skip", "name": "Bash", "input": {"command": format!("ls -la {concrete}")}},
                {"type": "tool_use", "id": "a_src_skip", "name": "Read", "input": {"file_path": "src/main.rs"}}
            ]
        }]
    });
    assert_eq!(
        detect_offload_reread_call_ids(&anth, "anthropic"),
        vec!["a_read", "a_grep", "a_cat", "a_gc", "a_sls", "a_compound"]
    );

    // OpenAI tool_calls
    let oai = json!({
        "messages": [{
            "role": "assistant",
            "tool_calls": [
                {"id": "o_read", "function": {"name": "read_file", "arguments": serde_json::to_string(&json!({"path": concrete})).unwrap()}},
                {"id": "o_rg", "function": {"name": "ripgrep", "arguments": serde_json::to_string(&json!({"pattern": "panic", "path": concrete})).unwrap()}},
                {"id": "o_tail", "function": {"name": "bash", "arguments": serde_json::to_string(&json!({"command": format!("tail -n 50 {concrete}")})).unwrap()}},
                {"id": "o_findstr", "function": {"name": "cmd", "arguments": serde_json::to_string(&json!({"cmd": format!("findstr ERROR {win_concrete}")})).unwrap()}},
                {"id": "o_awk", "function": {"name": "exec", "arguments": serde_json::to_string(&json!({"command": format!("awk '/ERROR/' {concrete}")})).unwrap()}},
                {"id": "o_type", "function": {"name": "shell", "arguments": serde_json::to_string(&json!({"command": format!("type {win_concrete}")})).unwrap()}},
                {"id": "o_rm_skip", "function": {"name": "shell", "arguments": serde_json::to_string(&json!({"command": format!("rm {concrete}")})).unwrap()}}
            ]
        }]
    });
    assert_eq!(
        detect_offload_reread_call_ids(&oai, "openai"),
        vec!["o_read", "o_rg", "o_tail", "o_findstr", "o_awk", "o_type"]
    );

    // Codex Responses function_call
    let codex = json!({
        "input": [
            {"type": "function_call", "call_id": "c_view", "name": "view_file", "arguments": serde_json::to_string(&json!({"path": concrete})).unwrap()},
            {"type": "function_call", "call_id": "c_search", "name": "find_in_files", "arguments": serde_json::to_string(&json!({"SearchPath": concrete, "query": "ERR"})).unwrap()},
            {"type": "function_call", "call_id": "c_gc", "name": "run_command", "arguments": serde_json::to_string(&json!({"CommandLine": format!("Get-Content {win_concrete} -TotalCount 30")})).unwrap()},
            {"type": "function_call", "call_id": "c_nested", "name": "powershell", "arguments": serde_json::to_string(&json!({"command": format!("bash -c \"cat {concrete}\"")})).unwrap()},
            {"type": "function_call", "call_id": "c_ls_skip", "name": "run_command", "arguments": serde_json::to_string(&json!({"CommandLine": format!("ls {concrete}")})).unwrap()}
        ]
    });
    assert_eq!(
        detect_offload_reread_call_ids(&codex, "openai"),
        vec!["c_view", "c_search", "c_gc", "c_nested"]
    );
}

#[test]
fn save_original_file_false_writes_zero_files_and_replays_in_memory() {
    let tmp = make_temp_dir("no-disk");
    let off_dir = offload_dir(&tmp);
    let cfg = OffloadConfig {
        mode: "balanced".into(),
        min_bytes: 2048,
        save_original_file: false,
        retention_hours: 24,
        ..Default::default()
    };
    let big_log = (0..220)
        .map(|i| {
            if i == 110 {
                "ERROR db connection timeout after 5000ms".to_string()
            } else {
                format!("INFO worker step {i} ok payload=xxxxxxxxxxxxxxxxxxxxxxxx")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");

    let mut replay = OffloadReplayStore::default();
    let mut b1 = json!({
        "model": "test-model",
        "messages": [
            {"role": "user", "content": "run tests"},
            {"role": "tool", "tool_call_id": "tc1", "content": big_log.clone()}
        ]
    });
    let r1 = apply_local_offload(&mut b1, "openai", &cfg, &off_dir, &mut replay);
    assert_eq!(r1.offloaded_count, 1);
    assert!(r1.saved_files.is_empty());
    let summary_t1 = b1["messages"][1]["content"].as_str().unwrap().to_string();
    assert!(summary_t1.contains("original not saved to disk"));
    assert!(!summary_t1.contains("saved at `"));
    assert!(
        !off_dir.exists(),
        "no-disk-originals mode must not create offload directory or files"
    );

    // Multi-turn replay from memory works identically with zero disk writes
    let mut b2 = json!({
        "model": "test-model",
        "messages": [
            {"role": "user", "content": "run tests"},
            {"role": "tool", "tool_call_id": "tc1", "content": big_log.clone()},
            {"role": "assistant", "content": "Found timeout error."},
            {"role": "user", "content": "explain fix"}
        ]
    });
    let r2 = apply_local_offload(&mut b2, "openai", &cfg, &off_dir, &mut replay);
    assert_eq!(r2.offloaded_count, 0);
    assert_eq!(r2.replayed_count, 1);
    assert_eq!(b2["messages"][1]["content"].as_str().unwrap(), summary_t1);
    assert!(!off_dir.exists(), "replay must not write any files to disk");

    // Also verify Codex Responses API path writes zero files
    let mut b_codex = json!({
        "model": "test-model",
        "input": [
            {"type": "function_call", "call_id": "fc1", "name": "bash", "arguments": "{\"command\":\"cargo test\"}"},
            {"type": "function_call_output", "call_id": "fc1", "output": format!("{big_log}\nEXTRA_CODEX_LINE")}
        ]
    });
    let rc = apply_local_offload(&mut b_codex, "openai", &cfg, &off_dir, &mut replay);
    assert_eq!(rc.offloaded_count, 1);
    assert!(!off_dir.exists(), "Codex no-disk mode must not create any files");

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn clear_offload_files_preserves_internal_files_and_cache_guard_ignores_injected_breakpoints() {
    let tmp = make_temp_dir("clear-and-drift");
    let off_dir = offload_dir(&tmp);
    fs::create_dir_all(&off_dir).unwrap();
    fs::write(off_dir.join("offload-a1b2c3d4e5f60011.txt"), b"raw").unwrap();
    fs::write(off_dir.join("offload-a1b2c3d4e5f60011.summary.txt"), b"sum").unwrap();
    fs::write(off_dir.join("replay-index.json"), b"{}").unwrap();
    fs::write(off_dir.join("replay-index.json.tmp"), b"{}").unwrap();

    let res = clear_offload_files(&tmp).unwrap();
    assert_eq!(res["deletedFiles"].as_u64(), Some(1));
    assert!(!off_dir.join("offload-a1b2c3d4e5f60011.txt").exists());
    assert!(off_dir.join("offload-a1b2c3d4e5f60011.summary.txt").exists());
    assert!(off_dir.join("replay-index.json").exists());
    assert!(off_dir.join("replay-index.json.tmp").exists());

    // Prune enforces >= 1h TTL even when retention_hours is configured as 0
    let old_file = off_dir.join("offload-bbbbbbbbbbbbbbbb.txt");
    fs::write(&old_file, b"old").unwrap();
    let stale_mtime = SystemTime::now() - Duration::from_secs(2 * 3600);
    let _ = fs::File::options()
        .write(true)
        .open(&old_file)
        .and_then(|f| f.set_modified(stale_mtime));
    let cfg_zero = OffloadConfig {
        mode: "balanced".into(),
        min_bytes: 2048,
        save_original_file: true,
        retention_hours: 0,
        ..Default::default()
    };
    let mut replay = OffloadReplayStore::default();
    let big_log = (0..220)
        .map(|i| format!("INFO prune test line {i} padding_padding_padding"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut b = json!({
        "model": "test-model",
        "messages": [
            {"role": "user", "content": "check"},
            {"role": "tool", "content": big_log}
        ]
    });
    let _ = apply_local_offload(&mut b, "openai", &cfg_zero, &off_dir, &mut replay);
    assert!(
        !old_file.exists(),
        "retention_hours=0 must clamp to 1h and still prune 2h-old raw files"
    );

    // Anthropic multi-turn cache_control injection must NOT cause false history_mutated drift
    let cg = CacheGuardConfig::default();
    let mut tracker = HashMap::new();
    let long_sys = "You are a helpful coding assistant. ".repeat(16);
    let mut t1 = json!({
        "model": "claude-sonnet-5",
        "system": long_sys,
        "messages": [
            {"role": "user", "content": "run tests"},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "u1", "name": "Bash", "input": {"command": "cargo test"}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "u1", "content": "ok"}]}
        ]
    });
    let r1 = apply_cache_guard(&mut t1, "anthropic", "sess-anth", &cg, &mut tracker);
    assert!(!r1.drift_detected);

    // Client sends Turn 2 WITHOUT echoing proxy-injected `cache_control`
    let mut t2 = json!({
        "model": "claude-sonnet-5",
        "system": long_sys,
        "messages": [
            {"role": "user", "content": "run tests"},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "u1", "name": "Bash", "input": {"command": "cargo test"}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "u1", "content": "ok"}]},
            {"role": "assistant", "content": "All passed."},
            {"role": "user", "content": "great, thanks"}
        ]
    });
    let r2 = apply_cache_guard(&mut t2, "anthropic", "sess-anth", &cg, &mut tracker);
    assert!(
        !r2.drift_detected,
        "Injected cache_control must not cause false drift, got: {}",
        r2.drift_reason
    );

    let _ = fs::remove_dir_all(&tmp);
}
