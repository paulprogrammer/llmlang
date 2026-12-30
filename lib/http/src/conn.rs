use crate::parse::{is_field_vchar, is_tchar};
use crate::server::HttpServer;
use llm_rt_sys as rt;
use std::ffi::{c_char, c_int, c_long, c_void};
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::Arc;

#[inline]
pub(crate) const fn ms(x: i64) -> i64 {
    x.saturating_mul(1_000_000)
}

#[repr(C)]
pub struct LlmTlsOps {
    pub config_init: extern "C" fn(*const c_char, *const c_char, c_int) -> *mut c_void,
    pub ctx_init: extern "C" fn(*mut c_void, *mut c_int) -> *mut c_void,
    pub handshake_until: extern "C" fn(*mut c_void, c_int, c_long) -> c_int,
    pub read: extern "C" fn(*mut c_void, *mut u8, usize) -> isize,
    pub write: extern "C" fn(*mut c_void, *const u8, usize) -> isize,
}

#[no_mangle]
pub static llm_tls_ops: AtomicPtr<LlmTlsOps> = AtomicPtr::new(null_mut());

#[inline]
pub(crate) fn tls_ops() -> Option<&'static LlmTlsOps> {
    let p = llm_tls_ops.load(Ordering::Acquire);
    // SAFETY: `llm_tls_register` only publishes `'static` `LlmTlsOps` vtables.
    unsafe { p.as_ref() }
}

pub(crate) fn listen_tcp(addr: (IpAddr, u16)) -> Option<(TcpListener, i32)> {
    let listener = match TcpListener::bind(SocketAddr::new(addr.0, addr.1)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("listen: {}", e);
            return None;
        }
    };
    if let Err(e) = listener.set_nonblocking(true) {
        eprintln!("nonblocking: {}", e);
        return None;
    }
    let local_port = listener.local_addr().map(|a| a.port() as i32).unwrap_or(addr.1 as i32);
    Some((listener, local_port))
}

/// Accepts one connection on `listener`, waiting up to `deadline` (0 = forever).
/// Returns `Ok((stream, peer_ip, peer_port))`, `Err(-2)` on deadline, or `Err(-1)` on error.
pub(crate) fn accept_conn(listener: &TcpListener, deadline: i64) -> Result<(TcpStream, String, i32), c_int> {
    let sfd = listener.as_raw_fd();
    loop {
        match listener.accept() {
            Ok((stream, peer)) => {
                let _ = stream.set_nonblocking(true);
                let _ = stream.set_nodelay(true);
                return Ok((stream, peer.ip().to_string(), peer.port() as i32));
            }
            Err(e)
                if e.kind() == ErrorKind::Interrupted
                    || e.kind() == ErrorKind::ConnectionAborted =>
            {
                continue;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                if rt::wait_fd(sfd, rt::LLM_WAIT_READ, deadline) <= 0 {
                    return Err(-2);
                }
            }
            Err(_) => return Err(-1),
        }
    }
}

pub(crate) fn install_stop_signals(handler: extern "C" fn(c_int)) {
    // SAFETY: installs async-signal-safe `handler` for SIGTERM/SIGINT and ignores SIGPIPE.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handler as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(libc::SIGTERM, &sa, null_mut());
        libc::sigaction(libc::SIGINT, &sa, null_mut());
    }
}

/// Heap-pinned connection state (`&mut (*c).fd` is stored by mbedTLS BIO callbacks).
pub(crate) struct HttpConn {
    pub(crate) stream: TcpStream,
    pub(crate) fd: c_int,
    pub(crate) tls_ctx: *mut c_void,
    pub(crate) buf: Vec<u8>,
    pub(crate) server: Arc<HttpServer>,
    pub(crate) close_after: bool,
    pub(crate) responded: bool,
    pub(crate) requests: i64,
    pub(crate) current: c_long, // RT_TYPE_SOCKET HttpRequest handle being dispatched (for panic hook)
    pub(crate) peer_ip: String,
    pub(crate) peer_port: i32,
    pub(crate) local_port: i32,
    pub(crate) protocol_major: i32,
}

impl HttpConn {
    pub(crate) fn new(
        stream: TcpStream,
        server: Arc<HttpServer>,
        peer_ip: String,
        peer_port: i32,
    ) -> Box<Self> {
        let fd = stream.as_raw_fd();
        let local_port = server.local_port;
        Box::new(HttpConn {
            stream,
            fd,
            tls_ctx: null_mut(),
            buf: Vec::with_capacity(8192),
            server,
            close_after: false,
            responded: false,
            requests: 0,
            current: 0,
            peer_ip,
            peer_port,
            local_port,
            protocol_major: 1,
        })
    }
}

