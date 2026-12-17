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
use std::io::Write;
use std::mem::size_of;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicPtr, AtomicUsize, Ordering};
use std::time::Duration;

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
// Low-level POSIX socket & signal primitives
// ---------------------------------------------------------------------------

mod sys {
    use super::*;

    #[inline]
    pub fn last_errno() -> c_int {
        std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
    }

    pub fn close_fd(fd: c_int) {
        if fd >= 0 {
            // SAFETY: caller transfers ownership of a valid open file descriptor.
            unsafe { libc::close(fd) };
        }
    }

    pub fn set_nonblocking(fd: c_int) {
        // SAFETY: `fd` is an open socket descriptor.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL, 0);
            if flags >= 0 {
                libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
        }
    }

    pub fn set_tcp_nodelay(fd: c_int) {
        let one: c_int = 1;
        // SAFETY: `fd` is an open TCP socket and `&one` is a valid `c_int`.
        unsafe {
            libc::setsockopt(
                fd,
                libc::IPPROTO_TCP,
                libc::TCP_NODELAY,
                &one as *const c_int as *const c_void,
                size_of::<c_int>() as libc::socklen_t,
            );
        }
    }

    pub fn read_fd(fd: c_int, buf: &mut [u8]) -> isize {
        // SAFETY: `buf` is valid writable memory for `buf.len()` bytes.
        unsafe { libc::read(fd, buf.as_mut_ptr() as *mut c_void, buf.len()) }
    }

    pub fn send_fd(fd: c_int, data: &[u8]) -> isize {
        // SAFETY: `data` is valid readable memory for `data.len()` bytes.
        unsafe { libc::send(fd, data.as_ptr() as *const c_void, data.len(), SEND_FLAGS) }
    }

    pub fn shutdown_write(fd: c_int) {
        if fd >= 0 {
            // SAFETY: `fd` is an open socket descriptor.
            unsafe { libc::shutdown(fd, libc::SHUT_WR) };
        }
    }

    pub fn listen_tcp(port: u16) -> Option<(c_int, i32)> {
        // SAFETY: standard POSIX socket/setsockopt/bind/listen/getsockname sequence.
        unsafe {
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
                return None;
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
                return None;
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
                return None;
            }
            if libc::listen(fd, 1024) < 0 {
                eprintln!("listen: {}", std::io::Error::last_os_error());
                libc::close(fd);
                return None;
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
            Some((fd, local_port))
        }
    }

    fn format_peer(peer: &libc::sockaddr_storage, peer_len: libc::socklen_t) -> (String, i32) {
        if peer_len == 0 {
            return (String::new(), 0);
        }
        let family = peer.ss_family as c_int;
        // SAFETY: `peer_len` bounds-checks the concrete sockaddr variant matching `ss_family`.
        unsafe {
            if family == libc::AF_INET && (peer_len as usize) >= size_of::<libc::sockaddr_in>() {
                let addr = &*(peer as *const libc::sockaddr_storage as *const libc::sockaddr_in);
                let ip = Ipv4Addr::from(u32::from_be(addr.sin_addr.s_addr)).to_string();
                let port = u16::from_be(addr.sin_port) as i32;
                return (ip, port);
            }
            if family == libc::AF_INET6 && (peer_len as usize) >= size_of::<libc::sockaddr_in6>() {
                let addr6 = &*(peer as *const libc::sockaddr_storage as *const libc::sockaddr_in6);
                let ip = Ipv6Addr::from(addr6.sin6_addr.s6_addr).to_string();
                let port = u16::from_be(addr6.sin6_port) as i32;
                return (ip, port);
            }
        }
        (String::new(), 0)
    }

