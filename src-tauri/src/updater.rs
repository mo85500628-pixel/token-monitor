use crate::balance::build_http_agent;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateManifest {
    pub version: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub pub_date: String,
    pub url: String,
    #[serde(default)]
    pub sha256: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub signature: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCheckResult {
    pub ok: bool,
    pub current_version: String,
    pub latest_version: String,
    pub has_update: bool,
    pub notes: String,
    pub pub_date: String,
    pub url: String,
    pub sha256: String,
    pub size: u64,
    pub signature: String,
    pub error: String,
}

pub fn parse_semver(v: &str) -> (u64, u64, u64) {
    let clean = v.trim().trim_start_matches(['v', 'V']);
    let core = clean.split('-').next().unwrap_or(clean);
    let mut parts = core.split('.').map(|s| s.parse::<u64>().unwrap_or(0));
    (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    )
}

pub fn is_newer_version(current: &str, latest: &str) -> bool {
    parse_semver(latest) > parse_semver(current)
}

pub fn compute_file_sha256(path: &Path) -> Result<String, String> {
    let mut file = File::open(path).map_err(|e| format!("打开文件失败: {e}"))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = file.read(&mut buf).map_err(|e| format!("读取文件失败: {e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

pub fn verify_manifest_signature(manifest: &UpdateManifest, signing_secret: &str) -> Result<(), String> {
    let expected_hash = manifest.sha256.trim().to_lowercase();
    if expected_hash.len() != 64 || !expected_hash.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("更新清单缺少有效的 64 位 SHA-256 校验值".into());
    }
    let secret = signing_secret.trim();
    if !secret.is_empty() {
        if manifest.signature.trim().is_empty() {
            return Err("已配置更新验签密钥，但更新清单缺少 signature 字段".into());
        }
        // Deterministic HMAC-SHA256 style verification: sha256(secret + ":" + version + ":" + sha256)
        let mut h = Sha256::new();
        h.update(format!("{secret}:{}:{expected_hash}", manifest.version.trim()).as_bytes());
        let expected_sig = hex::encode(h.finalize());
        if manifest.signature.trim().to_lowercase() != expected_sig {
            return Err("更新清单签名验证失败（signature 不匹配）".into());
        }
    }
    Ok(())
}

pub fn check_for_update(update_url: &str, current_version: &str, signing_secret: &str) -> UpdateCheckResult {
    let url = update_url.trim();
    if url.is_empty() {
        return UpdateCheckResult {
            ok: false,
            current_version: current_version.to_string(),
            latest_version: String::new(),
            has_update: false,
            notes: String::new(),
            pub_date: String::new(),
            url: String::new(),
            sha256: String::new(),
            size: 0,
            signature: String::new(),
            error: "请先在偏好设置中配置更新源 URL (latest.json)".into(),
        };
    }

    let agent = match build_http_agent() {
        Ok(a) => a,
        Err(e) => {
            return UpdateCheckResult {
                ok: false,
                current_version: current_version.to_string(),
                latest_version: String::new(),
                has_update: false,
                notes: String::new(),
                pub_date: String::new(),
                url: String::new(),
                sha256: String::new(),
                size: 0,
                signature: String::new(),
                error: e,
            };
        }
    };

    let resp = match agent.get(url).set("Accept", "application/json").call() {
        Ok(r) => r,
        Err(e) => {
            return UpdateCheckResult {
                ok: false,
                current_version: current_version.to_string(),
                latest_version: String::new(),
                has_update: false,
                notes: String::new(),
                pub_date: String::new(),
                url: String::new(),
                sha256: String::new(),
                size: 0,
                signature: String::new(),
                error: format!("检查更新失败: {e}"),
            };
        }
    };

    let manifest: UpdateManifest = match resp.into_json() {
        Ok(m) => m,
        Err(e) => {
            return UpdateCheckResult {
                ok: false,
                current_version: current_version.to_string(),
                latest_version: String::new(),
                has_update: false,
                notes: String::new(),
                pub_date: String::new(),
                url: String::new(),
                sha256: String::new(),
                size: 0,
                signature: String::new(),
                error: format!("解析更新清单失败: {e}"),
            };
        }
    };

    if let Err(sig_err) = verify_manifest_signature(&manifest, signing_secret) {
        return UpdateCheckResult {
            ok: false,
            current_version: current_version.to_string(),
            latest_version: manifest.version,
            has_update: false,
            notes: manifest.notes,
            pub_date: manifest.pub_date,
            url: manifest.url,
            sha256: manifest.sha256,
            size: manifest.size,
            signature: manifest.signature,
            error: sig_err,
        };
    }

    let has_update = is_newer_version(current_version, &manifest.version);
    UpdateCheckResult {
        ok: true,
        current_version: current_version.to_string(),
        latest_version: manifest.version,
        has_update,
        notes: manifest.notes,
        pub_date: manifest.pub_date,
        url: manifest.url,
        sha256: manifest.sha256,
        size: manifest.size,
        signature: manifest.signature,
        error: String::new(),
    }
}

pub fn download_with_resume(
    url: &str,
    part_path: &Path,
    expected_sha256: &str,
    expected_size: u64,
) -> Result<u64, String> {
    if let Some(parent) = part_path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }

    let existing_len = fs::metadata(part_path).map(|m| m.len()).unwrap_or(0);
    if expected_size > 0 && existing_len == expected_size {
        if compute_file_sha256(part_path)?.eq_ignore_ascii_case(expected_sha256.trim()) {
            return Ok(existing_len);
        }
        let _ = fs::remove_file(part_path);
    }

    let agent = build_http_agent()?;
    let current_part_len = fs::metadata(part_path).map(|m| m.len()).unwrap_or(0);
    let mut req = agent.get(url);
    if current_part_len > 0 {
        req = req.set("Range", &format!("bytes={current_part_len}-"));
    }

    let resp = req.call().map_err(|e| format!("下载更新包失败: {e}"))?;
    let status = resp.status();
    let is_partial = status == 206 && current_part_len > 0;

    let mut file = if is_partial {
        OpenOptions::new()
            .append(true)
            .open(part_path)
            .map_err(|e| format!("追加临时文件失败: {e}"))?
    } else {
        OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(part_path)
            .map_err(|e| format!("创建临时文件失败: {e}"))?
    };

    let mut reader = resp.into_reader();
    let mut buf = [0u8; 65536];
    let mut total_written = if is_partial { current_part_len } else { 0 };
    loop {
        let n = reader.read(&mut buf).map_err(|e| format!("下载流中断（可续传）: {e}"))?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n]).map_err(|e| format!("写入更新包失败: {e}"))?;
        total_written += n as u64;
    }
    file.flush().map_err(|e| e.to_string())?;
    drop(file);

    if expected_size > 0 && total_written != expected_size {
        return Err(format!(
            "下载大小不匹配（期望 {expected_size} 字节，实际 {total_written} 字节），下次可继续断点续传"
        ));
    }

    let actual_sha256 = compute_file_sha256(part_path)?;
    if !actual_sha256.eq_ignore_ascii_case(expected_sha256.trim()) {
        let _ = fs::remove_file(part_path);
        return Err(format!(
            "SHA-256 校验失败（期望 {}，实际 {}），已清除损坏文件",
            expected_sha256.trim(),
            actual_sha256
        ));
    }

    Ok(total_written)
}

