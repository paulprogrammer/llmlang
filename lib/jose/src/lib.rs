//! jose: JWT verification for Google IAP and OIDC issuers, and RS256 signing.
//!
//! llmlang interface (`jose.llmi`); every function returns 0 on failure and
//! sets the per-task last error (`I err code`, `I err msg`):
//!
//! - `verify_iap token audience`: ES256 token from the
//!   `x-goog-iap-jwt-assertion` header. Issuer `https://cloud.google.com/iap`,
//!   keys from Google's IAP JWK endpoint. Returns the claims as JSON.
//! - `verify token issuer audience`: OIDC. Discovers `jwks_uri` from
//!   `<issuer>/.well-known/openid-configuration`.
//! - `verify_jwks token jwks_url issuer audience`: explicit key URL.
//! - `sign_rs256 claims_json private_key_pem kid`: compact JWS.
//! - `claim claims_json name`: one claim as a string ("" when absent).
//!
//! Policy: only ES256 and RS256; `kid` required; the key must match the
//! token's algorithm (EC P-256 for ES256, RSA >= 2048 bits for RS256);
//! exact `iss`; `aud` must contain the audience; `exp` required; `nbf` and
//! `iat` honored; clock skew `JOSE_CLOCK_SKEW_S` (default 60, max 300).
//! Error codes: 401 token rejected, 503 key source unavailable, 400 bad
//! arguments.

mod keys;
#[cfg(feature = "legacy-jwt")]
mod legacy;

#[cfg(test)]
extern crate llm_bytes;
#[cfg(test)]
extern crate llm_memory;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use keys::JwkSet;
use llm_rt_sys as rt;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_TOKEN: usize = 16 * 1024;
const MAX_KEYSET: usize = 1024 * 1024;
const DEFAULT_IAP_JWKS: &str = "https://www.gstatic.com/iap/verify/public_key-jwk";
const DEFAULT_IAP_ISSUER: &str = "https://cloud.google.com/iap";

#[derive(Debug)]
pub struct Rejection {
    pub code: i32,
    pub msg: String,
}

fn reject(msg: impl Into<String>) -> Rejection {
    Rejection { code: 401, msg: msg.into() }
}

fn unavailable(msg: impl Into<String>) -> Rejection {
    Rejection { code: 503, msg: msg.into() }
}

fn now_s() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn insecure_http_allowed() -> bool {
    std::env::var("JOSE_ALLOW_INSECURE_HTTP").map(|v| v == "1").unwrap_or(false)
}

fn check_url(url: &str, what: &str) -> Result<(), Rejection> {
    if url.starts_with("https://") || (insecure_http_allowed() && url.starts_with("http://")) {
        Ok(())
    } else {
        Err(unavailable(format!("{} must use https: {}", what, url)))
    }
}

// ------------------------------------------------------------------ key cache

#[derive(Default)]
struct CacheState {
    keys: Option<Arc<JwkSet>>,
    expires_ms: u64,
    last_fetch_ms: u64,
    stale_until_ms: u64,
}

struct KeySource {
    url: String,
    state: Mutex<CacheState>,
    refreshing: AtomicBool,
}

struct RefreshFlag<'a>(&'a AtomicBool);
impl Drop for RefreshFlag<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn sources() -> &'static Mutex<HashMap<String, Arc<KeySource>>> {
    static S: OnceLock<Mutex<HashMap<String, Arc<KeySource>>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashMap::new()))
}

const MAX_CACHE_ENTRIES: usize = 256;

