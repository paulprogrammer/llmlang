//! store_gcs: Google Cloud Storage backend for the `store` component.
//!
//! URL: `gs://bucket[/prefix][?credentials=/path/key.json]`.
//!
//! All HTTP goes through the C runtime's `llm_fetch`, so transfers run on
//! the task reactor and the calling task parks while they are in flight.
//!
//! Credentials (Application Default Credentials order): the URL's
//! `credentials` key file, then `GOOGLE_APPLICATION_CREDENTIALS`, then the
//! metadata server (`GCE_METADATA_HOST`, default metadata.google.internal).
//! Access tokens are cached per store and refreshed single-flight; no lock
//! is held while a token is fetched.
//!
//! Uploads at or below `STORE_GCS_RESUMABLE_THRESHOLD` (default 8 MiB) use
//! one request; larger ones use a resumable session in
//! `STORE_GCS_CHUNK_BYTES` chunks (default 8 MiB, rounded to 256 KiB), and a
//! failed chunk resumes from the offset GCS reports. After every upload the
//! CRC32C GCS computed is compared with ours; on mismatch the object is
//! deleted and the put fails (MD5 is not available under the FIPS
//! provider, CRC32C is).
//!
//! Testing hooks: `STORE_GCS_ENDPOINT` (default
//! https://storage.googleapis.com), `STORE_GCS_RETRY_BASE_MS` (100).

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use llm_rt_sys as rt;

#[cfg(test)]
extern crate llm_bytes;
#[cfg(test)]
extern crate llm_spool;
#[cfg(test)]
extern crate llm_store;
#[cfg(test)]
extern crate llm_fetch;
#[cfg(test)]
extern crate llm_memory;
use serde_json::{json, Value};
use std::ffi::{c_char, c_int, c_long, c_void, CStr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

extern "C" {
    fn llm_store_register_backend(b: *const Backend);
    fn llm_spool_fd(h: c_long) -> c_int;
    fn llm_spool_size(h: c_long) -> c_long;
}

const SCOPE: &str = "https://www.googleapis.com/auth/devstorage.read_write";

#[derive(Debug)]
struct Fail {
    code: i32,
    msg: String,
}

fn fail<T>(code: i32, msg: impl Into<String>) -> Result<T, Fail> {
    Err(Fail { code, msg: msg.into() })
}

fn env_u64(k: &str, d: u64) -> u64 {
    std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d)
}

