//! JWK set parsing and JWS signature checks over OpenSSL, for the two
//! algorithms jose accepts (ES256, RS256).
//!
//! This replaces josekit. jose needs a small fraction of a general JOSE
//! library: public keys from a JWK set, one signature check per algorithm,
//! and RS256 signing for service-account assertions. Owning that code costs
//! about 200 lines; in return the binary drops josekit's JWE, JWT and
//! PEM/DER layers and their dependency tree, and every cryptographic
//! operation goes through OpenSSL's EVP interface, so the FIPS provider
//! covers all of it.
//!
//! Parsing is strict where it matters for security and lenient where a
//! provider's key set legitimately contains things we do not use:
//! - The document must be a JSON object with a `keys` array, or the whole
//!   set is rejected.
//! - Individual keys that are malformed, of an unsupported type, or too weak
//!   are kept as unusable entries. A token naming such a key is refused with
//!   "not usable", and the other keys in the set keep working.
//! - EC keys must be P-256 with 32-byte coordinates that lie on the curve.
//!   RSA keys need a modulus of at least 2048 bits and an odd exponent of at
//!   least 3.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use openssl::bn::BigNum;
use openssl::ec::{EcGroup, EcKey};
use openssl::ecdsa::EcdsaSig;
use openssl::hash::MessageDigest;
use openssl::nid::Nid;
use openssl::pkey::{Id, PKey, Public};
use openssl::rsa::Rsa;
use openssl::sign::{Signer, Verifier};
use serde_json::{Map, Value};

const MIN_RSA_BITS: u32 = 2048;
const MAX_RSA_BITS: u32 = 8192;

/// One entry of a JWK set. `key` is `None` when the entry could not be used.
pub struct Jwk {
    pub kid: String,
    alg: Option<String>,
    key_use: Option<String>,
    key: Option<PKey<Public>>,
}

impl Jwk {
    /// True when this key may verify a token signed with `alg`.
    pub fn usable_for(&self, alg: &str) -> bool {
        if self.alg.as_deref().is_some_and(|a| a != alg) {
            return false;
        }
        if self.key_use.as_deref().is_some_and(|u| u != "sig") {
            return false;
        }
        match (&self.key, alg) {
            (Some(k), "ES256") => k.id() == Id::EC,
            (Some(k), "RS256") => k.id() == Id::RSA,
            _ => false,
        }
    }
}

pub struct JwkSet {
    keys: Vec<Jwk>,
}

impl JwkSet {
    pub fn parse(body: &[u8]) -> Result<JwkSet, String> {
        let doc: Value = serde_json::from_slice(body).map_err(|_| "not JSON".to_string())?;
        let list = doc.get("keys").and_then(Value::as_array).ok_or("no 'keys' array")?;
        let mut keys = Vec::with_capacity(list.len());
        for entry in list {
            let Some(obj) = entry.as_object() else { continue };
            // A key without a kid can never be selected: jose requires kid.
            let Some(kid) = obj.get("kid").and_then(Value::as_str) else { continue };
            keys.push(Jwk {
                kid: kid.to_string(),
                alg: obj.get("alg").and_then(Value::as_str).map(str::to_string),
                key_use: obj.get("use").and_then(Value::as_str).map(str::to_string),
                key: public_key(obj).ok(),
            });
        }
        Ok(JwkSet { keys })
    }

    pub fn get(&self, kid: &str) -> Vec<&Jwk> {
        self.keys.iter().filter(|k| k.kid == kid).collect()
    }

    pub fn has(&self, kid: &str) -> bool {
        self.keys.iter().any(|k| k.kid == kid)
    }
}

fn b64_field(obj: &Map<String, Value>, name: &str) -> Result<Vec<u8>, String> {
    let s = obj.get(name).and_then(Value::as_str).ok_or_else(|| format!("missing '{}'", name))?;
    URL_SAFE_NO_PAD.decode(s).map_err(|_| format!("'{}' is not base64url", name))
}

