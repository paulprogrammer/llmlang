//! core-http-server: HTTP/1.1 server on core-tasks, request parser, route
//! guards, request context, and percent decoding.
//!
//! `rt` programs call `http serve_rt`: an acceptor task hands each accepted
//! connection to its own task (round-robin over carriers), which serves
//! keep-alive requests one after another and calls the generated dispatcher
//! for each. Request heads, bodies, idle keep-alive gaps and writes each have
//! their own deadline, request bodies are read lazily (streamed by components,
//! or buffered by `srv 3`), and bodies above `max_body` are refused with 413
//! before any handler runs. The legacy `( server` accept path uses the same
//! parser and limits but serves one request per connection.

mod parse;

use llm_rt_sys as rt;
use llm_rt_sys::raw;
use parse::{parse_request, ParseStatus};
use std::cell::UnsafeCell;
use std::ffi::{c_char, c_int, c_long, c_void, CStr};
use std::io::Write;
use std::mem::size_of;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicPtr, AtomicUsize, Ordering};

#[cfg(test)]
extern crate llm_db;
#[cfg(test)]
extern crate llm_memory;

#[inline]
const fn ms(x: i64) -> i64 {
    x.saturating_mul(1_000_000)
}

#[cfg(target_os = "linux")]
const SEND_FLAGS: c_int = libc::MSG_NOSIGNAL;
#[cfg(not(target_os = "linux"))]
const SEND_FLAGS: c_int = 0;

// ---------------------------------------------------------------------------
// Opt-in component hooks (TLS + outbound HTTP client)
// ---------------------------------------------------------------------------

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

#[no_mangle]
pub static llm_http_client_hook: AtomicUsize = AtomicUsize::new(0);

#[no_mangle]
pub extern "C" fn llm_tls_register(ops: *const LlmTlsOps) {
    llm_tls_ops.store(ops as *mut LlmTlsOps, Ordering::Release);
}

#[no_mangle]
pub extern "C" fn llm_http_client_register(hook: Option<raw::HttpClientHookFn>) {
    let addr = match hook {
        Some(f) => f as *const () as usize,
        None => 0,
    };
    llm_http_client_hook.store(addr, Ordering::Release);
}

#[no_mangle]
pub extern "C" fn llm_http_client_available() -> c_int {
    c_int::from(llm_http_client_hook.load(Ordering::Acquire) != 0)
}

/// Target of the `http method url body` expression. The compiler calls it
/// directly; the fetch component (linked whenever the source uses `http`)
/// provides the implementation.
#[no_mangle]
pub extern "C" fn llm_http_client(
    method_ptr: c_long,
    url_ptr: c_long,
    body_ptr: c_long,
) -> c_long {
    let addr = llm_http_client_hook.load(Ordering::Acquire);
    if addr == 0 {
        rt::set_error(501, "http: outbound HTTP needs the fetch component");
        return 0;
    }
    // SAFETY: `llm_http_client_register` only stores valid `HttpClientHookFn` pointers.
    let f: raw::HttpClientHookFn = unsafe { std::mem::transmute(addr) };
    f(method_ptr, url_ptr, body_ptr)
}

// ---------------------------------------------------------------------------
// Socket handles (ABI shared with src/runtime/io.c: sub_type 1 = Server, 2 = Request)
// ---------------------------------------------------------------------------

const SOCKET_SUB_SERVER: c_int = 1;
const SOCKET_SUB_REQUEST: c_int = 2;

#[repr(C)]
struct SocketHandle<T> {
    sub_type: c_int,
    inner: *mut T,
}

type DispatchFn = extern "C-unwind" fn(c_long) -> c_long;
type GuardDenyFn = extern "C-unwind" fn(c_long) -> c_long;

struct HttpServer {
    fd: AtomicI32,
    local_port: i32,
    tls_config: AtomicPtr<c_void>,
    max_body: AtomicI64,
    max_header: AtomicI64,
    header_timeout_ms: AtomicI64,
    body_timeout_ms: AtomicI64,
    idle_timeout_ms: AtomicI64,
    write_timeout_ms: AtomicI64,
    max_connections: AtomicI64,
    drain_ms: AtomicI64,
    active: AtomicI64,
    served: AtomicI64,
    shutting_down: AtomicBool,
    acceptor_done: AtomicBool,
    dispatch: AtomicUsize,
}

impl HttpServer {
    fn new(fd: c_int, local_port: i32) -> Self {
        HttpServer {
            fd: AtomicI32::new(fd),
            local_port,
            tls_config: AtomicPtr::new(null_mut()),
            max_body: AtomicI64::new(env_ms("LLM_HTTP_MAX_BODY", 10 * 1024 * 1024)),
            max_header: AtomicI64::new(env_ms("LLM_HTTP_MAX_HEADER", 64 * 1024)),
            header_timeout_ms: AtomicI64::new(env_ms("LLM_HTTP_HEADER_TIMEOUT_MS", 10_000)),
            body_timeout_ms: AtomicI64::new(env_ms("LLM_HTTP_BODY_TIMEOUT_MS", 30_000)),
            idle_timeout_ms: AtomicI64::new(env_ms("LLM_HTTP_IDLE_TIMEOUT_MS", 5_000)),
            write_timeout_ms: AtomicI64::new(env_ms("LLM_HTTP_WRITE_TIMEOUT_MS", 30_000)),
            max_connections: AtomicI64::new(env_ms("LLM_HTTP_MAX_CONNECTIONS", 1024)),
            drain_ms: AtomicI64::new(env_ms("LLM_HTTP_DRAIN_MS", 10_000)),
            active: AtomicI64::new(0),
            served: AtomicI64::new(0),
            shutting_down: AtomicBool::new(false),
            acceptor_done: AtomicBool::new(false),
            dispatch: AtomicUsize::new(0),
        }
    }
}

/// Heap-pinned connection state (`&mut (*c).fd` is stored by mbedTLS BIO callbacks).
struct HttpConn {
    fd: c_int,
    tls_ctx: *mut c_void,
    buf: Vec<u8>,
    server: *const HttpServer,
    close_after: bool,
    responded: bool,
    requests: i64,
    current: c_long, // RT_TYPE_SOCKET HttpRequest handle being dispatched (for panic hook)
    peer_ip: String,
    peer_port: i32,
    local_port: i32,
    protocol_major: i32,
}

struct CtxEntry {
    key: Vec<u8>,
    value: c_long,
    managed: bool,
}

struct HttpRequest {
    method: *mut c_char,
    path: *mut c_char,
    body: *mut c_char,
    headers: Vec<(*mut c_char, *mut c_char)>,
    conn: *mut HttpConn,
    owns_conn: bool,
    minor_version: i32,
    chunked: bool,
    content_length: i64,
    body_remaining: i64,
    body_total: i64,
    body_done: bool,
    body_error: i32,
    expect_continue: bool,
    continue_sent: bool,
    chunk_remaining: i64,
    chunk_state: i32,
    body_deadline: i64,
    ctx: Vec<CtxEntry>,
    in_guard_deny: bool,
}

impl Drop for HttpRequest {
    fn drop(&mut self) {
        unsafe {
            if self.owns_conn && !self.conn.is_null() {
                conn_free(self.conn);
            }
            self.conn = null_mut();
            for e in self.ctx.drain(..) {
                if e.managed {
                    raw::llm_drop(e.value);
                }
            }
            if !self.method.is_null() {
                raw::llm_drop(self.method as c_long);
                self.method = null_mut();
            }
            if !self.path.is_null() {
                raw::llm_drop(self.path as c_long);
                self.path = null_mut();
            }
            if !self.body.is_null() {
                raw::llm_drop(self.body as c_long);
                self.body = null_mut();
            }
            for (k, v) in self.headers.drain(..) {
                raw::llm_drop(k as c_long);
                raw::llm_drop(v as c_long);
            }
        }
    }
}

fn env_ms(name: &str, dflt: i64) -> i64 {
    match std::env::var(name) {
        Ok(v) if !v.is_empty() => match v.parse::<i64>() {
            Ok(n) if n > 0 => n,
            _ => dflt,
        },
        _ => dflt,
    }
}