fn endpoint() -> String {
    std::env::var("STORE_GCS_ENDPOINT").unwrap_or_else(|_| "https://storage.googleapis.com".into()).trim_end_matches('/').to_string()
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
struct KeyFile {
    client_email: String,
    private_key: String,
    private_key_id: String,
    token_uri: String,
}

#[derive(Clone)]
enum Creds {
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
fn load_key_file(path: &str) -> Result<KeyFile, Fail> {
    static CACHE: OnceLock<Mutex<HashMap<String, KeyFile>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(k) = cache.lock().unwrap().get(path) {
        return Ok(k.clone());
    }
    let k = read_key_file(path)?;
    cache.lock().unwrap().insert(path.to_string(), k.clone());
    Ok(k)
}

fn token_cache(creds: &Creds) -> Arc<TokenCache> {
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

fn now_s() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

struct TokenCache {
    token: Mutex<Option<(String, u64)>>, // (token, expires at monotonic ms)
    refreshing: AtomicBool,
}

struct ResetFlag<'a>(&'a AtomicBool);
impl Drop for ResetFlag<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn form_encode(pairs: &[(&str, &str)]) -> String {
    pairs.iter().map(|(k, v)| format!("{}={}", pct(k, false), pct(v, false))).collect::<Vec<_>>().join("&")
}

fn fetch_token(creds: &Creds) -> Result<(String, u64), Fail> {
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
            let mut rq = rt::FetchRequest::new("GET", &url).header("Metadata-Flavor", "Google");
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

// ------------------------------------------------------------------ store

pub struct Gcs {
    bucket: String,
    prefix: String, // "" or "a/b/" (with trailing slash)
    creds: Creds,
    tokens: Arc<TokenCache>,
}

impl Gcs {
    fn object(&self, key: &str) -> String {
        format!("{}{}", self.prefix, key)
    }

    fn token(&self) -> Result<String, Fail> {
        let deadline = rt::monotonic_ms() + 20_000;
        loop {
            if let Some((t, exp)) = self.tokens.token.lock().unwrap().as_ref() {
                if rt::monotonic_ms() < *exp {
                    return Ok(t.clone());
                }
            }
            if self.tokens.refreshing.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                let _reset = ResetFlag(&self.tokens.refreshing);
                let fresh = fetch_token(&self.creds)?;
                *self.tokens.token.lock().unwrap() = Some(fresh.clone());
                return Ok(fresh.0);
            }
            if rt::monotonic_ms() > deadline {
                return fail(503, "timed out waiting for an access token");
            }
            rt::sleep_ms(10);
        }
    }

    fn invalidate_token(&self) {
        *self.tokens.token.lock().unwrap() = None;
    }

    /// Authorized request with retries on transport errors, 429 and 5xx (and
    /// one token refresh on 401).
    fn call<'a>(&self, build: &dyn Fn(String) -> rt::FetchRequest<'a>) -> Result<rt::FetchResponse, Fail> {
        let mut refreshed = false;
        loop {
            let auth = format!("Bearer {}", self.token()?);
            let resp = with_retry(|| rt::fetch(&build(auth.clone())))?;
            if resp.status == 401 && !refreshed {
                refreshed = true;
                self.invalidate_token();
                continue;
            }
            return Ok(resp);
        }
    }
}

fn retry_base_ms() -> u64 {
    env_u64("STORE_GCS_RETRY_BASE_MS", 100)
}

/// Retries transport failures, 408, 429 and 5xx with exponential backoff.
fn with_retry<F: Fn() -> Result<rt::FetchResponse, String>>(f: F) -> Result<rt::FetchResponse, Fail> {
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

fn status_fail<T>(resp: &rt::FetchResponse, what: &str) -> Result<T, Fail> {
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

pub fn parse_location(location: &str) -> Result<(String, String, Option<String>), String> {
    let (path, query) = match location.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (location, None),
    };
    let (bucket, prefix) = match path.split_once('/') {
        Some((b, p)) => (b, p.trim_matches('/')),
        None => (path, ""),
    };
    let valid = (3..=222).contains(&bucket.len())
        && bucket.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"-_.".contains(&c))
        && bucket.as_bytes()[0].is_ascii_alphanumeric()
        && bucket.as_bytes()[bucket.len() - 1].is_ascii_alphanumeric();
    if !valid {
        return Err(format!("'{}' is not a valid bucket name", bucket));
    }
    if prefix.split('/').any(|s| s == ".." || s == ".") {
        return Err("prefix must not contain '.' or '..' segments".into());
    }
    let mut creds = None;
    for kv in query.unwrap_or("").split('&').filter(|s| !s.is_empty()) {
        match kv.split_once('=') {
            Some(("credentials", v)) => creds = Some(v.to_string()),
            _ => return Err(format!("unknown gs:// option '{}'", kv)),
        }
    }
    let prefix = if prefix.is_empty() { String::new() } else { format!("{}/", prefix) };
    Ok((bucket.to_string(), prefix, creds))
}

fn open(location: &str) -> Result<Gcs, Fail> {
    let (bucket, prefix, cred_path) = parse_location(location).or_else(|e| fail(400, format!("store: {}", e)))?;
    let creds = match cred_path.or_else(|| std::env::var("GOOGLE_APPLICATION_CREDENTIALS").ok().filter(|p| !p.is_empty())) {
        Some(p) => Creds::Key(load_key_file(&p)?),
        None => Creds::Metadata(std::env::var("GCE_METADATA_HOST").unwrap_or_else(|_| "metadata.google.internal".into())),
    };
    let tokens = token_cache(&creds);
    Ok(Gcs { bucket, prefix, creds, tokens })
}

enum Content<'a> {
    Spool { fd: i32, size: i64 },
    Mem(&'a [u8]),
}

impl Content<'_> {
    fn len(&self) -> i64 {
        match self {
            Content::Spool { size, .. } => *size,
            Content::Mem(d) => d.len() as i64,
        }
    }
    fn attach<'r>(&'r self, mut rq: rt::FetchRequest<'r>, off: i64, len: i64) -> rt::FetchRequest<'r> {
        match self {
            Content::Spool { fd, .. } => rq.upload = Some((*fd, off, len)),
            Content::Mem(d) => rq.body = Some(&d[off as usize..(off + len) as usize]),
        }
        rq
    }
}

