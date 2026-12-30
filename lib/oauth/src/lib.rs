//! oauth: OIDC discovery (TTL-cached), Authorization Code + PKCE (S256),
//! ID token verification with constant-time nonce validation, and
//! process-wide synchronized M2M token caching (`client_credentials`,
//! RFC 7523 `jwt-bearer`, and `refresh_token`).
//!
//! Strictly protocol-level: no session persistence, cookies, CSRF tokens, or
//! RBAC policy live here. Never holds a `std::sync::Mutex` across `rt::fetch`
//! or `rt::sleep_ms`; every FFI export wraps execution in `rt::guard`.

#[cfg(test)]
extern crate llm_bytes;
#[cfg(test)]
extern crate llm_memory;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use llm_rt_sys as rt;
use openssl::hash::{hash, Hasher, MessageDigest};
use openssl::memcmp;
use openssl::rand::rand_bytes;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::ffi::c_long;
use std::sync::atomic::{compiler_fence, AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_RESPONSE: usize = 1024 * 1024;
const MAX_CACHE_ENTRIES: usize = 256;
const WAIT_DEADLINE_MS: u64 = 15_000;

#[derive(Debug, Clone, PartialEq, Eq)]
struct OAuthErr {
    code: i32,
    msg: String,
}

impl OAuthErr {
    fn bad(msg: impl Into<String>) -> Self {
        Self { code: 400, msg: msg.into() }
    }

    fn unauth(msg: impl Into<String>) -> Self {
        Self { code: 401, msg: msg.into() }
    }

    fn unavail(msg: impl Into<String>) -> Self {
        Self { code: 503, msg: msg.into() }
    }
}

impl From<llm_jose::Rejection> for OAuthErr {
    fn from(r: llm_jose::Rejection) -> Self {
        Self { code: r.code, msg: r.msg }
    }
}

struct RefreshFlag<'a>(&'a AtomicBool);
impl Drop for RefreshFlag<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn zeroize(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        // SAFETY: `b` is a valid mutable byte in `buf`.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    compiler_fence(Ordering::SeqCst);
}

fn now_s() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn insecure_http_allowed() -> bool {
    std::env::var("OAUTH_ALLOW_INSECURE_HTTP")
        .map(|v| v == "1")
        .unwrap_or(false)
        || std::env::var("JOSE_ALLOW_INSECURE_HTTP")
            .map(|v| v == "1")
            .unwrap_or(false)
}

fn check_no_ctl(s: &str, what: &str) -> Result<(), OAuthErr> {
    if s.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0)) {
        return Err(OAuthErr::bad(format!("{} contains control characters", what)));
    }
    Ok(())
}

fn check_url(url: &str, what: &str) -> Result<(), OAuthErr> {
    if url.is_empty() {
        return Err(OAuthErr::bad(format!("{} must not be empty", what)));
    }
    check_no_ctl(url, what)?;
    if url.starts_with("https://")
        || (insecure_http_allowed() && url.starts_with("http://"))
    {
        Ok(())
    } else {
        Err(OAuthErr::bad(format!("{} must use https: {}", what, url)))
    }
}

fn max_age_s(cache_control: Option<String>) -> u64 {
    let parsed = cache_control.and_then(|cc| {
        cc.split(',').find_map(|d| {
            d.trim()
                .strip_prefix("max-age=")
                .and_then(|v| v.trim().parse::<u64>().ok())
        })
    });
    parsed.unwrap_or(300).clamp(60, 86_400)
}

fn str_arg(v: i64, what: &str) -> Result<String, OAuthErr> {
    rt::arg_string(v).ok_or_else(|| OAuthErr::bad(format!("{} must be a string", what)))
}

fn opt_str_arg(v: i64, what: &str) -> Result<String, OAuthErr> {
    if v == 0 {
        return Ok(String::new());
    }
    str_arg(v, what)
}

fn finish_str(res: Result<String, OAuthErr>) -> c_long {
    match res {
        Ok(s) => {
            rt::clear_error();
            rt::new_string(&s) as c_long
        }
        Err(e) => {
            rt::set_error(e.code, &e.msg);
            0
        }
    }
}

// ------------------------------------------------------------ OIDC Discovery

#[derive(Default, Clone)]
struct CachedDiscovery {
    raw_json: String,
    jwks_uri: String,
    expires_ms: u64,
    stale_until_ms: u64,
}

struct DiscoverySlot {
    issuer: String,
    state: Mutex<Option<CachedDiscovery>>,
    refreshing: AtomicBool,
}

