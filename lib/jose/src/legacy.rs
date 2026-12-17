//! Backing for the deprecated `lib/jwt.llm` API, kept call-compatible.
//!
//! - `legacy_sign header_json payload_json private_pem`: signs the exact
//!   header and payload text (ES256 or RS256, from the header's `alg`).
//!   ES256 signatures are now raw `r||s` per RFC 7518; the old mbedtls
//!   implementation emitted DER, which other JWT libraries reject.
//! - `legacy_verify token public_pem`: 1 when the signature is valid, else
//!   0. Signature only: no `exp`, `iss` or `aud` checks, as before. ES256
//!   accepts both raw and DER signatures so tokens issued by the old
//!   implementation still verify.
//! - `legacy_decode token`: the payload JSON, unverified.
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use llm_rt_sys as rt;
use openssl::bn::BigNum;
use openssl::ecdsa::EcdsaSig;
use openssl::hash::MessageDigest;
use openssl::pkey::{Id, PKey};
use openssl::sign::{Signer, Verifier};
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};

fn warn_once() {
    static WARNED: AtomicBool = AtomicBool::new(false);
    if !WARNED.swap(true, Ordering::Relaxed) {
        eprintln!(
            "warning: lib/jwt is deprecated and checks signatures only (no exp/iss/aud). \
             Use the jose component: I jose verify / verify_iap / verify_jwks."
        );
    }
}

fn header_alg(header_text: &[u8]) -> Option<String> {
    match serde_json::from_slice::<Value>(header_text).ok()? {
        Value::Object(m) => m.get("alg").and_then(Value::as_str).map(str::to_string),
        _ => None,
    }
}

fn sign(header: &[u8], payload: &[u8], pem: &[u8]) -> Result<String, String> {
    let alg = header_alg(header).ok_or("header must be JSON with an alg")?;
    let key = PKey::private_key_from_pem(pem).map_err(|_| "bad private key PEM")?;
    match (alg.as_str(), key.id()) {
        ("ES256", Id::EC) | ("RS256", Id::RSA) => {}
        (a, _) => return Err(format!("alg '{}' does not match the key (ES256 needs EC, RS256 needs RSA)", a)),
    }
    let input = format!("{}.{}", URL_SAFE_NO_PAD.encode(header), URL_SAFE_NO_PAD.encode(payload));
    let mut signer = Signer::new(MessageDigest::sha256(), &key).map_err(|e| e.to_string())?;
    signer.update(input.as_bytes()).map_err(|e| e.to_string())?;
    let mut sig = signer.sign_to_vec().map_err(|e| e.to_string())?;
    if alg == "ES256" {
        let der = EcdsaSig::from_der(&sig).map_err(|e| e.to_string())?;
        let mut raw = der.r().to_vec_padded(32).map_err(|e| e.to_string())?;
        raw.extend(der.s().to_vec_padded(32).map_err(|e| e.to_string())?);
        sig = raw;
    }
    Ok(format!("{}.{}", input, URL_SAFE_NO_PAD.encode(sig)))
}

fn verify(token: &str, pem: &[u8]) -> bool {
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return false;
    }
    let (Ok(header), Ok(sig)) = (URL_SAFE_NO_PAD.decode(parts[0]), URL_SAFE_NO_PAD.decode(parts[2])) else {
        return false;
    };
    let Some(alg) = header_alg(&header) else { return false };
    let Ok(key) = PKey::public_key_from_pem(pem) else { return false };
    let sig = match (alg.as_str(), key.id()) {
        ("RS256", Id::RSA) => sig,
        ("ES256", Id::EC) => {
            if sig.len() == 64 {
                let (Ok(r), Ok(s)) = (BigNum::from_slice(&sig[..32]), BigNum::from_slice(&sig[32..])) else { return false };
                match EcdsaSig::from_private_components(r, s).and_then(|e| e.to_der()) {
                    Ok(der) => der,
                    Err(_) => return false,
                }
            } else {
                sig // DER, as issued by the old mbedtls implementation
            }
        }
        _ => return false, // alg none, HS256 and key/alg mismatches
    };
    let input = format!("{}.{}", parts[0], parts[1]);
    let Ok(mut v) = Verifier::new(MessageDigest::sha256(), &key) else { return false };
    v.update(input.as_bytes()).is_ok() && v.verify(&sig).unwrap_or(false)
}