fn check_crc(g: &Gcs, resp: &rt::FetchResponse, key: &str, expected: &str) -> Result<(), Fail> {
    let got = serde_json::from_slice::<Value>(&resp.body).ok().and_then(|v| v.get("crc32c").and_then(Value::as_str).map(str::to_string));
    if got.as_deref() == Some(expected) {
        return Ok(());
    }
    // Corrupt object: remove it rather than leave bad data under the key.
    let url = format!("{}/storage/v1/b/{}/o/{}", endpoint(), g.bucket, pct(&g.object(key), false));
    let _ = g.call(&|auth| rt::FetchRequest::new("DELETE", &url).header("Authorization", &auth));
    fail(502, format!("integrity check failed for '{}': sent crc32c {}, GCS stored {}", key, expected, got.unwrap_or_else(|| "none".into())))
}

fn put(g: &Gcs, key: &str, content: Content, ctype: &str, crc: u32) -> Result<(), Fail> {
    let expected = crc32c_b64(crc);
    let total = content.len();
    let name = pct(&g.object(key), false);
    let threshold = env_u64("STORE_GCS_RESUMABLE_THRESHOLD", 8 << 20) as i64;
    if total <= threshold {
        let url = format!("{}/upload/storage/v1/b/{}/o?uploadType=media&name={}", endpoint(), g.bucket, name);
        let resp = g.call(&|auth| {
            let rq = rt::FetchRequest::new("POST", &url).header("Authorization", &auth).header("Content-Type", ctype).header("x-goog-hash", &format!("crc32c={}", expected));
            let mut rq = content.attach(rq, 0, total);
            rq.timeout_ms = 120_000;
            rq
        })?;
        if resp.status != 200 && resp.status != 201 {
            return status_fail(&resp, "upload");
        }
        return check_crc(g, &resp, key, &expected);
    }

    // Resumable session.
    let url = format!("{}/upload/storage/v1/b/{}/o?uploadType=resumable&name={}", endpoint(), g.bucket, name);
    let total_s = total.to_string();
    let resp = g.call(&|auth| {
        rt::FetchRequest::new("POST", &url)
            .header("Authorization", &auth)
            .header("X-Upload-Content-Type", ctype)
            .header("X-Upload-Content-Length", &total_s)
            .header("Content-Type", "application/json; charset=UTF-8")
            .body(b"{}")
    })?;
    if resp.status != 200 {
        return status_fail(&resp, "start resumable upload");
    }
    let session = resp.header("Location").ok_or(Fail { code: 502, msg: "resumable upload: no session URI".into() })?;
    let quantum = 256 * 1024;
    let chunk = ((env_u64("STORE_GCS_CHUNK_BYTES", 8 << 20) as i64 / quantum).max(1)) * quantum;
    let mut offset = 0i64;
    let mut failures = 0;
    loop {
        let len = chunk.min(total - offset);
        let range = format!("bytes {}-{}/{}", offset, offset + len - 1, total);
        let auth = format!("Bearer {}", g.token()?);
        let rq = content.attach(rt::FetchRequest::new("PUT", &session).header("Authorization", &auth).header("Content-Range", &range), offset, len);
        let result = rt::fetch(&rq);
        match result {
            Ok(r) if r.status == 200 || r.status == 201 => return check_crc(g, &r, key, &expected),
            Ok(r) if r.status == 308 => {
                offset = committed(&r);
                failures = 0;
                continue;
            }
            Ok(r) if r.status == 404 || r.status == 410 => return status_fail(&r, "resumable upload session expired"),
            Ok(r) if r.status < 500 && r.status != 408 && r.status != 429 => return status_fail(&r, "resumable upload"),
            _ => {}
        }
        // Transient failure: back off, ask GCS how much it has, resume there.
        failures += 1;
        if failures > env_u64("STORE_GCS_RETRIES", 4) as u32 {
            return fail(503, format!("resumable upload of '{}' failed at byte {} after retries", key, offset));
        }
        rt::sleep_ms(retry_base_ms() << (failures - 1).min(6));
        let probe_range = format!("bytes */{}", total);
        let probe = rt::fetch(&rt::FetchRequest::new("PUT", &session).header("Authorization", &auth).header("Content-Range", &probe_range).body(b""));
        match probe {
            Ok(r) if r.status == 200 || r.status == 201 => return check_crc(g, &r, key, &expected),
            Ok(r) if r.status == 308 => offset = committed(&r),
            _ => {} // retry the same chunk
        }
    }
}

