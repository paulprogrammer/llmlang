//! Cryptographic operations (`crypto` and `cms` components) over OpenSSL 3.

use llm_rt_sys as rt;
use openssl::cms::CmsContentInfo;
use openssl::error::ErrorStack;
use openssl::hash::{hash, MessageDigest};
use openssl::memcmp;
use openssl::pkey::PKey;
use openssl::rand::rand_bytes;
use openssl::sign::{Signer, Verifier};
use openssl::symm::{decrypt_aead, encrypt_aead, Cipher};
use std::ffi::c_long;
use std::sync::atomic::{compiler_fence, Ordering};

const MAX_RANDOM_BYTES: usize = 65_536;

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

#[no_mangle]
pub extern "C" fn crypto_random_bytes(n: c_long) -> c_long {
    rt::guard("crypto_random_bytes", 0, || {
        if n <= 0 || (n as usize) > MAX_RANDOM_BYTES {
            rt::set_error(400, "crypto random_bytes: length must be between 1 and 65536");
            return 0;
        }
        let mut buf = vec![0u8; n as usize];
        if let Err(e) = rand_bytes(&mut buf) {
            zeroize(&mut buf);
            rt::set_error(500, &format!("crypto random_bytes: rng failed: {}", e));
            return 0;
        }
        let out = rt::new_bytes(&buf) as c_long;
        zeroize(&mut buf);
        if out == 0 {
            rt::set_error(500, "crypto random_bytes: allocation failed");
            return 0;
        }
        rt::clear_error();
        out
    })
}

