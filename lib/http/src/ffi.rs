use crate::body::{read_full_body_vec, req_body_read};
use crate::conn::{
    accept_conn, conn_reply, conn_start_tls, install_stop_signals, llm_tls_ops, ms, reason_phrase,
    reply_error, tls_ops, HttpConn, LlmTlsOps,
};
use crate::ctx::{
    conn_ctx_int, conn_ctx_str, enter_guard_deny_hook, guard_deny_problem_json,
    leave_guard_deny_hook, retain_ctx_ptr, set_ctx_val, CtxVal, G_GUARD_DENY_FN,
};
use crate::server::{
    acceptor_task, conn_read_request, connection_panic_hook, listen_server, on_stop_signal,
    request_prepare, with_request, with_server, CBytes, SocketHandle, G_CAPACITY_LOCK,
    G_CAPACITY_Q, G_STOP_SIGNAL, SOCKET_SUB_REQUEST, SOCKET_SUB_SERVER,
};
use llm_rt_sys as rt;
use llm_rt_sys::raw;
use std::ffi::{c_char, c_int, c_long, c_void};
use std::io::Write;
use std::ptr::null_mut;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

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

#[no_mangle]
pub extern "C" fn llm_drop_socket(s: c_long) {
    if s == 0 {
        return;
    }
    // SAFETY: called only by `llm_drop` when the socket handle refcount reaches zero.
    unsafe {
        let sub_type = *(s as *const c_int);
        if sub_type == SOCKET_SUB_SERVER {
            let h = s as *mut SocketHandle<Arc<crate::server::HttpServer>>;
            if !(*h).inner.is_null() {
                drop(Box::from_raw((*h).inner));
                (*h).inner = null_mut();
            }
        } else if sub_type == SOCKET_SUB_REQUEST {
            let h = s as *mut SocketHandle<Mutex<crate::server::HttpRequest>>;
            if !(*h).inner.is_null() {
                drop(Box::from_raw((*h).inner));
                (*h).inner = null_mut();
            }
        }
    }
}

/// `) req "body"`: 200 with a guessed content type.
#[no_mangle]
pub extern "C" fn llm_http_server_respond(req_ptr: c_long, data_str: *const c_char) -> c_long {
    let body = rt::arg_bytes_vec(data_str as i64).unwrap_or_default();
    with_request(req_ptr, |req| {
        let owns_conn = req.owns_conn;
        let Some(c) = req.conn_mut() else {
            return 0;
        };
        if c.responded {
            return 0;
        }
        c_long::from(conn_reply(c, 200, None, &body, owns_conn))
    })
    .unwrap_or(0)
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

/// `http set_guard_deny fn` -> 1 (pass 0 to restore built-in problem+json responder)
#[no_mangle]
pub extern "C" fn http_set_guard_deny(fn_ptr: c_long) -> c_long {
    G_GUARD_DENY_FN.store(fn_ptr as usize, Ordering::SeqCst);
    1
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

#[no_mangle]
pub extern "C" fn http_decode(s: c_long) -> c_long {
    rt::with_arg_cstr_bytes(s as i64, |src| {
        let decoded = rt::util::percent_decode_bytes(src, true);
        rt::new_string_bytes(&decoded) as c_long
    })
    .unwrap_or_else(|| rt::empty_string() as c_long)
}

/// Owned header lookup used by llmlang's `hdr req "Name"` expression.
/// Rejects duplicate header names (error 400 + empty string) to prevent header
/// smuggling/desync between proxies and handlers.
#[no_mangle]
pub extern "C" fn llm_http_get_header(req_ptr: c_long, name_ptr: c_long) -> c_long {
    with_request(req_ptr, |req| {
        rt::with_arg_cstr_bytes(name_ptr as i64, |target| {
            let mut found: Option<&CBytes> = None;
            for (k, v) in &req.headers {
                if k.as_bytes().eq_ignore_ascii_case(target) {
                    if found.is_some() {
                        rt::set_error(400, "http: duplicate request header");
                        return rt::empty_string() as c_long;
                    }
                    found = Some(v);
                }
            }
            match found {
                Some(v) => v.to_rt_string(),
                None => rt::empty_string() as c_long,
            }
        })
        .unwrap_or_else(|| rt::empty_string() as c_long)
    })
    .unwrap_or_else(|| rt::empty_string() as c_long)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conn::listen_tcp;
    use std::io::Read;
    use std::net::{IpAddr, Ipv4Addr, TcpStream};

    extern crate llm_memory;

    #[test]
    fn respond_does_not_sniff_http1_and_get_header_rejects_duplicates() {
        let (listener, port) = listen_tcp((IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap();
        let client_handle = std::thread::spawn(move || {
            let mut s = TcpStream::connect(("127.0.0.1", port as u16)).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            use std::io::Write;
            s.write_all(
                b"GET / HTTP/1.1\r\nHost: localhost\r\nX-One: alpha\r\nX-Dup: a\r\nX-Dup: b\r\n\r\n",
            )
            .unwrap();
            let mut out = Vec::new();
            let _ = s.read_to_end(&mut out);
            out
        });

        let (stream, peer_ip, peer_port) = accept_conn(&listener, 0).unwrap();
        let server = Arc::new(crate::server::HttpServer::new(listener, port));
        let mut conn = HttpConn::new(stream, server, peer_ip, peer_port);
        conn.close_after = true;
        let mut status = 0;
        let req_handle = conn_read_request(&mut conn, rt::monotonic_ns() + ms(5000), &mut status);
        assert_ne!(req_handle, 0);
        let _ = Box::into_raw(conn);
        with_request(req_handle, |req| req.owns_conn = true);

        // Unique header succeeds; duplicate header sets error 400 and returns empty string.
        let h_one = rt::new_string("X-One");
        let v_one = llm_http_get_header(req_handle, h_one);
        assert_eq!(rt::arg_cstr_string(v_one as i64).as_deref(), Some("alpha"));
        rt::drop_value(h_one as i64);
        rt::drop_value(v_one as i64);

        rt::clear_error();
        let h_dup = rt::new_string("X-Dup");
        let v_dup = llm_http_get_header(req_handle, h_dup);
        assert_eq!(rt::arg_cstr_string(v_dup as i64).as_deref(), Some(""));
        assert_eq!(rt::error_code(), 400);
        rt::drop_value(h_dup as i64);
        rt::drop_value(v_dup as i64);

        // Respond with payload starting with "HTTP/1." — must be framed as response body, not raw headers.
        let payload = "HTTP/1.1 200 OK\r\nX-Injected: 1\r\n\r\nfake";
        let payload_val = rt::new_string(payload);
        assert_eq!(llm_http_server_respond(req_handle, payload_val as *const c_char), 1);
        rt::drop_value(payload_val as i64);
        llm_drop_socket(req_handle);
        rt::drop_value(req_handle as i64);

        let raw_resp = client_handle.join().unwrap();
        let resp_str = String::from_utf8(raw_resp).unwrap();
        let (head, body) = resp_str.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "head: {}", head);
        assert!(!head.contains("X-Injected"), "raw header injected: {}", head);
        assert_eq!(body, payload);
    }
}