fn discovery_cache() -> &'static Mutex<HashMap<String, Arc<DiscoverySlot>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Arc<DiscoverySlot>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn discovery_slot(issuer: &str) -> Arc<DiscoverySlot> {
    let mut map = discovery_cache().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(slot) = map.get(issuer) {
        return slot.clone();
    }
    if map.len() >= MAX_CACHE_ENTRIES {
        let now = rt::monotonic_ms();
        let victim = map
            .iter()
            .find(|(_, s)| {
                s.state
                    .lock()
                    .ok()
                    .and_then(|st| st.as_ref().map(|d| now >= d.stale_until_ms))
                    .unwrap_or(true)
            })
            .or_else(|| map.iter().next())
            .map(|(k, _)| k.clone());
        if let Some(k) = victim {
            map.remove(&k);
        }
    }
    map.entry(issuer.to_string())
        .or_insert_with(|| {
            Arc::new(DiscoverySlot {
                issuer: issuer.to_string(),
                state: Mutex::new(None),
                refreshing: AtomicBool::new(false),
            })
        })
        .clone()
}

fn parse_discovery_doc(issuer: &str, body: &[u8]) -> Result<(String, String), OAuthErr> {
    let doc: Map<String, Value> = match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(m)) => m,
        _ => return Err(OAuthErr::unavail("OIDC discovery document is not a JSON object")),
    };
    if doc.get("issuer").and_then(Value::as_str) != Some(issuer) {
        return Err(OAuthErr::unavail(format!(
            "OIDC discovery issuer does not match '{}'",
            issuer
        )));
    }
    let jwks_uri = doc
        .get("jwks_uri")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| OAuthErr::unavail("OIDC discovery document missing jwks_uri"))?
        .to_string();
    check_url(&jwks_uri, "jwks_uri").map_err(|e| OAuthErr::unavail(e.msg))?;
    for opt_key in [
        "authorization_endpoint",
        "token_endpoint",
        "end_session_endpoint",
    ] {
        if let Some(v) = doc.get(opt_key) {
            if !v.is_null() {
                let s = v.as_str().ok_or_else(|| {
                    OAuthErr::unavail(format!("OIDC discovery {} must be a string", opt_key))
                })?;
                check_url(s, opt_key).map_err(|e| OAuthErr::unavail(e.msg))?;
            }
        }
    }
    Ok((Value::Object(doc).to_string(), jwks_uri))
}

fn fetch_discovery(issuer: &str) -> Result<(String, String, u64), OAuthErr> {
    let url = format!("{}/.well-known/openid-configuration", issuer.trim_end_matches('/'));
    let mut rq = rt::FetchRequest::new("GET", &url).header("Accept", "application/json");
    rq.timeout_ms = 10_000;
    rq.max_response = MAX_RESPONSE;
    let resp = rt::fetch(&rq)
        .map_err(|e| OAuthErr::unavail(format!("OIDC discovery failed: {}", e)))?;
    if resp.status != 200 {
        return Err(OAuthErr::unavail(format!(
            "OIDC discovery returned HTTP {}",
            resp.status
        )));
    }
    let (raw_json, jwks_uri) = parse_discovery_doc(issuer, &resp.body)?;
    Ok((raw_json, jwks_uri, max_age_s(resp.header("Cache-Control"))))
}

fn discover_doc(issuer: &str) -> Result<(String, String), OAuthErr> {
    check_url(issuer, "issuer")?;
    let slot = discovery_slot(issuer);
    let deadline = rt::monotonic_ms().saturating_add(WAIT_DEADLINE_MS);
    loop {
        let now = rt::monotonic_ms();
        let stale = {
            let st = slot.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(d) = st.as_ref() {
                if now < d.expires_ms {
                    return Ok((d.raw_json.clone(), d.jwks_uri.clone()));
                }
                if now < d.stale_until_ms {
                    Some((d.raw_json.clone(), d.jwks_uri.clone()))
                } else {
                    None
                }
            } else {
                None
            }
        };
        if slot
            .refreshing
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let _flag = RefreshFlag(&slot.refreshing);
            match fetch_discovery(&slot.issuer) {
                Ok((raw_json, jwks_uri, ttl_s)) => {
                    let fetched_at = rt::monotonic_ms();
                    let expires_ms = fetched_at.saturating_add(ttl_s * 1000);
                    let mut st = slot.state.lock().unwrap_or_else(|e| e.into_inner());
                    *st = Some(CachedDiscovery {
                        raw_json: raw_json.clone(),
                        jwks_uri: jwks_uri.clone(),
                        expires_ms,
                        stale_until_ms: expires_ms.saturating_add(3_600_000),
                    });
                    return Ok((raw_json, jwks_uri));
                }
                Err(e) => {
                    if let Some(cached) = stale {
                        eprintln!("oauth: {} (serving stale discovery for {})", e.msg, issuer);
                        return Ok(cached);
                    }
                    return Err(e);
                }
            }
        }
        if let Some(cached) = stale {
            return Ok(cached);
        }
        if rt::monotonic_ms() >= deadline {
            return Err(OAuthErr::unavail("timed out waiting for OIDC discovery"));
        }
        rt::sleep_ms(20);
    }
}

