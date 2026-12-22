//! Strict RFC 9112 HTTP/1.1 request head parser (replaces `picohttpparser`).

pub const MAX_HEADERS: usize = 100;

#[derive(Debug, PartialEq, Eq)]
pub struct ParsedHeader<'a> {
    pub name: &'a [u8],
    pub value: &'a [u8],
}

#[derive(Debug, PartialEq, Eq)]
pub struct ParsedRequest<'a> {
    pub method: &'a [u8],
    pub path: &'a [u8],
    pub minor_version: i32,
    pub headers: Vec<ParsedHeader<'a>>,
    pub consumed: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ParseStatus<'a> {
    Complete(ParsedRequest<'a>),
    Partial,
    Error,
}

/// RFC 9110 token characters (`tchar`).
#[inline]
pub(crate) fn is_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

/// Printable ASCII without spaces or control chars for request-target.
#[inline]
fn is_target_char(b: u8) -> bool {
    (0x21..=0x7e).contains(&b)
}

/// Valid header field value character: HTAB, SP..=~, or obs-text (0x80..=0xff).
#[inline]
pub(crate) fn is_field_vchar(b: u8) -> bool {
    b == b'\t' || (0x20..=0x7e).contains(&b) || b >= 0x80
}

fn split_line(buf: &[u8]) -> Result<Option<(&[u8], usize)>, ()> {
    let Some(nl) = memchr::memchr(b'\n', buf) else {
        // Reject bare CR followed by something other than LF before we wait forever.
        if let Some(cr) = memchr::memchr(b'\r', buf) {
            if cr + 1 < buf.len() {
                return Err(());
            }
        }
        return Ok(None);
    };
    if nl == 0 || buf[nl - 1] != b'\r' {
        return Err(());
    }
    let line = &buf[..nl - 1];
    if memchr::memchr(b'\r', line).is_some() {
        return Err(());
    }
    Ok(Some((line, nl + 1)))
}

