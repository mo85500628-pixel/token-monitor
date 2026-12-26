use crate::config::{home_dir, write_json_atomic};
use crate::xray::analyze_global_xray;
use chrono::Local;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

/// Resolves the best path to `tm.exe` (preferring `<app_dir>\tm.exe`, then sibling of current exe).
pub fn resolve_tm_cli_path(app_dir: &Path) -> PathBuf {
    let bin_name = if cfg!(target_os = "windows") { "tm.exe" } else { "tm" };
    let root_candidate = app_dir.join(bin_name);
    if root_candidate.is_file() {
        return root_candidate;
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sib = dir.join(bin_name);
            if sib.is_file() {
                return sib;
            }
        }
    }
    let rel_candidate = app_dir.join("src-tauri").join("target").join("release").join(bin_name);
    if rel_candidate.is_file() {
        return rel_candidate;
    }
    let dbg_candidate = app_dir.join("src-tauri").join("target").join("debug").join(bin_name);
    if dbg_candidate.is_file() {
        return dbg_candidate;
    }
    root_candidate
}

/// Generates ready-to-use configuration snippets for Antigravity / Claude Code / Codex MCP,
/// Claude Code Statusline, Hooks Guardrails, and PowerShell prompt.
pub fn generate_ecosystem_configs(app_dir: &Path) -> Value {
    let tm_path = resolve_tm_cli_path(app_dir);
    let tm_str = tm_path.to_string_lossy().to_string();
    let tm_exists = tm_path.is_file();

    let mcp_config = json!({
        "mcpServers": {
            "token-monitor": {
                "command": tm_str,
                "args": ["mcp"]
            }
        }
    });

    let claude_settings_snippet = json!({
        "statusLine": {
            "type": "command",
            "command": format!("\"{}\" statusline", tm_str)
        },
        "hooks": {
            "PostToolUse": [
                {
                    "matcher": "*",
                    "hooks": [
                        {
                            "type": "command",
                            "command": format!("\"{}\" hook post-tool", tm_str)
                        }
                    ]
                }
            ],
            "Stop": [
                {
                    "hooks": [
                        {
                            "type": "command",
                            "command": format!("\"{}\" hook stop", tm_str)
                        }
                    ]
                }
            ]
        }
    });

    let ps_snippet = format!(
        "# 添加到 $PROFILE 即可在 PowerShell 中调用\nfunction tm-status {{ & '{}' statusline }}\n# 或放入 prompt 函数中实时显示",
        tm_str.replace('\'', "''")
    );

    let claude_settings_path = home_dir().join(".claude").join("settings.json");
    let claude_settings_exists = claude_settings_path.is_file();

    json!({
        "ok": true,
        "tmPath": tm_str,
        "tmExists": tm_exists,
        "claudeSettingsPath": claude_settings_path.to_string_lossy().to_string(),
        "claudeSettingsExists": claude_settings_exists,
        "mcpConfigJson": serde_json::to_string_pretty(&mcp_config).unwrap_or_default(),
        "claudeSettingsJson": serde_json::to_string_pretty(&claude_settings_snippet).unwrap_or_default(),
        "powershellSnippet": ps_snippet
    })
}

/// Safely merges Token Monitor Statusline and/or Hooks into `%USERPROFILE%\.claude\settings.json`
/// (creating a timestamped `.bak` backup first).
pub fn install_claude_code_integration(
    app_dir: &Path,
    target_settings_path: Option<&Path>,
    enable_statusline: bool,
    enable_hooks: bool,
) -> Result<Value, String> {
    let settings_path = target_settings_path
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| home_dir().join(".claude").join("settings.json"));
    let tm_str = resolve_tm_cli_path(app_dir).to_string_lossy().to_string();

    let mut current: Value = if settings_path.is_file() {
        let raw = fs::read_to_string(&settings_path).map_err(|e| format!("读取 Claude 配置失败: {e}"))?;
        let bak_path = settings_path.with_extension(format!("json.tm-{}.bak", Local::now().format("%Y%m%d%H%M%S")));
        let _ = fs::write(&bak_path, &raw);
        serde_json::from_str(raw.trim_start_matches('\u{feff}')).unwrap_or_else(|_| json!({}))
    } else {
        json!({})
    };
    if !current.is_object() {
        current = json!({});
    }

    if enable_statusline {
        current["statusLine"] = json!({
            "type": "command",
            "command": format!("\"{tm_str}\" statusline")
        });
    }

    if enable_hooks {
        if !current["hooks"].is_object() {
            current["hooks"] = json!({});
        }
        let post_cmd = format!("\"{tm_str}\" hook post-tool");
        let stop_cmd = format!("\"{tm_str}\" hook stop");
        let merge_hook = |hooks_obj: &mut Value, event: &str, cmd: &str, with_matcher: bool| {
            if !hooks_obj[event].is_array() {
                hooks_obj[event] = json!([]);
            }
            if let Some(arr) = hooks_obj[event].as_array_mut() {
                let already = arr.iter().any(|item| item.to_string().contains("hook post-tool") || item.to_string().contains("hook stop"));
                if !already {
                    let mut entry = json!({
                        "hooks": [{ "type": "command", "command": cmd }]
                    });
                    if with_matcher {
                        entry["matcher"] = json!("*");
                    }
                    arr.push(entry);
                }
            }
        };
        merge_hook(&mut current["hooks"], "PostToolUse", &post_cmd, true);
        merge_hook(&mut current["hooks"], "Stop", &stop_cmd, false);
    }

    write_json_atomic(&settings_path, &current)?;
    Ok(json!({
        "ok": true,
        "path": settings_path.to_string_lossy().to_string(),
        "statusLineInstalled": enable_statusline,
        "hooksInstalled": enable_hooks
    }))
}