// ------------------------------------------------------------ PKCE & Auth URL

fn is_pkce_verifier_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~')
}

fn generate_pkce_verifier() -> Result<String, OAuthErr> {
    let mut entropy = [0u8; 32];
    rand_bytes(&mut entropy)
        .map_err(|_| OAuthErr { code: 500, msg: "oauth pkce_verifier: RNG failed".to_string() })?;
    let v = URL_SAFE_NO_PAD.encode(entropy);
    zeroize(&mut entropy);
    Ok(v)
}

fn compute_pkce_challenge(verifier: &str) -> Result<String, OAuthErr> {
    let bytes = verifier.as_bytes();
    if !(43..=128).contains(&bytes.len()) || !bytes.iter().all(|&b| is_pkce_verifier_char(b)) {
        return Err(OAuthErr::bad(
            "oauth pkce_challenge: verifier must be 43..=128 RFC 7636 unreserved chars",
        ));
    }
    let digest = hash(MessageDigest::sha256(), bytes).map_err(|_| OAuthErr {
        code: 500,
        msg: "oauth pkce_challenge: sha256 failed".to_string(),
    })?;
    Ok(URL_SAFE_NO_PAD.encode(digest))
}

fn build_authorize_url(
    auth_endpoint: &str,
    client_id: &str,
    redirect_uri: &str,
    scope: &str,
    state: &str,
    nonce: &str,
    code_challenge: &str,
) -> Result<String, OAuthErr> {
    check_url(auth_endpoint, "auth_endpoint")?;
    if client_id.is_empty() || redirect_uri.is_empty() {
        return Err(OAuthErr::bad("authorize_url requires non-empty client_id and redirect_uri"));
    }
    for (label, val) in [
        ("client_id", client_id),
        ("redirect_uri", redirect_uri),
        ("scope", scope),
        ("state", state),
        ("nonce", nonce),
        ("code_challenge", code_challenge),
    ] {
        check_no_ctl(val, label)?;
    }

    let mut out = String::with_capacity(auth_endpoint.len() + 256);
    out.push_str(auth_endpoint);
    if !auth_endpoint.contains('?') {
        out.push('?');
    } else if !auth_endpoint.ends_with('?') && !auth_endpoint.ends_with('&') {
        out.push('&');
    }
    let mut push_param = |first: bool, k: &str, v: &str| {
        if !first {
            out.push('&');
        }
        out.push_str(k);
        out.push('=');
        out.push_str(&rt::util::percent_encode_bytes(v.as_bytes()));
    };
    push_param(true, "response_type", "code");
    push_param(false, "client_id", client_id);
    push_param(false, "redirect_uri", redirect_uri);
    if !scope.is_empty() {
        push_param(false, "scope", scope);
    }
    if !state.is_empty() {
        push_param(false, "state", state);
    }
    if !nonce.is_empty() {
        push_param(false, "nonce", nonce);
    }
    if !code_challenge.is_empty() {
        push_param(false, "code_challenge", code_challenge);
        push_param(false, "code_challenge_method", "S256");
    }
    Ok(out)
}

// ------------------------------------------------------------ Token endpoint POST

fn encode_form_pairs(pairs: &[(&str, &str)]) -> Vec<u8> {
    let mut body = String::new();
    for (i, (k, v)) in pairs.iter().enumerate() {
        if i > 0 {
            body.push('&');
        }
        body.push_str(&rt::util::percent_encode_bytes(k.as_bytes()));
        body.push('=');
        body.push_str(&rt::util::percent_encode_bytes(v.as_bytes()));
    }
    body.into_bytes()
}

fn sanitize_oauth_error(body: &[u8], status: i64) -> String {
    if let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(body) {
        let err = map.get("error").and_then(Value::as_str).unwrap_or("");
        let desc = map
            .get("error_description")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !err.is_empty() {
            let msg = if desc.is_empty() {
                format!("oauth error '{}'", err)
            } else {
                format!("oauth error '{}': {}", err, desc)
            };
            return msg
                .chars()
                .filter(|c| !c.is_control())
                .take(256)
                .collect();
        }
    }
    format!("token endpoint returned HTTP {}", status)
}