fn source_for(url: &str) -> Arc<KeySource> {
    let mut map = sources().lock().unwrap();
    if let Some(existing) = map.get(url) {
        return existing.clone();
    }
    if map.len() >= MAX_CACHE_ENTRIES {
        let now = rt::monotonic_ms();
        let evict_key = map
            .iter()
            .find(|(_, src)| {
                src.state
                    .lock()
                    .map(|st| st.keys.is_none() || now >= st.stale_until_ms)
                    .unwrap_or(false)
            })
            .or_else(|| map.iter().next())
            .map(|(k, _)| k.clone());
        if let Some(k) = evict_key {
            map.remove(&k);
        }
    }
    map.entry(url.to_string())
        .or_insert_with(|| {
            Arc::new(KeySource { url: url.to_string(), state: Mutex::new(CacheState::default()), refreshing: AtomicBool::new(false) })
        })
        .clone()
}

fn max_age_s(cache_control: Option<String>) -> u64 {
    let parsed = cache_control.and_then(|cc| {
        cc.split(',').find_map(|d| d.trim().strip_prefix("max-age=").and_then(|v| v.trim().parse::<u64>().ok()))
    });
    parsed.unwrap_or(300).clamp(60, 86_400)
}

fn fetch_keyset(url: &str) -> Result<(JwkSet, u64), Rejection> {
    let mut rq = rt::FetchRequest::new("GET", url).header("Accept", "application/json");
    rq.timeout_ms = 10_000;
    rq.max_response = MAX_KEYSET;
    let resp = rt::fetch(&rq).map_err(|e| unavailable(format!("JWKS fetch failed: {}", e)))?;
    if resp.status != 200 {
        return Err(unavailable(format!("JWKS fetch returned HTTP {}", resp.status)));
    }
    let set = JwkSet::parse(&resp.body).map_err(|e| unavailable(format!("JWKS is not a valid key set: {}", e)))?;
    Ok((set, max_age_s(resp.header("Cache-Control"))))
}

/// Returns the key set for `src`, refreshing when it is expired or does not
/// contain `kid`. No lock is held while fetching: the fetch parks the task,
/// and a sibling task on the same carrier must still be able to read.
fn keys_for(src: &KeySource, kid: &str) -> Result<Arc<JwkSet>, Rejection> {
    let min_refresh_ms = rt::util::env_u64_max("JOSE_JWKS_MIN_REFRESH_S", 30, 3600) * 1000;
    let deadline = rt::monotonic_ms() + 15_000;
    loop {
        let now = rt::monotonic_ms();
        let (cached, need_refresh) = {
            let st = src.state.lock().unwrap();
            match &st.keys {
                Some(keys) => {
                    let has_kid = keys.has(kid);
                    let fresh = now < st.expires_ms;
                    let may_refetch = now.saturating_sub(st.last_fetch_ms) >= min_refresh_ms;
                    if has_kid && fresh {
                        return Ok(keys.clone());
                    }
                    let usable = has_kid && now < st.stale_until_ms;
                    (if usable { Some(keys.clone()) } else { None }, !fresh || (!has_kid && may_refetch))
                }
                None => (None, true),
            }
        };
        if !need_refresh {
            // Fresh set without this kid, refetched too recently to retry.
            return Err(reject(format!("unknown signing key id '{}'", kid)));
        }
        if src.refreshing.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            let _flag = RefreshFlag(&src.refreshing);
            let result = fetch_keyset(&src.url);
            let now = rt::monotonic_ms();
            let mut st = src.state.lock().unwrap();
            st.last_fetch_ms = now;
            match result {
                Ok((set, ttl_s)) => {
                    let set = Arc::new(set);
                    st.keys = Some(set.clone());
                    st.expires_ms = now + ttl_s * 1000;
                    // Fail-static: keep using these keys for a while if the
                    // endpoint later goes down.
                    st.stale_until_ms = st.expires_ms + 3_600_000;
                    drop(st);
                    if !set.has(kid) {
                        return Err(reject(format!("unknown signing key id '{}'", kid)));
                    }
                    return Ok(set);
                }
                Err(e) => {
                    drop(st);
                    if let Some(keys) = cached {
                        eprintln!("jose: {} (serving cached keys from {})", e.msg, src.url);
                        return Ok(keys);
                    }
                    return Err(e);
                }
            }
        }
        // Another task is refreshing. Use usable cached keys, else wait.
        if let Some(keys) = cached {
            return Ok(keys);
        }
        if rt::monotonic_ms() > deadline {
            return Err(unavailable("timed out waiting for JWKS refresh"));
        }
        rt::sleep_ms(20);
    }
}