#[inline]
unsafe fn alloc_socket_handle<T>(sub_type: c_int, value: T) -> c_long {
    let inner = Box::into_raw(Box::new(value));
    let obj =
        raw::llm_rt_alloc(size_of::<SocketHandle<T>>(), rt::RT_TYPE_SOCKET) as *mut SocketHandle<T>;
    if obj.is_null() {
        drop(Box::from_raw(inner));
        return 0;
    }
    (*obj).sub_type = sub_type;
    (*obj).inner = inner;
    obj as c_long
}

#[inline]
unsafe fn as_server<'a>(v: c_long) -> Option<&'a HttpServer> {
    if raw::llm_rt_is_type(v, rt::RT_TYPE_SOCKET) == 0 {
        return None;
    }
    let h = v as *const SocketHandle<HttpServer>;
    if (*h).sub_type != SOCKET_SUB_SERVER || (*h).inner.is_null() {
        return None;
    }
    Some(&*(*h).inner)
}

#[inline]
unsafe fn as_request<'a>(v: c_long) -> Option<&'a mut HttpRequest> {
    if raw::llm_rt_is_type(v, rt::RT_TYPE_SOCKET) == 0 {
        return None;
    }
    let h = v as *const SocketHandle<HttpRequest>;
    if (*h).sub_type != SOCKET_SUB_REQUEST || (*h).inner.is_null() {
        return None;
    }
    Some(&mut *(*h).inner)
}

#[no_mangle]
pub extern "C" fn llm_is_http_request(v: c_long) -> c_int {
    unsafe { i32::from(as_request(v).is_some()) }
}