fn post_token_endpoint(
    token_endpoint: &str,
    pairs: &[(&str, &str)],
) -> Result<Map<String, Value>, OAuthErr> {
    check_url(token_endpoint, "token_endpoint")?;
    for (k, v) in pairs {
        check_no_ctl(v, k)?;
    }
    let body_bytes = encode_form_pairs(pairs);
    let mut rq = rt::FetchRequest::new("POST", token_endpoint)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Accept", "application/json")
        .header("Cache-Control", "no-store")
        .body(&body_bytes);
    rq.timeout_ms = 10_000;
    rq.max_response = MAX_RESPONSE;
    let resp = rt::fetch(&rq)
        .map_err(|e| OAuthErr::unavail(format!("token endpoint request failed: {}", e)))?;
    if !(200..300).contains(&resp.status) {
        let code = if (400..500).contains(&resp.status) {
            resp.status as i32
        } else {
            503
        };
        return Err(OAuthErr {
            code,
            msg: sanitize_oauth_error(&resp.body, resp.status),
        });
    }
    match serde_json::from_slice::<Value>(&resp.body) {
        Ok(Value::Object(m)) => Ok(m),
        _ => Err(OAuthErr::unavail("token endpoint response is not a JSON object")),
    }
}

struct TokenGrantResult {
    access_token: String,
    expires_in_s: u64,
    refresh_token: Option<String>,
}

fn extract_token_grant(doc: &Map<String, Value>) -> Result<TokenGrantResult, OAuthErr> {
    let access_token = doc
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| OAuthErr::unavail("token response missing access_token"))?
        .to_string();
    let expires_in_s = match doc.get("expires_in") {
        Some(v) => v
            .as_u64()
            .or_else(|| v.as_f64().filter(|f| f.is_finite() && *f >= 0.0).map(|f| f as u64))
            .unwrap_or(300)
            .clamp(0, 86_400),
        None => 300,
    };
    let refresh_token = doc
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Ok(TokenGrantResult { access_token, expires_in_s, refresh_token })
}

// ------------------------------------------------------------ ID token check

fn validate_id_claims(
    claims: &Map<String, Value>,
    audience: &str,
    expected_nonce: &str,
) -> Result<(), OAuthErr> {
    // OIDC Core 1.0 §3.1.3.7 rule 4/5: azp MUST match client_id when aud has multiple items.
    if let Some(Value::Array(auds)) = claims.get("aud") {
        if auds.len() > 1 {
            let azp = claims.get("azp").and_then(Value::as_str).unwrap_or("");
            if azp != audience {
                return Err(OAuthErr::unauth("ID token azp does not match audience"));
            }
        }
    }
    if !expected_nonce.is_empty() {
        let got = claims
            .get("nonce")
            .and_then(Value::as_str)
            .ok_or_else(|| OAuthErr::unauth("ID token has no nonce"))?;
        if got.len() != expected_nonce.len()
            || !memcmp::eq(got.as_bytes(), expected_nonce.as_bytes())
        {
            return Err(OAuthErr::unauth("ID token nonce mismatch"));
        }
    }
    Ok(())
}

// ------------------------------------------------------------ M2M token cache

#[derive(Default, Clone)]
struct CachedToken {
    access_token: String,
    expires_at_ms: u64,
    active_refresh_token: Option<String>,
}

struct TokenSlot {
    state: Mutex<Option<CachedToken>>,
    refreshing: AtomicBool,
}

fn token_cache() -> &'static Mutex<HashMap<[u8; 32], Arc<TokenSlot>>> {
    static CACHE: OnceLock<Mutex<HashMap<[u8; 32], Arc<TokenSlot>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn hash_cache_key(tag: &str, parts: &[&[u8]]) -> Result<[u8; 32], OAuthErr> {
    let mut hasher = Hasher::new(MessageDigest::sha256())
        .map_err(|_| OAuthErr { code: 500, msg: "oauth cache hash init failed".to_string() })?;
    let tbytes = tag.as_bytes();
    hasher
        .update(&(tbytes.len() as u64).to_be_bytes())
        .and_then(|_| hasher.update(tbytes))
        .map_err(|_| OAuthErr { code: 500, msg: "oauth cache hash update failed".to_string() })?;
    for p in parts {
        hasher
            .update(&(p.len() as u64).to_be_bytes())
            .and_then(|_| hasher.update(p))
            .map_err(|_| OAuthErr {
                code: 500,
                msg: "oauth cache hash update failed".to_string(),
            })?;
    }
    let digest = hasher
        .finish()
        .map_err(|_| OAuthErr { code: 500, msg: "oauth cache hash finish failed".to_string() })?;
    let mut key = [0u8; 32];
    key.copy_from_slice(&digest);
    Ok(key)
}

fn token_slot(key: [u8; 32]) -> Arc<TokenSlot> {
    let mut map = token_cache().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(slot) = map.get(&key) {
        return slot.clone();
    }
    if map.len() >= MAX_CACHE_ENTRIES {
        let now = rt::monotonic_ms();
        let victim = map
            .iter()
            .find(|(_, s)| {
                s.state
                    .lock()
                    .ok()
                    .and_then(|st| st.as_ref().map(|t| now >= t.expires_at_ms))
                    .unwrap_or(true)
            })
            .or_else(|| map.iter().next())
            .map(|(k, _)| *k);
        if let Some(k) = victim {
            map.remove(&k);
        }
    }
    map.entry(key)
        .or_insert_with(|| {
            Arc::new(TokenSlot {
                state: Mutex::new(None),
                refreshing: AtomicBool::new(false),
            })
        })
        .clone()
}