pub fn parse_request<'a>(buf: &'a [u8]) -> ParseStatus<'a> {
    let mut pos = 0usize;

    // Request line: METHOD SP request-target SP HTTP/1.<0|1> CRLF
    let req_line = match split_line(buf) {
        Ok(Some((line, adv))) => {
            pos += adv;
            line
        }
        Ok(None) => return ParseStatus::Partial,
        Err(()) => return ParseStatus::Error,
    };

    let Some(sp1) = memchr::memchr(b' ', req_line) else {
        return ParseStatus::Error;
    };
    let method = &req_line[..sp1];
    if method.is_empty() || !method.iter().all(|&b| is_tchar(b)) {
        return ParseStatus::Error;
    }

    let rest = &req_line[sp1 + 1..];
    let Some(sp2) = memchr::memchr(b' ', rest) else {
        return ParseStatus::Error;
    };
    let path = &rest[..sp2];
    if path.is_empty() || !path.iter().all(|&b| is_target_char(b)) {
        return ParseStatus::Error;
    }

    let ver = &rest[sp2 + 1..];
    let minor_version = match ver {
        b"HTTP/1.0" => 0,
        b"HTTP/1.1" => 1,
        _ => return ParseStatus::Error,
    };

    let mut headers = Vec::new();
    loop {
        let (line, adv) = match split_line(&buf[pos..]) {
            Ok(Some(v)) => v,
            Ok(None) => return ParseStatus::Partial,
            Err(()) => return ParseStatus::Error,
        };
        pos += adv;
        if line.is_empty() {
            return ParseStatus::Complete(ParsedRequest {
                method,
                path,
                minor_version,
                headers,
                consumed: pos,
            });
        }
        if headers.len() >= MAX_HEADERS {
            return ParseStatus::Error;
        }
        let Some(colon) = memchr::memchr(b':', line) else {
            return ParseStatus::Error;
        };
        let name = &line[..colon];
        // RFC 9112 5.1: no whitespace between field-name and colon; non-empty token.
        if name.is_empty() || !name.iter().all(|&b| is_tchar(b)) {
            return ParseStatus::Error;
        }
        let mut val = &line[colon + 1..];
        while let Some(&b) = val.first() {
            if b == b' ' || b == b'\t' {
                val = &val[1..];
            } else {
                break;
            }
        }
        while let Some(&b) = val.last() {
            if b == b' ' || b == b'\t' {
                val = &val[..val.len() - 1];
            } else {
                break;
            }
        }
        if !val.iter().all(|&b| is_field_vchar(b)) {
            return ParseStatus::Error;
        }
        headers.push(ParsedHeader { name, value: val });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_and_pipelined_requests() {
        let raw = b"POST /orders?x=1 HTTP/1.1\r\nHost: example.com\r\nX-Test:  hello world \t\r\n\r\nBODY";
        match parse_request(raw) {
            ParseStatus::Complete(r) => {
                assert_eq!(r.method, b"POST");
                assert_eq!(r.path, b"/orders?x=1");
                assert_eq!(r.minor_version, 1);
                assert_eq!(r.headers.len(), 2);
                assert_eq!(r.headers[0].name, b"Host");
                assert_eq!(r.headers[0].value, b"example.com");
                assert_eq!(r.headers[1].name, b"X-Test");
                assert_eq!(r.headers[1].value, b"hello world");
                assert_eq!(&raw[r.consumed..], b"BODY");
            }
            other => panic!("expected Complete, got {:?}", other),
        }
    }

    #[test]
    fn rejects_malformed_and_detects_partial() {
        assert_eq!(parse_request(b"GET / HTTP/1.1\r\nHost: x\r\n"), ParseStatus::Partial);
        assert_eq!(parse_request(b"BADLINE\r\n\r\n"), ParseStatus::Error);
        assert_eq!(parse_request(b"GET / HTTP/2.0\r\n\r\n"), ParseStatus::Error);
        assert_eq!(parse_request(b"GET / a HTTP/1.1\r\n\r\n"), ParseStatus::Error);
        assert_eq!(parse_request(b"GET / HTTP/1.1\r\nBad Header : v\r\n\r\n"), ParseStatus::Error);
        assert_eq!(parse_request(b"GET / HTTP/1.1\r\nX-Null: a\x00b\r\n\r\n"), ParseStatus::Error);
        assert_eq!(parse_request(b"GET / HTTP/1.1\r\nX-Cr: a\rb\r\n\r\n"), ParseStatus::Error);
        assert_eq!(parse_request(b"GET / HTTP/1.1\nHost: x\r\n\r\n"), ParseStatus::Error);
        assert_eq!(parse_request(b"GET / HTTP/1.1\r\nHost: x\n\r\n"), ParseStatus::Error);
        assert_eq!(parse_request(b"GET / HTTP/1.1\r\nHost: x\r\n\n"), ParseStatus::Error);
    }

    #[test]
    fn fuzz_http_parser_never_panics() {
        let mut state: u64 = 0x4854_5450_F022_0001;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let seeds: &[&[u8]] = &[
            b"GET / HTTP/1.1\r\nHost: a\r\n\r\n",
            b"POST /items?a=1&b=2 HTTP/1.0\r\nContent-Length: 99999999999999999\r\nTransfer-Encoding: chunked\r\n\r\n",
            b"HEAD /path\x00bad HTTP/1.1\nX: y\n\n",
            b"",
            b"\r\n\r\n",
        ];
        for i in 0..2200usize {
            let mut buf = if i < seeds.len() * 20 {
                seeds[i % seeds.len()].to_vec()
            } else {
                let len = (next() as usize) % 512;
                (0..len).map(|_| (next() & 0xff) as u8).collect()
            };
            if i % 3 == 0 && !buf.is_empty() {
                for _ in 0..3 {
                    let pos = (next() as usize) % buf.len();
                    let val = match next() % 6 {
                        0 => b'\r',
                        1 => b'\n',
                        2 => b':',
                        3 => b' ',
                        4 => 0,
                        _ => (next() & 0xff) as u8,
                    };
                    buf[pos] = val;
                }
            }
            if let ParseStatus::Complete(req) = parse_request(&buf) {
                assert!(req.consumed <= buf.len());
                assert!(req.headers.len() <= MAX_HEADERS);
            }
        }
        // Header flood (> MAX_HEADERS) must cleanly reject
        let mut flood = b"GET / HTTP/1.1\r\n".to_vec();
        for n in 0..=MAX_HEADERS {
            flood.extend_from_slice(format!("X-H{}: v\r\n", n).as_bytes());
        }
        flood.extend_from_slice(b"\r\n");
        assert_eq!(parse_request(&flood), ParseStatus::Error);
    }
}