    /// Accepts one connection on `sfd`, waiting up to `deadline` (0 = forever).
    /// Returns `Ok((fd, peer_ip, peer_port))`, `Err(-2)` on deadline, or `Err(-1)` on error.
    pub fn accept_fd(sfd: c_int, deadline: i64) -> Result<(c_int, String, i32), c_int> {
        if sfd < 0 {
            return Err(-1);
        }
        loop {
            // SAFETY: `peer` is valid zeroed storage of `peer_len` bytes for `accept`/`accept4`.
            let (fd, peer, peer_len) = unsafe {
                let mut peer: libc::sockaddr_storage = std::mem::zeroed();
                let mut peer_len = size_of::<libc::sockaddr_storage>() as libc::socklen_t;
                #[cfg(target_os = "linux")]
                let fd = libc::accept4(
                    sfd,
                    &mut peer as *mut libc::sockaddr_storage as *mut libc::sockaddr,
                    &mut peer_len,
                    libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                );
                #[cfg(not(target_os = "linux"))]
                let fd = {
                    let fd = libc::accept(
                        sfd,
                        &mut peer as *mut libc::sockaddr_storage as *mut libc::sockaddr,
                        &mut peer_len,
                    );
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
                (fd, peer, peer_len)
            };
            if fd >= 0 {
                let (ip, port) = format_peer(&peer, peer_len);
                return Ok((fd, ip, port));
            }
            let err = last_errno();
            if err == libc::EINTR || err == libc::ECONNABORTED {
                continue;
            }
            if err != libc::EAGAIN && err != libc::EWOULDBLOCK {
                return Err(-1);
            }
            if rt::wait_fd(sfd, rt::LLM_WAIT_READ, deadline) <= 0 {
                return Err(-2);
            }
        }
    }

    pub fn install_stop_signals(handler: extern "C" fn(c_int)) {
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
}

// ---------------------------------------------------------------------------
// Owned runtime string helper (NUL-terminated RT_TYPE_STRING with RAII Drop)
// ---------------------------------------------------------------------------

struct RtString(rt::RtVal);

impl RtString {
    fn from_bytes(bytes: &[u8]) -> Self {
        RtString(rt::RtVal::from_raw(rt::new_string_bytes(bytes)))
    }

    #[inline]
    fn as_c_ptr(&self) -> *const c_char {
        self.0.raw() as *const c_char
    }

    #[inline]
    fn as_bytes(&self) -> &[u8] {
        // SAFETY: `self.0` holds 0 or a live NUL-terminated `RT_TYPE_STRING` owned by `self`.
        unsafe { rt::cstr_bytes(self.as_c_ptr()) }.unwrap_or(&[])
    }

    #[inline]
    fn as_str(&self) -> &str {
        std::str::from_utf8(self.as_bytes()).unwrap_or("")
    }

    #[inline]
    fn dup_raw(&self) -> c_long {
        if self.0.raw() == 0 {
            rt::empty_string() as c_long
        } else {
            rt::dup_value(self.0.raw()) as c_long
        }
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

    fn close_listener(&self) {
        let fd = self.fd.swap(-1, Ordering::AcqRel);
        sys::close_fd(fd);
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

impl HttpConn {
    #[inline]
    fn server(&self) -> Option<&HttpServer> {
        // SAFETY: `self.server` points to the live `HttpServer` owning this connection.
        unsafe { self.server.as_ref() }
    }
}

impl Drop for HttpConn {
    fn drop(&mut self) {
        if !self.tls_ctx.is_null() {
            rt::drop_value(self.tls_ctx as i64);
            self.tls_ctx = null_mut();
        }
        sys::close_fd(self.fd);
        self.fd = -1;
    }
}

struct CtxEntry {
    key: Vec<u8>,
    value: c_long,
    _owned: Option<rt::RtVal>,
}

struct HttpRequest {
    method: RtString,
    path: RtString,
    body: Option<RtString>,
    headers: Vec<(RtString, RtString)>,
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
            // SAFETY: `owns_conn` means this `HttpRequest` uniquely owns the heap-pinned `HttpConn`.
            unsafe { conn_free(self.conn) };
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
    // SAFETY: allocates a `SocketHandle<T>` payload with `RT_TYPE_SOCKET` header.
    unsafe {
        let obj = raw::llm_rt_alloc(size_of::<SocketHandle<T>>(), rt::RT_TYPE_SOCKET)
            as *mut SocketHandle<T>;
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
fn as_server<'a>(v: c_long) -> Option<&'a HttpServer> {
    if !rt::is_type(v as i64, rt::RT_TYPE_SOCKET) {
        return None;
    }
    // SAFETY: verified live `RT_TYPE_SOCKET` allocation; `sub_type` identifies `HttpServer`.
    unsafe {
        let h = v as *const SocketHandle<HttpServer>;
        if (*h).sub_type != SOCKET_SUB_SERVER || (*h).inner.is_null() {
            return None;
        }
        Some(&*(*h).inner)
    }
}

#[inline]
fn as_request<'a>(v: c_long) -> Option<&'a mut HttpRequest> {
    if !rt::is_type(v as i64, rt::RT_TYPE_SOCKET) {
        return None;
    }
    // SAFETY: verified live `RT_TYPE_SOCKET` allocation; `sub_type` identifies `HttpRequest`.
    unsafe {
        let h = v as *const SocketHandle<HttpRequest>;
        if (*h).sub_type != SOCKET_SUB_REQUEST || (*h).inner.is_null() {
            return None;
        }
        Some(&mut *(*h).inner)
    }
}

#[no_mangle]
pub extern "C" fn llm_is_http_request(v: c_long) -> c_int {
    i32::from(as_request(v).is_some())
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
            let h = s as *mut SocketHandle<HttpServer>;
            if !(*h).inner.is_null() {
                drop(Box::from_raw((*h).inner));
                (*h).inner = null_mut();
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

/// Heap-pinned owning pointer to `HttpConn` (`&mut c.fd` stays fixed for mbedTLS BIO).
struct OwnedConn(*mut HttpConn);

impl OwnedConn {
    fn new(fd: c_int, server: &HttpServer, peer_ip: String, peer_port: i32) -> Self {
        sys::set_nonblocking(fd);
        sys::set_tcp_nodelay(fd);
        OwnedConn(Box::into_raw(Box::new(HttpConn {
            fd,
            tls_ctx: null_mut(),
            buf: Vec::with_capacity(8192),
            server: server as *const HttpServer,
            close_after: false,
            responded: false,
            requests: 0,
            current: 0,
            peer_ip,
            peer_port,
            local_port: server.local_port,
            protocol_major: 1,
        })))
    }

    /// # Safety
    /// `raw` must have been produced by `OwnedConn::into_raw` and not yet reclaimed.
    unsafe fn from_raw(raw: *mut HttpConn) -> Self {
        OwnedConn(raw)
    }

    fn into_raw(self) -> *mut HttpConn {
        let p = self.0;
        std::mem::forget(self);
        p
    }
}

impl std::ops::Deref for OwnedConn {
    type Target = HttpConn;
    fn deref(&self) -> &HttpConn {
        // SAFETY: `self.0` is valid and non-null for the lifetime of `OwnedConn`.
        unsafe { &*self.0 }
    }
}

impl std::ops::DerefMut for OwnedConn {
    fn deref_mut(&mut self) -> &mut HttpConn {
        // SAFETY: `OwnedConn` holds unique ownership of `self.0`.
        unsafe { &mut *self.0 }
    }
}

impl Drop for OwnedConn {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated by `Box::into_raw` and is uniquely owned here.
            unsafe { drop(Box::from_raw(self.0)) };
        }
    }
}

/// # Safety
/// `c` must have been allocated by `OwnedConn::new` and not yet freed.
unsafe fn conn_free(c: *mut HttpConn) {
    if !c.is_null() {
        drop(OwnedConn::from_raw(c));
    }
}

/// Reads more bytes into the connection buffer. Returns bytes read, 0 on EOF,
/// -1 on error and -2 on deadline.
fn conn_fill(c: &mut HttpConn, deadline: i64) -> c_long {
    let mut tmp = [0u8; 16384];
    loop {
        let n: isize = if !c.tls_ctx.is_null() {
            match tls_ops() {
                Some(ops) => (ops.read)(c.tls_ctx, tmp.as_mut_ptr(), tmp.len()),
                None => return -1,
            }
        } else {
            sys::read_fd(c.fd, &mut tmp)
        };
        if n > 0 {
            c.buf.extend_from_slice(&tmp[..n as usize]);
            return n as c_long;
        }
        if n == 0 {
            return 0;
        }
        let err = sys::last_errno();
        if err == libc::EINTR {
            continue;
        }
        if err != libc::EAGAIN && err != libc::EWOULDBLOCK {
            return -1;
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
    let timeout_ms = c
        .server()
        .map(|s| s.write_timeout_ms.load(Ordering::Relaxed))
        .unwrap_or(30_000);
    let deadline = rt::monotonic_ns() + ms(timeout_ms);
    while !data.is_empty() {
        let n: isize = if !c.tls_ctx.is_null() {
            match tls_ops() {
                Some(ops) => (ops.write)(c.tls_ctx, data.as_ptr(), data.len()),
                None => return false,
            }
        } else {
            sys::send_fd(c.fd, data)
        };
        if n > 0 {
            data = &data[n as usize..];
            continue;
        }
        let err = sys::last_errno();
        if n < 0 && err == libc::EINTR {
            continue;
        }
        if n < 0 && (err == libc::EAGAIN || err == libc::EWOULDBLOCK) {
            let mask =
                rt::LLM_WAIT_WRITE | if !c.tls_ctx.is_null() { rt::LLM_WAIT_READ } else { 0 };
            if rt::wait_fd(c.fd, mask, deadline) <= 0 {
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
    if c.server().is_some_and(|s| s.shutting_down.load(Ordering::SeqCst)) {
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
    let Some(req) = as_request(req_ptr) else {
        return 0;
    };
    let Some(c) = req.conn_mut() else {
        return 0;
    };
    // SAFETY: `headers` is null or a valid NUL-terminated C string; `body` has `len` bytes.
    let (hdrs, slice) = unsafe {
        let hdrs = rt::cstr_bytes(headers);
        let slice = if body.is_null() || len == 0 {
            &[]
        } else {
            std::slice::from_raw_parts(body, len)
        };
        (hdrs, slice)
    };
    c_int::from(conn_reply(c, status, hdrs, slice, false))
}

/// Lingering close: half-close, then discard unread client input for a bounded
/// time and volume so the kernel does not RST the client before it reads our error.
fn conn_linger(c: &HttpConn) {
    if c.fd < 0 {
        return;
    }
    sys::shutdown_write(c.fd);
    let deadline = rt::monotonic_ns() + ms(1000);
    let mut discarded = 0usize;
    let mut sink = [0u8; 16384];
    while discarded < (4usize << 20) {
        let n = sys::read_fd(c.fd, &mut sink);
        if n > 0 {
            discarded += n as usize;
            continue;
        }
        if n == 0 {
            break;
        }
        let err = sys::last_errno();
        if err == libc::EINTR {
            continue;
        }
        if err != libc::EAGAIN && err != libc::EWOULDBLOCK {
            break;
        }
        if rt::wait_fd(c.fd, rt::LLM_WAIT_READ, deadline) <= 0 {
            break;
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
    let Some(req) = as_request(req_ptr) else {
        return 0;
    };
    let owns_conn = req.owns_conn;
    let Some(c) = req.conn_mut() else {
        return 0;
    };
    if c.responded {
        return 0;
    }
    let data_val = data_str as i64;
    // SAFETY: `data_str` is a live llmlang string or Bytes argument for the duration of this call.
    let body = unsafe { rt::arg_bytes(data_val) }.unwrap_or(&[]);
    if !rt::is_bytes(data_val) && body.starts_with(b"HTTP/1.") {
        c.responded = true;
        c.close_after = true;
        return c_long::from(conn_write_all(c, body));
    }
    c_long::from(conn_reply(c, 200, None, body, owns_conn))
}

// ---------------------------------------------------------------------------
// Request parsing and framing validation
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn llm_http_req_header(req_ptr: c_long, name: *const c_char) -> *const c_char {
    // SAFETY: `name` is null or a valid NUL-terminated C string.
    let Some(target) = (unsafe { rt::cstr_bytes(name) }) else {
        return null();
    };
    let Some(req) = as_request(req_ptr) else {
        return null();
    };
    for (k, v) in req.headers.iter().rev() {
        if k.as_bytes().eq_ignore_ascii_case(target) {
            return v.as_c_ptr();
        }
    }
    null()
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
fn conn_read_request(c: &mut HttpConn, idle_deadline: i64, status: &mut c_int) -> c_long {
    let Some(s) = c.server() else {
        *status = 0;
        return 0;
    };
    let max_header = s.max_header.load(Ordering::Relaxed) as usize;
    let header_timeout_ms = s.header_timeout_ms.load(Ordering::Relaxed);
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
                    let method = RtString::from_bytes(parsed.method);
                    let path = RtString::from_bytes(parsed.path);
                    let mut headers = Vec::with_capacity(parsed.headers.len());
                    for h in &parsed.headers {
                        headers.push((RtString::from_bytes(h.name), RtString::from_bytes(h.value)));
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
    req.headers
        .iter()
        .rev()
        .find(|(k, _)| k.as_bytes().eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_bytes())
}

/// Validates framing headers. Returns 0 when the request may proceed, else the
/// HTTP error status to reply with (the connection is then closed).
fn request_prepare(req: &mut HttpRequest) -> c_int {
    let Some((max_body, body_timeout_ms)) = req.conn().and_then(|c| c.server()).map(|s| {
        (
            s.max_body.load(Ordering::Relaxed),
            s.body_timeout_ms.load(Ordering::Relaxed),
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
        .and_then(|c| c.server())
        .map(|s| s.max_body.load(Ordering::Relaxed))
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

#[no_mangle]
pub extern "C" fn llm_http_req_body_read(req_ptr: c_long, buf: *mut u8, cap: usize) -> c_long {
    let Some(req) = as_request(req_ptr) else {
        return -1;
    };
    if buf.is_null() || cap == 0 {
        return req_body_read(req, &mut []);
    }
    // SAFETY: caller provides writable `buf` of `cap` bytes.
    let slice = unsafe { std::slice::from_raw_parts_mut(buf, cap) };
    req_body_read(req, slice)
}

#[no_mangle]
pub extern "C" fn llm_http_req_max_body(req_ptr: c_long) -> c_long {
    let Some(req) = as_request(req_ptr) else {
        return 0;
    };
    req.conn()
        .and_then(|c| c.server())
        .map(|s| s.max_body.load(Ordering::Relaxed) as c_long)
        .unwrap_or(0)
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
    let Some((fd, local_port)) = sys::listen_tcp(port) else {
        return 0;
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
    let Some(ops) = tls_ops() else {
        eprintln!("http: HTTPS needs the tls component (I http https_serve links it)");
        rt::set_error(501, "http: HTTPS needs the tls component");
        return 0;
    };
    // SAFETY: `port_ptr` is a live llmlang string (or integer/null).
    let port = unsafe { rt::arg_cstr_bytes(port_ptr as i64) };
    let server_ptr = listen_server(port);
    if server_ptr == 0 {
        return 0;
    }
    let cfg = (ops.config_init)(cert_ptr as *const c_char, key_ptr as *const c_char, legacy as c_int);
    if cfg.is_null() {
        rt::drop_value(server_ptr as i64);
        return 0;
    }
    if let Some(s) = as_server(server_ptr) {
        s.tls_config.store(cfg, Ordering::Release);
    }
    server_ptr
}

fn conn_start_tls(c: &mut HttpConn) -> bool {
    let Some(s) = c.server() else {
        return false;
    };
    let tls_cfg = s.tls_config.load(Ordering::Acquire);
    if tls_cfg.is_null() {
        return true;
    }
    let Some(ops) = tls_ops() else {
        return false;
    };
    let header_timeout_ms = s.header_timeout_ms.load(Ordering::Relaxed);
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
    let Some(server) = as_server(server_ptr) else {
        return 0;
    };
    let sfd = server.fd.load(Ordering::Acquire);
    if sfd < 0 {
        return 0;
    }
    loop {
        let Ok((fd, peer_ip, peer_port)) = sys::accept_fd(sfd, 0) else {
            return 0;
        };
        let mut conn = OwnedConn::new(fd, server, peer_ip, peer_port);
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
        let req = as_request(req_handle).unwrap();
        req.owns_conn = true;
        let _ = conn.into_raw(); // ownership transferred to `HttpRequest`
        let bad = request_prepare(req);
        if bad != 0 {
            if let Some(c) = req.conn_mut() {
                reply_error(c, bad, reason_phrase(bad));
            }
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
        // SAFETY: `arg` is an llmlang string or integer/null.
        let port = unsafe { rt::arg_cstr_bytes(arg as i64) };
        return listen_server(port);
    }
    if op == 4 {
        if let Some(server) = as_server(arg) {
            server.close_listener();
        }
        return 0;
    }
    let Some(req) = as_request(arg) else {
        return rt::empty_string() as c_long;
    };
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
            req.body = Some(RtString::from_bytes(&raw_bytes[..cut]));
        }
        return rt::new_string_bytes(req.body.as_ref().unwrap().as_bytes()) as c_long;
    }
    0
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
    // SAFETY: `c_ptr` is owned by this panicking task and not yet freed.
    let c = unsafe { &mut *c_ptr };
    let s = c.server;
    if !c.responded {
        reply_error(c, 500, "Internal Server Error");
    }
    if c.current != 0 {
        // The unwind released the dispatcher's and handler's references to
        // the request (SPEC-panic-unwinding.md); this connection's own
        // reference, taken before dispatch, is the one left.
        rt::drop_value(c.current as i64);
        c.current = 0;
    }
    // SAFETY: `c_ptr` is uniquely owned by this task; `s` remains alive until `active` hits 0.
    unsafe {
        conn_free(c_ptr);
        if let Some(srv) = s.as_ref() {
            connection_closed(srv);
        }
    }
}

fn handle_unresponded(c: &mut HttpConn, req: &HttpRequest) {
    eprintln!(
        "http: handler for {} {} returned without responding",
        req.method.as_str(),
        req.path.as_str()
    );
    reply_error(c, 500, "Internal Server Error");
}

/// Per-connection task.
///
/// MUST be `extern "C-unwind"` with NO `Drop` locals live across `(dispatch)(req)`:
/// `llm_panic` raises `_Unwind_ForcedUnwind` straight through this frame to the
/// task trap, which then invokes `connection_panic_hook`.
extern "C-unwind" fn connection_task(arg: *mut c_void) {
    let c_ptr = arg as *mut HttpConn;
    // SAFETY: `c_ptr` was allocated by `conn_new` for this task and stays pinned until `conn_free`.
    let (s_ptr, tls_ok) = unsafe {
        raw::llm_task_set_data(raw::llm_task_current(), c_ptr as *mut c_void);
        let c = &mut *c_ptr;
        (c.server, conn_start_tls(c))
    };
    // SAFETY: `s_ptr` outlives all active connection tasks.
    let s = unsafe { &*s_ptr };
    if tls_ok {
        // SAFETY: `s.dispatch` was stored as a valid `DispatchFn` in `http_serve_rt`.
        let dispatch: DispatchFn = unsafe { std::mem::transmute(s.dispatch.load(Ordering::Acquire)) };
        loop {
            // SAFETY: `c_ptr` is uniquely owned by this task.
            let c = unsafe { &mut *c_ptr };
            let wait_ms = if c.requests > 0 {
                s.idle_timeout_ms.load(Ordering::Relaxed)
            } else {
                s.header_timeout_ms.load(Ordering::Relaxed)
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
                if s.shutting_down.load(Ordering::SeqCst) || rt::monotonic_ns() >= deadline {
                    status = 0;
                    break;
                }
            }
            if req_handle == 0 {
                if status > 0 {
                    reply_error(c, status, reason_phrase(status));
                }
                break;
            }
            c.requests += 1;
            c.responded = false;
            let req = as_request(req_handle).unwrap();
            let bad = request_prepare(req);
            if bad != 0 {
                reply_error(c, bad, reason_phrase(bad));
                rt::drop_value(req_handle as i64);
                break;
            }
            rt::dup_value(req_handle as i64); // keep the request alive until dispatch returns
            c.current = req_handle;
            let _rv = dispatch(req_handle);
            c.current = 0;
            let req = as_request(req_handle).unwrap();
            if !c.responded {
                handle_unresponded(c, req);
            }
            drain_body(req);
            rt::drop_value(req_handle as i64);
            s.served.fetch_add(1, Ordering::SeqCst);
            if c.close_after || s.shutting_down.load(Ordering::SeqCst) {
                break;
            }
        }
    }
    // SAFETY: clears task data pointer before freeing `c_ptr`.
    unsafe {
        raw::llm_task_set_data(raw::llm_task_current(), null_mut());
        conn_free(c_ptr);
    }
    connection_closed(s);
}

extern "C-unwind" fn acceptor_task(arg: *mut c_void) {
    let server_ptr = arg as c_long;
    let s = as_server(server_ptr).unwrap();
    let sfd = s.fd.load(Ordering::Acquire);
    let mut next: u32 = 0;
    let ncar = rt::carrier_count().max(1) as u32;
    while !s.shutting_down.load(Ordering::SeqCst) {
        {
            let mut g = G_CAPACITY_LOCK.lock();
            while s.active.load(Ordering::SeqCst) >= s.max_connections.load(Ordering::Relaxed)
                && !s.shutting_down.load(Ordering::SeqCst)
            {
                let dl = rt::monotonic_ns() + ms(250);
                G_CAPACITY_Q.wait(&mut g, dl);
            }
        }
        if s.shutting_down.load(Ordering::SeqCst) {
            break;
        }
        let (fd, peer_ip, peer_port) = match sys::accept_fd(sfd, rt::monotonic_ns() + ms(250)) {
            Ok(conn) => conn,
            Err(-2) => continue,
            Err(_) => {
                rt::sleep_ns(ms(10)); // EMFILE and friends: back off
                continue;
            }
        };
        let c_ptr = OwnedConn::new(fd, s, peer_ip, peer_port).into_raw();
        s.active.fetch_add(1, Ordering::SeqCst);
        let carrier = (next % ncar) as c_int;
        next = next.wrapping_add(1);
        // SAFETY: `c_ptr` ownership transfers to `connection_task` on non-null return.
        let spawned = unsafe { raw::llm_task_spawn_on(carrier, connection_task, c_ptr as *mut c_void) };
        if spawned.is_null() {
            // SAFETY: spawn failed, so `c_ptr` is still uniquely owned here.
            let mut conn = unsafe { OwnedConn::from_raw(c_ptr) };
            reply_error(&mut conn, 503, "Service Unavailable");
            drop(conn);
            connection_closed(s);
        }
    }
    s.acceptor_done.store(true, Ordering::SeqCst);
    rt::drop_value(server_ptr as i64);
}

extern "C" fn on_stop_signal(_sig: c_int) {
    G_STOP_SIGNAL.store(true, Ordering::Relaxed);
}

/// `http serve_rt server dispatcher`: serves until SIGTERM/SIGINT, then stops
/// accepting, lets in-flight requests finish (up to `drain_ms`) and returns 0.
#[no_mangle]
pub extern "C" fn http_serve_rt(server_ptr: c_long, dispatch_ptr: c_long) -> c_long {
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
    sys::set_nonblocking(sfd);
    sys::install_stop_signals(on_stop_signal);
    // SAFETY: registers `connection_panic_hook` and spawns `acceptor_task` with dup'd server handle.
    let spawned = unsafe {
        raw::llm_task_set_panic_hook(connection_panic_hook);
        rt::dup_value(server_ptr as i64); // the acceptor holds a reference until shutdown
        raw::llm_task_spawn_on(0, acceptor_task, server_ptr as *mut c_void)
    };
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
    // SAFETY: `name_ptr` is an llmlang string argument (or integer/null).
    let Some(n) = (unsafe { rt::arg_cstr_bytes(name_ptr as i64) }) else {
        return 0;
    };
    let Some(s) = as_server(server_ptr) else {
        return 0;
    };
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

// ---------------------------------------------------------------------------
// Request context and guards (SPEC-guards.md)
// ---------------------------------------------------------------------------

/// `http set_ctx req key value` -> 1 (0 for a bad request or reserved `conn.*` key)
#[no_mangle]
pub extern "C" fn http_set_ctx(req_ptr: c_long, key_ptr: c_long, value: c_long) -> c_long {
    // SAFETY: `key_ptr` is an llmlang string argument (or integer/null).
    let Some(key) = (unsafe { rt::arg_cstr_bytes(key_ptr as i64) }) else {
        return 0;
    };
    let Some(req) = as_request(req_ptr) else {
        return 0;
    };
    if key.starts_with(b"conn.") {
        return 0; // reserved read-only transport metadata
    }
    let owned = if rt::probe_value(value as i64) >= 0 {
        rt::dup_value(value as i64);
        Some(rt::RtVal::from_raw(value as i64))
    } else {
        None
    };
    for e in &mut req.ctx {
        if e.key.as_slice() == key {
            e.value = value;
            e._owned = owned;
            return 1;
        }
    }
    req.ctx.push(CtxEntry { key: key.to_vec(), value, _owned: owned });
    1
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
        value: dup as c_long,
        _owned: Some(rt::RtVal::from_raw(dup)),
    });
    dup as c_long
}

fn conn_ctx_get(req: &mut HttpRequest, key: &[u8]) -> c_long {
    let Some(c) = req.conn() else {
        return 0;
    };
    let peer_port = c.peer_port;
    let local_port = c.local_port;
    let has_tls = !c.tls_ctx.is_null();
    let proto_major = c.protocol_major;
    match &key[5..] {
        b"peer_ip" => {
            let ip = c.peer_ip.clone();
            ctx_cache_str(req, key, &ip)
        }
        b"peer_port" => peer_port as c_long,
        b"local_port" => local_port as c_long,
        b"tls" => c_long::from(has_tls),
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

/// `http ctx req key` -> the stored value (borrowed) or 0
#[no_mangle]
pub extern "C" fn http_ctx(req_ptr: c_long, key_ptr: c_long) -> c_long {
    // SAFETY: `key_ptr` is an llmlang string argument (or integer/null).
    let Some(key) = (unsafe { rt::arg_cstr_bytes(key_ptr as i64) }) else {
        return 0;
    };
    let Some(req) = as_request(req_ptr) else {
        return 0;
    };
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

fn guard_deny_problem_json(req_ptr: c_long, req: &HttpRequest) -> c_long {
    let mut code = rt::error_code() as c_int;
    let raw_msg = rt::error_msg_cstr();
    // SAFETY: `raw_msg` is null or points to the current task's NUL-terminated error message.
    let raw_nonempty = unsafe { rt::cstr_bytes(raw_msg) }.is_some_and(|b| !b.is_empty());
    let msg: *const c_char = if !(400..=599).contains(&code) {
        code = 403;
        c"forbidden".as_ptr()
    } else if !raw_nonempty {
        if code == 401 {
            c"unauthorized".as_ptr()
        } else {
            c"forbidden".as_ptr()
        }
    } else {
        raw_msg
    };
    let ctype = c"Content-Type: application/problem+json".as_ptr();
    // SAFETY: all C string pointers are valid NUL-terminated strings; `body` is malloc'd or null.
    unsafe {
        let body = raw::llm_json_problem_details(code, reason_phrase_cstr(code), msg, req.path.as_c_ptr());
        if body.is_null() {
            let fb = b"{\"type\":\"about:blank\",\"title\":\"Forbidden\",\"status\":403,\"detail\":\"forbidden\"}";
            return llm_http_req_reply(req_ptr, code, ctype, fb.as_ptr(), fb.len()) as c_long;
        }
        let len = rt::cstr_bytes(body).map_or(0, <[u8]>::len);
        let r = llm_http_req_reply(req_ptr, code, ctype, body as *const u8, len) as c_long;
        raw::free(body as *mut c_void);
        r
    }
}

/// Generated for a denial: calls the process-wide deny hook if installed,
/// otherwise replies with RFC 9457 `application/problem+json`.
///
/// MUST be `extern "C-unwind"` with no `Drop` locals live across `hook(req_ptr)`.
#[no_mangle]
pub extern "C-unwind" fn http_guard_deny(req_ptr: c_long) -> c_long {
    let Some(req) = as_request(req_ptr) else {
        return 0;
    };
    let hook_addr = G_GUARD_DENY_FN.load(Ordering::SeqCst);
    if hook_addr != 0 && !req.in_guard_deny {
        // SAFETY: `http_set_guard_deny` installs a valid `GuardDenyFn` pointer.
        let hook: GuardDenyFn = unsafe { std::mem::transmute(hook_addr) };
        req.in_guard_deny = true;
        rt::dup_value(req_ptr as i64); // the llmlang deny function takes ownership of req
        let r = hook(req_ptr);
        req.in_guard_deny = false;
        return r;
    }
    guard_deny_problem_json(req_ptr, req)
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
    if llm_is_http_request(req_ptr) == 0 {
        return 0;
    }
    // SAFETY: `body_ptr` and `headers_ptr` are live llmlang arguments for the duration of this call.
    let body = unsafe { rt::arg_bytes(body_ptr as i64) }.unwrap_or(&[]);
    let headers = if rt::maybe_ptr(headers_ptr as i64) {
        headers_ptr as *const c_char
    } else {
        null()
    };
    llm_http_req_reply(req_ptr, status as c_int, headers, body.as_ptr(), body.len()) as c_long
}

/// `http body req`: the whole request body as Bytes (0 on error).
#[no_mangle]
pub extern "C" fn http_body(req_ptr: c_long) -> c_long {
    let Some(req) = as_request(req_ptr) else {
        return 0;
    };
    read_full_body_vec(req).map(|v| rt::new_bytes(&v) as c_long).unwrap_or(0)
}

/// `http read_body req max`: the next chunk of the body as Bytes (empty at EOF),
/// or 0 on error.
#[no_mangle]
pub extern "C" fn http_read_body(req_ptr: c_long, mut max: c_long) -> c_long {
    let Some(req) = as_request(req_ptr) else {
        return 0;
    };
    if max <= 0 || max > (16 << 20) {
        max = 64 * 1024;
    }
    let cap = max as usize;
    let b = llm_bytes::llm_bytes_new(cap);
    if b.is_null() {
        return 0;
    }
    // SAFETY: `llm_bytes_new(cap)` allocates `cap + 1` writable bytes after the length prefix.
    let n = unsafe {
        let data = llm_bytes::bytes_data_mut(b);
        let slice = std::slice::from_raw_parts_mut(data, cap);
        req_body_read(req, slice)
    };
    if n < 0 {
        rt::drop_value(b as i64);
        return 0;
    }
    // SAFETY: updates the `Bytes` length prefix and trailing NUL byte to the bytes actually read.
    unsafe {
        let data = llm_bytes::bytes_data_mut(b);
        (b as *mut usize).write_unaligned(n as usize);
        *data.add(n as usize) = 0;
    }
    b as c_long
}

/// `http body_error req`: the HTTP status describing why reading the body failed
/// (400, 408, 413), or 0.
#[no_mangle]
pub extern "C" fn http_body_error(req_ptr: c_long) -> c_long {
    as_request(req_ptr).map(|r| r.body_error as c_long).unwrap_or(0)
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
    // SAFETY: `s` is an llmlang string argument (or integer/null).
    let Some(src) = (unsafe { rt::arg_cstr_bytes(s as i64) }) else {
        return rt::empty_string() as c_long;
    };
    let decoded = decode_percent_bytes(src);
    rt::new_string_bytes(&decoded) as c_long
}

/// Owned header lookup used by llmlang's `hdr req "Name"` expression (first
/// occurrence wins, returns a newly dup'd string or `""`).
#[no_mangle]
pub extern "C" fn llm_http_get_header(req_ptr: c_long, name_ptr: c_long) -> c_long {
    // SAFETY: `name_ptr` is an llmlang string argument (or integer/null).
    let Some(target) = (unsafe { rt::arg_cstr_bytes(name_ptr as i64) }) else {
        return rt::empty_string() as c_long;
    };
    let Some(req) = as_request(req_ptr) else {
        return rt::empty_string() as c_long;
    };
    for (k, v) in &req.headers {
        if k.as_bytes().eq_ignore_ascii_case(target) {
            return v.dup_raw();
        }
    }
    rt::empty_string() as c_long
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