fn cached_m2m_token(
    key: [u8; 32],
    fetch_fn: impl Fn(Option<&str>) -> Result<TokenGrantResult, OAuthErr>,
) -> Result<String, OAuthErr> {
    let skew_ms = rt::util::env_u64_max("OAUTH_TOKEN_SKEW_S", 60, 300) * 1000;
    let slot = token_slot(key);
    let deadline = rt::monotonic_ms().saturating_add(WAIT_DEADLINE_MS);
    loop {
        let now = rt::monotonic_ms();
        let active_rt = {
            let st = slot.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(tok) = st.as_ref() {
                if now.saturating_add(skew_ms) < tok.expires_at_ms {
                    return Ok(tok.access_token.clone());
                }
                tok.active_refresh_token.clone()
            } else {
                None
            }
        };
        if slot
            .refreshing
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let _flag = RefreshFlag(&slot.refreshing);
            let grant = fetch_fn(active_rt.as_deref())?;
            let now2 = rt::monotonic_ms();
            let expires_at_ms = now2.saturating_add(grant.expires_in_s.saturating_mul(1000));
            let next_rt = grant.refresh_token.or(active_rt);
            let mut st = slot.state.lock().unwrap_or_else(|e| e.into_inner());
            *st = Some(CachedToken {
                access_token: grant.access_token.clone(),
                expires_at_ms,
                active_refresh_token: next_rt,
            });
            return Ok(grant.access_token);
        }
        if rt::monotonic_ms() >= deadline {
            return Err(OAuthErr::unavail("timed out waiting for OAuth token refresh"));
        }
        rt::sleep_ms(20);
    }
}

// ------------------------------------------------------------ Exports

#[no_mangle]
pub extern "C" fn oauth_discover(issuer_url: i64) -> c_long {
    rt::guard("oauth_discover", 0, || {
        finish_str((|| {
            let issuer = str_arg(issuer_url, "issuer_url")?;
            let (raw, _) = discover_doc(&issuer)?;
            Ok(raw)
        })())
    })
}

#[no_mangle]
pub extern "C" fn oauth_pkce_verifier() -> c_long {
    rt::guard("oauth_pkce_verifier", 0, || {
        finish_str(generate_pkce_verifier())
    })
}

#[no_mangle]
pub extern "C" fn oauth_pkce_challenge(verifier: i64) -> c_long {
    rt::guard("oauth_pkce_challenge", 0, || {
        finish_str((|| {
            let v = str_arg(verifier, "verifier")?;
            compute_pkce_challenge(&v)
        })())
    })
}

#[no_mangle]
pub extern "C" fn oauth_authorize_url(
    auth_endpoint: i64,
    client_id: i64,
    redirect_uri: i64,
    scope: i64,
    state: i64,
    nonce: i64,
    code_challenge: i64,
) -> c_long {
    rt::guard("oauth_authorize_url", 0, || {
        finish_str((|| {
            let ep = str_arg(auth_endpoint, "auth_endpoint")?;
            let cid = str_arg(client_id, "client_id")?;
            let redir = str_arg(redirect_uri, "redirect_uri")?;
            let sc = opt_str_arg(scope, "scope")?;
            let st = opt_str_arg(state, "state")?;
            let nn = opt_str_arg(nonce, "nonce")?;
            let ch = opt_str_arg(code_challenge, "code_challenge")?;
            build_authorize_url(&ep, &cid, &redir, &sc, &st, &nn, &ch)
        })())
    })
}