// ------------------------------------------------------------------ OIDC discovery

fn discovery() -> &'static Mutex<HashMap<String, (String, u64)>> {
    static D: OnceLock<Mutex<HashMap<String, (String, u64)>>> = OnceLock::new();
    D.get_or_init(|| Mutex::new(HashMap::new()))
}

fn jwks_uri_for(issuer: &str) -> Result<String, Rejection> {
    check_url(issuer, "issuer")?;
    let now = rt::monotonic_ms();
    if let Some((uri, exp)) = discovery().lock().unwrap().get(issuer) {
        if now < *exp {
            return Ok(uri.clone());
        }
    }
    let url = format!("{}/.well-known/openid-configuration", issuer.trim_end_matches('/'));
    let mut rq = rt::FetchRequest::new("GET", &url).header("Accept", "application/json");
    rq.timeout_ms = 10_000;
    rq.max_response = MAX_KEYSET;
    let resp = rt::fetch(&rq).map_err(|e| unavailable(format!("OIDC discovery failed: {}", e)))?;
    if resp.status != 200 {
        return Err(unavailable(format!("OIDC discovery returned HTTP {}", resp.status)));
    }
    let doc: Value = serde_json::from_slice(&resp.body).map_err(|_| unavailable("OIDC discovery document is not JSON"))?;
    // OpenID Connect Discovery 1.0 section 4.3: the issuer must match exactly.
    if doc.get("issuer").and_then(Value::as_str) != Some(issuer) {
        return Err(unavailable(format!("discovery document issuer does not match '{}'", issuer)));
    }
    let uri = doc
        .get("jwks_uri")
        .and_then(Value::as_str)
        .ok_or_else(|| unavailable("discovery document has no jwks_uri"))?
        .to_string();
    check_url(&uri, "jwks_uri")?;
    let ttl = max_age_s(resp.header("Cache-Control")) * 1000;
    {
        let mut disc = discovery().lock().unwrap();
        let now2 = rt::monotonic_ms();
        disc.retain(|_, (_, exp)| now2 < *exp);
        if !disc.contains_key(issuer) && disc.len() >= MAX_CACHE_ENTRIES {
            if let Some(oldest) = disc.iter().min_by_key(|(_, (_, exp))| *exp).map(|(k, _)| k.clone()) {
                disc.remove(&oldest);
            }
        }
        disc.insert(issuer.to_string(), (uri.clone(), now.saturating_add(ttl)));
    }
    Ok(uri)
}

// ------------------------------------------------------------------ verification

fn b64_json(seg: &str, what: &str) -> Result<Map<String, Value>, Rejection> {
    let raw = URL_SAFE_NO_PAD.decode(seg).map_err(|_| reject(format!("{} is not base64url", what)))?;
    match serde_json::from_slice::<Value>(&raw) {
        Ok(Value::Object(m)) => Ok(m),
        _ => Err(reject(format!("{} is not a JSON object", what))),
    }
}

