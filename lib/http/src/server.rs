use crate::body::drain_body;
use crate::conn::{
    accept_conn, conn_consume, conn_fill, conn_start_tls, listen_tcp, ms, reason_phrase,
    reply_error, HttpConn,
};
use crate::ctx::CtxEntry;
use crate::parse::{parse_request, ParseStatus};
use llm_rt_sys as rt;
use llm_rt_sys::raw;
use std::ffi::{c_char, c_int, c_long, c_void};
use std::mem::size_of;
use std::net::TcpListener;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicPtr, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

pub(crate) const SOCKET_SUB_SERVER: c_int = 1;
pub(crate) const SOCKET_SUB_REQUEST: c_int = 2;

pub(crate) type DispatchFn = extern "C-unwind" fn(c_long) -> c_long;

#[repr(C)]
pub(crate) struct SocketHandle<T> {
    pub(crate) sub_type: c_int,
    pub(crate) inner: *mut T,
}

pub(crate) struct CBytes(Vec<u8>);

impl CBytes {
    pub(crate) fn from_bytes(bytes: &[u8]) -> Self {
        let cut = memchr::memchr(0, bytes).unwrap_or(bytes.len());
        CBytes(bytes[..cut].to_vec())
    }

    #[inline]
    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    #[inline]
    pub(crate) fn as_str(&self) -> &str {
        std::str::from_utf8(self.as_bytes()).unwrap_or("")
    }

    #[inline]
    pub(crate) fn to_rt_string(&self) -> c_long {
        rt::new_string_bytes(self.as_bytes()) as c_long
    }
}

pub(crate) struct HttpServer {
    pub(crate) listener: Mutex<Option<Arc<TcpListener>>>,
    pub(crate) local_port: i32,
    pub(crate) tls_config: AtomicPtr<c_void>,
    pub(crate) max_body: AtomicI64,
    pub(crate) max_header: AtomicI64,
    pub(crate) header_timeout_ms: AtomicI64,
    pub(crate) body_timeout_ms: AtomicI64,
    pub(crate) idle_timeout_ms: AtomicI64,
    pub(crate) write_timeout_ms: AtomicI64,
    pub(crate) max_connections: AtomicI64,
    pub(crate) drain_ms: AtomicI64,
    pub(crate) active: AtomicI64,
    pub(crate) served: AtomicI64,
    pub(crate) shutting_down: AtomicBool,
    pub(crate) acceptor_done: AtomicBool,
    pub(crate) dispatch: AtomicUsize,
}

impl HttpServer {
    pub(crate) fn new(listener: TcpListener, local_port: i32) -> Self {
        HttpServer {
            listener: Mutex::new(Some(Arc::new(listener))),
            local_port,
            tls_config: AtomicPtr::new(null_mut()),
            max_body: AtomicI64::new(rt::util::env_ms("LLM_HTTP_MAX_BODY", 10 * 1024 * 1024)),
            max_header: AtomicI64::new(rt::util::env_ms("LLM_HTTP_MAX_HEADER", 64 * 1024)),
            header_timeout_ms: AtomicI64::new(rt::util::env_ms("LLM_HTTP_HEADER_TIMEOUT_MS", 10_000)),
            body_timeout_ms: AtomicI64::new(rt::util::env_ms("LLM_HTTP_BODY_TIMEOUT_MS", 30_000)),
            idle_timeout_ms: AtomicI64::new(rt::util::env_ms("LLM_HTTP_IDLE_TIMEOUT_MS", 5_000)),
            write_timeout_ms: AtomicI64::new(rt::util::env_ms("LLM_HTTP_WRITE_TIMEOUT_MS", 30_000)),
            max_connections: AtomicI64::new(rt::util::env_ms("LLM_HTTP_MAX_CONNECTIONS", 1024)),
            drain_ms: AtomicI64::new(rt::util::env_ms("LLM_HTTP_DRAIN_MS", 10_000)),
            active: AtomicI64::new(0),
            served: AtomicI64::new(0),
            shutting_down: AtomicBool::new(false),
            acceptor_done: AtomicBool::new(false),
            dispatch: AtomicUsize::new(0),
        }
    }

