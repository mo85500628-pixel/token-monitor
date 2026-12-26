use crate::config::write_json_atomic;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x08000000;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WslDiscoveredSource {
    pub id: String,
    pub distro: String,
    pub linux_user: String,
    pub tool: String,
    pub root: String,
    pub filter: String,
    pub parser: String,
    pub already_configured: bool,
}

/// Decodes output from Windows `wsl.exe -l -q` which is UTF-16LE on modern Windows builds.
pub fn parse_wsl_distro_list(raw_bytes: &[u8]) -> Vec<String> {
    let text = if raw_bytes.len() >= 2 && raw_bytes.iter().filter(|&&b| b == 0).count() > raw_bytes.len() / 4 {
        // UTF-16LE decode
        let mut units = Vec::with_capacity(raw_bytes.len() / 2);
        let mut iter = raw_bytes.chunks_exact(2);
        for chunk in &mut iter {
            units.push(u16::from_le_bytes([chunk[0], chunk[1]]));
        }
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(raw_bytes).to_string()
    };

    text.trim_start_matches('\u{feff}')
        .lines()
        .map(|l| l.trim().trim_matches('\0').trim().to_string())
        .filter(|s| {
            !s.is_empty()
                && !s.eq_ignore_ascii_case("docker-desktop")
                && !s.eq_ignore_ascii_case("docker-desktop-data")
        })
        .collect()
}

pub fn list_wsl_distros() -> Vec<String> {
    #[cfg(not(target_os = "windows"))]
    {
        return Vec::new();
    }
    #[cfg(target_os = "windows")]
    {
        let mut cmd = Command::new("wsl.exe");
        cmd.args(["-l", "-q"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
        let Ok(out) = cmd.output() else {
            return Vec::new();
        };
        if !out.status.success() {
            return Vec::new();
        }
        parse_wsl_distro_list(&out.stdout)
    }
}

/// Scans a single WSL user's home directory (or test fixture directory) for supported AI coding logs.
pub fn discover_wsl_sources_in_home(
    distro: &str,
    linux_user: &str,
    user_home: &Path,
    existing_roots_lower: &HashSet<String>,
) -> Vec<WslDiscoveredSource> {
    let candidates: [(&str, &str, &str, &str, &str); 5] = [
        ("claude-code", "Claude Code", ".claude/projects", "*.jsonl", "claude-jsonl"),
        ("codex", "Codex", ".codex/sessions", "*.jsonl", "codex-jsonl"),
        ("kimi-code", "Kimi Code", ".kimi-code/sessions", "wire.jsonl", "kimi-code"),
        ("opencode", "OpenCode", ".local/share/opencode/storage/message", "*.json", "generic-json"),
        ("gemini-cli", "Gemini CLI", ".gemini/tmp", "*.json", "generic-json"),
    ];
    let slug_distro: String = distro
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let slug_user: String = linux_user
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();

    let mut found = Vec::new();
    for (base_id, tool_name, rel_path, filter, parser) in candidates {
        let mut full = user_home.to_path_buf();
        for seg in rel_path.split('/') {
            full.push(seg);
        }
        if full.is_dir() {
            let root_str = full.to_string_lossy().to_string();
            let already = existing_roots_lower.contains(&root_str.to_lowercase());
            found.push(WslDiscoveredSource {
                id: format!("wsl-{slug_distro}-{slug_user}-{base_id}"),
                distro: distro.to_string(),
                linux_user: linux_user.to_string(),
                tool: format!("{tool_name} (WSL:{distro})"),
                root: root_str,
                filter: filter.to_string(),
                parser: parser.to_string(),
                already_configured: already,
            });
        }
    }
    found
}

/// Discovers all installed WSL2 distros and probes `\\wsl.localhost\<distro>\home\<user>\` for AI logs.
pub fn discover_wsl_sources(existing_roots: &[String]) -> Value {
    let existing_lower: HashSet<String> = existing_roots.iter().map(|s| s.to_lowercase()).collect();
    let distros = list_wsl_distros();
    let mut discovered = Vec::new();

    for distro in &distros {
        let unc_base = PathBuf::from(format!(r"\\wsl.localhost\{distro}"));
        let home_parent = unc_base.join("home");
        if let Ok(entries) = fs::read_dir(&home_parent) {
            for ent in entries.flatten() {
                if ent.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    let uname = ent.file_name().to_string_lossy().to_string();
                    discovered.extend(discover_wsl_sources_in_home(
                        distro,
                        &uname,
                        &ent.path(),
                        &existing_lower,
                    ));
                }
            }
        }
        let root_home = unc_base.join("root");
        if root_home.is_dir() {
            discovered.extend(discover_wsl_sources_in_home(distro, "root", &root_home, &existing_lower));
        }
    }

    json!({
        "ok": true,
        "distros": distros,
        "discovered": discovered
    })
}

/// Adds selected WSL2 sources cleanly into `monitor-config.json` without duplicating existing roots.
pub fn add_wsl_sources_to_config(
    config_path: &Path,
    sources_to_add: &[WslDiscoveredSource],
) -> Result<Value, String> {
    let raw_txt = fs::read_to_string(config_path).map_err(|e| format!("读取配置失败: {e}"))?;
    let mut current: Value =
        serde_json::from_str(raw_txt.trim_start_matches('\u{feff}')).map_err(|e| e.to_string())?;
    if !current["sources"].is_array() {
        current["sources"] = json!([]);
    }
    let arr = current["sources"].as_array_mut().unwrap();
    let mut existing_roots: HashSet<String> = arr
        .iter()
        .filter_map(|s| s.get("root").and_then(|x| x.as_str()).map(|v| v.to_lowercase()))
        .collect();
    let mut existing_ids: HashSet<String> = arr
        .iter()
        .filter_map(|s| s.get("id").and_then(|x| x.as_str()).map(|v| v.to_string()))
        .collect();

    let mut added = 0usize;
    for s in sources_to_add {
        if existing_roots.contains(&s.root.to_lowercase()) {
            continue;
        }
        let mut id = s.id.clone();
        if existing_ids.contains(&id) {
            id = format!("{id}-{}", added + 1);
        }
        arr.push(json!({
            "id": id,
            "tool": s.tool,
            "root": s.root,
            "filter": s.filter,
            "parser": s.parser,
            "enabled": true,
            "optional": true,
            "useProjectIndex": s.parser == "kimi-code"
        }));
        existing_roots.insert(s.root.to_lowercase());
        existing_ids.insert(id);
        added += 1;
    }

    write_json_atomic(config_path, &current)?;
    Ok(json!({ "ok": true, "added": added }))
}