/// Verifies a compact JWS against the keys at `jwks_url` and validates the
/// standard claims. Returns the claims object.
pub fn verify_with(token: &str, jwks_url: &str, issuer: &str, audience: &str, algs: &[&str]) -> Result<Map<String, Value>, Rejection> {
    if token.is_empty() {
        return Err(reject("missing token"));
    }
    if token.len() > MAX_TOKEN {
        return Err(reject("token too large"));
    }
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return Err(reject("token is not a compact JWS"));
    }
    let header = b64_json(parts[0], "token header")?;
    let alg = header.get("alg").and_then(Value::as_str).unwrap_or("");
    if !algs.contains(&alg) {
        return Err(reject(format!("algorithm '{}' not accepted (allowed: {})", alg, algs.join(", "))));
    }
    if header.contains_key("crit") {
        return Err(reject("critical header extensions are not supported"));
    }
    let kid = header.get("kid").and_then(Value::as_str).ok_or_else(|| reject("token has no kid"))?;
    check_url(jwks_url, "JWKS URL")?;
    let keys = keys_for(&source_for(jwks_url), kid)?;
    let candidates: Vec<&keys::Jwk> = keys.get(kid).into_iter().filter(|k| k.usable_for(alg)).collect();
    if candidates.is_empty() {
        return Err(reject(format!("key '{}' is not usable for {}", kid, alg)));
    }
    let sig = URL_SAFE_NO_PAD.decode(parts[2]).map_err(|_| reject("signature is not base64url"))?;
    let input = &token.as_bytes()[..parts[0].len() + 1 + parts[1].len()];
    if !candidates.iter().any(|k| keys::verify(k, alg, input, &sig)) {
        return Err(reject("signature verification failed"));
    }
    let claims = b64_json(parts[1], "token payload")?;
    validate_claims(&claims, issuer, audience)?;
    Ok(claims)
}

fn num_claim(claims: &Map<String, Value>, name: &str) -> Result<Option<i64>, Rejection> {
    match claims.get(name) {
        None => Ok(None),
        Some(v) => v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)).map(Some).ok_or_else(|| reject(format!("'{}' is not a number", name))),
    }
}

pub fn validate_claims(claims: &Map<String, Value>, issuer: &str, audience: &str) -> Result<(), Rejection> {
    let skew = rt::util::env_u64_max("JOSE_CLOCK_SKEW_S", 60, 300) as i64;
    let now = now_s();
    match claims.get("iss").and_then(Value::as_str) {
        Some(iss) if iss == issuer => {}
        Some(iss) => return Err(reject(format!("issuer '{}' is not '{}'", iss, issuer))),
        None => return Err(reject("token has no issuer")),
    }
    let aud_ok = match claims.get("aud") {
        Some(Value::String(a)) => a == audience,
        Some(Value::Array(list)) => list.iter().any(|a| a.as_str() == Some(audience)),
        _ => false,
    };
    if !aud_ok {
        return Err(reject(format!("audience does not include '{}'", audience)));
    }
    let exp = num_claim(claims, "exp")?.ok_or_else(|| reject("token has no expiry"))?;
    if now > exp.saturating_add(skew) {
        return Err(reject("token expired"));
    }
    if let Some(nbf) = num_claim(claims, "nbf")? {
        if now.saturating_add(skew) < nbf {
            return Err(reject("token not yet valid"));
        }
    }
    if let Some(iat) = num_claim(claims, "iat")? {
        if now.saturating_add(skew) < iat {
            return Err(reject("token issued in the future"));
        }
    }
    if claims.get("sub").and_then(Value::as_str).map(str::is_empty).unwrap_or(true) {
        return Err(reject("token has no subject"));
    }
    Ok(())
}

/// Signs `claims` with an RSA private key (PEM, PKCS#8 or PKCS#1).
pub fn sign_rs256(claims: &Map<String, Value>, pem: &[u8], kid: &str) -> Result<String, String> {
    keys::sign_rs256(claims, pem, kid)
}

// ------------------------------------------------------------------ exports

fn finish(r: Result<Map<String, Value>, Rejection>) -> i64 {
    match r {
        Ok(claims) => {
            rt::clear_error();
            rt::new_string(&Value::Object(claims).to_string())
        }
        Err(e) => {
            rt::set_error(e.code, &e.msg);
            0
        }
    }
}

fn str_arg(v: i64, what: &str) -> Result<String, Rejection> {
    rt::arg_string(v).ok_or_else(|| Rejection { code: 400, msg: format!("{} must be a string", what) })
}

