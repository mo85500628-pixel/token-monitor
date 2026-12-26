use crate::balance::{build_http_agent, dpapi_decrypt, dpapi_encrypt};
use crate::config::{write_json_atomic, MonitorConfig};
use crate::ledger::ensure_db;
use crate::sources::UsageRecord;
use aes_gcm::aead::{Aead, KeyInit, OsRng, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use chrono::Local;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use hmac::Hmac;
use pbkdf2::pbkdf2;
use rusqlite::{params, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::Sha256;
use std::fs;
use std::io::{Read, Write};
use std::path::Path;

const SYNC_FORMAT: &str = "tmsync-v1";
const PBKDF2_ITERATIONS: u32 = 100_000;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SyncSettings {
    #[serde(default)]
    pub enabled: bool,
    /// "folder" | "webdav" | "gist"
    #[serde(default)]
    pub transport: String,
    #[serde(default)]
    pub folder_path: String,
    #[serde(default)]
    pub webdav_url: String,
    #[serde(default)]
    pub webdav_user: String,
    #[serde(default)]
    pub gist_id: String,
    #[serde(default)]
    pub last_sync_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct SyncSecretsFile {
    #[serde(default)]
    passphrase_enc: String,
    #[serde(default)]
    webdav_pass_enc: String,
    #[serde(default)]
    github_pat_enc: String,
    #[serde(default)]
    settings: SyncSettings,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncEventRow {
    pub event_hash: String,
    pub device_id: String,
    pub tool: String,
    pub model: String,
    pub day: String,
    pub hour: String,
    pub timestamp_ms: i64,
    pub session: String,
    pub project: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    #[serde(default)]
    pub reasoning_tokens: i64,
    #[serde(default)]
    pub cache_write_5m_tokens: i64,
    #[serde(default)]
    pub cache_write_1h_tokens: i64,
    #[serde(default)]
    pub parent_session: String,
    #[serde(default)]
    pub pricing_tier: String,
    pub cost_cny: f64,
    pub first_cost_cny: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncPackPayload {
    pub device_id: String,
    pub device_name: String,
    pub exported_at: String,
    pub events: Vec<SyncEventRow>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EncryptedSyncEnvelope {
    pub format: String,
    pub kdf: String,
    pub iterations: u32,
    pub cipher: String,
    pub compression: String,
    pub device_id: String,
    pub device_name: String,
    pub exported_at: String,
    pub event_count: usize,
    pub salt: String,
    pub nonce: String,
    pub ciphertext: String,
}

fn read_sync_store(path: &Path) -> SyncSecretsFile {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok())
        .unwrap_or_default()
}

fn save_sync_store(path: &Path, store: &SyncSecretsFile) -> Result<(), String> {
    let val = serde_json::to_value(store).map_err(|e| e.to_string())?;
    write_json_atomic(path, &val)
}

pub fn get_sync_status(sync_secrets_path: &Path, db_path: &Path, cfg: &MonitorConfig) -> Value {
    let store = read_sync_store(sync_secrets_path);
    let mut devices = Vec::new();
    if db_path.exists() {
        if let Ok(conn) = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
            if let Ok(mut stmt) = conn.prepare(
                "SELECT device_id, device_name, last_synced_at, event_count FROM sync_devices ORDER BY last_synced_at DESC",
            ) {
                if let Ok(rows) = stmt.query_map([], |r| {
                    Ok(json!({
                        "deviceId": r.get::<_, String>(0).unwrap_or_default(),
                        "deviceName": r.get::<_, String>(1).unwrap_or_default(),
                        "lastSyncedAt": r.get::<_, String>(2).unwrap_or_default(),
                        "eventCount": r.get::<_, i64>(3).unwrap_or(0),
                        "isCurrent": r.get::<_, String>(0).unwrap_or_default() == cfg.device_id
                    }))
                }) {
                    devices = rows.flatten().collect();
                }
            }
        }
    }
    json!({
        "ok": true,
        "deviceId": cfg.device_id,
        "deviceName": cfg.device_name,
        "settings": store.settings,
        "hasPassphrase": !store.passphrase_enc.is_empty(),
        "hasWebdavPassword": !store.webdav_pass_enc.is_empty(),
        "hasGithubToken": !store.github_pat_enc.is_empty(),
        "devices": devices
    })
}

#[allow(clippy::too_many_arguments)]
pub fn save_sync_config(
    sync_secrets_path: &Path,
    enabled: bool,
    transport: &str,
    folder_path: &str,
    webdav_url: &str,
    webdav_user: &str,
    gist_id: &str,
    passphrase: Option<&str>,
    webdav_password: Option<&str>,
    github_token: Option<&str>,
) -> Result<Value, String> {
    let mut store = read_sync_store(sync_secrets_path);
    store.settings.enabled = enabled;
    store.settings.transport = transport.trim().to_lowercase();
    store.settings.folder_path = folder_path.trim().to_string();
    store.settings.webdav_url = webdav_url.trim().trim_end_matches('/').to_string();
    store.settings.webdav_user = webdav_user.trim().to_string();
    store.settings.gist_id = gist_id.trim().to_string();

    if let Some(p) = passphrase {
        let t = p.trim();
        if !t.is_empty() {
            if t.len() < 6 {
                return Err("端到端加密口令长度至少需要 6 位".into());
            }
            store.passphrase_enc = dpapi_encrypt(t)?;
        }
    }
    if let Some(wp) = webdav_password {
        let t = wp.trim();
        if !t.is_empty() {
            store.webdav_pass_enc = dpapi_encrypt(t)?;
        }
    }
    if let Some(gt) = github_token {
        let t = gt.trim();
        if !t.is_empty() {
            store.github_pat_enc = dpapi_encrypt(t)?;
        }
    }

    save_sync_store(sync_secrets_path, &store)?;
    Ok(json!({ "ok": true }))
}

fn derive_key(passphrase: &str, salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut key = [0u8; 32];
    let _ = pbkdf2::<Hmac<Sha256>>(passphrase.as_bytes(), salt, iterations.max(10_000), &mut key);
    key
}

fn random_bytes<const N: usize>() -> Result<[u8; N], String> {
    use aes_gcm::aead::rand_core::RngCore;
    let mut buf = [0u8; N];
    OsRng.fill_bytes(&mut buf);
    Ok(buf)
}

/// Compresses (`gzip`) and encrypts (`PBKDF2-HMAC-SHA256` + `AES-256-GCM` with AAD) a device sync pack.
pub fn encrypt_sync_pack(payload: &SyncPackPayload, passphrase: &str) -> Result<EncryptedSyncEnvelope, String> {
    if passphrase.trim().len() < 6 {
        return Err("加密口令至少需要 6 个字符".into());
    }
    let json_bytes = serde_json::to_vec(payload).map_err(|e| e.to_string())?;
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&json_bytes).map_err(|e| e.to_string())?;
    let gz_bytes = encoder.finish().map_err(|e| e.to_string())?;

    let salt: [u8; 16] = random_bytes()?;
    let nonce_bytes: [u8; 12] = random_bytes()?;
    let key = derive_key(passphrase, &salt, PBKDF2_ITERATIONS);
    let cipher = Aes256Gcm::new_from_slice(&key).map_err(|_| "初始化 AES-256-GCM 失败".to_string())?;
    let aad = format!("{}|{}", SYNC_FORMAT, payload.device_id);
    let ct = cipher
        .encrypt(
            Nonce::from_slice(&nonce_bytes),
            Payload {
                msg: &gz_bytes,
                aad: aad.as_bytes(),
            },
        )
        .map_err(|_| "AES-256-GCM 加密失败".to_string())?;

    Ok(EncryptedSyncEnvelope {
        format: SYNC_FORMAT.into(),
        kdf: "pbkdf2-hmac-sha256".into(),
        iterations: PBKDF2_ITERATIONS,
        cipher: "aes-256-gcm".into(),
        compression: "gzip".into(),
        device_id: payload.device_id.clone(),
        device_name: payload.device_name.clone(),
        exported_at: payload.exported_at.clone(),
        event_count: payload.events.len(),
        salt: B64.encode(salt),
        nonce: B64.encode(nonce_bytes),
        ciphertext: B64.encode(ct),
    })
}

/// Decrypts and verifies authentication tag + AAD of an `.tmsync` envelope.
pub fn decrypt_sync_pack(env: &EncryptedSyncEnvelope, passphrase: &str) -> Result<SyncPackPayload, String> {
    if env.format != SYNC_FORMAT {
        return Err(format!("不支持的同步包格式: {}", env.format));
    }
    let salt = B64.decode(&env.salt).map_err(|_| "同步包 salt 格式损坏".to_string())?;
    let nonce_bytes = B64.decode(&env.nonce).map_err(|_| "同步包 nonce 格式损坏".to_string())?;
    if nonce_bytes.len() != 12 {
        return Err("同步包 nonce 长度非法".into());
    }
    let ct = B64.decode(&env.ciphertext).map_err(|_| "同步包密文格式损坏".to_string())?;
    let key = derive_key(passphrase, &salt, env.iterations);
    let cipher = Aes256Gcm::new_from_slice(&key).map_err(|_| "初始化解密器失败".to_string())?;
    let aad = format!("{}|{}", env.format, env.device_id);

    let gz_bytes = cipher
        .decrypt(
            Nonce::from_slice(&nonce_bytes),
            Payload {
                msg: &ct,
                aad: aad.as_bytes(),
            },
        )
        .map_err(|_| "解密失败：口令错误或同步包已被篡改".to_string())?;

    let mut decoder = GzDecoder::new(&gz_bytes[..]);
    let mut plain = Vec::new();
    decoder
        .read_to_end(&mut plain)
        .map_err(|e| format!("解压同步包失败: {e}"))?;

    serde_json::from_slice::<SyncPackPayload>(&plain).map_err(|e| format!("解析同步包内容失败: {e}"))
}

/// Exports ONLY local device's `usage_events` (strictly excluding `session_messages` / secrets).
pub fn export_local_sync_payload(db_path: &Path, cfg: &MonitorConfig) -> Result<SyncPackPayload, String> {
    let conn = Connection::open(db_path).map_err(|e| e.to_string())?;
    ensure_db(&conn)?;
    let mut stmt = conn
        .prepare(
            "SELECT event_hash, tool, model, day, hour, timestamp_ms, session, project,
                    input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
                    reasoning_tokens, cache_write_5m_tokens, cache_write_1h_tokens,
                    parent_session, pricing_tier, cost_cny, first_cost_cny
             FROM usage_events
             WHERE active=1 AND (device_id='' OR device_id=?1)",
        )
        .map_err(|e| e.to_string())?;

    let events: Vec<SyncEventRow> = stmt
        .query_map(params![&cfg.device_id], |r| {
            Ok(SyncEventRow {
                event_hash: r.get(0)?,
                device_id: cfg.device_id.clone(),
                tool: r.get(1)?,
                model: r.get(2)?,
                day: r.get(3)?,
                hour: r.get(4)?,
                timestamp_ms: r.get(5)?,
                session: r.get(6)?,
                project: r.get(7)?,
                input_tokens: r.get(8)?,
                output_tokens: r.get(9)?,
                cache_read_tokens: r.get(10)?,
                cache_write_tokens: r.get(11)?,
                reasoning_tokens: r.get(12).unwrap_or(0),
                cache_write_5m_tokens: r.get(13).unwrap_or(0),
                cache_write_1h_tokens: r.get(14).unwrap_or(0),
                parent_session: r.get(15).unwrap_or_default(),
                pricing_tier: r.get(16).unwrap_or_default(),
                cost_cny: r.get(17).unwrap_or(0.0),
                first_cost_cny: r.get(18).ok(),
            })
        })
        .map_err(|e| e.to_string())?
        .flatten()
        .collect();

    Ok(SyncPackPayload {
        device_id: cfg.device_id.clone(),
        device_name: cfg.device_name.clone(),
        exported_at: Local::now().to_rfc3339(),
        events,
    })
}

/// Idempotently merges a remote device's decrypted `SyncPackPayload` into local SQLite WAL.
pub fn merge_remote_sync_payload(db_path: &Path, payload: &SyncPackPayload) -> Result<usize, String> {
    let mut conn = Connection::open(db_path).map_err(|e| e.to_string())?;
    ensure_db(&conn)?;
    let now = Local::now().to_rfc3339();
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    let mut merged = 0usize;
    {
        let mut stmt = tx
            .prepare(
                "INSERT INTO usage_events
                 (event_hash,active,scan_id,source_file,tool,model,day,hour,timestamp_ms,session,project,
                  input_tokens,output_tokens,cache_read_tokens,cache_write_tokens,cost_cny,first_cost_cny,updated_at,
                  device_id,reasoning_tokens,cache_write_5m_tokens,cache_write_1h_tokens,parent_session,duration_ms,pricing_tier)
                 VALUES (?1,1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,0,?23)
                 ON CONFLICT(event_hash) DO UPDATE SET
                   active=1,
                   device_id=CASE WHEN usage_events.device_id='' THEN excluded.device_id ELSE usage_events.device_id END,
                   first_cost_cny=COALESCE(usage_events.first_cost_cny, excluded.first_cost_cny),
                   updated_at=excluded.updated_at",
            )
            .map_err(|e| e.to_string())?;

        let src_tag = format!("sync:{}", payload.device_id);
        for ev in &payload.events {
            let first = ev.first_cost_cny.unwrap_or(ev.cost_cny);
            if stmt
                .execute(params![
                    &ev.event_hash,
                    &now,
                    &src_tag,
                    &ev.tool,
                    &ev.model,
                    &ev.day,
                    &ev.hour,
                    ev.timestamp_ms,
                    &ev.session,
                    &ev.project,
                    ev.input_tokens,
                    ev.output_tokens,
                    ev.cache_read_tokens,
                    ev.cache_write_tokens,
                    ev.cost_cny,
                    first,
                    &now,
                    &payload.device_id,
                    ev.reasoning_tokens,
                    ev.cache_write_5m_tokens,
                    ev.cache_write_1h_tokens,
                    &ev.parent_session,
                    &ev.pricing_tier
                ])
                .is_ok()
            {
                merged += 1;
            }
        }
        let _ = tx.execute(
            "INSERT INTO sync_devices(device_id,device_name,last_synced_at,event_count) VALUES(?1,?2,?3,?4)
             ON CONFLICT(device_id) DO UPDATE SET device_name=excluded.device_name, last_synced_at=excluded.last_synced_at, event_count=excluded.event_count",
            params![&payload.device_id, &payload.device_name, &now, payload.events.len() as i64],
        );
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(merged)
}

/// Loads synced events originating from OTHER devices so local aggregator includes all devices seamlessly.
pub fn load_synced_remote_records(db_path: &Path, local_device_id: &str) -> Vec<(String, UsageRecord)> {
    if !db_path.exists() {
        return Vec::new();
    }
    let Ok(conn) = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return Vec::new();
    };
    let Ok(mut stmt) = conn.prepare(
        "SELECT device_id, event_hash, source_file, tool, model, day, hour, timestamp_ms, session, project,
                input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
                reasoning_tokens, cache_write_5m_tokens, cache_write_1h_tokens, parent_session, duration_ms
         FROM usage_events
         WHERE active=1 AND device_id != '' AND device_id != ?1",
    ) else {
        return Vec::new();
    };
    stmt.query_map(params![local_device_id], |r| {
        let dev_id: String = r.get(0).unwrap_or_default();
        Ok((
            dev_id,
            UsageRecord {
                event_id: r.get(1).unwrap_or_default(),
                source_file: r.get(2).unwrap_or_default(),
                tool: r.get(3).unwrap_or_default(),
                model: r.get(4).unwrap_or_default(),
                day: r.get(5).unwrap_or_default(),
                hour: r.get(6).unwrap_or_default(),
                ts: r.get(7).unwrap_or(0),
                session: r.get(8).unwrap_or_default(),
                project: r.get(9).unwrap_or_default(),
                input: r.get(10).unwrap_or(0),
                output: r.get(11).unwrap_or(0),
                cache_read: r.get(12).unwrap_or(0),
                cache_write: r.get(13).unwrap_or(0),
                reasoning: r.get(14).unwrap_or(0),
                cache_write_5m: r.get(15).unwrap_or(0),
                cache_write_1h: r.get(16).unwrap_or(0),
                parent_session: r.get(17).unwrap_or_default(),
                duration_ms: r.get(18).unwrap_or(0),
                cwd: String::new(),
            },
        ))
    })
    .map(|rows| rows.flatten().collect())
    .unwrap_or_default()
}

pub fn run_sync_now(sync_secrets_path: &Path, db_path: &Path, cfg: &MonitorConfig) -> Result<Value, String> {
    let mut store = read_sync_store(sync_secrets_path);
    if store.passphrase_enc.is_empty() {
        return Err("请先设置端到端加密口令（至少 6 位）".into());
    }
    let passphrase = dpapi_decrypt(&store.passphrase_enc)?;
    let local_payload = export_local_sync_payload(db_path, cfg)?;
    let local_env = encrypt_sync_pack(&local_payload, &passphrase)?;
    let local_file_name = format!("tm-sync-{}.tmsync", cfg.device_id);
    let env_json = serde_json::to_string_pretty(&local_env).map_err(|e| e.to_string())?;

    let mut peers_pulled = 0usize;
    let mut events_merged = 0usize;
    let mut errors: Vec<String> = Vec::new();

    match store.settings.transport.as_str() {
        "folder" => {
            let dir = Path::new(&store.settings.folder_path);
            if store.settings.folder_path.trim().is_empty() {
                return Err("请先配置本地同步目录路径".into());
            }
            fs::create_dir_all(dir).map_err(|e| format!("创建同步目录失败: {e}"))?;
            let out_path = dir.join(&local_file_name);
            let tmp_path = dir.join(format!("{local_file_name}.tmp"));
            fs::write(&tmp_path, &env_json).map_err(|e| e.to_string())?;
            fs::rename(&tmp_path, &out_path).map_err(|e| {
                let _ = fs::remove_file(&tmp_path);
                e.to_string()
            })?;

            if let Ok(entries) = fs::read_dir(dir) {
                for ent in entries.flatten() {
                    let p = ent.path();
                    let fname = ent.file_name().to_string_lossy().to_string();
                    if !fname.starts_with("tm-sync-") || !fname.ends_with(".tmsync") || fname == local_file_name {
                        continue;
                    }
                    match fs::read_to_string(&p)
                        .map_err(|e| e.to_string())
                        .and_then(|s| serde_json::from_str::<EncryptedSyncEnvelope>(&s).map_err(|e| e.to_string()))
                        .and_then(|env| decrypt_sync_pack(&env, &passphrase))
                        .and_then(|pl| merge_remote_sync_payload(db_path, &pl))
                    {
                        Ok(cnt) => {
                            peers_pulled += 1;
                            events_merged += cnt;
                        }
                        Err(e) => errors.push(format!("{fname}: {e}")),
                    }
                }
            }
        }
        "webdav" => {
            let base = store.settings.webdav_url.trim().trim_end_matches('/');
            if base.is_empty() {
                return Err("请先配置 WebDAV 地址".into());
            }
            let agent = build_http_agent()?;
            let webdav_pass = if !store.webdav_pass_enc.is_empty() {
                dpapi_decrypt(&store.webdav_pass_enc)?
            } else {
                String::new()
            };
            let auth_hdr = format!(
                "Basic {}",
                B64.encode(format!("{}:{webdav_pass}", store.settings.webdav_user))
            );
            // 1. Upload local encrypted pack
            agent
                .put(&format!("{base}/{local_file_name}"))
                .set("Authorization", &auth_hdr)
                .set("Content-Type", "application/json")
                .send_string(&env_json)
                .map_err(|e| format!("WebDAV 上传失败: {e}"))?;

            // 2. Update & read device manifest (`tm-sync-manifest.json`)
            let manifest_url = format!("{base}/tm-sync-manifest.json");
            let mut manifest_files: Vec<String> = agent
                .get(&manifest_url)
                .set("Authorization", &auth_hdr)
                .call()
                .ok()
                .and_then(|r| r.into_json::<Value>().ok())
                .and_then(|v| {
                    v.get("files")
                        .and_then(|x| x.as_array())
                        .map(|a| a.iter().filter_map(|i| i.as_str().map(|s| s.to_string())).collect())
                })
                .unwrap_or_default();
            if !manifest_files.iter().any(|f| f == &local_file_name) {
                manifest_files.push(local_file_name.clone());
                let _ = agent
                    .put(&manifest_url)
                    .set("Authorization", &auth_hdr)
                    .set("Content-Type", "application/json")
                    .send_string(&json!({ "files": manifest_files }).to_string());
            }
            // 3. Pull peer encrypted packs
            for fname in manifest_files {
                if fname == local_file_name || !fname.ends_with(".tmsync") {
                    continue;
                }
                match agent
                    .get(&format!("{base}/{fname}"))
                    .set("Authorization", &auth_hdr)
                    .call()
                    .map_err(|e| e.to_string())
                    .and_then(|r| r.into_json::<EncryptedSyncEnvelope>().map_err(|e| e.to_string()))
                    .and_then(|env| decrypt_sync_pack(&env, &passphrase))
                    .and_then(|pl| merge_remote_sync_payload(db_path, &pl))
                {
                    Ok(cnt) => {
                        peers_pulled += 1;
                        events_merged += cnt;
                    }
                    Err(e) => errors.push(format!("{fname}: {e}")),
                }
            }
        }
        "gist" => {
            if store.github_pat_enc.is_empty() {
                return Err("请先配置 GitHub Personal Access Token (gist 权限)".into());
            }
            let pat = dpapi_decrypt(&store.github_pat_enc)?;
            let agent = build_http_agent()?;
            let auth = format!("Bearer {pat}");
            let mut gist_id = store.settings.gist_id.trim().to_string();

            let gist_resp: Value = if gist_id.is_empty() {
                // Auto-create private Gist
                let body = json!({
                    "description": "Token Monitor v4.0 E2EE Sync Vault (AES-256-GCM)",
                    "public": false,
                    "files": {
                        &local_file_name: { "content": env_json }
                    }
                });
                let resp: Value = agent
                    .post("https://api.github.com/gists")
                    .set("Authorization", &auth)
                    .set("User-Agent", "TokenMonitor-v4")
                    .set("Accept", "application/vnd.github+json")
                    .send_json(body)
                    .map_err(|e| format!("创建 Private Gist 失败: {e}"))?
                    .into_json()
                    .map_err(|e| e.to_string())?;
                if let Some(new_id) = resp.get("id").and_then(|x| x.as_str()) {
                    gist_id = new_id.to_string();
                    store.settings.gist_id = gist_id.clone();
                }
                resp
            } else {
                let body = json!({
                    "files": {
                        &local_file_name: { "content": env_json }
                    }
                });
                agent
                    .request("PATCH", &format!("https://api.github.com/gists/{gist_id}"))
                    .set("Authorization", &auth)
                    .set("User-Agent", "TokenMonitor-v4")
                    .set("Accept", "application/vnd.github+json")
                    .send_json(body)
                    .map_err(|e| format!("更新 Private Gist 失败: {e}"))?
                    .into_json()
                    .map_err(|e| e.to_string())?
            };

            if let Some(files_obj) = gist_resp.get("files").and_then(|x| x.as_object()) {
                for (fname, fval) in files_obj {
                    if !fname.starts_with("tm-sync-") || !fname.ends_with(".tmsync") || fname == &local_file_name {
                        continue;
                    }
                    let content_str = fval.get("content").and_then(|x| x.as_str()).unwrap_or("");
                    if content_str.is_empty() {
                        continue;
                    }
                    match serde_json::from_str::<EncryptedSyncEnvelope>(content_str)
                        .map_err(|e| e.to_string())
                        .and_then(|env| decrypt_sync_pack(&env, &passphrase))
                        .and_then(|pl| merge_remote_sync_payload(db_path, &pl))
                    {
                        Ok(cnt) => {
                            peers_pulled += 1;
                            events_merged += cnt;
                        }
                        Err(e) => errors.push(format!("{fname}: {e}")),
                    }
                }
            }
        }
        other => {
            return Err(format!("请先选择同步通道（folder / webdav / gist），当前为: {other}"));
        }
    }

    store.settings.last_sync_at = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let _ = save_sync_store(sync_secrets_path, &store);

    Ok(json!({
        "ok": true,
        "transport": store.settings.transport,
        "exportedEvents": local_payload.events.len(),
        "peersPulled": peers_pulled,
        "eventsMerged": events_merged,
        "gistId": store.settings.gist_id,
        "lastSyncAt": store.settings.last_sync_at,
        "errors": errors
    }))
}