fn public_key(obj: &Map<String, Value>) -> Result<PKey<Public>, String> {
    match obj.get("kty").and_then(Value::as_str) {
        Some("EC") => {
            if obj.get("crv").and_then(Value::as_str) != Some("P-256") {
                return Err("only P-256 EC keys are supported".into());
            }
            let (x, y) = (b64_field(obj, "x")?, b64_field(obj, "y")?);
            // RFC 7518 section 6.2.1.2: coordinates are the full field size.
            if x.len() != 32 || y.len() != 32 {
                return Err("P-256 coordinates must be 32 bytes".into());
            }
            let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).map_err(|e| e.to_string())?;
            let (x, y) = (BigNum::from_slice(&x).map_err(|e| e.to_string())?, BigNum::from_slice(&y).map_err(|e| e.to_string())?);
            // Rejects points that are not on the curve (invalid-curve attacks).
            let ec = EcKey::from_public_key_affine_coordinates(&group, &x, &y).map_err(|e| e.to_string())?;
            ec.check_key().map_err(|e| e.to_string())?;
            PKey::from_ec_key(ec).map_err(|e| e.to_string())
        }
        Some("RSA") => {
            let (n, e) = (b64_field(obj, "n")?, b64_field(obj, "e")?);
            let n = BigNum::from_slice(&n).map_err(|e| e.to_string())?;
            let e = BigNum::from_slice(&e).map_err(|e| e.to_string())?;
            let bits = n.num_bits() as u32;
            if !(MIN_RSA_BITS..=MAX_RSA_BITS).contains(&bits) {
                return Err(format!("RSA modulus of {} bits (need {}..{})", bits, MIN_RSA_BITS, MAX_RSA_BITS));
            }
            if !e.is_bit_set(0) || e.num_bits() < 2 {
                return Err("RSA exponent must be odd and at least 3".into());
            }
            let rsa = Rsa::from_public_components(n, e).map_err(|e| e.to_string())?;
            PKey::from_rsa(rsa).map_err(|e| e.to_string())
        }
        Some(other) => Err(format!("unsupported key type '{}'", other)),
        None => Err("missing 'kty'".into()),
    }
}

/// Checks a JWS signature. `input` is `<header>.<payload>` as sent; `sig`
/// is the decoded signature. ES256 signatures must be the RFC 7518 raw
/// form (`r || s`, 64 bytes); DER is refused here.
pub fn verify(jwk: &Jwk, alg: &str, input: &[u8], sig: &[u8]) -> bool {
    let Some(key) = &jwk.key else { return false };
    let der;
    let sig = match alg {
        "ES256" => {
            if sig.len() != 64 {
                return false;
            }
            let (Ok(r), Ok(s)) = (BigNum::from_slice(&sig[..32]), BigNum::from_slice(&sig[32..])) else { return false };
            match EcdsaSig::from_private_components(r, s).and_then(|e| e.to_der()) {
                Ok(d) => {
                    der = d;
                    &der[..]
                }
                Err(_) => return false,
            }
        }
        "RS256" => sig,
        _ => return false,
    };
    let Ok(mut v) = Verifier::new(MessageDigest::sha256(), key) else { return false };
    v.update(input).is_ok() && v.verify(sig).unwrap_or(false)
}