#[no_mangle]
pub extern "C" fn jose_verify_iap(token: i64, audience: i64) -> i64 {
    rt::guard("jose_verify_iap", 0, || {
        finish((|| {
            let token = str_arg(token, "token")?;
            let audience = str_arg(audience, "audience")?;
            if audience.is_empty() {
                return Err(Rejection { code: 400, msg: "audience must not be empty".into() });
            }
            let jwks = std::env::var("JOSE_IAP_JWKS_URL").unwrap_or_else(|_| DEFAULT_IAP_JWKS.to_string());
            let issuer = std::env::var("JOSE_IAP_ISSUER").unwrap_or_else(|_| DEFAULT_IAP_ISSUER.to_string());
            let claims = verify_with(&token, &jwks, &issuer, &audience, &["ES256"])?;
            // IAP tokens always carry the user's email; refuse anything else.
            if claims.get("email").and_then(Value::as_str).map(str::is_empty).unwrap_or(true) {
                return Err(reject("IAP token has no email"));
            }
            Ok(claims)
        })())
    })
}

#[no_mangle]
pub extern "C" fn jose_verify(token: i64, issuer: i64, audience: i64) -> i64 {
    rt::guard("jose_verify", 0, || {
        finish((|| {
            let token = str_arg(token, "token")?;
            let issuer = str_arg(issuer, "issuer")?;
            let audience = str_arg(audience, "audience")?;
            let jwks = jwks_uri_for(&issuer)?;
            verify_with(&token, &jwks, &issuer, &audience, &["RS256", "ES256"])
        })())
    })
}

#[no_mangle]
pub extern "C" fn jose_verify_jwks(token: i64, jwks_url: i64, issuer: i64, audience: i64) -> i64 {
    rt::guard("jose_verify_jwks", 0, || {
        finish((|| {
            let token = str_arg(token, "token")?;
            let jwks = str_arg(jwks_url, "jwks_url")?;
            let issuer = str_arg(issuer, "issuer")?;
            let audience = str_arg(audience, "audience")?;
            verify_with(&token, &jwks, &issuer, &audience, &["RS256", "ES256"])
        })())
    })
}