#[no_mangle]
pub extern "C" fn jose_legacy_sign(header: i64, payload: i64, pem: i64) -> i64 {
    rt::guard("jose_legacy_sign", 0, || {
        warn_once();
        let (Some(h), Some(p), Some(k)) = (rt::arg_bytes_vec(header), rt::arg_bytes_vec(payload), rt::arg_bytes_vec(pem)) else {
            rt::set_error(400, "jwt sign: header, payload and key must be strings");
            return 0;
        };
        match sign(&h, &p, &k) {
            Ok(t) => rt::new_string(&t),
            Err(e) => {
                rt::set_error(400, &format!("jwt sign: {}", e));
                0
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn jose_legacy_verify(token: i64, pem: i64) -> i64 {
    rt::guard("jose_legacy_verify", 0, || {
        warn_once();
        match (rt::arg_string(token), rt::arg_bytes_vec(pem)) {
            (Some(t), Some(k)) => verify(&t, &k) as i64,
            _ => 0,
        }
    })
}

#[no_mangle]
pub extern "C" fn jose_legacy_decode(token: i64) -> i64 {
    rt::guard("jose_legacy_decode", 0, || {
        warn_once();
        let payload = rt::with_arg_str(token, |t| {
            t.split('.')
                .nth(1)
                .and_then(|p| URL_SAFE_NO_PAD.decode(p).ok())
                .map(|b| String::from_utf8_lossy(&b).into_owned())
        })
        .flatten()
        .unwrap_or_default();
        rt::new_string(&payload)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use openssl::ec::{EcGroup, EcKey};
    use openssl::nid::Nid;

    #[test]
    fn roundtrip_and_der_compat() {
        let ec = EcKey::generate(&EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).unwrap()).unwrap();
        let key = PKey::from_ec_key(ec).unwrap();
        let priv_pem = key.private_key_to_pem_pkcs8().unwrap();
        let pub_pem = key.public_key_to_pem().unwrap();
        let tok = sign(br#"{"alg":"ES256","typ":"JWT"}"#, br#"{"sub":"Paul"}"#, &priv_pem).unwrap();
        assert!(verify(&tok, &pub_pem));
        assert_eq!(URL_SAFE_NO_PAD.decode(tok.rsplit('.').next().unwrap()).unwrap().len(), 64, "raw r||s");

        // A token in the old DER format still verifies.
        let parts: Vec<&str> = tok.split('.').collect();
        let raw = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
        let der = EcdsaSig::from_private_components(BigNum::from_slice(&raw[..32]).unwrap(), BigNum::from_slice(&raw[32..]).unwrap())
            .unwrap()
            .to_der()
            .unwrap();
        assert!(verify(&format!("{}.{}.{}", parts[0], parts[1], URL_SAFE_NO_PAD.encode(der)), &pub_pem));

        // Tampering and algorithm downgrades fail.
        let forged = format!("{}.{}.{}", parts[0], URL_SAFE_NO_PAD.encode(br#"{"sub":"Eve"}"#), parts[2]);
        assert!(!verify(&forged, &pub_pem));
        let none = format!("{}.{}.", URL_SAFE_NO_PAD.encode(br#"{"alg":"none"}"#), parts[1]);
        assert!(!verify(&none, &pub_pem));
        assert!(sign(br#"{"alg":"RS256"}"#, b"{}", &priv_pem).is_err(), "alg/key mismatch refused");
    }
}
