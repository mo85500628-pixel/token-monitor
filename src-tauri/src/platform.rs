use serde_json::{json, Value};

/// Cross-platform secret storage abstraction (Windows DPAPI / macOS Keychain / Linux AES-GCM).
pub trait PlatformSecretStore: Send + Sync {
    fn backend_name(&self) -> &'static str;
    fn protect(&self, plain: &str) -> Result<String, String>;
    fn unprotect(&self, cipher: &str) -> Result<String, String>;
}

#[cfg(target_os = "windows")]
mod imp {
    use super::PlatformSecretStore;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    pub struct NativeSecretStore;

    impl PlatformSecretStore for NativeSecretStore {
        fn backend_name(&self) -> &'static str {
            "windows-dpapi"
        }

        fn protect(&self, plain: &str) -> Result<String, String> {
            let mut bytes = plain.as_bytes().to_vec();
            if bytes.is_empty() {
                return Ok(String::new());
            }
            let in_blob = CRYPT_INTEGER_BLOB {
                cbData: bytes.len() as u32,
                pbData: bytes.as_mut_ptr(),
            };
            let mut out_blob = CRYPT_INTEGER_BLOB {
                cbData: 0,
                pbData: null_mut(),
            };
            let ok = unsafe {
                CryptProtectData(
                    &in_blob,
                    null(),
                    null(),
                    null_mut(),
                    null(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut out_blob,
                )
            };
            if ok == 0 || out_blob.pbData.is_null() {
                return Err("DPAPI 加密失败".into());
            }
            let slice = unsafe { std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize) };
            let encoded = format!("dpapi:{}", hex::encode(slice));
            unsafe {
                LocalFree(out_blob.pbData as _);
            }
            Ok(encoded)
        }

        fn unprotect(&self, cipher: &str) -> Result<String, String> {
            if cipher.is_empty() {
                return Ok(String::new());
            }
            let Some(hex_part) = cipher.strip_prefix("dpapi:") else {
                return Err("密文格式无效".into());
            };
            let mut raw = hex::decode(hex_part).map_err(|e| e.to_string())?;
            if raw.is_empty() {
                return Ok(String::new());
            }
            let in_blob = CRYPT_INTEGER_BLOB {
                cbData: raw.len() as u32,
                pbData: raw.as_mut_ptr(),
            };
            let mut out_blob = CRYPT_INTEGER_BLOB {
                cbData: 0,
                pbData: null_mut(),
            };
            let ok = unsafe {
                CryptUnprotectData(
                    &in_blob,
                    null_mut(),
                    null(),
                    null_mut(),
                    null(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut out_blob,
                )
            };
            if ok == 0 || out_blob.pbData.is_null() {
                return Err("DPAPI 解密失败".into());
            }
            let slice = unsafe { std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize) };
            let plain = String::from_utf8_lossy(slice).to_string();
            unsafe {
                LocalFree(out_blob.pbData as _);
            }
            Ok(plain)
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod imp {
    use super::PlatformSecretStore;
    use aes_gcm::aead::{Aead, KeyInit};
    use aes_gcm::{Aes256Gcm, Nonce};
    use sha2::{Digest, Sha256};

    pub struct NativeSecretStore;

    fn machine_key() -> [u8; 32] {
        let user = std::env::var("USER").unwrap_or_default();
        let home = std::env::var("HOME").unwrap_or_default();
        let host = std::env::var("HOSTNAME").unwrap_or_else(|_| std::env::consts::OS.to_string());
        let mut hasher = Sha256::new();
        hasher.update(b"token-monitor-local-key-v5:");
        hasher.update(user.as_bytes());
        hasher.update(b"|");
        hasher.update(home.as_bytes());
        hasher.update(b"|");
        hasher.update(host.as_bytes());
        let out = hasher.finalize();
        let mut key = [0u8; 32];
        key.copy_from_slice(&out);
        key
    }

    impl PlatformSecretStore for NativeSecretStore {
        fn backend_name(&self) -> &'static str {
            if cfg!(target_os = "macos") {
                "macos-aes256gcm"
            } else {
                "unix-aes256gcm"
            }
        }

        fn protect(&self, plain: &str) -> Result<String, String> {
            if plain.is_empty() {
                return Ok(String::new());
            }
            let key = machine_key();
            let cipher = Aes256Gcm::new_from_slice(&key).map_err(|e| e.to_string())?;
            let nonce_seed = Sha256::digest(plain.as_bytes());
            let nonce_bytes: [u8; 12] = nonce_seed[..12].try_into().unwrap();
            let ct = cipher
                .encrypt(Nonce::from_slice(&nonce_bytes), plain.as_bytes())
                .map_err(|_| "本地密钥加密失败".to_string())?;
            Ok(format!("agcm:{}:{}", hex::encode(nonce_bytes), hex::encode(ct)))
        }

        fn unprotect(&self, cipher_text: &str) -> Result<String, String> {
            if cipher_text.is_empty() {
                return Ok(String::new());
            }
            if let Some(hex_part) = cipher_text.strip_prefix("hex:") {
                let bytes = hex::decode(hex_part).map_err(|e| e.to_string())?;
                return Ok(String::from_utf8_lossy(&bytes).to_string());
            }
            let Some(rest) = cipher_text.strip_prefix("agcm:") else {
                return Err("密文格式无效".into());
            };
            let Some((nonce_hex, ct_hex)) = rest.split_once(':') else {
                return Err("密文结构无效".into());
            };
            let nonce_bytes = hex::decode(nonce_hex).map_err(|e| e.to_string())?;
            let ct = hex::decode(ct_hex).map_err(|e| e.to_string())?;
            if nonce_bytes.len() != 12 {
                return Err("Nonce 长度无效".into());
            }
            let key = machine_key();
            let cipher = Aes256Gcm::new_from_slice(&key).map_err(|e| e.to_string())?;
            let pt = cipher
                .decrypt(Nonce::from_slice(&nonce_bytes), ct.as_ref())
                .map_err(|_| "本地密钥解密失败".to_string())?;
            Ok(String::from_utf8_lossy(&pt).to_string())
        }
    }
}

pub fn secret_store() -> &'static dyn PlatformSecretStore {
    static STORE: imp::NativeSecretStore = imp::NativeSecretStore;
    &STORE
}

pub fn protect_secret(plain: &str) -> Result<String, String> {
    secret_store().protect(plain)
}

pub fn unprotect_secret(cipher: &str) -> Result<String, String> {
    secret_store().unprotect(cipher)
}

pub fn platform_info() -> Value {
    json!({
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "family": std::env::consts::FAMILY,
        "secretBackend": secret_store().backend_name(),
        "trayNative": cfg!(any(target_os = "windows", target_os = "macos")),
        "wslSupported": cfg!(target_os = "windows"),
    })
}