pub fn apply_staged_binary_with_rollback(
    staged_path: &Path,
    target_exe: &Path,
    expected_sha256: &str,
) -> Result<PathBuf, String> {
    if !staged_path.is_file() {
        return Err("待应用更新包不存在".into());
    }
    let staged_hash = compute_file_sha256(staged_path)?;
    if !staged_hash.eq_ignore_ascii_case(expected_sha256.trim()) {
        return Err("待应用更新包 SHA-256 校验失败，已中止替换".into());
    }

    let backup_path = target_exe.with_extension("exe.bak");
    if target_exe.exists() {
        if backup_path.exists() {
            let _ = fs::remove_file(&backup_path);
        }
        fs::rename(target_exe, &backup_path).map_err(|e| format!("备份当前程序失败: {e}"))?;
    }

    let install_res = fs::copy(staged_path, target_exe)
        .map_err(|e| format!("写入新版本失败: {e}"))
        .and_then(|_| {
            let installed_hash = compute_file_sha256(target_exe)?;
            if !installed_hash.eq_ignore_ascii_case(expected_sha256.trim()) {
                Err("替换后校验失败".into())
            } else {
                Ok(())
            }
        });

    if let Err(err) = install_res {
        // Automatic rollback on failure
        if backup_path.exists() {
            let _ = fs::remove_file(target_exe);
            let _ = fs::rename(&backup_path, target_exe);
        }
        return Err(format!("{err}，已自动回滚至原版本"));
    }

    Ok(backup_path)
}

pub fn rollback_from_backup(target_exe: &Path) -> Result<Value, String> {
    let backup_path = target_exe.with_extension("exe.bak");
    if !backup_path.is_file() {
        return Err("未找到可回滚的备份文件 (TokenMonitor.exe.bak)".into());
    }
    let failed_path = target_exe.with_extension("exe.failed");
    if target_exe.exists() {
        let _ = fs::remove_file(&failed_path);
        fs::rename(target_exe, &failed_path).map_err(|e| format!("移出当前版本失败: {e}"))?;
    }
    if let Err(e) = fs::rename(&backup_path, target_exe) {
        if failed_path.exists() {
            let _ = fs::rename(&failed_path, target_exe);
        }
        return Err(format!("回滚失败: {e}"));
    }
    let _ = fs::remove_file(&failed_path);
    Ok(json!({ "ok": true, "message": "已回滚至上一版本，重启应用后生效" }))
}