#[no_mangle]
pub extern "C" fn jose_sign_rs256(claims: i64, pem: i64, kid: i64) -> i64 {
    rt::guard("jose_sign_rs256", 0, || {
        let claims = match rt::with_arg_str(claims, |s| serde_json::from_str::<Value>(s)) {
            Some(Ok(Value::Object(m))) => m,
            _ => {
                rt::set_error(400, "claims must be a JSON object");
                return 0;
            }
        };
        let Some(pem) = rt::arg_bytes_vec(pem) else {
            rt::set_error(400, "private key must be a PEM string");
            return 0;
        };
        let kid = rt::arg_string(kid).unwrap_or_default();
        match sign_rs256(&claims, &pem, &kid) {
            Ok(t) => rt::new_string(&t),
            Err(e) => {
                rt::set_error(400, &e);
                0
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn jose_claim(claims: i64, name: i64) -> i64 {
    rt::guard("jose_claim", 0, || {
        let parsed = rt::with_arg_str(claims, |s| serde_json::from_str::<Value>(s).ok()).flatten();
        let name = rt::arg_string(name).unwrap_or_default();
        let out = match parsed.as_ref().and_then(|v| v.get(&name)) {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) | None => String::new(),
            Some(other) => other.to_string(),
        };
        rt::new_string(&out)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claims(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn claim_validation_rules() {
        let now = now_s();
        let ok = claims(serde_json::json!({"iss":"https://idp","aud":["x","api"],"exp":now+60,"sub":"u1"}));
        assert!(validate_claims(&ok, "https://idp", "api").is_ok());
        let wrong_iss = claims(serde_json::json!({"iss":"https://idp/","aud":"api","exp":now+60,"sub":"u"}));
        assert!(validate_claims(&wrong_iss, "https://idp", "api").unwrap_err().msg.contains("issuer"));
        let expired = claims(serde_json::json!({"iss":"https://idp","aud":"api","exp":now-120,"sub":"u"}));
        assert_eq!(validate_claims(&expired, "https://idp", "api").unwrap_err().msg, "token expired");
        let in_skew = claims(serde_json::json!({"iss":"https://idp","aud":"api","exp":now-30,"sub":"u"}));
        assert!(validate_claims(&in_skew, "https://idp", "api").is_ok(), "30 s past exp is inside the 60 s skew");
        let no_exp = claims(serde_json::json!({"iss":"https://idp","aud":"api","sub":"u"}));
        assert!(validate_claims(&no_exp, "https://idp", "api").is_err());
        let future = claims(serde_json::json!({"iss":"https://idp","aud":"api","exp":now+600,"nbf":now+300,"sub":"u"}));
        assert!(validate_claims(&future, "https://idp", "api").is_err());
        let str_exp = claims(serde_json::json!({"iss":"https://idp","aud":"api","exp":"never","sub":"u"}));
        assert!(validate_claims(&str_exp, "https://idp", "api").is_err());
        let no_sub = claims(serde_json::json!({"iss":"https://idp","aud":"api","exp":now+60}));
        assert!(validate_claims(&no_sub, "https://idp", "api").is_err());
    }

    #[test]
    fn cache_control_bounds() {
        assert_eq!(max_age_s(Some("public, max-age=19800".into())), 19800);
        assert_eq!(max_age_s(Some("max-age=5".into())), 60);
        assert_eq!(max_age_s(None), 300);
        assert_eq!(max_age_s(Some("max-age=999999".into())), 86_400);
    }

    #[test]
    fn fuzz_jws_and_jwk_parsers_never_panic() {
        let mut state: u64 = 0x4A4F_5345_F022_0004;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let segs = [
            "", ".", "eyJhbGciOiJFUzI1NiIsImtpZCI6ImVrIn0",
            "eyJhbGciOiJSUzI1NiIsImtpZCI6InJrIiwiY3JpdCI6WyJleHAiXX0",
            "eyJpc3MiOiJodHRwczovL2lkcCIsImF1ZCI6ImFwaSIsImV4cCI6OTk5OTk5OTk5OX0",
            "{}", "{\"keys\":[{\"kty\":\"RSA\",\"kid\":\"k\",\"n\":\"AA\",\"e\":\"AQAB\"}]}",
            "{\"keys\":[{\"kty\":\"EC\",\"crv\":\"P-256\",\"kid\":\"c\",\"x\":\"AA\",\"y\":\"BB\"}]}",
            "!!!!", "AAAA", "a.b", "\"bad\"", "true", "0", "\0",
        ];
        for i in 0..1100usize {
            let mut token = String::new();
            let dots = next() as usize % 5;
            for d in 0..=dots {
                if d > 0 {
                    token.push('.');
                }
                token.push_str(segs[next() as usize % segs.len()]);
            }
            // Rejects on syntax/alg/kid/crit or non-https jwks_url before any network I/O
            let _ = verify_with(&token, "not-https://invalid.local/jwks", "https://idp", "api", &["ES256", "RS256"]);

            let mut jwk_blob = String::new();
            for _ in 0..(1 + next() as usize % 6) {
                jwk_blob.push_str(segs[next() as usize % segs.len()]);
            }
            let _ = JwkSet::parse(jwk_blob.as_bytes());
            let _ = b64_json(&jwk_blob, "fuzz");

            if i % 2 == 0 {
                let mut m = Map::new();
                m.insert("iss".into(), serde_json::json!(segs[next() as usize % segs.len()]));
                m.insert("aud".into(), serde_json::json!([segs[next() as usize % segs.len()]]));
                m.insert("exp".into(), serde_json::json!((next() % 2_000_000_000) as i64));
                if next() % 2 == 0 {
                    m.insert("sub".into(), serde_json::json!("u"));
                }
                let _ = validate_claims(&m, "https://idp", "api");
            }
        }
    }
}
