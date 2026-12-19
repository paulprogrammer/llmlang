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
use std::ffi::{c_char, c_int, c_long, c_void};
use std::io::{ErrorKind, Read, Write};
use std::mem::size_of;
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicPtr, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(test)]
extern crate llm_db;
#[cfg(test)]
extern crate llm_memory;

#[inline]
const fn ms(x: i64) -> i64 {
    x.saturating_mul(1_000_000)
}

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

#[inline]
fn tls_ops() -> Option<&'static LlmTlsOps> {
    let p = llm_tls_ops.load(Ordering::Acquire);
    // SAFETY: `llm_tls_register` only publishes `'static` `LlmTlsOps` vtables.
    unsafe { p.as_ref() }
}

#[no_mangle]
pub extern "C" fn llm_tls_register(ops: *const LlmTlsOps) {
    llm_tls_ops.store(ops as *mut LlmTlsOps, Ordering::Release);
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
    rt::call_http_client(method_ptr as i64, url_ptr as i64, body_ptr as i64) as c_long
}

// ---------------------------------------------------------------------------
// TCP listener / accept helpers and stop signal setup
// ---------------------------------------------------------------------------

fn listen_tcp(port: u16) -> Option<(TcpListener, i32)> {
    let listener = match TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)) {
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
    let local_port = listener.local_addr().map(|a| a.port() as i32).unwrap_or(port as i32);
    Some((listener, local_port))
}