/// Next offset from a 308's `Range: bytes=0-N` (no header: nothing stored).
fn committed(r: &rt::FetchResponse) -> i64 {
    r.header("Range")
        .and_then(|v| v.rsplit('-').next().and_then(|n| n.trim().parse::<i64>().ok()))
        .map(|n| n + 1)
        .unwrap_or(0)
}

/// Range read. `offset == -1` is a suffix read (`Range: bytes=-len`). A
/// non-empty `generation` adds `ifGenerationMatch`, so GCS answers 412 when
/// the object has been replaced since the caller's `stat`.
fn get(g: &Gcs, key: &str, offset: i64, len: i64, max: i64, generation: &str) -> Result<Vec<u8>, Fail> {
    let mut url = format!("{}/storage/v1/b/{}/o/{}?alt=media", endpoint(), g.bucket, pct(&g.object(key), false));
    if !generation.is_empty() {
        if !generation.bytes().all(|b| b.is_ascii_digit()) {
            return fail(400, format!("'{}' is not a GCS generation", generation));
        }
        url.push_str(&format!("&ifGenerationMatch={}", generation));
    }
    let range = if offset == -1 {
        Some(format!("bytes=-{}", len))
    } else if offset > 0 || len >= 0 {
        Some(if len >= 0 { format!("bytes={}-{}", offset, offset + len - 1) } else { format!("bytes={}-", offset) })
    } else {
        None
    };
    let mut refreshed = false;
    loop {
        let auth = format!("Bearer {}", g.token()?);
        let mut rq = rt::FetchRequest::new("GET", &url).header("Authorization", &auth);
        if let Some(r) = &range {
            rq = rq.header("Range", r);
        }
        // Room for error bodies (a 404's JSON is larger than a 10-byte
        // range); the caller's limit applies to object data below.
        rq.max_response = (max as usize).max(64 * 1024);
        rq.timeout_ms = 120_000;
        let resp = match with_retry(|| rt::fetch(&rq)) {
            Err(e) if e.msg.contains("exceeds") => return fail(413, format!("object '{}' exceeds {} bytes", key, max)),
            other => other?,
        };
        if resp.status == 401 && !refreshed {
            refreshed = true;
            g.invalidate_token();
            continue;
        }
        if resp.status == 416 {
            return Ok(Vec::new());
        }
        if resp.status == 412 {
            return fail(412, format!("object '{}' changed (expected generation {})", key, generation));
        }
        if resp.status != 200 && resp.status != 206 {
            return status_fail(&resp, &format!("get '{}'", key));
        }
        if resp.body.len() as i64 > max {
            return fail(413, format!("object '{}' exceeds {} bytes", key, max));
        }
        return Ok(resp.body);
    }
}

