use llm_rt_sys as rt;
use llm_rt_sys::util::env_u64;
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use crate::auth::{
    crc32c_b64, endpoint, fail, fetch_token, load_key_file, pct, retry_base_ms, status_fail,
    token_cache, with_retry, Creds, Fail, ResetFlag, TokenCache,
};

// ------------------------------------------------------------------ store

pub struct Gcs {
    pub(crate) bucket: String,
    pub(crate) prefix: String, // "" or "a/b/" (with trailing slash)
    pub(crate) creds: Creds,
    pub(crate) tokens: Arc<TokenCache>,
}

impl Gcs {
    pub(crate) fn object(&self, key: &str) -> String {
        format!("{}{}", self.prefix, key)
    }

    pub(crate) fn token(&self) -> Result<String, Fail> {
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

    pub(crate) fn invalidate_token(&self) {
        *self.tokens.token.lock().unwrap() = None;
    }

    /// Authorized request with retries on transport errors, 429 and 5xx (and
    /// one token refresh on 401).
    pub(crate) fn call<'a>(&self, build: &dyn Fn(String) -> rt::FetchRequest<'a>) -> Result<rt::FetchResponse, Fail> {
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

pub(crate) fn open(location: &str) -> Result<Gcs, Fail> {
    let (bucket, prefix, cred_path) = parse_location(location).or_else(|e| fail(400, format!("store: {}", e)))?;
    let creds = match cred_path.or_else(|| std::env::var("GOOGLE_APPLICATION_CREDENTIALS").ok().filter(|p| !p.is_empty())) {
        Some(p) => Creds::Key(load_key_file(&p)?),
        None => Creds::Metadata(std::env::var("GCE_METADATA_HOST").unwrap_or_else(|_| "metadata.google.internal".into())),
    };
    let tokens = token_cache(&creds);
    Ok(Gcs { bucket, prefix, creds, tokens })
}

pub(crate) enum Content<'a> {
    Spool { file: std::fs::File, size: i64 },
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
            Content::Spool { file, .. } => {
                rq.upload = Some(rt::UploadRange {
                    file,
                    offset: off.max(0) as u64,
                    len: len.max(0) as u64,
                });
            }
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

pub(crate) fn validate_session_uri(session: &str, ep: &str) -> bool {
    if session.is_empty()
        || session
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7f)
    {
        return false;
    }
    let ep = ep.trim_end_matches('/');
    let Some((ep_scheme, ep_rest)) = ep.split_once("://") else {
        return false;
    };
    let Some((sess_scheme, sess_rest)) = session.split_once("://") else {
        return false;
    };
    if !sess_scheme.eq_ignore_ascii_case(ep_scheme) {
        return false;
    }
    let ep_auth_end = ep_rest.find(['/', '?', '#']).unwrap_or(ep_rest.len());
    let sess_auth_end = sess_rest.find(['/', '?', '#']).unwrap_or(sess_rest.len());
    let ep_auth = &ep_rest[..ep_auth_end];
    let sess_auth = &sess_rest[..sess_auth_end];
    if ep_auth.is_empty() || !sess_auth.eq_ignore_ascii_case(ep_auth) {
        return false;
    }
    let ep_path = &ep_rest[ep_auth_end..];
    if ep_path.is_empty() {
        return true;
    }
    let sess_tail = &sess_rest[sess_auth_end..];
    sess_tail.starts_with(ep_path)
        && matches!(
            sess_tail.as_bytes().get(ep_path.len()).copied(),
            None | Some(b'/') | Some(b'?')
        )
}

pub(crate) fn put(g: &Gcs, key: &str, content: Content, ctype: &str, crc: u32) -> Result<(), Fail> {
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
    if !validate_session_uri(&session, &endpoint()) {
        return fail(502, "resumable upload: session URI origin mismatch");
    }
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
pub(crate) fn get(g: &Gcs, key: &str, offset: i64, len: i64, max: i64, generation: &str) -> Result<Vec<u8>, Fail> {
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

pub(crate) fn stat(g: &Gcs, key: &str) -> Result<String, Fail> {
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

pub(crate) fn list(g: &Gcs, prefix: &str, token: &str, max: i64) -> Result<String, Fail> {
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

pub(crate) fn delete(g: &Gcs, key: &str) -> Result<(), Fail> {
    let url = format!("{}/storage/v1/b/{}/o/{}", endpoint(), g.bucket, pct(&g.object(key), false));
    let resp = g.call(&|auth| rt::FetchRequest::new("DELETE", &url).header("Authorization", &auth))?;
    if resp.status != 204 && resp.status != 200 {
        return status_fail(&resp, &format!("delete '{}'", key));
    }
    Ok(())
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
    fn committed_range_header_parsing() {
        let empty = rt::FetchResponse::new(308, Vec::new(), String::new());
        assert_eq!(committed(&empty), 0);
        let partial = rt::FetchResponse::new(308, Vec::new(), "Range: bytes=0-4095\r\n".into());
        assert_eq!(committed(&partial), 4096);
    }

    #[test]
    fn validates_resumable_session_origin() {
        let ep = "https://storage.googleapis.com";
        assert!(validate_session_uri(
            "https://storage.googleapis.com/upload/storage/v1/b/bkt/o?uploadType=resumable&upload_id=abc",
            ep
        ));
        assert!(!validate_session_uri("https://evil.example.com/upload", ep));
        assert!(!validate_session_uri("https://storage.googleapis.com.evil.com/upload", ep));
        assert!(!validate_session_uri("http://storage.googleapis.com/upload", ep));
        assert!(!validate_session_uri("https://storage.googleapis.com/upload\r\nX-Hdr: 1", ep));
    }
}
