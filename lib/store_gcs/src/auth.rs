use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use llm_rt_sys as rt;
use llm_rt_sys::util::env_u64;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const SCOPE: &str = "https://www.googleapis.com/auth/devstorage.read_write";

#[derive(Debug)]
pub(crate) struct Fail {
    pub code: i32,
    pub msg: String,
}

pub(crate) fn fail<T>(code: i32, msg: impl Into<String>) -> Result<T, Fail> {
    Err(Fail { code, msg: msg.into() })
}

pub(crate) fn endpoint() -> String {
    std::env::var("STORE_GCS_ENDPOINT")
        .unwrap_or_else(|_| "https://storage.googleapis.com".into())
        .trim_end_matches('/')
        .to_string()
}

/// Percent-encodes everything except RFC 3986 unreserved characters (and
/// '/' when `keep_slash`).
pub fn pct(s: &str, keep_slash: bool) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(b as char),
            b'/' if keep_slash => out.push('/'),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

pub fn crc32c_b64(crc: u32) -> String {
    STANDARD.encode(crc.to_be_bytes())
}

// ------------------------------------------------------------------ credentials

#[derive(Clone, PartialEq)]
pub(crate) struct KeyFile {
    pub client_email: String,
    pub private_key: String,
    pub private_key_id: String,
    pub token_uri: String,
}

#[derive(Clone)]
pub(crate) enum Creds {
    Key(KeyFile),
    Metadata(String), // metadata host
}

impl Creds {
    fn identity(&self) -> String {
        match self {
            Creds::Key(k) => format!("key:{}:{}", k.client_email, k.private_key_id),
            Creds::Metadata(h) => format!("metadata:{}", h),
        }
    }
}

/// Parsed key files, by path. Programs open a store per request (llmlang has
/// no globals), so neither the key file nor the token may be per handle.
pub(crate) fn load_key_file(path: &str) -> Result<KeyFile, Fail> {
    static CACHE: OnceLock<Mutex<HashMap<String, KeyFile>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(k) = cache.lock().unwrap().get(path) {
        return Ok(k.clone());
    }
    let k = read_key_file(path)?;
    cache.lock().unwrap().insert(path.to_string(), k.clone());
    Ok(k)
}

pub(crate) fn token_cache(creds: &Creds) -> Arc<TokenCache> {
    static CACHES: OnceLock<Mutex<HashMap<String, Arc<TokenCache>>>> = OnceLock::new();
    CACHES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap()
        .entry(creds.identity())
        .or_insert_with(|| Arc::new(TokenCache { token: Mutex::new(None), refreshing: AtomicBool::new(false) }))
        .clone()
}

fn read_key_file(path: &str) -> Result<KeyFile, Fail> {
    let text = std::fs::read_to_string(path).or_else(|e| fail(500, format!("cannot read credentials {}: {}", path, e)))?;
    let v: Value = serde_json::from_str(&text).or_else(|_| fail(500, format!("credentials {} are not JSON", path)))?;
    if v.get("type").and_then(Value::as_str) != Some("service_account") {
        return fail(500, format!("credentials {} are not a service-account key", path));
    }
    let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    Ok(KeyFile {
        client_email: s("client_email").ok_or(Fail { code: 500, msg: "key file has no client_email".into() })?,
        private_key: s("private_key").ok_or(Fail { code: 500, msg: "key file has no private_key".into() })?,
        private_key_id: s("private_key_id").unwrap_or_default(),
        token_uri: s("token_uri").unwrap_or_else(|| "https://oauth2.googleapis.com/token".into()),
    })
}

pub(crate) fn now_s() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

pub(crate) struct TokenCache {
    pub token: Mutex<Option<(String, u64)>>, // (token, expires at monotonic ms)
    pub refreshing: AtomicBool,
}

pub(crate) struct ResetFlag<'a>(pub &'a AtomicBool);
impl Drop for ResetFlag<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn form_encode(pairs: &[(&str, &str)]) -> String {
    pairs.iter().map(|(k, v)| format!("{}={}", pct(k, false), pct(v, false))).collect::<Vec<_>>().join("&")
}