fn stat(g: &Gcs, key: &str) -> Result<String, Fail> {
    let url = format!("{}/storage/v1/b/{}/o/{}", endpoint(), g.bucket, pct(&g.object(key), false));
    let resp = g.call(&|auth| rt::FetchRequest::new("GET", &url).header("Authorization", &auth))?;
    if resp.status != 200 {
        return status_fail(&resp, &format!("stat '{}'", key));
    }
    let v: Value = serde_json::from_slice(&resp.body).or_else(|_| fail(502, "object metadata is not JSON"))?;
    let size = v.get("size").and_then(|s| s.as_str().and_then(|s| s.parse::<i64>().ok()).or(s.as_i64())).unwrap_or(0);
    Ok(json!({
        "key": key,
        "size": size,
        "content_type": v.get("contentType").and_then(Value::as_str).unwrap_or("application/octet-stream"),
        "crc32c": v.get("crc32c").and_then(Value::as_str).unwrap_or(""),
        "generation": v.get("generation").and_then(|g| g.as_str().map(str::to_string).or(g.as_i64().map(|n| n.to_string()))).unwrap_or_default(),
    })
    .to_string())
}

fn list(g: &Gcs, prefix: &str, token: &str, max: i64) -> Result<String, Fail> {
    let mut url = format!("{}/storage/v1/b/{}/o?prefix={}&maxResults={}", endpoint(), g.bucket, pct(&g.object(prefix), false), max);
    if !token.is_empty() {
        url.push_str(&format!("&pageToken={}", pct(token, false)));
    }
    let resp = g.call(&|auth| rt::FetchRequest::new("GET", &url).header("Authorization", &auth))?;
    if resp.status != 200 {
        return status_fail(&resp, "list");
    }
    let v: Value = serde_json::from_slice(&resp.body).or_else(|_| fail(502, "list response is not JSON"))?;
    let items: Vec<Value> = v
        .get("items")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|o| {
                    let name = o.get("name")?.as_str()?;
                    let key = name.strip_prefix(&g.prefix)?;
                    let size = o.get("size").and_then(|s| s.as_str().and_then(|s| s.parse::<i64>().ok()).or(s.as_i64())).unwrap_or(0);
                    Some(json!({"key": key, "size": size}))
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(json!({"items": items, "next_page_token": v.get("nextPageToken").and_then(Value::as_str).unwrap_or("")}).to_string())
}

fn delete(g: &Gcs, key: &str) -> Result<(), Fail> {
    let url = format!("{}/storage/v1/b/{}/o/{}", endpoint(), g.bucket, pct(&g.object(key), false));
    let resp = g.call(&|auth| rt::FetchRequest::new("DELETE", &url).header("Authorization", &auth))?;
    if resp.status != 204 && resp.status != 200 {
        return status_fail(&resp, &format!("delete '{}'", key));
    }
    Ok(())
}

/// UTC civil date from a Unix time (Howard Hinnant's algorithm).
pub fn utc(ts: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = ts.div_euclid(86_400);
    let secs = ts.rem_euclid(86_400) as u32;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    (y, m, d, secs / 3600, secs / 60 % 60, secs % 60)
}

/// V4 signed URL (GOOG4-RSA-SHA256). Needs a service-account key.
pub fn sign_url(key_file_email: &str, pem: &[u8], host_url: &str, bucket: &str, object: &str, method: &str, expires: i64, now: i64) -> Result<String, String> {
    use openssl::hash::{hash, MessageDigest};
    use openssl::pkey::PKey;
    use openssl::sign::Signer;
    let (y, mo, d, h, mi, s) = utc(now);
    let date = format!("{:04}{:02}{:02}", y, mo, d);
    let stamp = format!("{}T{:02}{:02}{:02}Z", date, h, mi, s);
    let (scheme, host) = host_url.split_once("://").ok_or("bad endpoint")?;
    let scope = format!("{}/auto/storage/goog4_request", date);
    let uri = format!("/{}/{}", bucket, pct(object, true));
    let mut q = vec![
        ("X-Goog-Algorithm".to_string(), "GOOG4-RSA-SHA256".to_string()),
        ("X-Goog-Credential".to_string(), format!("{}/{}", key_file_email, scope)),
        ("X-Goog-Date".to_string(), stamp.clone()),
        ("X-Goog-Expires".to_string(), expires.to_string()),
        ("X-Goog-SignedHeaders".to_string(), "host".to_string()),
    ];
    q.sort();
    let query = q.iter().map(|(k, v)| format!("{}={}", pct(k, false), pct(v, false))).collect::<Vec<_>>().join("&");
    let canonical = format!("{}\n{}\n{}\nhost:{}\n\nhost\nUNSIGNED-PAYLOAD", method, uri, query, host);
    let digest = hash(MessageDigest::sha256(), canonical.as_bytes()).map_err(|e| e.to_string())?;
    let to_sign = format!("GOOG4-RSA-SHA256\n{}\n{}\n{}", stamp, scope, hex(&digest));
    let key = PKey::private_key_from_pem(pem).map_err(|_| "bad private key")?;
    let mut signer = Signer::new(MessageDigest::sha256(), &key).map_err(|e| e.to_string())?;
    signer.update(to_sign.as_bytes()).map_err(|e| e.to_string())?;
    let sig = signer.sign_to_vec().map_err(|e| e.to_string())?;
    Ok(format!("{}://{}{}?{}&X-Goog-Signature={}", scheme, host, uri, query, hex(&sig)))
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{:02x}", x)).collect()
}

// ------------------------------------------------------------------ C vtable

#[repr(C)]
pub struct Backend {
    scheme: *const c_char,
    open: extern "C" fn(*const c_char) -> *mut c_void,
    close: extern "C" fn(*mut c_void),
    put: extern "C" fn(*mut c_void, *const c_char, c_long, *const u8, usize, *const c_char, u32) -> c_int,
    get: extern "C" fn(*mut c_void, *const c_char, c_long, c_long, c_long, *const c_char) -> c_long,
    stat: extern "C" fn(*mut c_void, *const c_char) -> c_long,
    list: extern "C" fn(*mut c_void, *const c_char, *const c_char, c_long) -> c_long,
    del: extern "C" fn(*mut c_void, *const c_char) -> c_int,
    signed_url: Option<extern "C" fn(*mut c_void, *const c_char, *const c_char, c_long) -> c_long>,
}

struct SyncBackend(Backend);
unsafe impl Sync for SyncBackend {}

static BACKEND: SyncBackend = SyncBackend(Backend {
    scheme: b"gs\0".as_ptr() as *const c_char,
    open: c_open,
    close: c_close,
    put: c_put,
    get: c_get,
    stat: c_stat,
    list: c_list,
    del: c_del,
    signed_url: Some(c_signed_url),
});

fn cstr<'a>(p: *const c_char) -> &'a str {
    if p.is_null() {
        ""
    } else {
        unsafe { CStr::from_ptr(p) }.to_str().unwrap_or("")
    }
}

fn store<'a>(ctx: *mut c_void) -> &'a Gcs {
    unsafe { &*(ctx as *const Gcs) }
}

fn report<T>(r: Result<T, Fail>, on_err: T) -> T {
    match r {
        Ok(v) => v,
        Err(e) => {
            rt::set_error(e.code, &e.msg);
            on_err
        }
    }
}

extern "C" fn c_open(location: *const c_char) -> *mut c_void {
    rt::guard("store_gcs open", 0, || report(open(cstr(location)).map(|g| Box::into_raw(Box::new(g)) as i64), 0)) as *mut c_void
}

extern "C" fn c_close(ctx: *mut c_void) {
    if !ctx.is_null() {
        let _ = std::panic::catch_unwind(|| drop(unsafe { Box::from_raw(ctx as *mut Gcs) }));
    }
}

extern "C" fn c_put(ctx: *mut c_void, key: *const c_char, spool: c_long, data: *const u8, len: usize, ctype: *const c_char, crc: u32) -> c_int {
    rt::guard("store_gcs put", -1, || {
        let content = if spool != 0 {
            Content::Spool { fd: unsafe { llm_spool_fd(spool) }, size: unsafe { llm_spool_size(spool) } as i64 }
        } else {
            Content::Mem(if len == 0 { &[] } else { unsafe { std::slice::from_raw_parts(data, len) } })
        };
        report(put(store(ctx), cstr(key), content, cstr(ctype), crc).map(|_| 0), -1)
    }) as c_int
}

extern "C" fn c_get(ctx: *mut c_void, key: *const c_char, offset: c_long, len: c_long, max: c_long, generation: *const c_char) -> c_long {
    rt::guard("store_gcs get", 0, || {
        let gen = if generation.is_null() { "" } else { cstr(generation) };
        report(get(store(ctx), cstr(key), offset as i64, len as i64, max as i64, gen).map(|b| rt::new_bytes(&b)), 0)
    }) as c_long
}

extern "C" fn c_stat(ctx: *mut c_void, key: *const c_char) -> c_long {
    rt::guard("store_gcs stat", 0, || report(stat(store(ctx), cstr(key)).map(|s| rt::new_string(&s)), 0)) as c_long
}

extern "C" fn c_list(ctx: *mut c_void, prefix: *const c_char, token: *const c_char, max: c_long) -> c_long {
    rt::guard("store_gcs list", 0, || report(list(store(ctx), cstr(prefix), cstr(token), max as i64).map(|s| rt::new_string(&s)), 0)) as c_long
}

extern "C" fn c_del(ctx: *mut c_void, key: *const c_char) -> c_int {
    rt::guard("store_gcs delete", -1, || report(delete(store(ctx), cstr(key)).map(|_| 0), -1)) as c_int
}

extern "C" fn c_signed_url(ctx: *mut c_void, key: *const c_char, method: *const c_char, expires: c_long) -> c_long {
    rt::guard("store_gcs signed_url", 0, || {
        let g = store(ctx);
        let r = match &g.creds {
            Creds::Key(k) => sign_url(&k.client_email, k.private_key.as_bytes(), &endpoint(), &g.bucket, &g.object(cstr(key)), cstr(method), expires as i64, now_s())
                .map_err(|e| Fail { code: 500, msg: format!("signed_url: {}", e) }),
            Creds::Metadata(_) => fail(501, "signed URLs need a service-account key (metadata-server credentials cannot sign locally)"),
        };
        report(r.map(|u| rt::new_string(&u)), 0)
    }) as c_long
}

/// Called from the generated component constructor (manifest `init`).
#[no_mangle]
pub extern "C" fn store_gcs_register() {
    unsafe { llm_store_register_backend(&BACKEND.0) }
}

/// `I store_gcs enabled`: importing anything links the backend.
#[no_mangle]
pub extern "C" fn store_gcs_enabled() -> i64 {
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locations() {
        assert_eq!(parse_location("acme-invoices/2026/q4").unwrap(), ("acme-invoices".into(), "2026/q4/".into(), None));
        assert_eq!(parse_location("acme-invoices").unwrap().1, "");
        assert_eq!(parse_location("b-1?credentials=/k.json").unwrap().2.as_deref(), Some("/k.json"));
        assert!(parse_location("Acme").is_err());
        assert!(parse_location("ab").is_err());
        assert!(parse_location("acme/../x").is_err());
        assert!(parse_location("acme?token=x").is_err());
    }

    #[test]
    fn encoding_and_dates() {
        assert_eq!(pct("invoices/2026/INV 4417+α.pdf", false), "invoices%2F2026%2FINV%204417%2B%CE%B1.pdf");
        assert_eq!(pct("a/b c", true), "a/b%20c");
        assert_eq!(utc(0), (1970, 1, 1, 0, 0, 0));
        assert_eq!(utc(1_765_843_200), (2025, 12, 16, 0, 0, 0));
        assert_eq!(utc(951_782_400), (2000, 2, 29, 0, 0, 0));
        // CRC32C("123456789") = 0xE3069283
        assert_eq!(crc32c_b64(0xE306_9283), "4waSgw==");
    }
}