/// Generates actionable optimization artifacts (`.claudeignore`, MCP diet checklist, `/compact` prompt)
/// strictly grounded in SQLite `turn_tools` X-Ray data.
pub fn generate_project_optimization(db_path: &Path, project_filter: &str, window_days: i64) -> Value {
    let xray = analyze_global_xray(db_path, window_days);
    let proj_f = project_filter.trim();

    let mut ignore_rules: BTreeSet<String> = BTreeSet::new();
    // Standard safe high-bloat baseline patterns
    for base in [
        "node_modules/",
        "target/",
        "dist/",
        "build/",
        "*.lock",
        "package-lock.json",
        "*.min.js",
        "*.map",
        "*.log",
    ] {
        ignore_rules.insert(base.to_string());
    }

    let mut bloated_findings: Vec<Value> = Vec::new();
    if let Some(paths) = xray.get("topBloatedPaths").and_then(|x| x.as_array()) {
        for p in paths {
            let p_proj = p.get("project").and_then(|x| x.as_str()).unwrap_or("");
            if !proj_f.is_empty() && !p_proj.eq_ignore_ascii_case(proj_f) {
                continue;
            }
            let target = p.get("targetPath").and_then(|x| x.as_str()).unwrap_or("");
            let est_tok = p.get("estTokens").and_then(|x| x.as_i64()).unwrap_or(0);
            if target.is_empty() || target.starts_with("cmd:") {
                continue;
            }
            bloated_findings.push(p.clone());
            // Derive relative ignore pattern for big non-source files or generated folders
            let norm = target.replace('\\', "/");
            let fname = norm.rsplit('/').next().unwrap_or(&norm);
            let low = fname.to_lowercase();
            if est_tok >= 8_000
                || low.ends_with(".json")
                || low.ends_with(".log")
                || low.ends_with(".sql")
                || low.ends_with(".csv")
                || low.ends_with(".lock")
                || low.ends_with(".bundle.js")
            {
                if !fname.is_empty() && fname.len() <= 80 {
                    ignore_rules.insert(fname.to_string());
                }
            }
        }
    }

    let claudeignore = format!(
        "# Auto-generated by Token Monitor v4.0 X-Ray Optimizer ({})\n# 将此文件放入项目根目录，可显著避免 AI 反复读取大产物与锁文件导致上下文膨胀\n\n{}\n",
        Local::now().format("%Y-%m-%d"),
        ignore_rules.into_iter().collect::<Vec<_>>().join("\n")
    );

    let mut mcp_diet: Vec<Value> = Vec::new();
    if let Some(mcps) = xray.get("topMcpServers").and_then(|x| x.as_array()) {
        for m in mcps {
            let srv = m.get("mcpServer").and_then(|x| x.as_str()).unwrap_or("");
            let avg = m.get("avgTokens").and_then(|x| x.as_i64()).unwrap_or(0);
            let err_rate = m.get("errorRate").and_then(|x| x.as_f64()).unwrap_or(0.0);
            if avg >= 2_000 || err_rate >= 15.0 {
                let advice = if err_rate >= 15.0 {
                    format!("MCP `{srv}` 报错率达 {err_rate:.1}%，容易引发多轮无效重试，建议检查鉴权或参数约束。")
                } else {
                    format!("MCP `{srv}` 单次平均吐出 ~{avg} Tokens，建议在调用提示中要求限制返回字段或分页条数。")
                };
                mcp_diet.push(json!({
                    "mcpServer": srv,
                    "avgTokens": avg,
                    "errorRate": err_rate,
                    "estTokens": m.get("estTokens").and_then(|x| x.as_i64()).unwrap_or(0),
                    "advice": advice
                }));
            }
        }
    }

    let compact_prompt = "/compact 仅保留：1）当前未完成任务目标与验收标准；2）已修改的关键文件路径与核心设计决策；3）尚未解决的报错与下一步行动。丢弃历史完整文件内容、冗长构建日志及已解决的试错过程。";

    json!({
        "ok": true,
        "project": if proj_f.is_empty() { "全局项目" } else { proj_f },
        "claudeignore": claudeignore,
        "bloatedFindings": bloated_findings,
        "mcpDiet": mcp_diet,
        "compactPrompt": compact_prompt
    })
}