#[no_mangle]
pub extern "C" fn oauth_exchange_code(
    token_endpoint: i64,
    client_id: i64,
    client_secret: i64,
    code: i64,
    redirect_uri: i64,
    code_verifier: i64,
) -> c_long {
    rt::guard("oauth_exchange_code", 0, || {
        finish_str((|| {
            let ep = str_arg(token_endpoint, "token_endpoint")?;
            let cid = str_arg(client_id, "client_id")?;
            let secret = opt_str_arg(client_secret, "client_secret")?;
            let cd = str_arg(code, "code")?;
            let redir = str_arg(redirect_uri, "redirect_uri")?;
            let verif = opt_str_arg(code_verifier, "code_verifier")?;
            if cid.is_empty() || cd.is_empty() || redir.is_empty() {
                return Err(OAuthErr::bad(
                    "exchange_code requires non-empty client_id, code, and redirect_uri",
                ));
            }
            let mut pairs = vec![
                ("grant_type", "authorization_code"),
                ("code", cd.as_str()),
                ("redirect_uri", redir.as_str()),
                ("client_id", cid.as_str()),
            ];
            if !secret.is_empty() {
                pairs.push(("client_secret", secret.as_str()));
            }
            if !verif.is_empty() {
                pairs.push(("code_verifier", verif.as_str()));
            }
            let doc = post_token_endpoint(&ep, &pairs)?;
            let has_token = doc
                .get("access_token")
                .and_then(Value::as_str)
                .map(|s| !s.is_empty())
                .unwrap_or(false)
                || doc
                    .get("id_token")
                    .and_then(Value::as_str)
                    .map(|s| !s.is_empty())
                    .unwrap_or(false);
            if !has_token {
                return Err(OAuthErr::unavail(
                    "exchange_code response missing access_token or id_token",
                ));
            }
            Ok(Value::Object(doc).to_string())
        })())
    })
}

#[no_mangle]
pub extern "C" fn oauth_verify_id_token(
    id_token: i64,
    issuer: i64,
    audience: i64,
    expected_nonce: i64,
) -> c_long {
    rt::guard("oauth_verify_id_token", 0, || {
        finish_str((|| {
            let tok = str_arg(id_token, "id_token")?;
            let iss = str_arg(issuer, "issuer")?;
            let aud = str_arg(audience, "audience")?;
            let exp_nonce = opt_str_arg(expected_nonce, "expected_nonce")?;
            if tok.is_empty() || iss.is_empty() || aud.is_empty() {
                return Err(OAuthErr::bad(
                    "verify_id_token requires non-empty id_token, issuer, and audience",
                ));
            }
            let (_, jwks_uri) = discover_doc(&iss)?;
            let claims = llm_jose::verify_with(&tok, &jwks_uri, &iss, &aud, &["RS256", "ES256"])?;
            validate_id_claims(&claims, &aud, &exp_nonce)?;
            Ok(Value::Object(claims).to_string())
        })())
    })
}

#[no_mangle]
pub extern "C" fn oauth_client_credentials(
    token_endpoint: i64,
    client_id: i64,
    client_secret: i64,
    scope: i64,
) -> c_long {
    rt::guard("oauth_client_credentials", 0, || {
        finish_str((|| {
            let ep = str_arg(token_endpoint, "token_endpoint")?;
            let cid = str_arg(client_id, "client_id")?;
            let secret = str_arg(client_secret, "client_secret")?;
            let sc = opt_str_arg(scope, "scope")?;
            check_url(&ep, "token_endpoint")?;
            if cid.is_empty() || secret.is_empty() {
                return Err(OAuthErr::bad(
                    "client_credentials requires non-empty client_id and client_secret",
                ));
            }
            check_no_ctl(&cid, "client_id")?;
            check_no_ctl(&secret, "client_secret")?;
            check_no_ctl(&sc, "scope")?;
            let key = hash_cache_key(
                "cc",
                &[ep.as_bytes(), cid.as_bytes(), secret.as_bytes(), sc.as_bytes()],
            )?;
            cached_m2m_token(key, |_| {
                let mut pairs = vec![
                    ("grant_type", "client_credentials"),
                    ("client_id", cid.as_str()),
                    ("client_secret", secret.as_str()),
                ];
                if !sc.is_empty() {
                    pairs.push(("scope", sc.as_str()));
                }
                let doc = post_token_endpoint(&ep, &pairs)?;
                extract_token_grant(&doc)
            })
        })())
    })
}

#[no_mangle]
pub extern "C" fn oauth_jwt_bearer(token_endpoint: i64, assertion: i64) -> c_long {
    rt::guard("oauth_jwt_bearer", 0, || {
        finish_str((|| {
            let ep = str_arg(token_endpoint, "token_endpoint")?;
            let jwt = str_arg(assertion, "assertion")?;
            check_url(&ep, "token_endpoint")?;
            if jwt.is_empty() {
                return Err(OAuthErr::bad("jwt_bearer requires non-empty assertion"));
            }
            check_no_ctl(&jwt, "assertion")?;
            let key = hash_cache_key("jwt_bearer", &[ep.as_bytes(), jwt.as_bytes()])?;
            cached_m2m_token(key, |_| {
                let doc = post_token_endpoint(
                    &ep,
                    &[
                        ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
                        ("assertion", jwt.as_str()),
                    ],
                )?;
                extract_token_grant(&doc)
            })
        })())
    })
}