    pub(crate) fn listener(&self) -> Option<Arc<TcpListener>> {
        self.listener.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(crate) fn close_listener(&self) {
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

pub(crate) struct HttpRequest {
    pub(crate) method: CBytes,
    pub(crate) path: CBytes,
    pub(crate) body: Option<CBytes>,
    pub(crate) headers: Vec<(CBytes, CBytes)>,
    pub(crate) conn: *mut HttpConn,
    pub(crate) owns_conn: bool,
    pub(crate) minor_version: i32,
    pub(crate) chunked: bool,
    pub(crate) content_length: i64,
    pub(crate) body_remaining: i64,
    pub(crate) body_total: i64,
    pub(crate) body_done: bool,
    pub(crate) body_error: i32,
    pub(crate) expect_continue: bool,
    pub(crate) continue_sent: bool,
    pub(crate) chunk_remaining: i64,
    pub(crate) chunk_state: i32,
    pub(crate) trailer_bytes: usize,
    pub(crate) trailer_lines: usize,
    pub(crate) body_deadline: i64,
    pub(crate) ctx: Vec<CtxEntry>,
    pub(crate) in_guard_deny: bool,
}

impl HttpRequest {
    #[inline]
    pub(crate) fn conn(&self) -> Option<&HttpConn> {
        // SAFETY: `self.conn` is null or points to the live connection serving this request.
        unsafe { self.conn.as_ref() }
    }

    #[inline]
    pub(crate) fn conn_mut(&mut self) -> Option<&mut HttpConn> {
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

#[inline]
pub(crate) fn alloc_socket_handle<T>(sub_type: c_int, value: T) -> c_long {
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
pub(crate) fn with_server<R>(v: c_long, f: impl FnOnce(&Arc<HttpServer>) -> R) -> Option<R> {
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
pub(crate) fn with_request<R>(v: c_long, f: impl FnOnce(&mut HttpRequest) -> R) -> Option<R> {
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

pub(crate) fn header_has_token(value: Option<&[u8]>, token: &[u8]) -> bool {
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
pub(crate) fn conn_read_request(c: &mut HttpConn, idle_deadline: i64, status: &mut c_int) -> c_long {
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
                        trailer_bytes: 0,
                        trailer_lines: 0,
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

pub(crate) fn req_header_bytes<'a>(req: &'a HttpRequest, name: &[u8]) -> Option<&'a [u8]> {
    req.headers
        .iter()
        .rev()
        .find(|(k, _)| k.as_bytes().eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_bytes())
}

pub(crate) fn prepare_framing_only(
    req: &mut HttpRequest,
    max_body: i64,
    body_timeout_ms: i64,
) -> (c_int, bool) {
    let mut te: Option<&[u8]> = None;
    let mut cl: Option<&[u8]> = None;
    let mut host_count: usize = 0;

    for (k, v) in &req.headers {
        let name = k.as_bytes();
        let val = v.as_bytes();
        if name.eq_ignore_ascii_case(b"Host") {
            host_count += 1;
            if host_count > 1 {
                return (400, false);
            }
        } else if name.eq_ignore_ascii_case(b"Transfer-Encoding") {
            if te.is_some() {
                return (400, false);
            }
            te = Some(val);
        } else if name.eq_ignore_ascii_case(b"Content-Length") {
            // Repeated Content-Length must agree (request smuggling defense).
            if let Some(prev) = cl {
                if prev != val {
                    return (400, false);
                }
            }
            cl = Some(val);
        }
    }
    if te.is_some() && cl.is_some() {
        return (400, false); // RFC 9112 6.1: reject, do not guess
    }
    if let Some(te_val) = te {
        if !te_val.eq_ignore_ascii_case(b"chunked") {
            return (501, false);
        }
        req.chunked = true;
    } else if let Some(cl_val) = cl {
        if cl_val.is_empty() || !cl_val.iter().all(|b| b.is_ascii_digit()) {
            return (400, false);
        }
        if cl_val.len() > 18 {
            return (413, false);
        }
        let parsed = std::str::from_utf8(cl_val)
            .ok()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(i64::MAX);
        req.content_length = parsed;
        if req.content_length > max_body {
            return (413, false);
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

    if let Some(expect) = req_header_bytes(req, b"Expect") {
        if !expect.eq_ignore_ascii_case(b"100-continue") {
            return (417, close_after);
        }
        req.expect_continue = true;
    }
    req.body_deadline = rt::monotonic_ns() + ms(body_timeout_ms);
    (0, close_after)
}

/// Validates framing headers. Returns 0 when the request may proceed, else the
/// HTTP error status to reply with (the connection is then closed).
pub(crate) fn request_prepare(req: &mut HttpRequest) -> c_int {
    let Some((max_body, body_timeout_ms)) = req.conn().map(|c| {
        (
            c.server.max_body.load(Ordering::Relaxed),
            c.server.body_timeout_ms.load(Ordering::Relaxed),
        )
    }) else {
        return 500;
    };
    let (status, close_after) = prepare_framing_only(req, max_body, body_timeout_ms);
    if status != 0 {
        return status;
    }
    if close_after {
        if let Some(c) = req.conn_mut() {
            c.close_after = true;
        }
    }
    0
}

pub(crate) fn parse_port(s: Option<&[u8]>) -> u16 {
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

pub(crate) fn parse_bind_addr(s: Option<&[u8]>) -> (std::net::IpAddr, u16) {
    let default = (std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED), 8080);
    let Some(bytes) = s else {
        return default;
    };
    if let Ok(raw) = std::str::from_utf8(bytes) {
        let trimmed = raw.trim();
        if trimmed.contains(':') {
            if let Ok(sa) = trimmed.parse::<std::net::SocketAddr>() {
                if sa.port() > 0 {
                    return (sa.ip(), sa.port());
                }
            }
        }
    }
    (std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED), parse_port(Some(bytes)))
}

pub(crate) fn listen_server(port_bytes: Option<&[u8]>) -> c_long {
    let addr = parse_bind_addr(port_bytes);
    let Some((listener, local_port)) = listen_tcp(addr) else {
        return 0;
    };
    alloc_socket_handle(SOCKET_SUB_SERVER, Arc::new(HttpServer::new(listener, local_port)))
}

pub(crate) static G_CAPACITY_LOCK: rt::TaskMutex<()> = rt::TaskMutex::new(());
pub(crate) static G_CAPACITY_Q: rt::TaskWaitQueue = rt::TaskWaitQueue::new();
pub(crate) static G_STOP_SIGNAL: AtomicBool = AtomicBool::new(false);

pub(crate) fn connection_closed(s: &HttpServer) {
    let g = G_CAPACITY_LOCK.lock();
    s.active.fetch_sub(1, Ordering::SeqCst);
    G_CAPACITY_Q.signal(&g);
}

pub(crate) extern "C" fn connection_panic_hook(t: *mut c_void, _msg: *const c_char) {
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

pub(crate) extern "C-unwind" fn acceptor_task(arg: *mut c_void) {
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

pub(crate) extern "C" fn on_stop_signal(_sig: c_int) {
    G_STOP_SIGNAL.store(true, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_req(minor_version: i32, hdrs: &[(&[u8], &[u8])]) -> HttpRequest {
        HttpRequest {
            method: CBytes::from_bytes(b"POST"),
            path: CBytes::from_bytes(b"/"),
            body: None,
            headers: hdrs
                .iter()
                .map(|(k, v)| (CBytes::from_bytes(k), CBytes::from_bytes(v)))
                .collect(),
            conn: null_mut(),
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
            trailer_bytes: 0,
            trailer_lines: 0,
            body_deadline: 0,
            ctx: Vec::new(),
            in_guard_deny: false,
        }
    }

    #[test]
    fn header_tokens_and_port_parsing() {
        assert!(header_has_token(Some(b"keep-alive, Upgrade"), b"keep-alive"));
        assert!(header_has_token(Some(b"foo, close"), b"CLOSE"));
        assert!(!header_has_token(Some(b"closely"), b"close"));
        assert_eq!(parse_port(Some(b" 8081 ")), 8081);
        assert_eq!(parse_port(Some(b"0")), 8080);
        assert_eq!(parse_port(Some(b"-9")), 8080);
        assert_eq!(parse_port(Some(b"abc")), 8080);
        assert_eq!(
            parse_bind_addr(Some(b"127.0.0.1:9000")),
            (std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 9000)
        );
        assert_eq!(
            parse_bind_addr(Some(b"9000")),
            (std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED), 9000)
        );
    }

    #[test]
    fn request_framing_rejects_smuggling_and_bad_headers() {
        let mut ok_req = mk_req(1, &[(b"Content-Length", b"5")]);
        assert_eq!(prepare_framing_only(&mut ok_req, 1024, 1000), (0, false));
        assert_eq!(ok_req.content_length, 5);

        let mut te_cl = mk_req(1, &[(b"Transfer-Encoding", b"chunked"), (b"Content-Length", b"5")]);
        assert_eq!(prepare_framing_only(&mut te_cl, 1024, 1000).0, 400);

        let mut dup_cl = mk_req(1, &[(b"Content-Length", b"5"), (b"Content-Length", b"6")]);
        assert_eq!(prepare_framing_only(&mut dup_cl, 1024, 1000).0, 400);

        let mut bad_te = mk_req(1, &[(b"Transfer-Encoding", b"gzip")]);
        assert_eq!(prepare_framing_only(&mut bad_te, 1024, 1000).0, 501);

        let mut too_big = mk_req(1, &[(b"Content-Length", b"2048")]);
        assert_eq!(prepare_framing_only(&mut too_big, 1024, 1000).0, 413);

        let mut bad_expect = mk_req(1, &[(b"Expect", b"unknown")]);
        assert_eq!(prepare_framing_only(&mut bad_expect, 1024, 1000).0, 417);

        let mut dup_host = mk_req(1, &[(b"Host", b"a.example"), (b"Host", b"b.example")]);
        assert_eq!(prepare_framing_only(&mut dup_host, 1024, 1000).0, 400);
    }
}