/// Accepts one connection on `listener`, waiting up to `deadline` (0 = forever).
/// Returns `Ok((stream, peer_ip, peer_port))`, `Err(-2)` on deadline, or `Err(-1)` on error.
fn accept_conn(listener: &TcpListener, deadline: i64) -> Result<(TcpStream, String, i32), c_int> {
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

fn install_stop_signals(handler: extern "C" fn(c_int)) {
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

// ---------------------------------------------------------------------------
// Owned NUL-terminated byte string helper for parsed HTTP head fields
// ---------------------------------------------------------------------------

struct CBytes(Vec<u8>);

impl CBytes {
    fn from_bytes(bytes: &[u8]) -> Self {
        let cut = memchr::memchr(0, bytes).unwrap_or(bytes.len());
        CBytes(bytes[..cut].to_vec())
    }

    #[inline]
    fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    #[inline]
    fn as_str(&self) -> &str {
        std::str::from_utf8(self.as_bytes()).unwrap_or("")
    }

    #[inline]
    fn to_rt_string(&self) -> c_long {
        rt::new_string_bytes(self.as_bytes()) as c_long
    }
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
    listener: Mutex<Option<Arc<TcpListener>>>,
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
    fn new(listener: TcpListener, local_port: i32) -> Self {
        HttpServer {
            listener: Mutex::new(Some(Arc::new(listener))),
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

    fn listener(&self) -> Option<Arc<TcpListener>> {
        self.listener.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn close_listener(&self) {
        *self.listener.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        self.close_listener();
        let tls = self.tls_config.swap(null_mut(), Ordering::AcqRel);
        if !tls.is_null() {
            rt::drop_value(tls as i64);
        }
    }
}

/// Heap-pinned connection state (`&mut (*c).fd` is stored by mbedTLS BIO callbacks).
struct HttpConn {
    stream: TcpStream,
    fd: c_int,
    tls_ctx: *mut c_void,
    buf: Vec<u8>,
    server: Arc<HttpServer>,
    close_after: bool,
    responded: bool,
    requests: i64,
    current: c_long, // RT_TYPE_SOCKET HttpRequest handle being dispatched (for panic hook)
    peer_ip: String,
    peer_port: i32,
    local_port: i32,
    protocol_major: i32,
}

impl HttpConn {
    fn new(stream: TcpStream, server: Arc<HttpServer>, peer_ip: String, peer_port: i32) -> Box<Self> {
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

enum CtxVal {
    Int(i64),
    Str { raw: c_long, _owned: Option<rt::RtVal> },
    Bytes { raw: c_long, _owned: Option<rt::RtVal> },
    Handle { raw: c_long, _owned: Option<rt::RtVal> },
}

struct CtxEntry {
    key: Vec<u8>,
    val: CtxVal,
}

struct HttpRequest {
    method: CBytes,
    path: CBytes,
    body: Option<CBytes>,
    headers: Vec<(CBytes, CBytes)>,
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

impl HttpRequest {
    #[inline]
    fn conn(&self) -> Option<&HttpConn> {
        // SAFETY: `self.conn` is null or points to the live connection serving this request.
        unsafe { self.conn.as_ref() }
    }

    #[inline]
    fn conn_mut(&mut self) -> Option<&mut HttpConn> {
        // SAFETY: `self.conn` is null or exclusively accessed by the request's owning task.
        unsafe { self.conn.as_mut() }
    }
}

impl Drop for HttpRequest {
    fn drop(&mut self) {
        if self.owns_conn && !self.conn.is_null() {
            // SAFETY: `owns_conn` means this `HttpRequest` uniquely owns the boxed `HttpConn`.
            unsafe { drop(Box::from_raw(self.conn)) };
        }
        self.conn = null_mut();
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
fn alloc_socket_handle<T>(sub_type: c_int, value: T) -> c_long {
    let inner = Box::into_raw(Box::new(value));
    let obj = rt::rt_alloc(size_of::<SocketHandle<T>>(), rt::RT_TYPE_SOCKET)
        as *mut SocketHandle<T>;
    // SAFETY: `obj` is null or a freshly allocated `SocketHandle<T>` payload.
    unsafe {
        if obj.is_null() {
            drop(Box::from_raw(inner));
            return 0;
        }
        (*obj).sub_type = sub_type;
        (*obj).inner = inner;
        obj as c_long
    }
}

#[inline]
fn with_server<R>(v: c_long, f: impl FnOnce(&Arc<HttpServer>) -> R) -> Option<R> {
    let (ty, owned) = rt::probe_and_dup(v as i64)?;
    let _guard = if owned { Some(rt::RtVal::from_raw(v as i64)) } else { None };
    if ty != rt::RT_TYPE_SOCKET {
        return None;
    }
    // SAFETY: verified live `RT_TYPE_SOCKET` allocation pinned by `_guard`.
    let srv = unsafe {
        let h = v as *const SocketHandle<Arc<HttpServer>>;
        if (*h).sub_type != SOCKET_SUB_SERVER || (*h).inner.is_null() {
            return None;
        }
        &*(*h).inner
    };
    Some(f(srv))
}

#[inline]
fn with_request<R>(v: c_long, f: impl FnOnce(&mut HttpRequest) -> R) -> Option<R> {
    let (ty, owned) = rt::probe_and_dup(v as i64)?;
    let _guard = if owned { Some(rt::RtVal::from_raw(v as i64)) } else { None };
    if ty != rt::RT_TYPE_SOCKET {
        return None;
    }
    // SAFETY: verified live `RT_TYPE_SOCKET` allocation pinned by `_guard`.
    let mu = unsafe {
        let h = v as *const SocketHandle<Mutex<HttpRequest>>;
        if (*h).sub_type != SOCKET_SUB_REQUEST || (*h).inner.is_null() {
            return None;
        }
        &*(*h).inner
    };
    let mut guard = mu.lock().unwrap_or_else(|e| e.into_inner());
    Some(f(&mut guard))
}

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
            for (k, v) in req.headers.iter().rev() {
                if k.as_bytes().eq_ignore_ascii_case(target) {
                    return Some(v.as_str().to_string());
                }
            }
            None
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

#[no_mangle]
pub extern "C" fn llm_drop_socket(s: c_long) {
    if s == 0 {
        return;
    }
    // SAFETY: called only by `llm_drop` when the socket handle refcount reaches zero.
    unsafe {
        let sub_type = *(s as *const c_int);
        if sub_type == SOCKET_SUB_SERVER {
            let h = s as *mut SocketHandle<Arc<HttpServer>>;
            if !(*h).inner.is_null() {
                drop(Box::from_raw((*h).inner));
                (*h).inner = null_mut();
            }
        } else if sub_type == SOCKET_SUB_REQUEST {
            let h = s as *mut SocketHandle<Mutex<HttpRequest>>;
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

/// Reads more bytes into the connection buffer. Returns bytes read, 0 on EOF,
/// -1 on error and -2 on deadline.
fn conn_fill(c: &mut HttpConn, deadline: i64) -> c_long {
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

fn conn_write_all(c: &HttpConn, mut data: &[u8]) -> bool {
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

fn conn_reply(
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
fn conn_linger(c: &HttpConn) {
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

fn reply_error(c: &mut HttpConn, status: c_int, msg: &str) {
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
    let data_val = data_str as i64;
    let is_bytes = rt::is_bytes(data_val);
    let body = rt::arg_bytes_vec(data_val).unwrap_or_default();
    with_request(req_ptr, |req| {
        let owns_conn = req.owns_conn;
        let Some(c) = req.conn_mut() else {
            return 0;
        };
        if c.responded {
            return 0;
        }
        if !is_bytes && body.starts_with(b"HTTP/1.") {
            c.responded = true;
            c.close_after = true;
            return c_long::from(conn_write_all(c, &body));
        }
        c_long::from(conn_reply(c, 200, None, &body, owns_conn))
    })
    .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Request parsing and framing validation
// ---------------------------------------------------------------------------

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
fn conn_read_request(c: &mut HttpConn, idle_deadline: i64, status: &mut c_int) -> c_long {
    let max_header = c.server.max_header.load(Ordering::Relaxed) as usize;
    let header_timeout_ms = c.server.header_timeout_ms.load(Ordering::Relaxed);
    let mut head_deadline: i64 = if !c.buf.is_empty() {
        rt::monotonic_ns() + ms(header_timeout_ms)
    } else {
        0
    };
    *status = 0;

    loop {
        if !c.buf.is_empty() {
            if head_deadline == 0 {
                head_deadline = rt::monotonic_ns() + ms(header_timeout_ms);
            }
            match parse_request(&c.buf) {
                ParseStatus::Complete(parsed) => {
                    if parsed.consumed > max_header {
                        *status = 431;
                        return 0;
                    }
                    let method = CBytes::from_bytes(parsed.method);
                    let path = CBytes::from_bytes(parsed.path);
                    let mut headers = Vec::with_capacity(parsed.headers.len());
                    for h in &parsed.headers {
                        headers.push((CBytes::from_bytes(h.name), CBytes::from_bytes(h.value)));
                    }
                    let consumed = parsed.consumed;
                    let minor_version = parsed.minor_version;
                    let req = HttpRequest {
                        method,
                        path,
                        body: None,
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
                    let handle = alloc_socket_handle(SOCKET_SUB_REQUEST, Mutex::new(req));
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
    req.headers
        .iter()
        .rev()
        .find(|(k, _)| k.as_bytes().eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_bytes())
}

/// Validates framing headers. Returns 0 when the request may proceed, else the
/// HTTP error status to reply with (the connection is then closed).
fn request_prepare(req: &mut HttpRequest) -> c_int {
    let Some((max_body, body_timeout_ms)) = req.conn().map(|c| {
        (
            c.server.max_body.load(Ordering::Relaxed),
            c.server.body_timeout_ms.load(Ordering::Relaxed),
        )
    }) else {
        return 500;
    };
    let mut te: Option<&[u8]> = None;
    let mut cl: Option<&[u8]> = None;

    for (k, v) in &req.headers {
        let name = k.as_bytes();
        let val = v.as_bytes();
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

    let close_after = {
        let conn_hdr = req_header_bytes(req, b"Connection");
        if req.minor_version == 0 {
            !header_has_token(conn_hdr, b"keep-alive")
        } else {
            header_has_token(conn_hdr, b"close")
        }
    };
    if close_after {
        if let Some(c) = req.conn_mut() {
            c.close_after = true;
        }
    }

    if let Some(expect) = req_header_bytes(req, b"Expect") {
        if !expect.eq_ignore_ascii_case(b"100-continue") {
            return 417;
        }
        req.expect_continue = true;
    }
    req.body_deadline = rt::monotonic_ns() + ms(body_timeout_ms);
    0
}

// ---------------------------------------------------------------------------
// Body reading
// ---------------------------------------------------------------------------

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

fn req_body_read(req: &mut HttpRequest, buf: &mut [u8]) -> c_long {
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
                (line_len == 2 && c.buf[0] == b'\r') || line_len == 1
            };
            if !valid {
                return body_fail(req, 400);
            }
            conn_consume(req.conn_mut().unwrap(), line_len);
            req.chunk_state = 0;
            continue;
        }
        if req.chunk_state == 3 {
            let empty = line_len <= 2;
            conn_consume(req.conn_mut().unwrap(), line_len);
            if empty {
                req.body_done = true;
                return 0;
            }
            continue; // trailer field: ignored
        }
        // chunk-size [; ext] CRLF
        let parsed_chunk = {
            let c = req.conn().unwrap();
            let mut size: i64 = 0;
            let mut digits = 0;
            let mut overflow = false;
            for &ch in &c.buf[..line_len] {
                let v = match ch {
                    b'0'..=b'9' => (ch - b'0') as i64,
                    b'a'..=b'f' => (ch - b'a' + 10) as i64,
                    b'A'..=b'F' => (ch - b'A' + 10) as i64,
                    _ => break,
                };
                digits += 1;
                if digits > 15 {
                    overflow = true;
                    break;
                }
                size = size * 16 + v;
            }
            (size, digits, overflow)
        };
        let (size, digits, overflow) = parsed_chunk;
        if overflow {
            return body_fail(req, 413);
        }
        if digits == 0 {
            return body_fail(req, 400);
        }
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

fn read_full_body_vec(req: &mut HttpRequest) -> Option<Vec<u8>> {
    let init_cap = if req.content_length > 0 { req.content_length as usize } else { 4096 };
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

fn drain_body(req: &mut HttpRequest) {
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

fn listen_server(port_bytes: Option<&[u8]>) -> c_long {
    let port = parse_port(port_bytes);
    let Some((listener, local_port)) = listen_tcp(port) else {
        return 0;
    };
    alloc_socket_handle(SOCKET_SUB_SERVER, Arc::new(HttpServer::new(listener, local_port)))
}

#[no_mangle]
pub extern "C" fn llm_https_server(
    port_ptr: c_long,
    cert_ptr: c_long,
    key_ptr: c_long,
    legacy: c_long,
) -> c_long {
    let Some(ops) = tls_ops() else {
        eprintln!("http: HTTPS needs the tls component (I http https_serve links it)");
        rt::set_error(501, "http: HTTPS needs the tls component");
        return 0;
    };
    let port = rt::with_arg_cstr_bytes(port_ptr as i64, <[u8]>::to_vec);
    let server_ptr = listen_server(port.as_deref());
    if server_ptr == 0 {
        return 0;
    }
    let cfg = (ops.config_init)(cert_ptr as *const c_char, key_ptr as *const c_char, legacy as c_int);
    if cfg.is_null() {
        rt::drop_value(server_ptr as i64);
        return 0;
    }
    with_server(server_ptr, |s| s.tls_config.store(cfg, Ordering::Release));
    server_ptr
}

fn conn_start_tls(c: &mut HttpConn) -> bool {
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

/// `( server`: serial accept, one request per connection (`Connection: close`).
#[no_mangle]
pub extern "C" fn llm_http_server_accept(server_ptr: c_long) -> c_long {
    let Some(server) = with_server(server_ptr, Arc::clone) else {
        return 0;
    };
    let Some(listener) = server.listener() else {
        return 0;
    };
    loop {
        let Ok((stream, peer_ip, peer_port)) = accept_conn(&listener, 0) else {
            return 0;
        };
        let mut conn = HttpConn::new(stream, Arc::clone(&server), peer_ip, peer_port);
        conn.close_after = true;
        if !conn_start_tls(&mut conn) {
            continue;
        }
        let mut status: c_int = 0;
        let deadline = rt::monotonic_ns() + ms(server.header_timeout_ms.load(Ordering::Relaxed));
        let req_handle = conn_read_request(&mut conn, deadline, &mut status);
        if req_handle == 0 {
            if status > 0 {
                reply_error(&mut conn, status, reason_phrase(status));
            }
            continue;
        }
        let _ = Box::into_raw(conn); // ownership transferred to `HttpRequest`
        let bad = with_request(req_handle, |req| {
            req.owns_conn = true;
            let bad = request_prepare(req);
            if bad != 0 {
                if let Some(c) = req.conn_mut() {
                    reply_error(c, bad, reason_phrase(bad));
                }
            }
            bad
        })
        .unwrap_or(500);
        if bad != 0 {
            rt::drop_value(req_handle as i64);
            continue;
        }
        return req_handle;
    }
}

/// `srv op arg`: 0 listen(port), 1 method, 2 path, 3 body, 4 close(server)
#[no_mangle]
pub extern "C" fn llm_http_server(op: c_long, arg: c_long) -> c_long {
    if op == 0 {
        let port = rt::with_arg_cstr_bytes(arg as i64, <[u8]>::to_vec);
        return listen_server(port.as_deref());
    }
    if op == 4 {
        with_server(arg, |server| server.close_listener());
        return 0;
    }
    with_request(arg, |req| {
        if op == 1 {
            return rt::new_string_bytes(req.method.as_bytes()) as c_long;
        }
        if op == 2 {
            return rt::new_string_bytes(req.path.as_bytes()) as c_long;
        }
        if op == 3 {
            if req.body.is_none() {
                let Some(raw_bytes) = read_full_body_vec(req) else {
                    return rt::empty_string() as c_long;
                };
                let cut = memchr::memchr(0, &raw_bytes).unwrap_or(raw_bytes.len());
                req.body = Some(CBytes::from_bytes(&raw_bytes[..cut]));
            }
            return rt::new_string_bytes(req.body.as_ref().unwrap().as_bytes()) as c_long;
        }
        0
    })
    .unwrap_or_else(|| rt::empty_string() as c_long)
}

// ---------------------------------------------------------------------------
// Task-per-connection serving (http serve_rt)
// ---------------------------------------------------------------------------

static G_CAPACITY_LOCK: rt::TaskMutex<()> = rt::TaskMutex::new(());
static G_CAPACITY_Q: rt::TaskWaitQueue = rt::TaskWaitQueue::new();
static G_STOP_SIGNAL: AtomicBool = AtomicBool::new(false);

fn connection_closed(s: &HttpServer) {
    let g = G_CAPACITY_LOCK.lock();
    s.active.fetch_sub(1, Ordering::SeqCst);
    G_CAPACITY_Q.signal(&g);
}

extern "C" fn connection_panic_hook(t: *mut c_void, _msg: *const c_char) {
    // SAFETY: `t` is the panicking task whose data pointer is its uniquely owned `HttpConn`.
    let c_ptr = unsafe { raw::llm_task_get_data(t) as *mut HttpConn };
    if c_ptr.is_null() {
        return;
    }
    // SAFETY: `c_ptr` is uniquely owned by this panicking task and not yet freed.
    let mut conn = unsafe { Box::from_raw(c_ptr) };
    let s = Arc::clone(&conn.server);
    if !conn.responded {
        reply_error(&mut conn, 500, "Internal Server Error");
    }
    if conn.current != 0 {
        // The unwind released the dispatcher's and handler's references to
        // the request (SPEC-panic-unwinding.md); detach `req.conn` before
        // freeing `conn`, then release this connection's own reference.
        let cur = conn.current;
        conn.current = 0;
        with_request(cur, |req| req.conn = null_mut());
        rt::drop_value(cur as i64);
    }
    drop(conn);
    connection_closed(&s);
}

fn handle_unresponded(req: &mut HttpRequest) {
    eprintln!(
        "http: handler for {} {} returned without responding",
        req.method.as_str(),
        req.path.as_str()
    );
    if let Some(c) = req.conn_mut() {
        reply_error(c, 500, "Internal Server Error");
    }
}

fn read_next_request(c_ptr: *mut HttpConn) -> c_long {
    // SAFETY: `c_ptr` is uniquely owned by the calling `connection_task`; no `HttpRequest` borrows it here.
    let c = unsafe { &mut *c_ptr };
    let wait_ms = if c.requests > 0 {
        c.server.idle_timeout_ms.load(Ordering::Relaxed)
    } else {
        c.server.header_timeout_ms.load(Ordering::Relaxed)
    };
    let deadline = rt::monotonic_ns() + ms(wait_ms);
    let mut status: c_int = 0;
    let mut req_handle: c_long;
    // Waiting for the next request wakes every 250 ms so a shutdown
    // closes idle keep-alive connections promptly.
    loop {
        let step = rt::monotonic_ns() + ms(250);
        req_handle = conn_read_request(c, step.min(deadline), &mut status);
        if req_handle != 0 || status != -1 {
            break;
        }
        if c.server.shutting_down.load(Ordering::SeqCst) || rt::monotonic_ns() >= deadline {
            status = 0;
            break;
        }
    }
    if req_handle == 0 {
        if status > 0 {
            reply_error(c, status, reason_phrase(status));
        }
        return 0;
    }
    c.requests += 1;
    c.responded = false;
    req_handle
}

fn finish_request(c_ptr: *mut HttpConn, req_handle: c_long) -> bool {
    with_request(req_handle, |req| {
        if req.conn().is_some_and(|c| !c.responded) {
            handle_unresponded(req);
        }
        drain_body(req);
        req.conn = null_mut();
    });
    // SAFETY: `req.conn` has been detached; `c_ptr` is exclusively owned by this task.
    let c = unsafe { &*c_ptr };
    c.server.served.fetch_add(1, Ordering::SeqCst);
    c.close_after || c.server.shutting_down.load(Ordering::SeqCst)
}

/// Per-connection task.
///
/// MUST be `extern "C-unwind"` with NO `Drop` locals live across `(dispatch)(req)`:
/// `llm_panic` raises `_Unwind_ForcedUnwind` straight through this frame to the
/// task trap, which then invokes `connection_panic_hook`.
extern "C-unwind" fn connection_task(arg: *mut c_void) {
    let c_ptr = arg as *mut HttpConn;
    // SAFETY: `c_ptr` was allocated by `HttpConn::new` for this task and stays pinned until reclaimed.
    let (tls_ok, dispatch): (bool, DispatchFn) = unsafe {
        raw::llm_task_set_data(raw::llm_task_current(), c_ptr as *mut c_void);
        let c = &mut *c_ptr;
        (conn_start_tls(c), std::mem::transmute(c.server.dispatch.load(Ordering::Acquire)))
    };
    if tls_ok {
        loop {
            let req_handle = read_next_request(c_ptr);
            if req_handle == 0 {
                break;
            }
            let bad = with_request(req_handle, request_prepare).unwrap_or(500);
            if bad != 0 {
                with_request(req_handle, |req| {
                    if let Some(c) = req.conn_mut() {
                        reply_error(c, bad, reason_phrase(bad));
                    }
                    req.conn = null_mut();
                });
                rt::drop_value(req_handle as i64);
                break;
            }
            rt::dup_value(req_handle as i64); // keep the request alive until dispatch returns
            // SAFETY: `c_ptr` is uniquely owned by this task; no `&mut HttpConn` lives across `dispatch`.
            unsafe { (*c_ptr).current = req_handle };
            let _rv = dispatch(req_handle);
            // SAFETY: `dispatch` returned normally; `c_ptr` is uniquely owned by this task.
            unsafe { (*c_ptr).current = 0 };
            let should_close = finish_request(c_ptr, req_handle);
            rt::drop_value(req_handle as i64);
            if should_close {
                break;
            }
        }
    }
    // SAFETY: clears task data pointer before reclaiming `c_ptr`.
    let conn = unsafe {
        raw::llm_task_set_data(raw::llm_task_current(), null_mut());
        Box::from_raw(c_ptr)
    };
    let s = Arc::clone(&conn.server);
    drop(conn);
    connection_closed(&s);
}

extern "C-unwind" fn acceptor_task(arg: *mut c_void) {
    let server_ptr = arg as c_long;
    let s = with_server(server_ptr, Arc::clone).unwrap();
    let mut next: u32 = 0;
    let ncar = rt::carrier_count().max(1) as u32;
    while !s.shutting_down.load(Ordering::SeqCst) {
        {
            let mut g = G_CAPACITY_LOCK.lock();
            while s.active.load(Ordering::SeqCst) >= s.max_connections.load(Ordering::Relaxed)
                && !s.shutting_down.load(Ordering::SeqCst)
            {
                let dl = rt::monotonic_ns() + ms(250);
                (g, _) = G_CAPACITY_Q.wait(&G_CAPACITY_LOCK, g, dl);
            }
        }
        if s.shutting_down.load(Ordering::SeqCst) {
            break;
        }
        let Some(listener) = s.listener() else {
            break;
        };
        let (stream, peer_ip, peer_port) =
            match accept_conn(&listener, rt::monotonic_ns() + ms(250)) {
                Ok(conn) => conn,
                Err(-2) => continue,
                Err(_) => {
                    rt::sleep_ns(ms(10)); // EMFILE and friends: back off
                    continue;
                }
            };
        let c_ptr = Box::into_raw(HttpConn::new(stream, Arc::clone(&s), peer_ip, peer_port));
        s.active.fetch_add(1, Ordering::SeqCst);
        let carrier = (next % ncar) as c_int;
        next = next.wrapping_add(1);
        // SAFETY: `c_ptr` ownership transfers to `connection_task` on non-null return.
        let spawned = unsafe { raw::llm_task_spawn_on(carrier, connection_task, c_ptr as *mut c_void) };
        if spawned.is_null() {
            // SAFETY: spawn failed, so `c_ptr` is still uniquely owned here.
            let mut conn = unsafe { Box::from_raw(c_ptr) };
            reply_error(&mut conn, 503, "Service Unavailable");
            drop(conn);
            connection_closed(&s);
        }
    }
    s.acceptor_done.store(true, Ordering::SeqCst);
    drop(s);
    rt::drop_value(server_ptr as i64);
}

extern "C" fn on_stop_signal(_sig: c_int) {
    G_STOP_SIGNAL.store(true, Ordering::Relaxed);
}

/// `http serve_rt server dispatcher`: serves until SIGTERM/SIGINT, then stops
/// accepting, lets in-flight requests finish (up to `drain_ms`) and returns 0.
#[no_mangle]
pub extern "C" fn http_serve_rt(server_ptr: c_long, dispatch_ptr: c_long) -> c_long {
    let Some(s) = with_server(server_ptr, Arc::clone) else {
        return -1;
    };
    if dispatch_ptr == 0 || s.listener().is_none() {
        return -1;
    }
    s.dispatch.store(dispatch_ptr as usize, Ordering::Release);
    install_stop_signals(on_stop_signal);
    rt::set_task_panic_hook(connection_panic_hook);
    rt::dup_value(server_ptr as i64); // the acceptor holds a reference until shutdown
    // SAFETY: spawns `acceptor_task` with the dup'd server handle.
    let spawned = unsafe { raw::llm_task_spawn_on(0, acceptor_task, server_ptr as *mut c_void) };
    if spawned.is_null() {
        rt::drop_value(server_ptr as i64);
        return -1;
    }
    while !G_STOP_SIGNAL.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(50));
    }
    s.shutting_down.store(true, Ordering::SeqCst);
    {
        let g = G_CAPACITY_LOCK.lock();
        G_CAPACITY_Q.broadcast(&g);
    }

    let deadline = rt::monotonic_ns() + ms(s.drain_ms.load(Ordering::Relaxed));
    while s.active.load(Ordering::SeqCst) > 0 && rt::monotonic_ns() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let left = s.active.load(Ordering::SeqCst);
    // The acceptor wakes at least every 250 ms; let it release the listener.
    let acc_deadline = rt::monotonic_ns() + ms(1000);
    while !s.acceptor_done.load(Ordering::SeqCst) && rt::monotonic_ns() < acc_deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    eprintln!(
        "http: shutdown complete ({} requests served, {} connections abandoned)",
        s.served.load(Ordering::SeqCst),
        left
    );
    let _ = std::io::stdout().flush();
    0
}

/// `http set_limit server name value`
#[no_mangle]
pub extern "C" fn http_set_limit(server_ptr: c_long, name_ptr: c_long, value: c_long) -> c_long {
    if value <= 0 {
        return 0;
    }
    let v = value as i64;
    with_server(server_ptr, |s| {
        rt::with_arg_cstr_bytes(name_ptr as i64, |n| {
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
        })
        .unwrap_or(0)
    })
    .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Request context and guards (SPEC-guards.md)
// ---------------------------------------------------------------------------

fn retain_ctx_ptr(value: c_long) -> Option<rt::RtVal> {
    if rt::probe_value(value as i64) >= 0 {
        rt::dup_value(value as i64);
        Some(rt::RtVal::from_raw(value as i64))
    } else {
        None
    }
}

fn set_ctx_val(req_ptr: c_long, key_ptr: c_long, make_val: impl FnOnce() -> CtxVal) -> c_long {
    with_request(req_ptr, |req| {
        rt::with_arg_cstr_bytes(key_ptr as i64, |key| {
            if key.starts_with(b"conn.") {
                return 0; // reserved read-only transport metadata
            }
            let val = make_val();
            for e in &mut req.ctx {
                if e.key.as_slice() == key {
                    e.val = val;
                    return 1;
                }
            }
            req.ctx.push(CtxEntry { key: key.to_vec(), val });
            1
        })
        .unwrap_or(0)
    })
    .unwrap_or(0)
}

/// `http set_ctx_int req key value` -> 1 (0 for a bad request or `conn.*` key)
#[no_mangle]
pub extern "C" fn http_set_ctx_int(req_ptr: c_long, key_ptr: c_long, value: c_long) -> c_long {
    set_ctx_val(req_ptr, key_ptr, || CtxVal::Int(value as i64))
}

/// `http set_ctx_str req key value` -> 1 (0 for a bad request or `conn.*` key)
#[no_mangle]
pub extern "C" fn http_set_ctx_str(req_ptr: c_long, key_ptr: c_long, value: c_long) -> c_long {
    set_ctx_val(req_ptr, key_ptr, || CtxVal::Str {
        raw: value,
        _owned: retain_ctx_ptr(value),
    })
}

/// `http set_ctx_bytes req key value` -> 1 (0 for a bad request or `conn.*` key)
#[no_mangle]
pub extern "C" fn http_set_ctx_bytes(req_ptr: c_long, key_ptr: c_long, value: c_long) -> c_long {
    set_ctx_val(req_ptr, key_ptr, || CtxVal::Bytes {
        raw: value,
        _owned: retain_ctx_ptr(value),
    })
}

/// `http set_ctx_handle req key value` -> 1 (0 for a bad request or `conn.*` key)
#[no_mangle]
pub extern "C" fn http_set_ctx_handle(req_ptr: c_long, key_ptr: c_long, value: c_long) -> c_long {
    set_ctx_val(req_ptr, key_ptr, || CtxVal::Handle {
        raw: value,
        _owned: retain_ctx_ptr(value),
    })
}

fn ctx_cache_str(req: &mut HttpRequest, key: &[u8], val: &str) -> c_long {
    if val.is_empty() {
        return 0;
    }
    let dup = rt::new_string_bytes(val.as_bytes());
    if dup == 0 {
        return 0;
    }
    req.ctx.push(CtxEntry {
        key: key.to_vec(),
        val: CtxVal::Str {
            raw: dup as c_long,
            _owned: Some(rt::RtVal::from_raw(dup)),
        },
    });
    dup as c_long
}

fn conn_ctx_str(req: &mut HttpRequest, key: &[u8]) -> c_long {
    let Some(c) = req.conn() else {
        return 0;
    };
    let has_tls = !c.tls_ctx.is_null();
    let proto_major = c.protocol_major;
    match &key[5..] {
        b"peer_ip" => {
            let ip = c.peer_ip.clone();
            ctx_cache_str(req, key, &ip)
        }
        b"scheme" => ctx_cache_str(req, key, if has_tls { "https" } else { "http" }),
        b"protocol" => {
            let proto = match proto_major {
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

fn conn_ctx_int(req: &HttpRequest, key: &[u8]) -> c_long {
    let Some(c) = req.conn() else {
        return 0;
    };
    match &key[5..] {
        b"peer_port" => c.peer_port as c_long,
        b"local_port" => c.local_port as c_long,
        b"tls" => c_long::from(!c.tls_ctx.is_null()),
        _ => 0,
    }
}

/// `http ctx_int req key` -> integer context entry or `conn.*` integer metadata (0 if unset)
#[no_mangle]
pub extern "C" fn http_ctx_int(req_ptr: c_long, key_ptr: c_long) -> c_long {
    with_request(req_ptr, |req| {
        rt::with_arg_cstr_bytes(key_ptr as i64, |key| {
            if let Some(entry) = req.ctx.iter().find(|e| e.key.as_slice() == key) {
                match entry.val {
                    CtxVal::Int(n) => n as c_long,
                    _ => 0,
                }
            } else if key.starts_with(b"conn.") {
                conn_ctx_int(req, key)
            } else {
                0
            }
        })
        .unwrap_or(0)
    })
    .unwrap_or(0)
}

/// `http ctx_str req key` -> owned string reference (or `conn.*` string metadata), or 0
#[no_mangle]
pub extern "C" fn http_ctx_str(req_ptr: c_long, key_ptr: c_long) -> c_long {
    with_request(req_ptr, |req| {
        rt::with_arg_cstr_bytes(key_ptr as i64, |key| {
            let val = if let Some(entry) = req.ctx.iter().find(|e| e.key.as_slice() == key) {
                match entry.val {
                    CtxVal::Str { raw, .. } => raw,
                    _ => 0,
                }
            } else if key.starts_with(b"conn.") {
                conn_ctx_str(req, key)
            } else {
                0
            };
            rt::dup_value(val as i64);
            val
        })
        .unwrap_or(0)
    })
    .unwrap_or(0)
}

/// `http ctx_bytes req key` -> owned Bytes reference or 0
#[no_mangle]
pub extern "C" fn http_ctx_bytes(req_ptr: c_long, key_ptr: c_long) -> c_long {
    with_request(req_ptr, |req| {
        rt::with_arg_cstr_bytes(key_ptr as i64, |key| {
            let val = req
                .ctx
                .iter()
                .find(|e| e.key.as_slice() == key)
                .and_then(|e| match e.val {
                    CtxVal::Bytes { raw, .. } => Some(raw),
                    _ => None,
                })
                .unwrap_or(0);
            rt::dup_value(val as i64);
            val
        })
        .unwrap_or(0)
    })
    .unwrap_or(0)
}

/// `http ctx_handle req key` -> owned handle reference or 0
#[no_mangle]
pub extern "C" fn http_ctx_handle(req_ptr: c_long, key_ptr: c_long) -> c_long {
    with_request(req_ptr, |req| {
        rt::with_arg_cstr_bytes(key_ptr as i64, |key| {
            let val = req
                .ctx
                .iter()
                .find(|e| e.key.as_slice() == key)
                .and_then(|e| match e.val {
                    CtxVal::Handle { raw, .. } => Some(raw),
                    _ => None,
                })
                .unwrap_or(0);
            rt::dup_value(val as i64);
            val
        })
        .unwrap_or(0)
    })
    .unwrap_or(0)
}

/// Generated before each guard: a guard starts with no per-task error.
#[no_mangle]
pub extern "C" fn http_guard_reset() -> c_long {
    rt::clear_error();
    0
}

static G_GUARD_DENY_FN: AtomicUsize = AtomicUsize::new(0);

/// `http set_guard_deny fn` -> 1 (pass 0 to restore built-in problem+json responder)
#[no_mangle]
pub extern "C" fn http_set_guard_deny(fn_ptr: c_long) -> c_long {
    G_GUARD_DENY_FN.store(fn_ptr as usize, Ordering::SeqCst);
    1
}

fn guard_deny_problem_json(req: &mut HttpRequest) -> c_long {
    let mut code = rt::error_code();
    let detail_owned = rt::error_msg();
    let detail: &str = if !(400..=599).contains(&code) {
        code = 403;
        "forbidden"
    } else if detail_owned.is_empty() {
        if code == 401 { "unauthorized" } else { "forbidden" }
    } else {
        &detail_owned
    };
    let instance = std::str::from_utf8(req.path.as_bytes()).unwrap_or("");
    let body = llm_json::problem_details(code, reason_phrase(code as c_int), detail, instance);
    let Some(c) = req.conn_mut() else {
        return 0;
    };
    c_long::from(conn_reply(
        c,
        code as c_int,
        Some(b"Content-Type: application/problem+json"),
        body.as_bytes(),
        false,
    ))
}

fn enter_guard_deny_hook(req_ptr: c_long) -> Option<GuardDenyFn> {
    let hook_addr = G_GUARD_DENY_FN.load(Ordering::SeqCst);
    if hook_addr == 0 {
        return None;
    }
    with_request(req_ptr, |req| {
        if req.in_guard_deny {
            return None;
        }
        req.in_guard_deny = true;
        // SAFETY: `http_set_guard_deny` installs a valid `GuardDenyFn` pointer.
        Some(unsafe { std::mem::transmute::<usize, GuardDenyFn>(hook_addr) })
    })
    .flatten()
}

fn leave_guard_deny_hook(req_ptr: c_long) {
    with_request(req_ptr, |req| req.in_guard_deny = false);
}

/// Generated for a denial: calls the process-wide deny hook if installed,
/// otherwise replies with RFC 9457 `application/problem+json`.
///
/// MUST be `extern "C-unwind"` with no `Drop` locals live across `hook(req_ptr)`.
#[no_mangle]
pub extern "C-unwind" fn http_guard_deny(req_ptr: c_long) -> c_long {
    if let Some(hook) = enter_guard_deny_hook(req_ptr) {
        rt::dup_value(req_ptr as i64); // the llmlang deny function takes ownership of req
        let r = hook(req_ptr);
        leave_guard_deny_hook(req_ptr);
        return r;
    }
    with_request(req_ptr, guard_deny_problem_json).unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Public llmlang entry points
// ---------------------------------------------------------------------------

fn reply_with_body(req_ptr: c_long, status: c_long, headers_ptr: c_long, body: &[u8]) -> c_long {
    let headers = rt::with_arg_cstr_bytes(headers_ptr as i64, <[u8]>::to_vec);
    with_request(req_ptr, |req| {
        let Some(c) = req.conn_mut() else {
            return 0;
        };
        c_long::from(conn_reply(c, status as c_int, headers.as_deref(), body, false))
    })
    .unwrap_or(0)
}

/// `http reply req status headers body` (body: str)
#[no_mangle]
pub extern "C" fn http_reply(
    req_ptr: c_long,
    status: c_long,
    headers_ptr: c_long,
    body_ptr: c_long,
) -> c_long {
    let body = rt::with_arg_cstr_bytes(body_ptr as i64, <[u8]>::to_vec).unwrap_or_default();
    reply_with_body(req_ptr, status, headers_ptr, &body)
}

/// `http reply_bytes req status headers body` (body: bytes)
#[no_mangle]
pub extern "C" fn http_reply_bytes(
    req_ptr: c_long,
    status: c_long,
    headers_ptr: c_long,
    body_ptr: c_long,
) -> c_long {
    let body = rt::arg_bytes_vec(body_ptr as i64).unwrap_or_default();
    reply_with_body(req_ptr, status, headers_ptr, &body)
}

/// `http body req`: the whole request body as Bytes (0 on error).
#[no_mangle]
pub extern "C" fn http_body(req_ptr: c_long) -> c_long {
    with_request(req_ptr, |req| {
        read_full_body_vec(req).map(|v| rt::new_bytes(&v) as c_long).unwrap_or(0)
    })
    .unwrap_or(0)
}

/// `http read_body req max`: the next chunk of the body as Bytes (empty at EOF),
/// or 0 on error.
#[no_mangle]
pub extern "C" fn http_read_body(req_ptr: c_long, mut max: c_long) -> c_long {
    if max <= 0 || max > (16 << 20) {
        max = 64 * 1024;
    }
    with_request(req_ptr, |req| {
        llm_bytes::new_bytes_with(max as usize, |buf| {
            let n = req_body_read(req, buf);
            if n < 0 { None } else { Some(n as usize) }
        }) as c_long
    })
    .unwrap_or(0)
}

/// `http body_error req`: the HTTP status describing why reading the body failed
/// (400, 408, 413), or 0.
#[no_mangle]
pub extern "C" fn http_body_error(req_ptr: c_long) -> c_long {
    with_request(req_ptr, |r| r.body_error as c_long).unwrap_or(0)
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
    rt::with_arg_cstr_bytes(s as i64, |src| {
        let decoded = decode_percent_bytes(src);
        rt::new_string_bytes(&decoded) as c_long
    })
    .unwrap_or_else(|| rt::empty_string() as c_long)
}

/// Owned header lookup used by llmlang's `hdr req "Name"` expression (first
/// occurrence wins, returns a newly dup'd string or `""`).
#[no_mangle]
pub extern "C" fn llm_http_get_header(req_ptr: c_long, name_ptr: c_long) -> c_long {
    with_request(req_ptr, |req| {
        rt::with_arg_cstr_bytes(name_ptr as i64, |target| {
            for (k, v) in &req.headers {
                if k.as_bytes().eq_ignore_ascii_case(target) {
                    return v.to_rt_string();
                }
            }
            rt::empty_string() as c_long
        })
        .unwrap_or_else(|| rt::empty_string() as c_long)
    })
    .unwrap_or_else(|| rt::empty_string() as c_long)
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