#[no_mangle]
pub extern "C" fn oauth_jwt_bearer_rs256(
    token_endpoint: i64,
    iss: i64,
    sub: i64,
    scope: i64,
    pem: i64,
    kid: i64,
) -> c_long {
    rt::guard("oauth_jwt_bearer_rs256", 0, || {
        finish_str((|| {
            let ep = str_arg(token_endpoint, "token_endpoint")?;
            let iss_s = str_arg(iss, "iss")?;
            let sub_s = opt_str_arg(sub, "sub")?;
            let sc_s = opt_str_arg(scope, "scope")?;
            let mut pem_bytes = rt::arg_bytes_vec(pem)
                .filter(|b| !b.is_empty())
                .ok_or_else(|| OAuthErr::bad("private key must be a non-empty PEM string"))?;
            let kid_s = opt_str_arg(kid, "kid")?;
            let key_res = (|| {
                check_url(&ep, "token_endpoint")?;
                if iss_s.is_empty() {
                    return Err(OAuthErr::bad("jwt_bearer_rs256 requires non-empty iss"));
                }
                check_no_ctl(&iss_s, "iss")?;
                check_no_ctl(&sub_s, "sub")?;
                check_no_ctl(&sc_s, "scope")?;
                hash_cache_key(
                    "jwt_rs256",
                    &[
                        ep.as_bytes(),
                        iss_s.as_bytes(),
                        sub_s.as_bytes(),
                        sc_s.as_bytes(),
                        &pem_bytes,
                        kid_s.as_bytes(),
                    ],
                )
            })();
            let cache_key = match key_res {
                Ok(k) => k,
                Err(e) => {
                    zeroize(&mut pem_bytes);
                    return Err(e);
                }
            };
            let res = cached_m2m_token(cache_key, |_| {
                let now = now_s();
                let mut claims = Map::new();
                claims.insert("iss".into(), Value::String(iss_s.clone()));
                if !sub_s.is_empty() {
                    claims.insert("sub".into(), Value::String(sub_s.clone()));
                } else {
                    claims.insert("sub".into(), Value::String(iss_s.clone()));
                }
                if !sc_s.is_empty() {
                    claims.insert("scope".into(), Value::String(sc_s.clone()));
                }
                claims.insert("aud".into(), Value::String(ep.clone()));
                claims.insert("iat".into(), serde_json::json!(now));
                claims.insert("exp".into(), serde_json::json!(now + 3600));
                let assertion = llm_jose::sign_rs256(&claims, &pem_bytes, &kid_s)
                    .map_err(OAuthErr::bad)?;
                let doc = post_token_endpoint(
                    &ep,
                    &[
                        ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
                        ("assertion", assertion.as_str()),
                    ],
                )?;
                extract_token_grant(&doc)
            });
            zeroize(&mut pem_bytes);
            res
        })())
    })
}

#[no_mangle]
pub extern "C" fn oauth_refresh_token(
    token_endpoint: i64,
    client_id: i64,
    client_secret: i64,
    refresh_token: i64,
) -> c_long {
    rt::guard("oauth_refresh_token", 0, || {
        finish_str((|| {
            let ep = str_arg(token_endpoint, "token_endpoint")?;
            let cid = str_arg(client_id, "client_id")?;
            let secret = opt_str_arg(client_secret, "client_secret")?;
            let rt_tok = str_arg(refresh_token, "refresh_token")?;
            check_url(&ep, "token_endpoint")?;
            if cid.is_empty() || rt_tok.is_empty() {
                return Err(OAuthErr::bad(
                    "refresh_token requires non-empty client_id and refresh_token",
                ));
            }
            check_no_ctl(&cid, "client_id")?;
            check_no_ctl(&secret, "client_secret")?;
            check_no_ctl(&rt_tok, "refresh_token")?;
            let key = hash_cache_key(
                "rt",
                &[ep.as_bytes(), cid.as_bytes(), secret.as_bytes(), rt_tok.as_bytes()],
            )?;
            cached_m2m_token(key, |active_rt| {
                let tok = active_rt.unwrap_or(rt_tok.as_str());
                let mut pairs = vec![
                    ("grant_type", "refresh_token"),
                    ("refresh_token", tok),
                    ("client_id", cid.as_str()),
                ];
                if !secret.is_empty() {
                    pairs.push(("client_secret", secret.as_str()));
                }
                let doc = post_token_endpoint(&ep, &pairs)?;
                extract_token_grant(&doc)
            })
        })())
    })
}