pub(crate) fn fetch_token(creds: &Creds) -> Result<(String, u64), Fail> {
    let resp = match creds {
        Creds::Key(k) => {
            let iat = now_s();
            let claims = json!({"iss": k.client_email, "scope": SCOPE, "aud": k.token_uri, "iat": iat, "exp": iat + 3600});
            let assertion = llm_jose::sign_rs256(claims.as_object().unwrap(), k.private_key.as_bytes(), &k.private_key_id)
                .or_else(|e| fail(500, format!("cannot sign token request: {}", e)))?;
            let body = form_encode(&[("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"), ("assertion", &assertion)]);
            let rq = rt::FetchRequest::new("POST", &k.token_uri)
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body(body.as_bytes());
            with_retry(|| rt::fetch(&rq))?
        }
        Creds::Metadata(host) => {
            let url = format!("http://{}/computeMetadata/v1/instance/service-accounts/default/token", host);
            let mut rq = rt::FetchRequest::new("GET", &url)
                .header("Metadata-Flavor", "Google")
                .allow_private(true);
            rq.timeout_ms = 5_000;
            with_retry(|| rt::fetch(&rq))?
        }
    };
    if resp.status != 200 {
        return fail(if resp.status == 400 || resp.status == 401 { 403 } else { 503 }, format!("token endpoint returned HTTP {}: {}", resp.status, String::from_utf8_lossy(&resp.body).chars().take(200).collect::<String>()));
    }
    let v: Value = serde_json::from_slice(&resp.body).or_else(|_| fail(503, "token response is not JSON"))?;
    let token = v.get("access_token").and_then(Value::as_str).ok_or(Fail { code: 503, msg: "token response has no access_token".into() })?;
    let ttl = v.get("expires_in").and_then(Value::as_u64).unwrap_or(3600);
    // Refresh a minute early so a token never expires mid-request.
    Ok((token.to_string(), rt::monotonic_ms() + ttl.saturating_sub(60).max(1) * 1000))
}

pub(crate) fn retry_base_ms() -> u64 {
    env_u64("STORE_GCS_RETRY_BASE_MS", 100)
}

/// Retries transport failures, 408, 429 and 5xx with exponential backoff.
pub(crate) fn with_retry<F: Fn() -> Result<rt::FetchResponse, String>>(f: F) -> Result<rt::FetchResponse, Fail> {
    let attempts = env_u64("STORE_GCS_RETRIES", 4).max(1);
    let mut last = String::new();
    for i in 0..attempts {
        if i > 0 {
            rt::sleep_ms(retry_base_ms() << (i - 1).min(6));
        }
        match f() {
            Ok(r) if r.status == 408 || r.status == 429 || r.status >= 500 => last = format!("HTTP {}", r.status),
            Ok(r) => return Ok(r),
            Err(e) => last = e,
        }
    }
    fail(503, format!("GCS unavailable after {} attempts ({})", attempts, last))
}

pub(crate) fn status_fail<T>(resp: &rt::FetchResponse, what: &str) -> Result<T, Fail> {
    let detail = serde_json::from_slice::<Value>(&resp.body)
        .ok()
        .and_then(|v| v.pointer("/error/message").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_default();
    let code = match resp.status {
        404 => 404,
        401 | 403 => 403,
        409 | 412 => 409,
        400 => 400,
        _ => 502,
    };
    fail(code, format!("{}: GCS returned HTTP {} {}", what, resp.status, detail).trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoding_and_crc32c() {
        assert_eq!(pct("invoices/2026/INV 4417+α.pdf", false), "invoices%2F2026%2FINV%204417%2B%CE%B1.pdf");
        assert_eq!(pct("a/b c", true), "a/b%20c");
        // CRC32C("123456789") = 0xE3069283
        assert_eq!(crc32c_b64(0xE306_9283), "4waSgw==");
    }
}
