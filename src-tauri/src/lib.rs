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

/// Returns the OS-standard per-user data directory for Token Monitor.
pub fn default_user_data_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            return home
                .join("Library")
                .join("Application Support")
                .join("TokenMonitor");
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
            return local.join("TokenMonitor");
        }
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
            let p = PathBuf::from(xdg);
            if !p.as_os_str().is_empty() {
                return p.join("token-monitor");
            }
        }
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            return home.join(".local").join("share").join("token-monitor");
        }
    }
    PathBuf::from(".").join("TokenMonitor")
}

/// Resolves the Token Monitor application root directory (where `monitor-config.json` & `data/` live).
pub fn resolve_app_root() -> PathBuf {
    if let Ok(env_root) = std::env::var("TOKEN_MONITOR_ROOT") {
        let p = PathBuf::from(env_root.trim());
        if !p.as_os_str().is_empty() && p.is_dir() {
            return p;
        }
    }
    let exe_path = std::env::current_exe().ok();
    #[cfg(target_os = "macos")]
    if let Some(ref exe) = exe_path {
        let exe_s = exe.to_string_lossy();
        if exe_s.contains(".app/Contents/MacOS") || exe_s.contains(".app\\Contents\\MacOS") {
            let dir = default_user_data_dir();
            let _ = fs::create_dir_all(&dir);
            return dir;
        }
    }
    let mut candidates = Vec::new();
    if let Some(exe) = exe_path {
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
    #[cfg(target_os = "macos")]
    {
        let mac_dir = default_user_data_dir();
        if mac_dir.join("monitor-config.json").is_file() || mac_dir.join("data").is_dir() {
            return mac_dir;
        }
    }
    if let Some(exe_dir) = candidates.first() {
        let probe = exe_dir.join(".tm-write-test");
        if fs::write(&probe, b"1").is_ok() {
            let _ = fs::remove_file(&probe);
            return exe_dir.clone();
        }
    }
    let fallback = default_user_data_dir();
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