#[no_mangle]
pub extern "C" fn oauth_cache_clear() -> c_long {
    rt::guard("oauth_cache_clear", 0, || {
        discovery_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        token_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        rt::clear_error();
        1
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_rfc7636_vector_and_validation() {
        // RFC 7636 Appendix B test vector
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let ch = compute_pkce_challenge(verifier).unwrap();
        assert_eq!(ch, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");

        let gen = generate_pkce_verifier().unwrap();
        assert_eq!(gen.len(), 43);
        assert!(gen.bytes().all(is_pkce_verifier_char));
        let gen_ch = compute_pkce_challenge(&gen).unwrap();
        assert_eq!(gen_ch.len(), 43);

        // Too short, too long, and disallowed chars rejected with 400
        assert_eq!(compute_pkce_challenge("short").unwrap_err().code, 400);
        assert_eq!(compute_pkce_challenge(&"a".repeat(129)).unwrap_err().code, 400);
        assert_eq!(compute_pkce_challenge(&format!("{}=", "a".repeat(42))).unwrap_err().code, 400);

        let v_arg = rt::new_string(verifier);
        let out = oauth_pkce_challenge(v_arg);
        assert_ne!(out, 0);
        assert_eq!(rt::arg_string(out as i64).as_deref(), Some("E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"));
        rt::drop_value(v_arg);
        rt::drop_value(out as i64);

        let bad_arg = rt::new_string("too_short");
        assert_eq!(oauth_pkce_challenge(bad_arg), 0);
        assert_eq!(rt::error_code(), 400);
        rt::drop_value(bad_arg);
    }

    #[test]
    fn authorize_url_encoding_and_https_enforcement() {
        let url = build_authorize_url(
            "https://idp.example.com/auth",
            "cli 1",
            "https://app.example.com/cb?a=1&b=2",
            "openid profile email",
            "st+1",
            "nn_1",
            "ch_abc",
        )
        .unwrap();
        assert_eq!(
            url,
            "https://idp.example.com/auth?response_type=code&client_id=cli%201&redirect_uri=https%3A%2F%2Fapp.example.com%2Fcb%3Fa%3D1%26b%3D2&scope=openid%20profile%20email&state=st%2B1&nonce=nn_1&code_challenge=ch_abc&code_challenge_method=S256"
        );

        let with_q = build_authorize_url(
            "https://idp.example.com/auth?tenant=acme",
            "cli",
            "https://app.example.com/cb",
            "",
            "",
            "",
            "",
        )
        .unwrap();
        assert_eq!(
            with_q,
            "https://idp.example.com/auth?tenant=acme&response_type=code&client_id=cli&redirect_uri=https%3A%2F%2Fapp.example.com%2Fcb"
        );

        // CRLF or non-https rejected (assuming OAUTH_ALLOW_INSECURE_HTTP is unset)
        assert_eq!(
            build_authorize_url(
                "https://idp.example.com/auth",
                "cli\r\n",
                "https://app.example.com/cb",
                "",
                "",
                "",
                "",
            )
            .unwrap_err()
            .code,
            400
        );
        if !insecure_http_allowed() {
            assert_eq!(
                build_authorize_url(
                    "http://idp.example.com/auth",
                    "cli",
                    "https://app.example.com/cb",
                    "",
                    "",
                    "",
                    "",
                )
                .unwrap_err()
                .code,
                400
            );
        }
    }

    #[test]
    fn nonce_azp_and_cache_key_rules() {
        let mut claims: Map<String, Value> = serde_json::from_str(
            r#"{"aud":["app-1","other"],"azp":"app-1","nonce":"n-secret-123"}"#,
        )
        .unwrap();
        assert!(validate_id_claims(&claims, "app-1", "n-secret-123").is_ok());
        assert_eq!(
            validate_id_claims(&claims, "app-1", "n-secret-124").unwrap_err().code,
            401
        );
        assert_eq!(
            validate_id_claims(&claims, "app-1", "wrong-len").unwrap_err().code,
            401
        );

        claims.insert("azp".into(), serde_json::json!("other"));
        assert_eq!(
            validate_id_claims(&claims, "app-1", "n-secret-123").unwrap_err().code,
            401
        );

        let mut no_nonce = claims.clone();
        no_nonce.insert("azp".into(), serde_json::json!("app-1"));
        no_nonce.remove("nonce");
        assert!(validate_id_claims(&no_nonce, "app-1", "").is_ok());
        assert_eq!(
            validate_id_claims(&no_nonce, "app-1", "n1").unwrap_err().code,
            401
        );

        let k1 = hash_cache_key("cc", &[b"https://idp/t", b"a", b"b", b"read"]).unwrap();
        let k2 = hash_cache_key("cc", &[b"https://idp/t", b"a", b"b", b"read"]).unwrap();
        let k3 = hash_cache_key("cc", &[b"https://idp/t", b"ab", b"", b"read"]).unwrap();
        assert_eq!(k1, k2);
        assert_ne!(k1, k3, "length-prefixed hash keys must prevent boundary collisions");
        assert_eq!(max_age_s(Some("public, max-age=1200".into())), 1200);
        assert_eq!(max_age_s(Some("max-age=5".into())), 60);
        assert_eq!(max_age_s(None), 300);
    }
}