#[no_mangle]
pub extern "C" fn crypto_sha256(data_ptr: c_long) -> c_long {
    rt::guard("crypto_sha256", 0, || {
        let Some(res) = rt::with_arg_bytes(data_ptr as i64, |data| {
            hash(MessageDigest::sha256(), data)
        }) else {
            rt::set_error(400, "crypto sha256: null or invalid data");
            return 0;
        };
        match res {
            Ok(digest) => {
                let out = rt::new_bytes(&digest) as c_long;
                if out == 0 {
                    rt::set_error(500, "crypto sha256: allocation failed");
                    return 0;
                }
                rt::clear_error();
                out
            }
            Err(e) => {
                rt::set_error(500, &format!("crypto sha256: hash failed: {}", e));
                0
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn crypto_hmac_sha256(key_ptr: c_long, data_ptr: c_long) -> c_long {
    rt::guard("crypto_hmac_sha256", 0, || {
        let Some(mut key) = rt::with_arg_bytes(key_ptr as i64, |b| b.to_vec()) else {
            rt::set_error(400, "crypto hmac_sha256: null or invalid key");
            return 0;
        };
        if key.is_empty() {
            rt::set_error(400, "crypto hmac_sha256: empty key");
            return 0;
        }
        let pkey = PKey::hmac(&key);
        zeroize(&mut key);
        let pkey = match pkey {
            Ok(k) => k,
            Err(e) => {
                rt::set_error(400, &format!("crypto hmac_sha256: invalid key: {}", e));
                return 0;
            }
        };
        let Some(res) = rt::with_arg_bytes(data_ptr as i64, |data| -> Result<Vec<u8>, ErrorStack> {
            let mut signer = Signer::new(MessageDigest::sha256(), &pkey)?;
            signer.update(data)?;
            signer.sign_to_vec()
        }) else {
            rt::set_error(400, "crypto hmac_sha256: null or invalid data");
            return 0;
        };
        match res {
            Ok(mut mac) => {
                let out = rt::new_bytes(&mac) as c_long;
                zeroize(&mut mac);
                if out == 0 {
                    rt::set_error(500, "crypto hmac_sha256: allocation failed");
                    return 0;
                }
                rt::clear_error();
                out
            }
            Err(e) => {
                rt::set_error(500, &format!("crypto hmac_sha256: hmac failed: {}", e));
                0
            }
        }
    })
}

fn ct_eq_impl(a_ptr: c_long, b_ptr: c_long, op_name: &str) -> c_long {
    let res = rt::with_arg_bytes(a_ptr as i64, |a| {
        rt::with_arg_bytes(b_ptr as i64, |b| {
            if a.len() != b.len() {
                false
            } else if a.is_empty() {
                true
            } else {
                memcmp::eq(a, b)
            }
        })
    })
    .flatten();
    match res {
        Some(eq) => {
            rt::clear_error();
            c_long::from(eq)
        }
        None => {
            rt::set_error(400, &format!("crypto {}: null or invalid argument", op_name));
            0
        }
    }
}

#[no_mangle]
pub extern "C" fn crypto_ct_eq(a_ptr: c_long, b_ptr: c_long) -> c_long {
    rt::guard("crypto_ct_eq", 0, || ct_eq_impl(a_ptr, b_ptr, "ct_eq"))
}

#[no_mangle]
pub extern "C" fn crypto_ct_eq_bytes(a_ptr: c_long, b_ptr: c_long) -> c_long {
    rt::guard("crypto_ct_eq_bytes", 0, || {
        ct_eq_impl(a_ptr, b_ptr, "ct_eq_bytes")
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

    #[test]
    fn random_bytes_length_uniqueness_and_bounds() {
        rt::set_error(500, "stale");
        let r1 = crypto_random_bytes(1);
        assert_ne!(r1, 0);
        assert_eq!(rt::error_code(), 0);
        assert!(rt::is_bytes(r1 as i64));
        assert_eq!(rt::with_arg_bytes(r1 as i64, |b| b.len()), Some(1));

        let r32_a = crypto_random_bytes(32);
        let r32_b = crypto_random_bytes(32);
        assert_ne!(r32_a, 0);
        assert_ne!(r32_b, 0);
        assert_eq!(rt::error_code(), 0);
        assert!(rt::is_bytes(r32_a as i64));
        assert!(rt::is_bytes(r32_b as i64));
        let bytes_a = rt::with_arg_bytes(r32_a as i64, |b| b.to_vec()).unwrap();
        let bytes_b = rt::with_arg_bytes(r32_b as i64, |b| b.to_vec()).unwrap();
        assert_eq!(bytes_a.len(), 32);
        assert_eq!(bytes_b.len(), 32);
        assert!(bytes_a.iter().any(|&x| x != 0));
        assert_ne!(bytes_a, bytes_b);

        let r_max = crypto_random_bytes(MAX_RANDOM_BYTES as c_long);
        assert_ne!(r_max, 0);
        assert_eq!(rt::error_code(), 0);
        assert_eq!(
            rt::with_arg_bytes(r_max as i64, |b| b.len()),
            Some(MAX_RANDOM_BYTES)
        );

        for bad in [0, -1, -100, (MAX_RANDOM_BYTES as c_long) + 1] {
            rt::clear_error();
            assert_eq!(crypto_random_bytes(bad), 0);
            assert_eq!(rt::error_code(), 400);
        }

        rt::drop_value(r_max as i64);
        rt::drop_value(r32_b as i64);
        rt::drop_value(r32_a as i64);
        rt::drop_value(r1 as i64);
    }

    #[test]
    fn sha256_known_vectors_and_invalid_args() {
        let vectors: &[(&[u8], &str)] = &[
            (
                b"",
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            ),
            (
                b"abc",
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            ),
            (
                b"\x00abc\x00",
                "fd357b81c2fa2818e49c4627dcadcdb1667ddcc505621a675d6a02b6bcd195f3",
            ),
            (
                b"dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk",
                "13d31e961a1ad8ec2f16b10c4c982e0876a878ad6df144566ee1894acb70f9c3",
            ),
        ];

        for &(input, expected_hex) in vectors {
            rt::set_error(500, "stale");
            let arg = rt::new_bytes(input);
            let out = crypto_sha256(arg as c_long);
            assert_ne!(out, 0);
            assert_eq!(rt::error_code(), 0);
            assert!(rt::is_bytes(out as i64));
            let digest = rt::with_arg_bytes(out as i64, |b| b.to_vec()).unwrap();
            assert_eq!(digest.len(), 32);
            assert_eq!(hex_encode(&digest), expected_hex);
            rt::drop_value(out as i64);
            rt::drop_value(arg);
        }

        for bad in [0 as c_long, 42 as c_long] {
            rt::clear_error();
            assert_eq!(crypto_sha256(bad), 0);
            assert_eq!(rt::error_code(), 400);
        }
    }

    #[test]
    fn hmac_sha256_rfc4231_vectors_and_errors() {
        let key_tc1 = vec![0x0bu8; 20];
        let key_tc3 = vec![0xaau8; 20];
        let data_tc3 = vec![0xddu8; 50];
        let key_tc4: Vec<u8> = (1u8..=25u8).collect();
        let data_tc4 = vec![0xcdu8; 50];
        let key_tc6_7 = vec![0xaau8; 131];

        let vectors: &[(&[u8], &[u8], &str)] = &[
            (
                &key_tc1,
                b"Hi There",
                "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7",
            ),
            (
                b"Jefe",
                b"what do ya want for nothing?",
                "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843",
            ),
            (
                &key_tc3,
                &data_tc3,
                "773ea91e36800e46854db8ebd09181a72959098b3ef8c122d9635514ced565fe",
            ),
            (
                &key_tc4,
                &data_tc4,
                "82558a389a443c0ea4cc819899f2083a85f0faa3e578f8077a2e3ff46729665b",
            ),
            (
                &key_tc6_7,
                b"Test Using Larger Than Block-Size Key - Hash Key First",
                "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54",
            ),
            (
                &key_tc6_7,
                b"This is a test using a larger than block-size key and a larger than block-size data. The key needs to be hashed before being used by the HMAC algorithm.",
                "9b09ffa71b942fcb27635fbcd5b0e944bfdc63644f0713938a7f51535c3a35e2",
            ),
            (
                b"secret-key",
                b"",
                "345fba21f06a4f75ed673fb93dc16cd47d8dc7a69f52e84e3016fcf69835fdb8",
            ),
            (
                b"k\x00y",
                b"d\x00ta",
                "7c168fa4852e2eeb79a70fe2a805edda3f8892b6748479faa7d6587ac70caf02",
            ),
        ];

        for &(key_bytes, data_bytes, expected_hex) in vectors {
            rt::set_error(500, "stale");
            let key = rt::new_bytes(key_bytes);
            let data = rt::new_bytes(data_bytes);
            let out = crypto_hmac_sha256(key as c_long, data as c_long);
            assert_ne!(out, 0);
            assert_eq!(rt::error_code(), 0);
            assert!(rt::is_bytes(out as i64));
            let mac = rt::with_arg_bytes(out as i64, |b| b.to_vec()).unwrap();
            assert_eq!(mac.len(), 32);
            assert_eq!(hex_encode(&mac), expected_hex);
            rt::drop_value(out as i64);
            rt::drop_value(data);
            rt::drop_value(key);
        }

        let valid_key = rt::new_bytes(b"secret");
        let empty_key = rt::new_bytes(b"");
        let valid_data = rt::new_bytes(b"payload");

        for (k, d) in [
            (0 as c_long, valid_data as c_long),
            (42 as c_long, valid_data as c_long),
            (empty_key as c_long, valid_data as c_long),
            (valid_key as c_long, 0 as c_long),
            (valid_key as c_long, 42 as c_long),
        ] {
            rt::clear_error();
            assert_eq!(crypto_hmac_sha256(k, d), 0);
            assert_eq!(rt::error_code(), 400);
        }

        rt::drop_value(valid_data);
        rt::drop_value(empty_key);
        rt::drop_value(valid_key);
    }

    #[test]
    fn ct_eq_and_ct_eq_bytes_semantics() {
        let s_tok = rt::new_string("tok_abcdef123456");
        let s_same = rt::new_string("tok_abcdef123456");
        let s_diff_first = rt::new_string("Xok_abcdef123456");
        let s_diff_mid = rt::new_string("tok_abcXef123456");
        let s_diff_last = rt::new_string("tok_abcdef12345X");
        let s_short = rt::new_string("tok_abc");
        let s_empty1 = rt::new_string("");
        let s_empty2 = rt::new_string("");

        rt::set_error(500, "stale");
        assert_eq!(crypto_ct_eq(s_tok as c_long, s_same as c_long), 1);
        assert_eq!(rt::error_code(), 0);

        rt::set_error(500, "stale");
        assert_eq!(crypto_ct_eq(s_tok as c_long, s_diff_first as c_long), 0);
        assert_eq!(rt::error_code(), 0);
        assert_eq!(crypto_ct_eq(s_tok as c_long, s_diff_mid as c_long), 0);
        assert_eq!(crypto_ct_eq(s_tok as c_long, s_diff_last as c_long), 0);

        rt::set_error(500, "stale");
        assert_eq!(crypto_ct_eq(s_tok as c_long, s_short as c_long), 0);
        assert_eq!(rt::error_code(), 0);

        assert_eq!(crypto_ct_eq(s_empty1 as c_long, s_empty2 as c_long), 1);
        assert_eq!(rt::error_code(), 0);
        assert_eq!(crypto_ct_eq(s_empty1 as c_long, s_tok as c_long), 0);
        assert_eq!(rt::error_code(), 0);

        for (a, b) in [
            (0 as c_long, s_tok as c_long),
            (s_tok as c_long, 0 as c_long),
            (0 as c_long, 0 as c_long),
            (42 as c_long, s_tok as c_long),
            (s_tok as c_long, 42 as c_long),
        ] {
            rt::clear_error();
            assert_eq!(crypto_ct_eq(a, b), 0);
            assert_eq!(rt::error_code(), 400);
        }

        let b1 = rt::new_bytes(b"\x00\x01\x00\x02");
        let b2 = rt::new_bytes(b"\x00\x01\x00\x02");
        let b_diff = rt::new_bytes(b"\x00\x01\x00\x03");
        let b_short = rt::new_bytes(b"\x00\x01");
        let b_empty1 = rt::new_bytes(b"");
        let b_empty2 = rt::new_bytes(b"");

        rt::set_error(500, "stale");
        assert_eq!(crypto_ct_eq_bytes(b1 as c_long, b2 as c_long), 1);
        assert_eq!(rt::error_code(), 0);
        assert_eq!(crypto_ct_eq_bytes(b1 as c_long, b_diff as c_long), 0);
        assert_eq!(rt::error_code(), 0);
        assert_eq!(crypto_ct_eq_bytes(b1 as c_long, b_short as c_long), 0);
        assert_eq!(rt::error_code(), 0);
        assert_eq!(crypto_ct_eq_bytes(b_empty1 as c_long, b_empty2 as c_long), 1);
        assert_eq!(rt::error_code(), 0);
        assert_eq!(crypto_ct_eq_bytes(b_empty1 as c_long, b1 as c_long), 0);
        assert_eq!(rt::error_code(), 0);

        for (a, b) in [
            (0 as c_long, b1 as c_long),
            (b1 as c_long, 0 as c_long),
            (0 as c_long, 0 as c_long),
            (42 as c_long, b1 as c_long),
            (b1 as c_long, 42 as c_long),
        ] {
            rt::clear_error();
            assert_eq!(crypto_ct_eq_bytes(a, b), 0);
            assert_eq!(rt::error_code(), 400);
        }

        for v in [
            s_tok,
            s_same,
            s_diff_first,
            s_diff_mid,
            s_diff_last,
            s_short,
            s_empty1,
            s_empty2,
            b1,
            b2,
            b_diff,
            b_short,
            b_empty1,
            b_empty2,
        ] {
            rt::drop_value(v);
        }
    }
}
