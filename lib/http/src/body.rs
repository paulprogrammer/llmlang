use crate::conn::{conn_consume, conn_fill, conn_write_all};
use crate::server::{with_request, HttpRequest};
use std::ffi::{c_int, c_long};
use std::sync::atomic::Ordering;

/// Safe pull-style reader over an HTTP request body for Rust components (`spool`, `multipart`).
pub struct BodyReader {
    req: c_long,
}

impl BodyReader {
    /// `None` when `v` is not an HTTP request.
    pub fn new(v: i64) -> Option<BodyReader> {
        with_request(v as c_long, |_| ())?;
        Some(BodyReader { req: v as c_long })
    }

    /// `Ok(0)` at the end of the body; `Err(status)` when the transport failed
    /// (400 malformed, 408 timeout, 413 too large).
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize, i32> {
        with_request(self.req, |req| {
            let n = req_body_read(req, buf);
            if n < 0 {
                let code = req.body_error;
                Err(if code == 0 { 400 } else { code })
            } else {
                Ok(n as usize)
            }
        })
        .unwrap_or(Err(400))
    }

    pub fn header(&self, name: &str) -> Option<String> {
        let target = name.as_bytes();
        with_request(self.req, |req| {
            let mut found: Option<&str> = None;
            for (k, v) in &req.headers {
                if k.as_bytes().eq_ignore_ascii_case(target) {
                    if found.is_some() {
                        llm_rt_sys::set_error(400, "http: duplicate request header");
                        return None;
                    }
                    found = Some(v.as_str());
                }
            }
            found.map(str::to_string)
        })
        .flatten()
    }

    pub fn max_body(&self) -> i64 {
        with_request(self.req, |req| {
            req.conn()
                .map(|c| c.server.max_body.load(Ordering::Relaxed))
                .unwrap_or(0)
        })
        .unwrap_or(0)
    }
}

pub(crate) fn parse_chunk_size_line(line: &[u8]) -> Result<i64, c_int> {
    let mut trimmed = line.strip_suffix(b"\r\n").ok_or(400)?;
    if memchr::memchr(b'\r', trimmed).is_some() || memchr::memchr(b'\0', trimmed).is_some() {
        return Err(400);
    }
    let mut size: i64 = 0;
    let mut digits = 0usize;
    for &ch in trimmed {
        let v = match ch {
            b'0'..=b'9' => (ch - b'0') as i64,
            b'a'..=b'f' => (ch - b'a' + 10) as i64,
            b'A'..=b'F' => (ch - b'A' + 10) as i64,
            _ => break,
        };
        digits += 1;
        if digits > 15 {
            return Err(413);
        }
        size = size * 16 + v;
    }
    if digits == 0 {
        return Err(400);
    }
    trimmed = &trimmed[digits..];
    while let Some(&b) = trimmed.first() {
        if b == b' ' || b == b'\t' {
            trimmed = &trimmed[1..];
        } else {
            break;
        }
    }
    if !trimmed.is_empty() {
        if !trimmed.starts_with(b";")
            || !trimmed[1..]
                .iter()
                .all(|&b| b == b'\t' || (0x20..=0x7e).contains(&b))
        {
            return Err(400);
        }
    }
    Ok(size)
}

fn body_fail(req: &mut HttpRequest, status: c_int) -> c_long {
    req.body_error = status;
    req.body_done = true;
    if let Some(c) = req.conn_mut() {
        c.close_after = true; // framing is unknown now
    }
    -1
}

fn body_need(req: &mut HttpRequest) -> bool {
    let need_continue = req.expect_continue && !req.continue_sent;
    let body_deadline = req.body_deadline;
    let Some(c) = req.conn_mut() else {
        return false;
    };
    if !c.buf.is_empty() {
        return true;
    }
    if need_continue {
        req.continue_sent = true;
        let Some(c) = req.conn_mut() else {
            return false;
        };
        if !conn_write_all(c, b"HTTP/1.1 100 Continue\r\n\r\n") {
            body_fail(req, 400);
            return false;
        }
    }
    let Some(c) = req.conn_mut() else {
        return false;
    };
    let n = conn_fill(c, body_deadline);
    if n == -2 {
        body_fail(req, 408);
        return false;
    }
    if n <= 0 {
        body_fail(req, 400);
        return false;
    }
    true
}