impl Drop for HttpConn {
    fn drop(&mut self) {
        if !self.tls_ctx.is_null() {
            rt::drop_value(self.tls_ctx as i64);
            self.tls_ctx = null_mut();
        }
        self.fd = -1;
        // `self.stream` drops automatically after `Drop::drop`, closing the fd.
    }
}

/// Reads more bytes into the connection buffer. Returns bytes read, 0 on EOF,
/// -1 on error and -2 on deadline.
pub(crate) fn conn_fill(c: &mut HttpConn, deadline: i64) -> c_long {
    let mut tmp = [0u8; 16384];
    loop {
        if !c.tls_ctx.is_null() {
            let n = match tls_ops() {
                Some(ops) => (ops.read)(c.tls_ctx, tmp.as_mut_ptr(), tmp.len()),
                None => return -1,
            };
            if n > 0 {
                c.buf.extend_from_slice(&tmp[..n as usize]);
                return n as c_long;
            }
            if n == 0 {
                return 0;
            }
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if err == libc::EINTR {
                continue;
            }
            if err != libc::EAGAIN && err != libc::EWOULDBLOCK {
                return -1;
            }
        } else {
            match (&c.stream).read(&mut tmp) {
                Ok(0) => return 0,
                Ok(n) => {
                    c.buf.extend_from_slice(&tmp[..n]);
                    return n as c_long;
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(_) => return -1,
            }
        }
        let r = rt::wait_fd(c.fd, rt::LLM_WAIT_READ, deadline);
        if r == 0 {
            return -2;
        }
        if r < 0 {
            return -1;
        }
    }
}

pub(crate) fn conn_write_all(c: &HttpConn, mut data: &[u8]) -> bool {
    let timeout_ms = c.server.write_timeout_ms.load(Ordering::Relaxed);
    let deadline = rt::monotonic_ns() + ms(timeout_ms);
    while !data.is_empty() {
        if !c.tls_ctx.is_null() {
            let n = match tls_ops() {
                Some(ops) => (ops.write)(c.tls_ctx, data.as_ptr(), data.len()),
                None => return false,
            };
            if n > 0 {
                data = &data[n as usize..];
                continue;
            }
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if n < 0 && err == libc::EINTR {
                continue;
            }
            if n < 0 && (err == libc::EAGAIN || err == libc::EWOULDBLOCK) {
                if rt::wait_fd(c.fd, rt::LLM_WAIT_WRITE | rt::LLM_WAIT_READ, deadline) <= 0 {
                    return false;
                }
                continue;
            }
            return false;
        } else {
            match (&c.stream).write(data) {
                Ok(0) => return false,
                Ok(n) => data = &data[n..],
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    if rt::wait_fd(c.fd, rt::LLM_WAIT_WRITE, deadline) <= 0 {
                        return false;
                    }
                }
                Err(_) => return false,
            }
        }
    }
    true
}

pub(crate) fn conn_consume(c: &mut HttpConn, n: usize) {
    let len = c.buf.len();
    if n >= len {
        c.buf.clear();
        return;
    }
    c.buf.copy_within(n..len, 0);
    c.buf.truncate(len - n);
}

pub(crate) fn conn_start_tls(c: &mut HttpConn) -> bool {
    let tls_cfg = c.server.tls_config.load(Ordering::Acquire);
    if tls_cfg.is_null() {
        return true;
    }
    let Some(ops) = tls_ops() else {
        return false;
    };
    let header_timeout_ms = c.server.header_timeout_ms.load(Ordering::Relaxed);
    let ctx = (ops.ctx_init)(tls_cfg, &mut c.fd as *mut c_int);
    c.tls_ctx = ctx;
    if ctx.is_null() {
        return false;
    }
    let deadline = rt::monotonic_ns() + ms(header_timeout_ms);
    (ops.handshake_until)(ctx, c.fd, deadline as c_long) == 0
}

pub(crate) fn reason_phrase(status: c_int) -> &'static str {
    match status {
        100 => "Continue",
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        410 => "Gone",
        411 => "Length Required",
        412 => "Precondition Failed",
        413 => "Content Too Large",
        414 => "URI Too Long",
        415 => "Unsupported Media Type",
        417 => "Expectation Failed",
        422 => "Unprocessable Content",
        428 => "Precondition Required",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Status",
    }
}

pub(crate) fn has_header_line(headers: Option<&[u8]>, name: &[u8]) -> bool {
    let Some(h) = headers else {
        return false;
    };
    for line in h.split(|&b| b == b'\n') {
        if line.len() > name.len()
            && line[..name.len()].eq_ignore_ascii_case(name)
            && line[name.len()] == b':'
        {
            return true;
        }
    }
    false
}

