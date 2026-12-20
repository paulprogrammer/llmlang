use crate::auth::pct;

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_dates_and_sign_url_errors() {
        assert_eq!(utc(0), (1970, 1, 1, 0, 0, 0));
        assert_eq!(utc(1_765_843_200), (2025, 12, 16, 0, 0, 0));
        assert_eq!(utc(951_782_400), (2000, 2, 29, 0, 0, 0));

        assert_eq!(
            sign_url("svc@example.com", b"not-a-pem", "no-scheme", "b", "obj", "GET", 60, 0)
                .unwrap_err(),
            "bad endpoint"
        );
        assert_eq!(
            sign_url("svc@example.com", b"not-a-pem", "https://storage.googleapis.com", "b", "obj", "GET", 60, 0)
                .unwrap_err(),
            "bad private key"
        );
    }
}
