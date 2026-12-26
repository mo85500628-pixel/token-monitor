#![recursion_limit = "256"]

pub mod aggregator;
pub mod alerts;
pub mod balance;
pub mod config;
pub mod finops_shield;
pub mod gateway;
pub mod git_roi;
pub mod hooks;
pub mod ledger;
pub mod mcp;
pub mod optimizer;
pub mod platform;
pub mod plugins;
pub mod pricing;
pub mod pricing_sync;
pub mod quota;
pub mod sources;
pub mod statusline;
pub mod sync;
pub mod updater;
pub mod wrapped;
pub mod wsl;
pub mod xray;

use std::fs;
use std::path::PathBuf;

pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Resolves the Token Monitor application root directory (where `monitor-config.json` & `data/` live).
pub fn resolve_app_root() -> PathBuf {
    if let Ok(env_root) = std::env::var("TOKEN_MONITOR_ROOT") {
        let p = PathBuf::from(env_root.trim());
        if !p.as_os_str().is_empty() && p.is_dir() {
            return p;
        }
    }
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        let mut cur = exe.parent().map(|p| p.to_path_buf());
        for _ in 0..5 {
            if let Some(dir) = cur {
                candidates.push(dir.clone());
                cur = dir.parent().map(|p| p.to_path_buf());
            } else {
                break;
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd);
    }
    for dir in &candidates {
        if dir.join("monitor-config.json").is_file() {
            return dir.clone();
        }
    }
    if let Some(exe_dir) = candidates.first() {
        let probe = exe_dir.join(".tm-write-test");
        if fs::write(&probe, b"1").is_ok() {
            let _ = fs::remove_file(&probe);
            return exe_dir.clone();
        }
    }
    let fallback = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("TokenMonitor");
    let _ = fs::create_dir_all(&fallback);
    fallback
}

pub fn format_tokens(n: i64) -> String {
    if n >= 1_000_000_000 {
        format!("{:.2}B", n as f64 / 1e9)
    } else if n >= 1_000_000 {
        format!("{:.2}M", n as f64 / 1e6)
    } else if n >= 1_000 {
        format!("{:.1}K", n as f64 / 1e3)
    } else {
        n.to_string()
    }
}