pub(crate) fn validate_reply_headers(headers: &[u8]) -> bool {
    if memchr::memchr(b'\r', headers).is_some() || memchr::memchr(b'\0', headers).is_some() {
        return false;
    }
    for line in headers.split(|&b| b == b'\n') {
        if line.is_empty() {
            continue;
        }
        let Some(colon) = memchr::memchr(b':', line) else {
            return false;
        };
        let name = &line[..colon];
        if name.is_empty() || !name.iter().all(|&b| is_tchar(b)) {
            return false;
        }
        if name.eq_ignore_ascii_case(b"Content-Length")
            || name.eq_ignore_ascii_case(b"Transfer-Encoding")
            || name.eq_ignore_ascii_case(b"Connection")
        {
            return false;
        }
        let val = &line[colon + 1..];
        if !val.iter().all(|&b| is_field_vchar(b)) {
            return false;
        }
    }
    true
}

pub(crate) fn conn_reply(
    c: &mut HttpConn,
    mut status: c_int,
    headers: Option<&[u8]>,
    body: &[u8],
    close_conn: bool,
) -> bool {
    if c.responded {
        return false;
    }
    if let Some(h) = headers {
        if !validate_reply_headers(h) {
            return false; // header injection / framing guard
        }
    }
    c.responded = true;
    if close_conn {
        c.close_after = true;
    }
    if !(100..=999).contains(&status) {
        status = 500;
    }

    let mut head = Vec::with_capacity(256 + headers.map_or(0, |h| h.len() + 32));
    let _ = write!(head, "HTTP/1.1 {} {}\r\n", status, reason_phrase(status));
    if !has_header_line(headers, b"Content-Type") && status != 204 && status != 304 {
        let first = body
            .iter()
            .copied()
            .find(|&b| !matches!(b, b' ' | b'\n' | b'\r' | b'\t'));
        let ctype = if matches!(first, Some(b'{') | Some(b'[')) {
            "application/json; charset=utf-8"
        } else {
            "text/plain; charset=utf-8"
        };
        let _ = write!(head, "Content-Type: {}\r\n", ctype);
    }
    if let Some(h) = headers {
        for line in h.split(|&b| b == b'\n') {
            if !line.is_empty() {
                head.extend_from_slice(line);
                head.extend_from_slice(b"\r\n");
            }
        }
    }
    if c.server.shutting_down.load(Ordering::SeqCst) {
        c.close_after = true;
    }
    let _ = write!(
        head,
        "Content-Length: {}\r\nConnection: {}\r\n\r\n",
        body.len(),
        if c.close_after { "close" } else { "keep-alive" }
    );
    let mut ok = conn_write_all(c, &head);
    if ok && !body.is_empty() {
        ok = conn_write_all(c, body);
    }
    if !ok {
        c.close_after = true;
    }
    ok
}

/// Lingering close: half-close, then discard unread client input for a bounded
/// time and volume so the kernel does not RST the client before it reads our error.
pub(crate) fn conn_linger(c: &HttpConn) {
    let _ = c.stream.shutdown(Shutdown::Write);
    let deadline = rt::monotonic_ns() + ms(1000);
    let mut discarded = 0usize;
    let mut sink = [0u8; 16384];
    while discarded < (4usize << 20) {
        match (&c.stream).read(&mut sink) {
            Ok(0) => break,
            Ok(n) => discarded += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                if rt::wait_fd(c.fd, rt::LLM_WAIT_READ, deadline) <= 0 {
                    break;
                }
            }
            Err(_) => break,
        }
    }
}

pub(crate) fn reply_error(c: &mut HttpConn, status: c_int, msg: &str) {
    conn_reply(
        c,
        status,
        Some(b"Content-Type: text/plain; charset=utf-8"),
        msg.as_bytes(),
        true,
    );
    if c.tls_ctx.is_null() {
        conn_linger(c);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn has_header_line_and_reason_phrases() {
        assert!(has_header_line(Some(b"X-A: 1\ncontent-type: text/html"), b"Content-Type"));
        assert!(!has_header_line(Some(b"X-Content-Type: a"), b"Content-Type"));
        assert!(!has_header_line(None, b"Content-Type"));

        assert_eq!(reason_phrase(200), "OK");
        assert_eq!(reason_phrase(413), "Content Too Large");
        assert_eq!(reason_phrase(431), "Request Header Fields Too Large");
        assert_eq!(reason_phrase(999), "Status");

        assert!(validate_reply_headers(b"X-Ok: hello\nContent-Type: application/json"));
        assert!(!validate_reply_headers(b"X-Bad: a\r\nSet-Cookie: x=1"));
        assert!(!validate_reply_headers(b"X-Null: a\x00b"));
        assert!(!validate_reply_headers(b"NoColonHeader"));
        assert!(!validate_reply_headers(b"Content-Length: 99"));
        assert!(!validate_reply_headers(b"Transfer-Encoding: chunked"));
        assert!(!validate_reply_headers(b"Connection: keep-alive"));
    }
}