#[no_mangle]
pub extern "C" fn llm_drop_socket(s: c_long) {
    if s == 0 {
        return;
    }
    unsafe {
        let sub_type = *(s as *const c_int);
        if sub_type == SOCKET_SUB_SERVER {
            let h = s as *mut SocketHandle<HttpServer>;
            if !(*h).inner.is_null() {
                let server = Box::from_raw((*h).inner);
                (*h).inner = null_mut();
                let fd = server.fd.swap(-1, Ordering::AcqRel);
                if fd >= 0 {
                    libc::close(fd);
                }
                let tls = server.tls_config.swap(null_mut(), Ordering::AcqRel);
                if !tls.is_null() {
                    raw::llm_drop(tls as c_long);
                }
            }
        } else if sub_type == SOCKET_SUB_REQUEST {
            let h = s as *mut SocketHandle<HttpRequest>;
            if !(*h).inner.is_null() {
                drop(Box::from_raw((*h).inner));
                (*h).inner = null_mut();
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Connection I/O
// ---------------------------------------------------------------------------

unsafe fn format_peer(peer: *const libc::sockaddr_storage, peer_len: libc::socklen_t) -> (String, i32) {
    if peer.is_null() || peer_len == 0 {
        return (String::new(), 0);
    }
    let family = (*peer).ss_family as c_int;
    if family == libc::AF_INET && (peer_len as usize) >= size_of::<libc::sockaddr_in>() {
        let addr = &*(peer as *const libc::sockaddr_in);
        let ip = Ipv4Addr::from(u32::from_be(addr.sin_addr.s_addr)).to_string();
        let port = u16::from_be(addr.sin_port) as i32;
        return (ip, port);
    }
    if family == libc::AF_INET6 && (peer_len as usize) >= size_of::<libc::sockaddr_in6>() {
        let addr6 = &*(peer as *const libc::sockaddr_in6);
        let ip = Ipv6Addr::from(addr6.sin6_addr.s6_addr).to_string();
        let port = u16::from_be(addr6.sin6_port) as i32;
        return (ip, port);
    }
    (String::new(), 0)
}

unsafe fn conn_new(
    fd: c_int,
    server: *const HttpServer,
    peer: *const libc::sockaddr_storage,
    peer_len: libc::socklen_t,
) -> *mut HttpConn {
    let (peer_ip, peer_port) = format_peer(peer, peer_len);
    let local_port = if server.is_null() { 0 } else { (*server).local_port };
    let flags = libc::fcntl(fd, libc::F_GETFL, 0);
    if flags >= 0 {
        libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
    let one: c_int = 1;
    libc::setsockopt(
        fd,
        libc::IPPROTO_TCP,
        libc::TCP_NODELAY,
        &one as *const c_int as *const c_void,
        size_of::<c_int>() as libc::socklen_t,
    );
    Box::into_raw(Box::new(HttpConn {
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
    }))
}

unsafe fn conn_free(c: *mut HttpConn) {
    if c.is_null() {
        return;
    }
    let conn = Box::from_raw(c);
    if !conn.tls_ctx.is_null() {
        raw::llm_drop(conn.tls_ctx as c_long);
    }
    if conn.fd >= 0 {
        libc::close(conn.fd);
    }
}

#[inline]
fn last_errno() -> c_int {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// Reads more bytes into the connection buffer. Returns bytes read, 0 on EOF,
/// -1 on error and -2 on deadline.
unsafe fn conn_fill(c: &mut HttpConn, deadline: c_long) -> c_long {
    if c.buf.len() + 4096 > c.buf.capacity() {
        let mut ncap = c.buf.capacity().max(8192) * 2;
        while c.buf.len() + 4096 > ncap {
            ncap *= 2;
        }
        c.buf.reserve(ncap - c.buf.len());
    }
    loop {
        let len = c.buf.len();
        let avail = c.buf.capacity() - len;
        let dst = c.buf.as_mut_ptr().add(len);
        let n: isize = if !c.tls_ctx.is_null() {
            ((*llm_tls_ops.load(Ordering::Acquire)).read)(c.tls_ctx, dst, avail)
        } else {
            libc::read(c.fd, dst as *mut c_void, avail)
        };
        if n > 0 {
            c.buf.set_len(len + n as usize);
            return n as c_long;
        }
        if n == 0 {
            return 0;
        }
        let err = last_errno();
        if err == libc::EINTR {
            continue;
        }
        if err != libc::EAGAIN && err != libc::EWOULDBLOCK {
            return -1;
        }
        let r = raw::llm_wait_fd(c.fd, rt::LLM_WAIT_READ, deadline);
        if r == 0 {
            return -2;
        }
        if r < 0 {
            return -1;
        }
    }
}

unsafe fn conn_write_all(c: &HttpConn, mut data: &[u8]) -> bool {
    let timeout_ms = if c.server.is_null() {
        30_000
    } else {
        (*c.server).write_timeout_ms.load(Ordering::Relaxed)
    };
    let deadline = raw::llm_monotonic_ns() + ms(timeout_ms) as c_long;
    while !data.is_empty() {
        let n: isize = if !c.tls_ctx.is_null() {
            ((*llm_tls_ops.load(Ordering::Acquire)).write)(c.tls_ctx, data.as_ptr(), data.len())
        } else {
            libc::send(c.fd, data.as_ptr() as *const c_void, data.len(), SEND_FLAGS)
        };
        if n > 0 {
            data = &data[n as usize..];
            continue;
        }
        let err = last_errno();
        if n < 0 && err == libc::EINTR {
            continue;
        }
        if n < 0 && (err == libc::EAGAIN || err == libc::EWOULDBLOCK) {
            let mask = rt::LLM_WAIT_WRITE | if !c.tls_ctx.is_null() { rt::LLM_WAIT_READ } else { 0 };
            if raw::llm_wait_fd(c.fd, mask, deadline) <= 0 {
                return false;
            }
            continue;
        }
        return false;
    }
    true
}

fn conn_consume(c: &mut HttpConn, n: usize) {
    let len = c.buf.len();
    if n >= len {
        c.buf.clear();
        return;
    }
    c.buf.copy_within(n..len, 0);
    c.buf.truncate(len - n);
}

// ---------------------------------------------------------------------------
// Responses
// ---------------------------------------------------------------------------

fn reason_phrase(status: c_int) -> &'static str {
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
        411 => "Length Required",
        413 => "Content Too Large",
        415 => "Unsupported Media Type",
        417 => "Expectation Failed",
        422 => "Unprocessable Content",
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

fn reason_phrase_cstr(status: c_int) -> *const c_char {
    let bytes: &'static [u8] = match status {
        100 => b"Continue\0",
        200 => b"OK\0",
        201 => b"Created\0",
        202 => b"Accepted\0",
        204 => b"No Content\0",
        301 => b"Moved Permanently\0",
        302 => b"Found\0",
        304 => b"Not Modified\0",
        400 => b"Bad Request\0",
        401 => b"Unauthorized\0",
        403 => b"Forbidden\0",
        404 => b"Not Found\0",
        405 => b"Method Not Allowed\0",
        408 => b"Request Timeout\0",
        409 => b"Conflict\0",
        411 => b"Length Required\0",
        413 => b"Content Too Large\0",
        415 => b"Unsupported Media Type\0",
        417 => b"Expectation Failed\0",
        422 => b"Unprocessable Content\0",
        429 => b"Too Many Requests\0",
        431 => b"Request Header Fields Too Large\0",
        500 => b"Internal Server Error\0",
        501 => b"Not Implemented\0",
        502 => b"Bad Gateway\0",
        503 => b"Service Unavailable\0",
        504 => b"Gateway Timeout\0",
        _ => b"Status\0",
    };
    bytes.as_ptr() as *const c_char
}

fn has_header_line(headers: Option<&[u8]>, name: &[u8]) -> bool {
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

unsafe fn conn_reply(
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
        if memchr::memchr(b'\r', h).is_some() {
            return false; // header injection guard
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
    if !c.server.is_null() && (*c.server).shutting_down.load(Ordering::SeqCst) {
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

#[no_mangle]
pub extern "C" fn llm_http_req_reply(
    req_ptr: c_long,
    status: c_int,
    headers: *const c_char,
    body: *const u8,
    len: usize,
) -> c_int {
    unsafe {
        let Some(req) = as_request(req_ptr) else {
            return 0;
        };
        if req.conn.is_null() {
            return 0;
        }
        let hdrs = if headers.is_null() {
            None
        } else {
            Some(CStr::from_ptr(headers).to_bytes())
        };
        let slice = if body.is_null() || len == 0 {
            &[]
        } else {
            std::slice::from_raw_parts(body, len)
        };
        c_int::from(conn_reply(&mut *req.conn, status, hdrs, slice, false))
    }
}

/// Lingering close: half-close, then discard unread client input for a bounded
/// time and volume so the kernel does not RST the client before it reads our error.
unsafe fn conn_linger(c: &HttpConn) {
    if c.fd < 0 {
        return;
    }
    libc::shutdown(c.fd, libc::SHUT_WR);
    let deadline = raw::llm_monotonic_ns() + ms(1000) as c_long;
    let mut discarded = 0usize;
    let mut sink = [0u8; 16384];
    while discarded < (4usize << 20) {
        let n = libc::read(c.fd, sink.as_mut_ptr() as *mut c_void, sink.len());
        if n > 0 {
            discarded += n as usize;
            continue;
        }
        if n == 0 {
            break;
        }
        let err = last_errno();
        if err == libc::EINTR {
            continue;
        }
        if err != libc::EAGAIN && err != libc::EWOULDBLOCK {
            break;
        }
        if raw::llm_wait_fd(c.fd, rt::LLM_WAIT_READ, deadline) <= 0 {
            break;
        }
    }
}

unsafe fn reply_error(c: &mut HttpConn, status: c_int, msg: &str) {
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

/// `) req "body"`: 200 with a guessed content type, or a raw response when the
/// body starts with `"HTTP/1."` (the connection then closes).
#[no_mangle]
pub extern "C" fn llm_http_server_respond(req_ptr: c_long, data_str: *const c_char) -> c_long {
    unsafe {
        let Some(req) = as_request(req_ptr) else {
            return 0;
        };
        if req.conn.is_null() || (*req.conn).responded {
            return 0;
        }
        let c = &mut *req.conn;
        let data_val = data_str as c_long;
        let mut body_ptr: *const u8 = null();
        let mut body_len: usize = 0;
        let body: &[u8] = if rt::maybe_ptr(data_val as i64)
            && raw::llm_bytes_view(data_val, &mut body_ptr, &mut body_len) != 0
            && !body_ptr.is_null()
        {
            std::slice::from_raw_parts(body_ptr, body_len)
        } else {
            &[]
        };
        if raw::llm_is_bytes(data_val) == 0 && body.starts_with(b"HTTP/1.") {
            c.responded = true;
            c.close_after = true;
            return c_long::from(conn_write_all(c, body));
        }
        c_long::from(conn_reply(c, 200, None, body, req.owns_conn))
    }
}

// ---------------------------------------------------------------------------
// Request parsing and framing validation
// ---------------------------------------------------------------------------

unsafe fn dup_token(bytes: &[u8]) -> *mut c_char {
    let res = raw::llm_rt_alloc(bytes.len() + 1, rt::RT_TYPE_STRING) as *mut u8;
    if res.is_null() {
        return null_mut();
    }
    if !bytes.is_empty() {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), res, bytes.len());
    }
    *res.add(bytes.len()) = 0;
    res as *mut c_char
}

#[no_mangle]
pub extern "C" fn llm_http_req_header(req_ptr: c_long, name: *const c_char) -> *const c_char {
    if name.is_null() {
        return null();
    }
    unsafe {
        let Some(req) = as_request(req_ptr) else {
            return null();
        };
        let target = CStr::from_ptr(name).to_bytes();
        for &(k, v) in req.headers.iter().rev() {
            if CStr::from_ptr(k).to_bytes().eq_ignore_ascii_case(target) {
                return v as *const c_char;
            }
        }
        null()
    }
}

fn header_has_token(value: Option<&[u8]>, token: &[u8]) -> bool {
    let Some(mut p) = value else {
        return false;
    };
    while !p.is_empty() {
        while let Some(&b) = p.first() {
            if b == b' ' || b == b',' || b == b'\t' {
                p = &p[1..];
            } else {
                break;
            }
        }
        if p.len() >= token.len()
            && p[..token.len()].eq_ignore_ascii_case(token)
            && (p.len() == token.len()
                || matches!(p[token.len()], b',' | b' ' | b';' | b'\t'))
        {
            return true;
        }
        match memchr::memchr(b',', p) {
            Some(i) => p = &p[i + 1..],
            None => break,
        }
    }
    false
}

/// Reads and parses one request head. Returns the `SocketHandle<HttpRequest>`
/// pointer or 0 with `*status` set:
///   0  connection closed or failed
///  -1  idle deadline passed with nothing buffered
///  >0  HTTP error status to send before closing
unsafe fn conn_read_request(c: &mut HttpConn, idle_deadline: c_long, status: &mut c_int) -> c_long {
    let s = &*c.server;
    let max_header = s.max_header.load(Ordering::Relaxed) as usize;
    let header_timeout_ms = s.header_timeout_ms.load(Ordering::Relaxed);
    let mut head_deadline: c_long = if !c.buf.is_empty() {
        raw::llm_monotonic_ns() + ms(header_timeout_ms) as c_long
    } else {
        0
    };
    *status = 0;

    loop {
        if !c.buf.is_empty() {
            if head_deadline == 0 {
                head_deadline = raw::llm_monotonic_ns() + ms(header_timeout_ms) as c_long;
            }
            match parse_request(&c.buf) {
                ParseStatus::Complete(parsed) => {
                    if parsed.consumed > max_header {
                        *status = 431;
                        return 0;
                    }
                    let method = dup_token(parsed.method);
                    let path = dup_token(parsed.path);
                    let mut headers = Vec::with_capacity(parsed.headers.len());
                    for h in &parsed.headers {
                        headers.push((dup_token(h.name), dup_token(h.value)));
                    }
                    let consumed = parsed.consumed;
                    let minor_version = parsed.minor_version;
                    let req = HttpRequest {
                        method,
                        path,
                        body: null_mut(),
                        headers,
                        conn: c as *mut HttpConn,
                        owns_conn: false,
                        minor_version,
                        chunked: false,
                        content_length: -1,
                        body_remaining: 0,
                        body_total: 0,
                        body_done: false,
                        body_error: 0,
                        expect_continue: false,
                        continue_sent: false,
                        chunk_remaining: 0,
                        chunk_state: 0,
                        body_deadline: 0,
                        ctx: Vec::new(),
                        in_guard_deny: false,
                    };
                    let handle = alloc_socket_handle(SOCKET_SUB_REQUEST, req);
                    if handle == 0 {
                        *status = 500;
                        return 0;
                    }
                    conn_consume(c, consumed);
                    return handle;
                }
                ParseStatus::Error => {
                    *status = 400;
                    return 0;
                }
                ParseStatus::Partial => {
                    if c.buf.len() > max_header {
                        *status = 431;
                        return 0;
                    }
                }
            }
        }
        let deadline = if !c.buf.is_empty() { head_deadline } else { idle_deadline };
        let n = conn_fill(c, deadline);
        if n == -2 {
            *status = if !c.buf.is_empty() { 408 } else { -1 };
            return 0;
        }
        if n <= 0 {
            *status = 0;
            return 0;
        }
    }
}

fn req_header_bytes<'a>(req: &'a HttpRequest, name: &[u8]) -> Option<&'a [u8]> {
    unsafe {
        for &(k, v) in req.headers.iter().rev() {
            if CStr::from_ptr(k).to_bytes().eq_ignore_ascii_case(name) {
                return Some(CStr::from_ptr(v).to_bytes());
            }
        }
        None
    }
}

/// Validates framing headers. Returns 0 when the request may proceed, else the
/// HTTP error status to reply with (the connection is then closed).
unsafe fn request_prepare(req: &mut HttpRequest) -> c_int {
    let s = &*(*req.conn).server;
    let max_body = s.max_body.load(Ordering::Relaxed);
    let body_timeout_ms = s.body_timeout_ms.load(Ordering::Relaxed);
    let mut te: Option<&[u8]> = None;
    let mut cl: Option<&[u8]> = None;

    for &(k, v) in &req.headers {
        let name = CStr::from_ptr(k).to_bytes();
        let val = CStr::from_ptr(v).to_bytes();
        if name.eq_ignore_ascii_case(b"Transfer-Encoding") {
            if te.is_some() {
                return 400;
            }
            te = Some(val);
        } else if name.eq_ignore_ascii_case(b"Content-Length") {
            // Repeated Content-Length must agree (request smuggling defense).
            if let Some(prev) = cl {
                if prev != val {
                    return 400;
                }
            }
            cl = Some(val);
        }
    }
    if te.is_some() && cl.is_some() {
        return 400; // RFC 9112 6.1: reject, do not guess
    }
    if let Some(te_val) = te {
        if !te_val.eq_ignore_ascii_case(b"chunked") {
            return 501;
        }
        req.chunked = true;
    } else if let Some(cl_val) = cl {
        if cl_val.is_empty() || !cl_val.iter().all(|b| b.is_ascii_digit()) {
            return 400;
        }
        if cl_val.len() > 18 {
            return 413;
        }
        let parsed = std::str::from_utf8(cl_val)
            .ok()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(i64::MAX);
        req.content_length = parsed;
        if req.content_length > max_body {
            return 413;
        }
        req.body_remaining = req.content_length;
    }
    if !req.chunked && req.content_length <= 0 {
        req.body_done = true;
    }

    let conn_hdr = req_header_bytes(req, b"Connection");
    if req.minor_version == 0 {
        if !header_has_token(conn_hdr, b"keep-alive") {
            (*req.conn).close_after = true;
        }
    } else if header_has_token(conn_hdr, b"close") {
        (*req.conn).close_after = true;
    }

    if let Some(expect) = req_header_bytes(req, b"Expect") {
        if !expect.eq_ignore_ascii_case(b"100-continue") {
            return 417;
        }
        req.expect_continue = true;
    }
    req.body_deadline = raw::llm_monotonic_ns() as i64 + ms(body_timeout_ms);
    0
}

// ---------------------------------------------------------------------------
// Body reading
// ---------------------------------------------------------------------------

unsafe fn body_fail(req: &mut HttpRequest, status: c_int) -> c_long {
    req.body_error = status;
    req.body_done = true;
    (*req.conn).close_after = true; // framing is unknown now
    -1
}

unsafe fn body_need(req: &mut HttpRequest) -> bool {
    let c = &mut *req.conn;
    if !c.buf.is_empty() {
        return true;
    }
    if req.expect_continue && !req.continue_sent {
        req.continue_sent = true;
        if !conn_write_all(c, b"HTTP/1.1 100 Continue\r\n\r\n") {
            body_fail(req, 400);
            return false;
        }
    }
    let n = conn_fill(c, req.body_deadline as c_long);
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

unsafe fn req_body_read(req: &mut HttpRequest, buf: *mut u8, cap: usize) -> c_long {
    if req.conn.is_null() || req.body_error != 0 {
        return -1;
    }
    if req.body_done || cap == 0 {
        return 0;
    }
    let c = &mut *req.conn;
    let max_body = (*c.server).max_body.load(Ordering::Relaxed);

    if !req.chunked {
        if req.body_remaining <= 0 {
            req.body_done = true;
            return 0;
        }
        if !body_need(req) {
            return -1;
        }
        let n = c.buf.len().min(req.body_remaining as usize).min(cap);
        std::ptr::copy_nonoverlapping(c.buf.as_ptr(), buf, n);
        conn_consume(c, n);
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
            let n = c.buf.len().min(req.chunk_remaining as usize).min(cap);
            if req.body_total + n as i64 > max_body {
                return body_fail(req, 413);
            }
            std::ptr::copy_nonoverlapping(c.buf.as_ptr(), buf, n);
            conn_consume(c, n);
            req.chunk_remaining -= n as i64;
            req.body_total += n as i64;
            if req.chunk_remaining == 0 {
                req.chunk_state = 2;
            }
            return n as c_long;
        }
        let Some(nl) = memchr::memchr(b'\n', &c.buf) else {
            if c.buf.len() > 1024 {
                return body_fail(req, 400);
            }
            if !body_need(req) {
                return -1;
            }
            if memchr::memchr(b'\n', &c.buf).is_none() {
                let n = conn_fill(c, req.body_deadline as c_long);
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
            if !((line_len == 2 && c.buf[0] == b'\r') || line_len == 1) {
                return body_fail(req, 400);
            }
            conn_consume(c, line_len);
            req.chunk_state = 0;
            continue;
        }
        if req.chunk_state == 3 {
            let empty = line_len <= 2;
            conn_consume(c, line_len);
            if empty {
                req.body_done = true;
                return 0;
            }
            continue; // trailer field: ignored
        }
        // chunk-size [; ext] CRLF
        let mut size: i64 = 0;
        let mut digits = 0;
        for &ch in &c.buf[..line_len] {
            let v = match ch {
                b'0'..=b'9' => (ch - b'0') as i64,
                b'a'..=b'f' => (ch - b'a' + 10) as i64,
                b'A'..=b'F' => (ch - b'A' + 10) as i64,
                _ => break,
            };
            digits += 1;
            if digits > 15 {
                return body_fail(req, 413);
            }
            size = size * 16 + v;
        }
        if digits == 0 {
            return body_fail(req, 400);
        }
        conn_consume(c, line_len);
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

#[no_mangle]
pub extern "C" fn llm_http_req_body_read(req_ptr: c_long, buf: *mut u8, cap: usize) -> c_long {
    unsafe {
        let Some(req) = as_request(req_ptr) else {
            return -1;
        };
        req_body_read(req, buf, cap)
    }
}

#[no_mangle]
pub extern "C" fn llm_http_req_max_body(req_ptr: c_long) -> c_long {
    unsafe {
        let Some(req) = as_request(req_ptr) else {
            return 0;
        };
        if req.conn.is_null() || (*req.conn).server.is_null() {
            return 0;
        }
        (*(*req.conn).server).max_body.load(Ordering::Relaxed) as c_long
    }
}

unsafe fn read_full_body(req: &mut HttpRequest) -> *mut c_void {
    let init_cap = if req.content_length > 0 { req.content_length as usize } else { 4096 };
    let mut tmp = Vec::with_capacity(init_cap);
    let mut chunk = [0u8; 8192];
    loop {
        let n = req_body_read(req, chunk.as_mut_ptr(), chunk.len());
        if n < 0 {
            return null_mut();
        }
        if n == 0 {
            break;
        }
        tmp.extend_from_slice(&chunk[..n as usize]);
    }
    raw::llm_bytes_from(tmp.as_ptr() as *const c_void, tmp.len())
}

unsafe fn drain_body(req: &mut HttpRequest) {
    if req.body_done || req.body_error != 0 {
        return;
    }
    if !req.chunked && req.body_remaining > 256 * 1024 {
        (*req.conn).close_after = true;
        return;
    }
    if req.expect_continue && !req.continue_sent {
        (*req.conn).close_after = true;
        return;
    }
    let mut sink = [0u8; 8192];
    let mut drained: i64 = 0;
    while drained < 256 * 1024 {
        let n = req_body_read(req, sink.as_mut_ptr(), sink.len());
        if n <= 0 {
            break;
        }
        drained += n as i64;
    }
    if !req.body_done {
        (*req.conn).close_after = true;
    }
}

// ---------------------------------------------------------------------------
// Server objects and the legacy accept path
// ---------------------------------------------------------------------------

fn parse_port(s: Option<&[u8]>) -> u16 {
    let Some(bytes) = s else {
        return 8080;
    };
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    let neg = if i < bytes.len() && bytes[i] == b'-' {
        i += 1;
        true
    } else {
        if i < bytes.len() && bytes[i] == b'+' {
            i += 1;
        }
        false
    };
    let mut n: i64 = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        n = n.saturating_mul(10).saturating_add((bytes[i] - b'0') as i64);
        i += 1;
    }
    if neg || n <= 0 {
        8080
    } else {
        n as u16
    }
}

unsafe fn listen_server(port_str: *const c_char) -> c_long {
    let port = if port_str.is_null() {
        8080
    } else {
        parse_port(Some(CStr::from_ptr(port_str).to_bytes()))
    };

    #[cfg(target_os = "linux")]
    let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
    #[cfg(not(target_os = "linux"))]
    let fd = {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0);
        if fd >= 0 {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
        fd
    };
    if fd < 0 {
        eprintln!("socket: {}", std::io::Error::last_os_error());
        return 0;
    }
    let opt: c_int = 1;
    if libc::setsockopt(
        fd,
        libc::SOL_SOCKET,
        libc::SO_REUSEADDR,
        &opt as *const c_int as *const c_void,
        size_of::<c_int>() as libc::socklen_t,
    ) < 0
    {
        eprintln!("setsockopt: {}", std::io::Error::last_os_error());
        libc::close(fd);
        return 0;
    }
    let mut addr: libc::sockaddr_in = std::mem::zeroed();
    addr.sin_family = libc::AF_INET as libc::sa_family_t;
    addr.sin_addr.s_addr = libc::INADDR_ANY.to_be();
    addr.sin_port = port.to_be();
    if libc::bind(
        fd,
        &addr as *const libc::sockaddr_in as *const libc::sockaddr,
        size_of::<libc::sockaddr_in>() as libc::socklen_t,
    ) < 0
    {
        eprintln!("bind: {}", std::io::Error::last_os_error());
        libc::close(fd);
        return 0;
    }
    if libc::listen(fd, 1024) < 0 {
        eprintln!("listen: {}", std::io::Error::last_os_error());
        libc::close(fd);
        return 0;
    }

    let mut bound: libc::sockaddr_in = std::mem::zeroed();
    let mut blen = size_of::<libc::sockaddr_in>() as libc::socklen_t;
    let local_port = if libc::getsockname(
        fd,
        &mut bound as *mut libc::sockaddr_in as *mut libc::sockaddr,
        &mut blen,
    ) == 0
    {
        u16::from_be(bound.sin_port) as i32
    } else {
        port as i32
    };
    alloc_socket_handle(SOCKET_SUB_SERVER, HttpServer::new(fd, local_port))
}

#[no_mangle]
pub extern "C" fn llm_https_server(
    port_ptr: c_long,
    cert_ptr: c_long,
    key_ptr: c_long,
    legacy: c_long,
) -> c_long {
    unsafe {
        let tls_ops = llm_tls_ops.load(Ordering::Acquire);
        if tls_ops.is_null() {
            eprintln!("http: HTTPS needs the tls component (I http https_serve links it)");
            rt::set_error(501, "http: HTTPS needs the tls component");
            return 0;
        }
        let port = if rt::maybe_ptr(port_ptr as i64) {
            port_ptr as *const c_char
        } else {
            null()
        };
        let server_ptr = listen_server(port);
        if server_ptr == 0 {
            return 0;
        }
        let cfg = ((*tls_ops).config_init)(
            cert_ptr as *const c_char,
            key_ptr as *const c_char,
            legacy as c_int,
        );
        if cfg.is_null() {
            raw::llm_drop(server_ptr);
            return 0;
        }
        if let Some(s) = as_server(server_ptr) {
            s.tls_config.store(cfg, Ordering::Release);
        }
        server_ptr
    }
}

unsafe fn accept_conn(
    server: &HttpServer,
    deadline: c_long,
    peer: *mut libc::sockaddr_storage,
    peer_len: *mut libc::socklen_t,
) -> c_int {
    let sfd = server.fd.load(Ordering::Acquire);
    if sfd < 0 {
        return -1;
    }
    loop {
        if !peer_len.is_null() {
            *peer_len = size_of::<libc::sockaddr_storage>() as libc::socklen_t;
        }
        #[cfg(target_os = "linux")]
        let fd = libc::accept4(
            sfd,
            peer as *mut libc::sockaddr,
            peer_len,
            libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
        );
        #[cfg(not(target_os = "linux"))]
        let fd = {
            let fd = libc::accept(sfd, peer as *mut libc::sockaddr, peer_len);
            if fd >= 0 {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                let fl = libc::fcntl(fd, libc::F_GETFL, 0);
                if fl >= 0 {
                    libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
                }
                #[cfg(target_os = "macos")]
                {
                    let one: c_int = 1;
                    libc::setsockopt(
                        fd,
                        libc::SOL_SOCKET,
                        libc::SO_NOSIGPIPE,
                        &one as *const c_int as *const c_void,
                        size_of::<c_int>() as libc::socklen_t,
                    );
                }
            }
            fd
        };
        if fd >= 0 {
            return fd;
        }
        let err = last_errno();
        if err == libc::EINTR || err == libc::ECONNABORTED {
            continue;
        }
        if err != libc::EAGAIN && err != libc::EWOULDBLOCK {
            return -1;
        }
        if raw::llm_wait_fd(sfd, rt::LLM_WAIT_READ, deadline) <= 0 {
            return -2;
        }
    }
}

unsafe fn conn_start_tls(c: *mut HttpConn) -> bool {
    let s = &*(*c).server;
    let tls_cfg = s.tls_config.load(Ordering::Acquire);
    if tls_cfg.is_null() {
        return true;
    }
    let tls_ops = llm_tls_ops.load(Ordering::Acquire);
    let ctx = ((*tls_ops).ctx_init)(tls_cfg, &mut (*c).fd as *mut c_int);
    (*c).tls_ctx = ctx;
    if ctx.is_null() {
        return false;
    }
    let deadline =
        raw::llm_monotonic_ns() + ms(s.header_timeout_ms.load(Ordering::Relaxed)) as c_long;
    ((*tls_ops).handshake_until)(ctx, (*c).fd, deadline) == 0
}

/// `( server`: serial accept, one request per connection (`Connection: close`).
#[no_mangle]
pub extern "C" fn llm_http_server_accept(server_ptr: c_long) -> c_long {
    unsafe {
        let Some(server) = as_server(server_ptr) else {
            return 0;
        };
        if server.fd.load(Ordering::Acquire) < 0 {
            return 0;
        }
        loop {
            let mut peer: libc::sockaddr_storage = std::mem::zeroed();
            let mut peer_len = size_of::<libc::sockaddr_storage>() as libc::socklen_t;
            let fd = accept_conn(server, 0, &mut peer, &mut peer_len);
            if fd < 0 {
                return 0;
            }
            let c = conn_new(fd, server as *const HttpServer, &peer, peer_len);
            (*c).close_after = true;
            if !conn_start_tls(c) {
                conn_free(c);
                continue;
            }
            let mut status: c_int = 0;
            let deadline = raw::llm_monotonic_ns()
                + ms(server.header_timeout_ms.load(Ordering::Relaxed)) as c_long;
            let req_handle = conn_read_request(&mut *c, deadline, &mut status);
            if req_handle == 0 {
                if status > 0 {
                    reply_error(&mut *c, status, reason_phrase(status));
                }
                conn_free(c);
                continue;
            }
            let req = as_request(req_handle).unwrap();
            req.owns_conn = true;
            let bad = request_prepare(req);
            if bad != 0 {
                reply_error(&mut *c, bad, reason_phrase(bad));
                raw::llm_drop(req_handle);
                continue;
            }
            return req_handle;
        }
    }
}

/// `srv op arg`: 0 listen(port), 1 method, 2 path, 3 body, 4 close(server)
#[no_mangle]
pub extern "C" fn llm_http_server(op: c_long, arg: c_long) -> c_long {
    unsafe {
        if op == 0 {
            let port = if rt::maybe_ptr(arg as i64) { arg as *const c_char } else { null() };
            return listen_server(port);
        }
        if op == 4 {
            if let Some(server) = as_server(arg) {
                let fd = server.fd.swap(-1, Ordering::AcqRel);
                if fd >= 0 {
                    libc::close(fd);
                }
            }
            return 0;
        }
        let Some(req) = as_request(arg) else {
            return raw::llm_rt_strdup(b"\0".as_ptr() as *const c_char) as c_long;
        };
        if op == 1 {
            let p = if req.method.is_null() { b"\0".as_ptr() as *const c_char } else { req.method };
            return raw::llm_rt_strdup(p) as c_long;
        }
        if op == 2 {
            let p = if req.path.is_null() { b"\0".as_ptr() as *const c_char } else { req.path };
            return raw::llm_rt_strdup(p) as c_long;
        }
        if op == 3 {
            if req.body.is_null() {
                let b = read_full_body(req);
                if b.is_null() {
                    return raw::llm_rt_strdup(b"\0".as_ptr() as *const c_char) as c_long;
                }
                let text = llm_bytes::bytes_data_mut(b) as *const c_char;
                req.body = raw::llm_rt_strdup(text);
                raw::llm_drop(b as c_long);
            }
            return raw::llm_rt_strdup(req.body) as c_long;
        }
        0
    }
}

// ---------------------------------------------------------------------------
// Task-per-connection serving (http serve_rt)
// ---------------------------------------------------------------------------

struct SyncMutex(UnsafeCell<libc::pthread_mutex_t>);
unsafe impl Sync for SyncMutex {}

struct SyncWaitQueue(UnsafeCell<raw::LlmWaitQueue>);
unsafe impl Sync for SyncWaitQueue {}

static G_CAPACITY_LOCK: SyncMutex = SyncMutex(UnsafeCell::new(libc::PTHREAD_MUTEX_INITIALIZER));
static G_CAPACITY_Q: SyncWaitQueue =
    SyncWaitQueue(UnsafeCell::new(raw::LlmWaitQueue { head: null_mut(), tail: null_mut() }));
static G_STOP_SIGNAL: AtomicBool = AtomicBool::new(false);

unsafe fn connection_closed(s: &HttpServer) {
    libc::pthread_mutex_lock(G_CAPACITY_LOCK.0.get());
    s.active.fetch_sub(1, Ordering::SeqCst);
    raw::llm_waitq_signal(G_CAPACITY_Q.0.get());
    libc::pthread_mutex_unlock(G_CAPACITY_LOCK.0.get());
}

extern "C" fn connection_panic_hook(t: *mut c_void, _msg: *const c_char) {
    unsafe {
        let c = raw::llm_task_get_data(t) as *mut HttpConn;
        if c.is_null() {
            return;
        }
        let s = &*(*c).server;
        if !(*c).responded {
            reply_error(&mut *c, 500, "Internal Server Error");
        }
        if (*c).current != 0 {
            // The unwind released the dispatcher's and handler's references to
            // the request (SPEC-panic-unwinding.md); this connection's own
            // reference, taken before dispatch, is the one left.
            raw::llm_drop((*c).current);
            (*c).current = 0;
        }
        conn_free(c);
        connection_closed(s);
    }
}

/// Per-connection task.
///
/// MUST be `extern "C-unwind"` with NO `Drop` locals live across `(dispatch)(req)`:
/// `llm_panic` raises `_Unwind_ForcedUnwind` straight through this frame to the
/// task trap, which then invokes `connection_panic_hook`.
extern "C-unwind" fn connection_task(arg: *mut c_void) {
    unsafe {
        let c = arg as *mut HttpConn;
        let s = &*(*c).server;
        raw::llm_task_set_data(raw::llm_task_current(), c as *mut c_void);
        if conn_start_tls(c) {
            let dispatch: DispatchFn = std::mem::transmute(s.dispatch.load(Ordering::Acquire));
            loop {
                let wait_ms = if (*c).requests > 0 {
                    s.idle_timeout_ms.load(Ordering::Relaxed)
                } else {
                    s.header_timeout_ms.load(Ordering::Relaxed)
                };
                let deadline = raw::llm_monotonic_ns() + ms(wait_ms) as c_long;
                let mut status: c_int = 0;
                let mut req_handle: c_long;
                // Waiting for the next request wakes every 250 ms so a shutdown
                // closes idle keep-alive connections promptly.
                loop {
                    let step = raw::llm_monotonic_ns() + ms(250) as c_long;
                    req_handle = conn_read_request(
                        &mut *c,
                        if step < deadline { step } else { deadline },
                        &mut status,
                    );
                    if req_handle != 0 || status != -1 {
                        break;
                    }
                    if s.shutting_down.load(Ordering::SeqCst) || raw::llm_monotonic_ns() >= deadline
                    {
                        status = 0;
                        break;
                    }
                }
                if req_handle == 0 {
                    if status > 0 {
                        reply_error(&mut *c, status, reason_phrase(status));
                    }
                    break;
                }
                (*c).requests += 1;
                (*c).responded = false;
                let req = as_request(req_handle).unwrap();
                let bad = request_prepare(req);
                if bad != 0 {
                    reply_error(&mut *c, bad, reason_phrase(bad));
                    raw::llm_drop(req_handle);
                    break;
                }
                raw::llm_dup(req_handle); // keep the request alive until dispatch returns
                (*c).current = req_handle;
                let _rv = dispatch(req_handle);
                (*c).current = 0;
                let req = as_request(req_handle).unwrap();
                if !(*c).responded {
                    let m = if req.method.is_null() {
                        ""
                    } else {
                        CStr::from_ptr(req.method).to_str().unwrap_or("")
                    };
                    let p = if req.path.is_null() {
                        ""
                    } else {
                        CStr::from_ptr(req.path).to_str().unwrap_or("")
                    };
                    eprintln!("http: handler for {} {} returned without responding", m, p);
                    reply_error(&mut *c, 500, "Internal Server Error");
                }
                drain_body(req);
                raw::llm_drop(req_handle);
                s.served.fetch_add(1, Ordering::SeqCst);
                if (*c).close_after || s.shutting_down.load(Ordering::SeqCst) {
                    break;
                }
            }
        }
        raw::llm_task_set_data(raw::llm_task_current(), null_mut());
        conn_free(c);
        connection_closed(s);
    }
}

extern "C-unwind" fn acceptor_task(arg: *mut c_void) {
    unsafe {
        let server_ptr = arg as c_long;
        let s = as_server(server_ptr).unwrap();
        let mut next: u32 = 0;
        let ncar = raw::llm_task_carrier_count().max(1) as u32;
        while !s.shutting_down.load(Ordering::SeqCst) {
            libc::pthread_mutex_lock(G_CAPACITY_LOCK.0.get());
            while s.active.load(Ordering::SeqCst) >= s.max_connections.load(Ordering::Relaxed)
                && !s.shutting_down.load(Ordering::SeqCst)
            {
                let dl = raw::llm_monotonic_ns() + ms(250) as c_long;
                raw::llm_waitq_wait(G_CAPACITY_Q.0.get(), G_CAPACITY_LOCK.0.get(), dl);
            }
            libc::pthread_mutex_unlock(G_CAPACITY_LOCK.0.get());
            if s.shutting_down.load(Ordering::SeqCst) {
                break;
            }
            let mut peer: libc::sockaddr_storage = std::mem::zeroed();
            let mut peer_len = size_of::<libc::sockaddr_storage>() as libc::socklen_t;
            let fd = accept_conn(s, raw::llm_monotonic_ns() + ms(250) as c_long, &mut peer, &mut peer_len);
            if fd == -2 {
                continue;
            }
            if fd < 0 {
                raw::llm_task_sleep_ns(ms(10) as c_long); // EMFILE and friends: back off
                continue;
            }
            let c = conn_new(fd, s as *const HttpServer, &peer, peer_len);
            s.active.fetch_add(1, Ordering::SeqCst);
            let carrier = (next % ncar) as c_int;
            next = next.wrapping_add(1);
            if raw::llm_task_spawn_on(carrier, connection_task, c as *mut c_void).is_null() {
                reply_error(&mut *c, 503, "Service Unavailable");
                conn_free(c);
                connection_closed(s);
            }
        }
        s.acceptor_done.store(true, Ordering::SeqCst);
        raw::llm_drop(server_ptr);
    }
}

extern "C" fn on_stop_signal(_sig: c_int) {
    G_STOP_SIGNAL.store(true, Ordering::Relaxed);
}

fn sleep_ms_os(dur_ms: i64) {
    let ts = libc::timespec {
        tv_sec: dur_ms / 1000,
        tv_nsec: (dur_ms % 1000) * 1_000_000,
    };
    unsafe {
        libc::nanosleep(&ts, null_mut());
    }
}

/// `http serve_rt server dispatcher`: serves until SIGTERM/SIGINT, then stops
/// accepting, lets in-flight requests finish (up to `drain_ms`) and returns 0.
#[no_mangle]
pub extern "C" fn http_serve_rt(server_ptr: c_long, dispatch_ptr: c_long) -> c_long {
    unsafe {
        let Some(s) = as_server(server_ptr) else {
            return -1;
        };
        if dispatch_ptr == 0 {
            return -1;
        }
        let sfd = s.fd.load(Ordering::Acquire);
        if sfd < 0 {
            return -1;
        }
        s.dispatch.store(dispatch_ptr as usize, Ordering::Release);
        let flags = libc::fcntl(sfd, libc::F_GETFL, 0);
        if flags >= 0 {
            libc::fcntl(sfd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_stop_signal as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(libc::SIGTERM, &sa, null_mut());
        libc::sigaction(libc::SIGINT, &sa, null_mut());
        raw::llm_task_set_panic_hook(connection_panic_hook);

        raw::llm_dup(server_ptr); // the acceptor holds a reference until shutdown
        if raw::llm_task_spawn_on(0, acceptor_task, server_ptr as *mut c_void).is_null() {
            raw::llm_drop(server_ptr);
            return -1;
        }
        while !G_STOP_SIGNAL.load(Ordering::Relaxed) {
            sleep_ms_os(50);
        }
        s.shutting_down.store(true, Ordering::SeqCst);
        libc::pthread_mutex_lock(G_CAPACITY_LOCK.0.get());
        raw::llm_waitq_broadcast(G_CAPACITY_Q.0.get());
        libc::pthread_mutex_unlock(G_CAPACITY_LOCK.0.get());

        let deadline = raw::llm_monotonic_ns() + ms(s.drain_ms.load(Ordering::Relaxed)) as c_long;
        while s.active.load(Ordering::SeqCst) > 0 && raw::llm_monotonic_ns() < deadline {
            sleep_ms_os(20);
        }
        let left = s.active.load(Ordering::SeqCst);
        // The acceptor wakes at least every 250 ms; let it release the listener.
        let acc_deadline = raw::llm_monotonic_ns() + ms(1000) as c_long;
        while !s.acceptor_done.load(Ordering::SeqCst) && raw::llm_monotonic_ns() < acc_deadline {
            sleep_ms_os(10);
        }
        eprintln!(
            "http: shutdown complete ({} requests served, {} connections abandoned)",
            s.served.load(Ordering::SeqCst),
            left
        );
        let _ = std::io::stdout().flush();
        0
    }
}

/// `http set_limit server name value`
#[no_mangle]
pub extern "C" fn http_set_limit(server_ptr: c_long, name_ptr: c_long, value: c_long) -> c_long {
    unsafe {
        if !rt::maybe_ptr(name_ptr as i64) || value <= 0 {
            return 0;
        }
        let Some(s) = as_server(server_ptr) else {
            return 0;
        };
        let n = CStr::from_ptr(name_ptr as *const c_char).to_bytes();
        let v = value as i64;
        match n {
            b"max_body" => s.max_body.store(v, Ordering::Relaxed),
            b"max_header" => s.max_header.store(v, Ordering::Relaxed),
            b"header_timeout_ms" => s.header_timeout_ms.store(v, Ordering::Relaxed),
            b"body_timeout_ms" => s.body_timeout_ms.store(v, Ordering::Relaxed),
            b"idle_timeout_ms" => s.idle_timeout_ms.store(v, Ordering::Relaxed),
            b"write_timeout_ms" => s.write_timeout_ms.store(v, Ordering::Relaxed),
            b"max_connections" => s.max_connections.store(v, Ordering::Relaxed),
            b"drain_ms" => s.drain_ms.store(v, Ordering::Relaxed),
            _ => return 0,
        }
        1
    }
}

// ---------------------------------------------------------------------------
// Request context and guards (SPEC-guards.md)
// ---------------------------------------------------------------------------

/// `http set_ctx req key value` -> 1 (0 for a bad request or reserved `conn.*` key)
#[no_mangle]
pub extern "C" fn http_set_ctx(req_ptr: c_long, key_ptr: c_long, value: c_long) -> c_long {
    unsafe {
        if !rt::maybe_ptr(key_ptr as i64) {
            return 0;
        }
        let Some(req) = as_request(req_ptr) else {
            return 0;
        };
        let key = CStr::from_ptr(key_ptr as *const c_char).to_bytes();
        if key.starts_with(b"conn.") {
            return 0; // reserved read-only transport metadata
        }
        let managed = raw::llm_rt_probe(value) >= 0;
        if managed {
            raw::llm_dup(value);
        }
        for e in &mut req.ctx {
            if e.key.as_slice() == key {
                if e.managed {
                    raw::llm_drop(e.value);
                }
                e.value = value;
                e.managed = managed;
                return 1;
            }
        }
        req.ctx.push(CtxEntry { key: key.to_vec(), value, managed });
        1
    }
}

unsafe fn ctx_cache_str(req: &mut HttpRequest, key: &[u8], val: &str) -> c_long {
    if val.is_empty() {
        return 0;
    }
    let dup = dup_token(val.as_bytes());
    if dup.is_null() {
        return 0;
    }
    req.ctx.push(CtxEntry { key: key.to_vec(), value: dup as c_long, managed: true });
    dup as c_long
}

unsafe fn conn_ctx_get(req: &mut HttpRequest, key: &[u8]) -> c_long {
    if req.conn.is_null() {
        return 0;
    }
    let c = &*req.conn;
    match &key[5..] {
        b"peer_ip" => {
            let ip = c.peer_ip.clone();
            ctx_cache_str(req, key, &ip)
        }
        b"peer_port" => c.peer_port as c_long,
        b"local_port" => c.local_port as c_long,
        b"tls" => c_long::from(!c.tls_ctx.is_null()),
        b"scheme" => ctx_cache_str(req, key, if !c.tls_ctx.is_null() { "https" } else { "http" }),
        b"protocol" => {
            let proto = match c.protocol_major {
                3 => "HTTP/3",
                2 => "HTTP/2",
                _ if req.minor_version == 0 => "HTTP/1.0",
                _ => "HTTP/1.1",
            };
            ctx_cache_str(req, key, proto)
        }
        _ => 0,
    }
}

/// `http ctx req key` -> the stored value (borrowed) or 0
#[no_mangle]
pub extern "C" fn http_ctx(req_ptr: c_long, key_ptr: c_long) -> c_long {
    unsafe {
        if !rt::maybe_ptr(key_ptr as i64) {
            return 0;
        }
        let Some(req) = as_request(req_ptr) else {
            return 0;
        };
        let key = CStr::from_ptr(key_ptr as *const c_char).to_bytes();
        for e in &req.ctx {
            if e.key.as_slice() == key {
                return e.value;
            }
        }
        if key.starts_with(b"conn.") {
            return conn_ctx_get(req, key);
        }
        0
    }
}

/// Generated before each guard: a guard starts with no per-task error.
#[no_mangle]
pub extern "C" fn http_guard_reset() -> c_long {
    unsafe { raw::llm_clear_error() };
    0
}

static G_GUARD_DENY_FN: AtomicUsize = AtomicUsize::new(0);

/// `http set_guard_deny fn` -> 1 (pass 0 to restore built-in problem+json responder)
#[no_mangle]
pub extern "C" fn http_set_guard_deny(fn_ptr: c_long) -> c_long {
    G_GUARD_DENY_FN.store(fn_ptr as usize, Ordering::SeqCst);
    1
}

unsafe fn guard_deny_problem_json(req_ptr: c_long, req: &HttpRequest) -> c_long {
    let mut code = raw::llm_error_code();
    let raw_msg = raw::llm_error_msg();
    let msg: *const c_char = if !(400..=599).contains(&code) {
        code = 403;
        b"forbidden\0".as_ptr() as *const c_char
    } else if raw_msg.is_null() || *raw_msg == 0 {
        if code == 401 {
            b"unauthorized\0".as_ptr() as *const c_char
        } else {
            b"forbidden\0".as_ptr() as *const c_char
        }
    } else {
        raw_msg
    };
    let ctype = b"Content-Type: application/problem+json\0".as_ptr() as *const c_char;
    let body = raw::llm_json_problem_details(code, reason_phrase_cstr(code), msg, req.path);
    if body.is_null() {
        let fb = b"{\"type\":\"about:blank\",\"title\":\"Forbidden\",\"status\":403,\"detail\":\"forbidden\"}";
        return llm_http_req_reply(req_ptr, code, ctype, fb.as_ptr(), fb.len()) as c_long;
    }
    let len = CStr::from_ptr(body).to_bytes().len();
    let r = llm_http_req_reply(req_ptr, code, ctype, body as *const u8, len) as c_long;
    raw::free(body as *mut c_void);
    r
}

/// Generated for a denial: calls the process-wide deny hook if installed,
/// otherwise replies with RFC 9457 `application/problem+json`.
///
/// MUST be `extern "C-unwind"` with no `Drop` locals live across `hook(req_ptr)`.
#[no_mangle]
pub extern "C-unwind" fn http_guard_deny(req_ptr: c_long) -> c_long {
    unsafe {
        let Some(req) = as_request(req_ptr) else {
            return 0;
        };
        let hook_addr = G_GUARD_DENY_FN.load(Ordering::SeqCst);
        if hook_addr != 0 && !req.in_guard_deny {
            let hook: GuardDenyFn = std::mem::transmute(hook_addr);
            req.in_guard_deny = true;
            raw::llm_dup(req_ptr); // the llmlang deny function takes ownership of req
            let r = hook(req_ptr);
            req.in_guard_deny = false;
            return r;
        }
        guard_deny_problem_json(req_ptr, req)
    }
}

// ---------------------------------------------------------------------------
// Public llmlang entry points
// ---------------------------------------------------------------------------

/// `http reply req status headers body` (body: string or Bytes)
#[no_mangle]
pub extern "C" fn http_reply(
    req_ptr: c_long,
    status: c_long,
    headers_ptr: c_long,
    body_ptr: c_long,
) -> c_long {
    unsafe {
        if llm_is_http_request(req_ptr) == 0 {
            return 0;
        }
        let mut body: *const u8 = b"".as_ptr();
        let mut len: usize = 0;
        if rt::maybe_ptr(body_ptr as i64) {
            raw::llm_bytes_view(body_ptr, &mut body, &mut len);
        }
        let headers = if rt::maybe_ptr(headers_ptr as i64) {
            headers_ptr as *const c_char
        } else {
            null()
        };
        llm_http_req_reply(req_ptr, status as c_int, headers, body, len) as c_long
    }
}

/// `http body req`: the whole request body as Bytes (0 on error).
#[no_mangle]
pub extern "C" fn http_body(req_ptr: c_long) -> c_long {
    unsafe {
        let Some(req) = as_request(req_ptr) else {
            return 0;
        };
        read_full_body(req) as c_long
    }
}

/// `http read_body req max`: the next chunk of the body as Bytes (empty at EOF),
/// or 0 on error.
#[no_mangle]
pub extern "C" fn http_read_body(req_ptr: c_long, mut max: c_long) -> c_long {
    unsafe {
        let Some(req) = as_request(req_ptr) else {
            return 0;
        };
        if max <= 0 || max > (16 << 20) {
            max = 64 * 1024;
        }
        let b = llm_bytes::llm_bytes_new(max as usize);
        if b.is_null() {
            return 0;
        }
        let data = llm_bytes::bytes_data_mut(b);
        let n = req_body_read(req, data, max as usize);
        if n < 0 {
            raw::llm_drop(b as c_long);
            return 0;
        }
        (b as *mut usize).write_unaligned(n as usize);
        *data.add(n as usize) = 0;
        b as c_long
    }
}

/// `http body_error req`: the HTTP status describing why reading the body failed
/// (400, 408, 413), or 0.
#[no_mangle]
pub extern "C" fn http_body_error(req_ptr: c_long) -> c_long {
    unsafe {
        let Some(req) = as_request(req_ptr) else {
            return 0;
        };
        req.body_error as c_long
    }
}

#[no_mangle]
pub extern "C" fn http_serve(port_ptr: c_long) -> c_long {
    llm_http_server(0, port_ptr)
}

#[no_mangle]
pub extern "C" fn http_https_serve(
    port_ptr: c_long,
    cert_ptr: c_long,
    key_ptr: c_long,
    legacy: c_long,
) -> c_long {
    llm_https_server(port_ptr, cert_ptr, key_ptr, legacy)
}

#[no_mangle]
pub extern "C" fn http_accept(server_ptr: c_long) -> c_long {
    llm_http_server_accept(server_ptr)
}

#[no_mangle]
pub extern "C" fn http_respond(req_ptr: c_long, data_ptr: c_long) -> c_long {
    llm_http_server_respond(req_ptr, data_ptr as *const c_char)
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(10 + b - b'a'),
        b'A'..=b'F' => Some(10 + b - b'A'),
        _ => None,
    }
}

fn decode_percent_bytes(src: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(src.len());
    let mut i = 0;
    while i < src.len() {
        if src[i] == b'+' {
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

#[no_mangle]
pub extern "C" fn http_decode(s: c_long) -> c_long {
    unsafe {
        if !rt::maybe_ptr(s as i64) {
            return raw::llm_rt_strdup(b"\0".as_ptr() as *const c_char) as c_long;
        }
        let src = CStr::from_ptr(s as *const c_char).to_bytes();
        let decoded = decode_percent_bytes(src);
        dup_token(&decoded) as c_long
    }
}

/// Owned header lookup used by llmlang's `hdr req "Name"` expression (first
/// occurrence wins, returns a newly dup'd string or `""`).
#[no_mangle]
pub extern "C" fn llm_http_get_header(req_ptr: c_long, name_ptr: c_long) -> c_long {
    unsafe {
        if !rt::maybe_ptr(name_ptr as i64) {
            return raw::llm_rt_strdup(b"\0".as_ptr() as *const c_char) as c_long;
        }
        let Some(req) = as_request(req_ptr) else {
            return raw::llm_rt_strdup(b"\0".as_ptr() as *const c_char) as c_long;
        };
        let target = CStr::from_ptr(name_ptr as *const c_char).to_bytes();
        for &(k, v) in &req.headers {
            if CStr::from_ptr(k).to_bytes().eq_ignore_ascii_case(target) {
                return raw::llm_dup(v as c_long);
            }
        }
        raw::llm_rt_strdup(b"\0".as_ptr() as *const c_char) as c_long
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_token_and_line_helpers() {
        assert!(header_has_token(Some(b"keep-alive, Upgrade"), b"keep-alive"));
        assert!(header_has_token(Some(b"foo, close"), b"CLOSE"));
        assert!(!header_has_token(Some(b"closely"), b"close"));
        assert!(has_header_line(Some(b"X-A: 1\ncontent-type: text/html"), b"Content-Type"));
        assert!(!has_header_line(Some(b"X-Content-Type: a"), b"Content-Type"));
    }

    #[test]
    fn percent_decoding() {
        assert_eq!(decode_percent_bytes(b"hello+world%21%2F%ZZ%2"), b"hello world!/%ZZ%2");
        assert_eq!(parse_port(Some(b" 8081 ")), 8081);
        assert_eq!(parse_port(Some(b"0")), 8080);
        assert_eq!(parse_port(Some(b"abc")), 8080);
    }

    #[test]
    fn reason_phrases_cover_common_statuses() {
        assert_eq!(reason_phrase(200), "OK");
        assert_eq!(reason_phrase(413), "Content Too Large");
        assert_eq!(reason_phrase(431), "Request Header Fields Too Large");
        assert_eq!(reason_phrase(999), "Status");
    }
}