pub(crate) fn req_body_read(req: &mut HttpRequest, buf: &mut [u8]) -> c_long {
    if req.conn.is_null() || req.body_error != 0 {
        return -1;
    }
    if req.body_done || buf.is_empty() {
        return 0;
    }
    let Some(max_body) = req
        .conn()
        .map(|c| c.server.max_body.load(Ordering::Relaxed))
    else {
        return -1;
    };

    if !req.chunked {
        if req.body_remaining <= 0 {
            req.body_done = true;
            return 0;
        }
        if !body_need(req) {
            return -1;
        }
        let remaining = req.body_remaining as usize;
        let n = {
            let c = req.conn_mut().unwrap();
            let n = c.buf.len().min(remaining).min(buf.len());
            buf[..n].copy_from_slice(&c.buf[..n]);
            conn_consume(c, n);
            n
        };
        req.body_remaining -= n as i64;
        req.body_total += n as i64;
        if req.body_remaining == 0 {
            req.body_done = true;
        }
        return n as c_long;
    }

    // Chunked decoding. chunk_state: 0 = expect size line, 1 = in data,
    // 2 = expect CRLF after data, 3 = trailers.
    loop {
        if req.chunk_state == 1 {
            if !body_need(req) {
                return -1;
            }
            let chunk_rem = req.chunk_remaining as usize;
            let avail = req.conn().unwrap().buf.len().min(chunk_rem).min(buf.len());
            if req.body_total + avail as i64 > max_body {
                return body_fail(req, 413);
            }
            {
                let c = req.conn_mut().unwrap();
                buf[..avail].copy_from_slice(&c.buf[..avail]);
                conn_consume(c, avail);
            }
            req.chunk_remaining -= avail as i64;
            req.body_total += avail as i64;
            if req.chunk_remaining == 0 {
                req.chunk_state = 2;
            }
            return avail as c_long;
        }
        let nl = memchr::memchr(b'\n', &req.conn().unwrap().buf);
        let Some(nl) = nl else {
            if req.conn().unwrap().buf.len() > 1024 {
                return body_fail(req, 400);
            }
            if !body_need(req) {
                return -1;
            }
            if memchr::memchr(b'\n', &req.conn().unwrap().buf).is_none() {
                let dl = req.body_deadline;
                let n = conn_fill(req.conn_mut().unwrap(), dl);
                if n == -2 {
                    return body_fail(req, 408);
                }
                if n <= 0 {
                    return body_fail(req, 400);
                }
            }
            continue;
        };
        let line_len = nl + 1;
        if req.chunk_state == 2 {
            let valid = {
                let c = req.conn().unwrap();
                line_len == 2 && c.buf[0] == b'\r' && c.buf[1] == b'\n'
            };
            if !valid {
                return body_fail(req, 400);
            }
            conn_consume(req.conn_mut().unwrap(), line_len);
            req.chunk_state = 0;
            continue;
        }
        if req.chunk_state == 3 {
            let (empty, bad_trailer) = {
                let c = req.conn().unwrap();
                let line = &c.buf[..line_len];
                match line.strip_suffix(b"\r\n") {
                    Some(b"") => (true, false),
                    Some(stripped) => {
                        let bad = memchr::memchr(b'\r', stripped).is_some()
                            || memchr::memchr(b'\0', stripped).is_some()
                            || memchr::memchr(b':', stripped).is_none();
                        (false, bad)
                    }
                    None => (false, true),
                }
            };
            conn_consume(req.conn_mut().unwrap(), line_len);
            if empty {
                req.body_done = true;
                return 0;
            }
            if bad_trailer {
                return body_fail(req, 400);
            }
            let max_header = req
                .conn()
                .map(|c| c.server.max_header.load(Ordering::Relaxed) as usize)
                .unwrap_or(64 * 1024);
            req.trailer_lines = req.trailer_lines.saturating_add(1);
            req.trailer_bytes = req.trailer_bytes.saturating_add(line_len);
            if req.trailer_bytes > max_header || req.trailer_lines > crate::parse::MAX_HEADERS {
                return body_fail(req, 431);
            }
            continue; // trailer field: ignored
        }
        let parsed_chunk = parse_chunk_size_line(&req.conn().unwrap().buf[..line_len]);
        let size = match parsed_chunk {
            Ok(s) => s,
            Err(code) => return body_fail(req, code),
        };
        conn_consume(req.conn_mut().unwrap(), line_len);
        if size == 0 {
            req.chunk_state = 3;
            continue;
        }
        if req.body_total + size > max_body {
            return body_fail(req, 413);
        }
        req.chunk_remaining = size;
        req.chunk_state = 1;
    }
}

pub(crate) fn read_full_body_vec(req: &mut HttpRequest) -> Option<Vec<u8>> {
    let init_cap = if req.content_length > 0 {
        (req.content_length as usize).min(64 * 1024)
    } else {
        4096
    };
    let mut tmp = Vec::with_capacity(init_cap);
    let mut chunk = [0u8; 8192];
    loop {
        let n = req_body_read(req, &mut chunk);
        if n < 0 {
            return None;
        }
        if n == 0 {
            break;
        }
        tmp.extend_from_slice(&chunk[..n as usize]);
    }
    Some(tmp)
}

pub(crate) fn drain_body(req: &mut HttpRequest) {
    if req.body_done || req.body_error != 0 {
        return;
    }
    if (!req.chunked && req.body_remaining > 256 * 1024)
        || (req.expect_continue && !req.continue_sent)
    {
        if let Some(c) = req.conn_mut() {
            c.close_after = true;
        }
        return;
    }
    let mut sink = [0u8; 8192];
    let mut drained: i64 = 0;
    while drained < 256 * 1024 {
        let n = req_body_read(req, &mut sink);
        if n <= 0 {
            break;
        }
        drained += n as i64;
    }
    if !req.body_done {
        if let Some(c) = req.conn_mut() {
            c.close_after = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_size_line_valid_and_invalid() {
        assert_eq!(parse_chunk_size_line(b"1a;ext=1\r\n"), Ok(0x1a));
        assert_eq!(parse_chunk_size_line(b"5 \t;ext=1\r\n"), Ok(5));
        assert_eq!(parse_chunk_size_line(b"5 \t;ext=1\n"), Err(400));
        assert_eq!(parse_chunk_size_line(b"0\r\n"), Ok(0));
        assert_eq!(parse_chunk_size_line(b"0\n"), Err(400));
        assert_eq!(parse_chunk_size_line(b"xyz\r\n"), Err(400));
        assert_eq!(parse_chunk_size_line(b"10xyz\r\n"), Err(400));
        assert_eq!(parse_chunk_size_line(b"10\rfoo\r\n"), Err(400));
        assert_eq!(parse_chunk_size_line(b"\r\n"), Err(400));
        assert_eq!(parse_chunk_size_line(b"ffffffffffffffff\r\n"), Err(413));
    }
}
