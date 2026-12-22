//! Cryptographic operations (`crypto` and `cms` components) over OpenSSL 3.

use llm_rt_sys as rt;
use openssl::cms::CmsContentInfo;
use openssl::hash::MessageDigest;
use openssl::pkey::PKey;
use openssl::rand::rand_bytes;
use openssl::sign::{Signer, Verifier};
use openssl::symm::{decrypt_aead, encrypt_aead, Cipher};
use std::ffi::c_long;
use std::sync::atomic::{compiler_fence, Ordering};

fn zeroize(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        // SAFETY: `b` is a valid mutable byte in `buf`.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    compiler_fence(Ordering::SeqCst);
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn hex_decode(hex: &[u8]) -> Option<Vec<u8>> {
    if hex.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(hex.len() / 2);
    for pair in hex.chunks_exact(2) {
        let hi = (pair[0] as char).to_digit(16)? as u8;
        let lo = (pair[1] as char).to_digit(16)? as u8;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

#[no_mangle]
pub extern "C" fn llm_drop_crypto_key(_s: c_long) {}

#[no_mangle]
pub extern "C" fn llm_crypto_component_init() {
    rt::set_builtin_drop(
        rt::RT_TYPE_CRYPTO_KEY,
        c"crypto.key",
        Some(llm_drop_crypto_key),
    );
}

#[no_mangle]
pub extern "C" fn crypto_sign(key_ptr: c_long, data_ptr: c_long) -> c_long {
    rt::guard("crypto_sign", 0, || {
        let Some(mut key_pem) = rt::with_arg_cstr_bytes(key_ptr as i64, |b| b.to_vec()) else {
            rt::set_error(400, "crypto sign: null key");
            return 0;
        };
        let Some(data) = rt::with_arg_bytes(data_ptr as i64, |b| b.to_vec()) else {
            zeroize(&mut key_pem);
            rt::set_error(400, "crypto sign: null data");
            return 0;
        };
        let pkey = PKey::private_key_from_pem(&key_pem);
        zeroize(&mut key_pem);
        let pkey = match pkey {
            Ok(k) => k,
            Err(e) => {
                rt::set_error(400, &format!("crypto sign: invalid private key: {}", e));
                return 0;
            }
        };
        let mut signer = match Signer::new(MessageDigest::sha256(), &pkey) {
            Ok(s) => s,
            Err(e) => {
                rt::set_error(500, &format!("crypto sign: signer init failed: {}", e));
                return 0;
            }
        };
        if let Err(e) = signer.update(&data) {
            rt::set_error(500, &format!("crypto sign: update failed: {}", e));
            return 0;
        }
        match signer.sign_to_vec() {
            Ok(sig) => {
                rt::clear_error();
                rt::new_string(&hex_encode(&sig)) as c_long
            }
            Err(e) => {
                rt::set_error(500, &format!("crypto sign: signing failed: {}", e));
                0
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn crypto_verify(key_ptr: c_long, sig_ptr: c_long, data_ptr: c_long) -> c_long {
    rt::guard("crypto_verify", 0, || {
        let Some(key_pem) = rt::with_arg_cstr_bytes(key_ptr as i64, |b| b.to_vec()) else {
            rt::set_error(400, "crypto verify: null key");
            return 0;
        };
        let Some(sig_hex) = rt::with_arg_cstr_bytes(sig_ptr as i64, |b| b.to_vec()) else {
            rt::set_error(400, "crypto verify: null signature");
            return 0;
        };
        let Some(data) = rt::with_arg_bytes(data_ptr as i64, |b| b.to_vec()) else {
            rt::set_error(400, "crypto verify: null data");
            return 0;
        };
        let Some(sig) = hex_decode(&sig_hex) else {
            rt::set_error(400, "crypto verify: invalid hex signature");
            return 0;
        };
        let pkey = match PKey::public_key_from_pem(&key_pem) {
            Ok(k) => k,
            Err(e) => {
                rt::set_error(400, &format!("crypto verify: invalid public key: {}", e));
                return 0;
            }
        };
        let mut verifier = match Verifier::new(MessageDigest::sha256(), &pkey) {
            Ok(v) => v,
            Err(e) => {
                rt::set_error(500, &format!("crypto verify: verifier init failed: {}", e));
                return 0;
            }
        };
        if let Err(e) = verifier.update(&data) {
            rt::set_error(500, &format!("crypto verify: update failed: {}", e));
            return 0;
        }
        match verifier.verify(&sig) {
            Ok(true) => {
                rt::clear_error();
                1
            }
            Ok(false) => 0,
            Err(e) => {
                rt::set_error(400, &format!("crypto verify: error: {}", e));
                0
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn crypto_encrypt(key_ptr: c_long, data_ptr: c_long) -> c_long {
    rt::guard("crypto_encrypt", 0, || {
        let Some(mut key_hex) = rt::with_arg_cstr_bytes(key_ptr as i64, |b| b.to_vec()) else {
            rt::set_error(400, "crypto encrypt: null key");
            return 0;
        };
        let Some(data) = rt::with_arg_bytes(data_ptr as i64, |b| b.to_vec()) else {
            zeroize(&mut key_hex);
            rt::set_error(400, "crypto encrypt: null data");
            return 0;
        };
        let key_opt = hex_decode(&key_hex);
        zeroize(&mut key_hex);
        let Some(mut key) = key_opt else {
            rt::set_error(400, "crypto encrypt: key must be valid hex");
            return 0;
        };
        if key.len() != 32 {
            zeroize(&mut key);
            rt::set_error(400, "crypto encrypt: key must be 32 bytes (64 hex chars)");
            return 0;
        }
        let mut iv = [0u8; 12];
        if let Err(e) = rand_bytes(&mut iv) {
            zeroize(&mut key);
            rt::set_error(500, &format!("crypto encrypt: rng failed: {}", e));
            return 0;
        }
        let mut tag = [0u8; 16];
        let enc_res = encrypt_aead(
            Cipher::aes_256_gcm(),
            &key,
            Some(&iv),
            &[],
            &data,
            &mut tag,
        );
        zeroize(&mut key);
        match enc_res {
            Ok(ct) => {
                rt::clear_error();
                let mut out = String::with_capacity((iv.len() + tag.len() + ct.len()) * 2);
                out.push_str(&hex_encode(&iv));
                out.push_str(&hex_encode(&tag));
                out.push_str(&hex_encode(&ct));
                rt::new_string(&out) as c_long
            }
            Err(e) => {
                rt::set_error(500, &format!("crypto encrypt: aead failed: {}", e));
                0
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn crypto_decrypt(key_ptr: c_long, enc_ptr: c_long) -> c_long {
    rt::guard("crypto_decrypt", 0, || {
        let Some(mut key_hex) = rt::with_arg_cstr_bytes(key_ptr as i64, |b| b.to_vec()) else {
            rt::set_error(400, "crypto decrypt: null key");
            return 0;
        };
        let Some(enc_hex) = rt::with_arg_cstr_bytes(enc_ptr as i64, |b| b.to_vec()) else {
            zeroize(&mut key_hex);
            rt::set_error(400, "crypto decrypt: null ciphertext");
            return 0;
        };
        let key_opt = hex_decode(&key_hex);
        zeroize(&mut key_hex);
        let Some(mut key) = key_opt else {
            rt::set_error(400, "crypto decrypt: invalid hex key");
            return 0;
        };
        if key.len() != 32 {
            zeroize(&mut key);
            rt::set_error(400, "crypto decrypt: key must be 32 bytes (64 hex chars)");
            return 0;
        }
        let Some(raw) = hex_decode(&enc_hex) else {
            zeroize(&mut key);
            rt::set_error(400, "crypto decrypt: invalid hex ciphertext");
            return 0;
        };
        if raw.len() < 12 + 16 {
            zeroize(&mut key);
            rt::set_error(400, "crypto decrypt: truncated ciphertext");
            return 0;
        }
        let (iv, rest) = raw.split_at(12);
        let (tag, ct) = rest.split_at(16);
        let dec_res = decrypt_aead(Cipher::aes_256_gcm(), &key, Some(iv), &[], ct, tag);
        zeroize(&mut key);
        match dec_res {
            Ok(plain) => {
                rt::clear_error();
                rt::new_string_bytes(&plain) as c_long
            }
            Err(_) => {
                rt::set_error(400, "crypto decrypt: decryption failed");
                0
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn cms_unwrap(env_ptr: c_long, key_ptr: c_long) -> c_long {
    rt::guard("cms_unwrap", 0, || {
        let Some(env_hex) = rt::with_arg_cstr_bytes(env_ptr as i64, |b| b.to_vec()) else {
            rt::set_error(400, "cms unwrap: null envelope");
            return 0;
        };
        let Some(mut key_pem) = rt::with_arg_cstr_bytes(key_ptr as i64, |b| b.to_vec()) else {
            rt::set_error(400, "cms unwrap: null private key");
            return 0;
        };
        let Some(der) = hex_decode(&env_hex) else {
            zeroize(&mut key_pem);
            rt::set_error(400, "cms unwrap: invalid hex DER payload");
            return 0;
        };
        let pkey = PKey::private_key_from_pem(&key_pem);
        zeroize(&mut key_pem);
        let pkey = match pkey {
            Ok(k) => k,
            Err(e) => {
                rt::set_error(400, &format!("cms unwrap: invalid private key PEM: {}", e));
                return 0;
            }
        };
        let cms = match CmsContentInfo::from_der(&der) {
            Ok(c) => c,
            Err(e) => {
                rt::set_error(400, &format!("cms unwrap: invalid CMS DER: {}", e));
                return 0;
            }
        };
        match cms.decrypt_without_cert_check(&pkey) {
            Ok(plain) => {
                rt::clear_error();
                rt::new_string_bytes(&plain) as c_long
            }
            Err(_) => {
                rt::set_error(400, "cms unwrap: decryption failed");
                0
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use openssl::asn1::Asn1Time;
    use openssl::cms::CMSOptions;
    use openssl::ec::{EcGroup, EcKey};
    use openssl::nid::Nid;
    use openssl::rsa::Rsa;
    use openssl::stack::Stack;
    use openssl::x509::{X509NameBuilder, X509};

    #[test]
    fn rsa_and_ecdsa_sign_verify_roundtrip() {
        llm_crypto_component_init();
        let rsa = Rsa::generate(2048).unwrap();
        let pkey = PKey::from_rsa(rsa).unwrap();
        let priv_s = rt::new_string_bytes(&pkey.private_key_to_pem_pkcs8().unwrap());
        let pub_s = rt::new_string_bytes(&pkey.public_key_to_pem().unwrap());
        let data = rt::new_string("remittance-1000");

        let sig = crypto_sign(priv_s as c_long, data as c_long);
        assert_ne!(sig, 0);
        assert_eq!(crypto_verify(pub_s as c_long, sig, data as c_long), 1);

        let bad_data = rt::new_string("remittance-9999");
        assert_eq!(crypto_verify(pub_s as c_long, sig, bad_data as c_long), 0);

        rt::drop_value(bad_data);
        rt::drop_value(sig);
        rt::drop_value(data);
        rt::drop_value(pub_s);
        rt::drop_value(priv_s);

        let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).unwrap();
        let ec = EcKey::generate(&group).unwrap();
        let ec_pkey = PKey::from_ec_key(ec).unwrap();
        let ec_priv = rt::new_string_bytes(&ec_pkey.private_key_to_pem_pkcs8().unwrap());
        let ec_pub = rt::new_string_bytes(&ec_pkey.public_key_to_pem().unwrap());
        let msg = rt::new_string("ec-payload");
        let ec_sig = crypto_sign(ec_priv as c_long, msg as c_long);
        assert_ne!(ec_sig, 0);
        assert_eq!(crypto_verify(ec_pub as c_long, ec_sig, msg as c_long), 1);

        rt::drop_value(ec_sig);
        rt::drop_value(msg);
        rt::drop_value(ec_pub);
        rt::drop_value(ec_priv);
    }

    #[test]
    fn aes_256_gcm_roundtrip_and_tamper_detection() {
        let key = rt::new_string("000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f");
        let plain = rt::new_string("secret settlement payload");
        let enc = crypto_encrypt(key as c_long, plain as c_long);
        assert_ne!(enc, 0);

        let dec = crypto_decrypt(key as c_long, enc);
        assert_ne!(dec, 0);
        assert_eq!(
            rt::with_arg_str(dec as i64, str::to_owned).as_deref(),
            Some("secret settlement payload")
        );

        let mut tampered = rt::with_arg_str(enc as i64, str::to_owned).unwrap().into_bytes();
        let last = tampered.len() - 1;
        tampered[last] = if tampered[last] == b'0' { b'1' } else { b'0' };
        let bad_enc = rt::new_string_bytes(&tampered);
        assert_eq!(crypto_decrypt(key as c_long, bad_enc as c_long), 0);
        assert_eq!(rt::error_code(), 400);

        rt::drop_value(bad_enc);
        rt::drop_value(dec);
        rt::drop_value(enc);
        rt::drop_value(plain);
        rt::drop_value(key);
    }

    #[test]
    fn cms_unwrap_rfc5652_roundtrip_and_wrong_key() {
        let rsa = Rsa::generate(2048).unwrap();
        let pkey = PKey::from_rsa(rsa).unwrap();
        let wrong_pkey = PKey::from_rsa(Rsa::generate(2048).unwrap()).unwrap();
        let mut name = X509NameBuilder::new().unwrap();
        name.append_entry_by_text("CN", "cms-unit").unwrap();
        let name = name.build();
        let mut builder = X509::builder().unwrap();
        builder.set_version(2).unwrap();
        builder.set_subject_name(&name).unwrap();
        builder.set_issuer_name(&name).unwrap();
        builder.set_pubkey(&pkey).unwrap();
        builder.set_not_before(&Asn1Time::days_from_now(0).unwrap()).unwrap();
        builder.set_not_after(&Asn1Time::days_from_now(30).unwrap()).unwrap();
        builder.sign(&pkey, MessageDigest::sha256()).unwrap();
        let cert = builder.build();

        let mut certs = Stack::new().unwrap();
        certs.push(cert).unwrap();
        let cms = CmsContentInfo::encrypt(
            &certs,
            b"CMS Payload decrypted successfully!",
            Cipher::aes_128_cbc(),
            CMSOptions::BINARY,
        )
        .unwrap();
        let env_hex = hex_encode(&cms.to_der().unwrap());

        let env_s = rt::new_string(&env_hex);
        let priv_s = rt::new_string_bytes(&pkey.private_key_to_pem_pkcs8().unwrap());
        let wrong_s = rt::new_string_bytes(&wrong_pkey.private_key_to_pem_pkcs8().unwrap());

        let dec = cms_unwrap(env_s as c_long, priv_s as c_long);
        assert_ne!(dec, 0, "{}", rt::error_msg());
        assert_eq!(
            rt::with_arg_str(dec as i64, str::to_owned).as_deref(),
            Some("CMS Payload decrypted successfully!")
        );

        assert_eq!(cms_unwrap(env_s as c_long, wrong_s as c_long), 0);
        assert_eq!(rt::error_code(), 400);

        rt::drop_value(dec);
        rt::drop_value(wrong_s);
        rt::drop_value(priv_s);
        rt::drop_value(env_s);
    }
}
