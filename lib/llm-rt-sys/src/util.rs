/// Shared environment-parsing and encoding helpers for component crates.

pub fn env_long(name: &str, dflt: i64, lo: i64, hi: i64) -> i64 {
    match std::env::var(name) {
        Ok(v) if !v.is_empty() => match v.parse::<i64>() {
            Ok(n) => n.clamp(lo, hi),
            Err(_) => dflt,
        },
        _ => dflt,
    }
}

pub fn env_ms(name: &str, dflt: i64) -> i64 {
    match std::env::var(name) {
        Ok(v) if !v.is_empty() => match v.parse::<i64>() {
            Ok(n) if n > 0 => n,
            _ => dflt,
        },
        _ => dflt,
    }
}

pub fn env_u64(k: &str, d: u64) -> u64 {
    std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d)
}

pub fn env_u64_max(name: &str, default: u64, max: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(default)
        .min(max)
}

#[inline]
pub fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(10 + b - b'a'),
        b'A'..=b'F' => Some(10 + b - b'A'),
        _ => None,
    }
}

/// Decodes `%XX` sequences in `src`; when `plus_as_space` is true, also turns `+` into `' '`
/// (HTTP query/form decoding). Invalid/truncated `%` sequences are kept verbatim.
pub fn percent_decode_bytes(src: &[u8], plus_as_space: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(src.len());
    let mut i = 0;
    while i < src.len() {
        if plus_as_space && src[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if src[i] == b'%' && i + 2 < src.len() {
            if let (Some(h1), Some(h2)) = (hex_val(src[i + 1]), hex_val(src[i + 2])) {
                out.push((h1 << 4) | h2);
                i += 3;
                continue;
            }
            out.push(b'%');
            i += 1;
        } else {
            out.push(src[i]);
            i += 1;
        }
    }
    out
}

pub fn percent_decode(s: &str) -> String {
    let out = percent_decode_bytes(s.as_bytes(), false);
    String::from_utf8_lossy(&out).into_owned()
}

pub fn percent_encode_bytes(src: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(src.len());
    for &b in src {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

pub fn userinfo_encode(inp: &str) -> String {
    percent_encode_bytes(inp.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_and_percent_decode_valid_and_malformed() {
        assert_eq!(hex_val(b'0'), Some(0));
        assert_eq!(hex_val(b'f'), Some(15));
        assert_eq!(hex_val(b'A'), Some(10));
        assert_eq!(hex_val(b'g'), None);

        assert_eq!(percent_decode("a%2Fb%20c+d"), "a/b c+d");
        assert_eq!(percent_decode_bytes(b"hello+world%21", true), b"hello world!");
        // Truncated or invalid `%` escapes stay literal instead of panicking.
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%ZZ%2"), "%ZZ%2");
    }

    #[test]
    fn userinfo_and_percent_encode_preserves_unreserved_and_escapes_special() {
        assert_eq!(percent_encode_bytes(b""), "");
        assert_eq!(percent_encode_bytes(b"hello world+a&b=c?d/e#f%g"), "hello%20world%2Ba%26b%3Dc%3Fd%2Fe%23f%25g");
        assert_eq!(percent_encode_bytes("é".as_bytes()), "%C3%A9");
        assert_eq!(userinfo_encode("alice_1-2.3~"), "alice_1-2.3~");
        assert_eq!(userinfo_encode("p@ss:w/ord?"), "p%40ss%3Aw%2Ford%3F");
    }

    #[test]
    fn env_helpers_clamp_and_handle_invalid_values() {
        let missing = "LLM_RT_UTIL_UNIT_MISSING_VAR";
        assert_eq!(env_long(missing, 42, 1, 100), 42);
        assert_eq!(env_ms(missing, 5000), 5000);
        assert_eq!(env_u64(missing, 7), 7);
        assert_eq!(env_u64_max(missing, 90, 60), 60);

        std::env::set_var("LLM_RT_UTIL_BAD_INT", "not-a-num");
        assert_eq!(env_long("LLM_RT_UTIL_BAD_INT", 15, 0, 50), 15);
        assert_eq!(env_ms("LLM_RT_UTIL_BAD_INT", 300), 300);

        std::env::set_var("LLM_RT_UTIL_ZERO", "0");
        assert_eq!(env_ms("LLM_RT_UTIL_ZERO", 300), 300);
        assert_eq!(env_long("LLM_RT_UTIL_ZERO", 15, 5, 50), 5);

        std::env::set_var("LLM_RT_UTIL_HUGE", "99999");
        assert_eq!(env_long("LLM_RT_UTIL_HUGE", 15, 5, 50), 50);
    }
}
