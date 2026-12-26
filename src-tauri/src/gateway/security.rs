use sha2::{Digest, Sha256};
use std::collections::HashMap;

fn is_valid_port(port: &str) -> bool {
    !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().is_ok()
}

pub(crate) fn validate_host_header(headers: &HashMap<String, String>) -> Result<(), &'static str> {
    let Some(raw_host) = headers.get("host") else {
        return Ok(());
    };
    let h = raw_host.trim().to_ascii_lowercase();
    if h.is_empty() {
        return Ok(());
    }
    if let Some(after_bracket) = h.strip_prefix('[') {
        if let Some((ip, rest)) = after_bracket.split_once(']') {
            if ip == "::1" {
                if rest.is_empty() {
                    return Ok(());
                }
                if let Some(port) = rest.strip_prefix(':') {
                    if is_valid_port(port) {
                        return Ok(());
                    }
                }
            }
        }
        return Err("Forbidden: non-loopback Host header rejected");
    }
    if h == "::1" {
        return Ok(());
    }
    let host_part = if let Some((name, port)) = h.split_once(':') {
        if !is_valid_port(port) {
            return Err("Forbidden: invalid Host header port");
        }
        name
    } else {
        h.as_str()
    };
    if host_part == "127.0.0.1" || host_part == "localhost" {
        Ok(())
    } else {
        Err("Forbidden: non-loopback Host header rejected")
    }
}

fn matches_origin_prefix(origin_lower: &str, prefix: &str) -> bool {
    let Some(rest) = origin_lower.strip_prefix(prefix) else {
        return false;
    };
    if rest.is_empty() || rest.starts_with('/') {
        return true;
    }
    if let Some(after_colon) = rest.strip_prefix(':') {
        let port = after_colon.split('/').next().unwrap_or("");
        return is_valid_port(port);
    }
    false
}

pub(crate) fn is_allowed_origin(origin: &str) -> bool {
    let o = origin.trim().to_ascii_lowercase();
    if o.is_empty() || o.contains('\r') || o.contains('\n') {
        return false;
    }
    if let Some(rest) = o.strip_prefix("tauri://") {
        let authority = rest.split('/').next().unwrap_or("");
        return !authority.is_empty() && !authority.contains('@');
    }
    matches_origin_prefix(&o, "http://127.0.0.1")
        || matches_origin_prefix(&o, "http://localhost")
        || matches_origin_prefix(&o, "http://[::1]")
        || matches_origin_prefix(&o, "https://tauri.localhost")
}

pub(crate) fn validate_origin_header(
    headers: &HashMap<String, String>,
) -> Result<Option<String>, &'static str> {
    let Some(raw_origin) = headers.get("origin") else {
        return Ok(None);
    };
    let trimmed = raw_origin.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if is_allowed_origin(trimmed) {
        Ok(Some(trimmed.to_string()))
    } else {
        Err("Forbidden: cross-origin request rejected")
    }
}

pub(crate) fn validate_sec_fetch_site(
    headers: &HashMap<String, String>,
) -> Result<(), &'static str> {
    if let Some(sfs) = headers.get("sec-fetch-site") {
        if sfs.trim().eq_ignore_ascii_case("cross-site") {
            return Err("Forbidden: cross-site Sec-Fetch-Site rejected");
        }
    }
    Ok(())
}

/// Validates Host, Origin, and Sec-Fetch-Site headers against DNS rebinding and CSRF.
/// Returns `Ok(Some(origin))` when a valid loopback/Tauri `Origin` header is present.
pub(crate) fn validate_request_origin(
    headers: &HashMap<String, String>,
) -> Result<Option<String>, &'static str> {
    validate_host_header(headers)?;
    let allowed_origin = validate_origin_header(headers)?;
    validate_sec_fetch_site(headers)?;
    Ok(allowed_origin)
}

pub(crate) fn format_cors_headers(allowed_origin: Option<&str>) -> String {
    match allowed_origin {
        Some(origin) if !origin.is_empty() && !origin.contains('\r') && !origin.contains('\n') => {
            format!("Access-Control-Allow-Origin: {origin}\r\nVary: Origin\r\n")
        }
        _ => String::new(),
    }
}

/// Length-hiding constant-time comparison via SHA-256 digest XOR fold.
pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let ha = Sha256::digest(a);
    let hb = Sha256::digest(b);
    let mut diff: u8 = 0;
    for i in 0..32 {
        diff |= ha[i] ^ hb[i];
    }
    std::hint::black_box(diff) == 0
}

pub(crate) fn verify_local_auth(headers: &HashMap<String, String>, expected_token: &str) -> bool {
    if expected_token.is_empty() {
        return true;
    }
    let expected = expected_token.as_bytes();
    let mut matched = false;

    if let Some(auth) = headers.get("authorization") {
        let trimmed = auth.trim();
        if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("bearer ") {
            let bearer = trimmed[7..].trim();
            matched |= constant_time_eq(bearer.as_bytes(), expected);
        }
    }
    if let Some(key) = headers.get("x-api-key") {
        matched |= constant_time_eq(key.trim().as_bytes(), expected);
    }
    if let Some(key) = headers.get("x-goog-api-key") {
        matched |= constant_time_eq(key.trim().as_bytes(), expected);
    }
    if let Some(key) = headers.get("x-tm-auth") {
        matched |= constant_time_eq(key.trim().as_bytes(), expected);
    }
    matched
}