/// Signs `claims` as an RS256 compact JWS with an RSA private key (PEM,
/// PKCS#8 or PKCS#1).
pub fn sign_rs256(claims: &Map<String, Value>, pem: &[u8], kid: &str) -> Result<String, String> {
    let key = PKey::private_key_from_pem(pem).map_err(|_| "bad RSA private key: not a PEM private key".to_string())?;
    if key.id() != Id::RSA {
        return Err("bad RSA private key: key is not RSA".into());
    }
    if key.bits() < MIN_RSA_BITS {
        return Err(format!("bad RSA private key: {} bits, need at least {}", key.bits(), MIN_RSA_BITS));
    }
    let mut header = Map::new();
    header.insert("alg".into(), Value::from("RS256"));
    header.insert("typ".into(), Value::from("JWT"));
    if !kid.is_empty() {
        header.insert("kid".into(), Value::from(kid));
    }
    let input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(Value::Object(header).to_string()),
        URL_SAFE_NO_PAD.encode(Value::Object(claims.clone()).to_string())
    );
    let mut signer = Signer::new(MessageDigest::sha256(), &key).map_err(|e| format!("signing failed: {}", e))?;
    signer.update(input.as_bytes()).map_err(|e| format!("signing failed: {}", e))?;
    let sig = signer.sign_to_vec().map_err(|e| format!("signing failed: {}", e))?;
    Ok(format!("{}.{}", input, URL_SAFE_NO_PAD.encode(sig)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use openssl::ec::EcKey;
    use openssl::pkey::Private;
    use serde_json::json;

    fn b64(b: &[u8]) -> String {
        URL_SAFE_NO_PAD.encode(b)
    }

    fn ec_pair() -> (PKey<Private>, Value) {
        let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).unwrap();
        let ec = EcKey::generate(&group).unwrap();
        let mut ctx = openssl::bn::BigNumContext::new().unwrap();
        let (mut x, mut y) = (BigNum::new().unwrap(), BigNum::new().unwrap());
        ec.public_key().affine_coordinates(&group, &mut x, &mut y, &mut ctx).unwrap();
        let jwk = json!({"kty":"EC","crv":"P-256","kid":"ec1","alg":"ES256","use":"sig",
            "x": b64(&x.to_vec_padded(32).unwrap()), "y": b64(&y.to_vec_padded(32).unwrap())});
        (PKey::from_ec_key(ec).unwrap(), jwk)
    }

    fn rsa_pair(bits: u32, kid: &str) -> (PKey<Private>, Value) {
        let rsa = Rsa::generate(bits).unwrap();
        let jwk = json!({"kty":"RSA","kid":kid,"n": b64(&rsa.n().to_vec()), "e": b64(&rsa.e().to_vec())});
        (PKey::from_rsa(rsa).unwrap(), jwk)
    }

    fn set(keys: Vec<Value>) -> JwkSet {
        JwkSet::parse(json!({ "keys": keys }).to_string().as_bytes()).unwrap()
    }

    fn es256_raw(key: &PKey<Private>, input: &[u8]) -> (Vec<u8>, Vec<u8>) {
        let mut s = Signer::new(MessageDigest::sha256(), key).unwrap();
        s.update(input).unwrap();
        let der = s.sign_to_vec().unwrap();
        let sig = EcdsaSig::from_der(&der).unwrap();
        let mut raw = sig.r().to_vec_padded(32).unwrap();
        raw.extend(sig.s().to_vec_padded(32).unwrap());
        (raw, der)
    }

    #[test]
    fn es256_raw_signature_verifies_and_der_is_refused() {
        let (key, jwk) = ec_pair();
        let ks = set(vec![jwk]);
        let k = ks.get("ec1")[0];
        assert!(k.usable_for("ES256"));
        assert!(!k.usable_for("RS256"));
        let (raw, der) = es256_raw(&key, b"h.p");
        assert!(verify(k, "ES256", b"h.p", &raw));
        assert!(!verify(k, "ES256", b"h.q", &raw), "different input");
        assert!(!verify(k, "ES256", b"h.p", &der), "DER form must be refused");
        let mut flipped = raw.clone();
        flipped[10] ^= 1;
        assert!(!verify(k, "ES256", b"h.p", &flipped));
    }

    #[test]
    fn ec_point_off_curve_or_short_coordinates_is_unusable() {
        let (_, mut jwk) = ec_pair();
        let mut y = URL_SAFE_NO_PAD.decode(jwk["y"].as_str().unwrap()).unwrap();
        y[31] ^= 1; // almost certainly off the curve
        jwk["y"] = Value::from(b64(&y));
        let (_, mut short) = ec_pair();
        short["kid"] = "short".into();
        short["x"] = Value::from(b64(&[1u8; 31]));
        let (_, mut p384) = ec_pair();
        p384["kid"] = "p384".into();
        p384["crv"] = "P-384".into();
        let ks = set(vec![jwk, short, p384]);
        for kid in ["ec1", "short", "p384"] {
            assert!(ks.has(kid), "{} is listed", kid);
            assert!(!ks.get(kid)[0].usable_for("ES256"), "{} must be unusable", kid);
        }
    }

    #[test]
    fn rs256_roundtrip_and_weak_keys() {
        let (key, jwk) = rsa_pair(2048, "rsa1");
        let (_, weak) = rsa_pair(1024, "weak");
        let mut even_e = jwk.clone();
        even_e["kid"] = "even".into();
        even_e["e"] = Value::from(b64(&[1, 0, 0]));
        let ks = set(vec![jwk, weak, even_e]);
        let pem = key.private_key_to_pem_pkcs8().unwrap();
        let claims = json!({"iss":"svc","sub":"u"}).as_object().unwrap().clone();
        let tok = sign_rs256(&claims, &pem, "rsa1").unwrap();
        let parts: Vec<&str> = tok.split('.').collect();
        let header: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[0]).unwrap()).unwrap();
        assert_eq!(header, json!({"alg":"RS256","typ":"JWT","kid":"rsa1"}));
        let sig = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
        let input = format!("{}.{}", parts[0], parts[1]);
        assert!(verify(ks.get("rsa1")[0], "RS256", input.as_bytes(), &sig));
        assert!(!verify(ks.get("rsa1")[0], "RS256", b"x.y", &sig));
        assert!(!ks.get("weak")[0].usable_for("RS256"), "1024-bit RSA");
        assert!(!ks.get("even")[0].usable_for("RS256"), "even exponent");
        // PKCS#1 PEM is accepted too; EC and short RSA keys are refused.
        let pkcs1 = key.rsa().unwrap().private_key_to_pem().unwrap();
        assert!(sign_rs256(&claims, &pkcs1, "").is_ok());
        let (ec, _) = ec_pair();
        assert!(sign_rs256(&claims, &ec.private_key_to_pem_pkcs8().unwrap(), "k").unwrap_err().contains("not RSA"));
        let (small, _) = rsa_pair(1024, "s");
        assert!(sign_rs256(&claims, &small.private_key_to_pem_pkcs8().unwrap(), "k").unwrap_err().contains("1024 bits"));
        assert!(sign_rs256(&claims, b"not a key", "k").is_err());
    }

    #[test]
    fn alg_and_use_pins_and_set_shape() {
        let (_, mut jwk) = ec_pair();
        jwk["alg"] = "RS256".into();
        let (_, mut enc) = ec_pair();
        enc["kid"] = "enc".into();
        enc["use"] = "enc".into();
        let ks = set(vec![
            jwk,
            enc,
            json!({"kty":"oct","kid":"hmac","k":"c2VjcmV0"}),
            json!({"kty":"OKP","crv":"Ed25519","kid":"ed","x":"AAAA"}),
            json!({"kty":"RSA","kid":"bad-b64","n":"!!","e":"AQAB"}),
            json!("not an object"),
            json!({"kty":"EC","crv":"P-256","x":"AA","y":"AA"}),
        ]);
        assert!(!ks.get("ec1")[0].usable_for("ES256"), "alg pinned to RS256");
        assert!(!ks.get("enc")[0].usable_for("ES256"), "use=enc");
        for kid in ["hmac", "ed", "bad-b64"] {
            assert!(!ks.get(kid)[0].usable_for("RS256") && !ks.get(kid)[0].usable_for("ES256"), "{}", kid);
        }
        assert!(!ks.has("missing"));
        assert!(JwkSet::parse(b"[]").is_err());
        assert!(JwkSet::parse(b"{\"keys\": {}}").is_err());
        assert!(JwkSet::parse(b"<html>").is_err());
        assert!(JwkSet::parse(b"{\"keys\": []}").is_ok());
    }
}
