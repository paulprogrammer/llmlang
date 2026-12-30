use crate::conn::{conn_reply, has_header_line, reason_phrase, validate_reply_headers};
use crate::server::{with_request, HttpRequest};
use llm_rt_sys as rt;
use std::ffi::{c_int, c_long};
use std::sync::atomic::{AtomicUsize, Ordering};

pub(crate) enum CtxVal {
    Int(i64),
    Str { raw: c_long, _owned: Option<rt::RtVal> },
    Bytes { raw: c_long, _owned: Option<rt::RtVal> },
    Handle { raw: c_long, _owned: Option<rt::RtVal> },
}

pub(crate) struct CtxEntry {
    pub(crate) key: Vec<u8>,
    pub(crate) val: CtxVal,
}

pub(crate) type GuardDenyFn = extern "C-unwind" fn(c_long) -> c_long;

pub(crate) static G_GUARD_DENY_FN: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn retain_ctx_ptr(value: c_long) -> Option<rt::RtVal> {
    if value == 0 {
        None
    } else {
        rt::dup_value(value as i64);
        Some(rt::RtVal::from_raw(value as i64))
    }
}

pub(crate) fn set_ctx_val(
    req_ptr: c_long,
    key_ptr: c_long,
    make_val: impl FnOnce() -> CtxVal,
) -> c_long {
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

pub(crate) fn conn_ctx_str(req: &mut HttpRequest, key: &[u8]) -> c_long {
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

pub(crate) fn conn_ctx_int(req: &HttpRequest, key: &[u8]) -> c_long {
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

pub(crate) fn reply_problem_json(
    req: &mut HttpRequest,
    mut status: c_int,
    detail: &str,
    content_type: &[u8],
    cache_no_store: bool,
    extra_hdrs: Option<&[u8]>,
) -> c_long {
    if !(100..=599).contains(&status) {
        status = 500;
    }
    if let Some(extra) = extra_hdrs {
        if !extra.is_empty()
            && (!validate_reply_headers(extra) || has_header_line(Some(extra), b"Content-Type"))
        {
            return 0;
        }
    }
    let mut hdrs = Vec::with_capacity(content_type.len() + 32 + extra_hdrs.map_or(0, |e| e.len()));
    hdrs.extend_from_slice(content_type);
    if cache_no_store && !has_header_line(extra_hdrs, b"Cache-Control") {
        hdrs.extend_from_slice(b"\nCache-Control: no-store");
    }
    if let Some(extra) = extra_hdrs {
        for line in extra.split(|&b| b == b'\n') {
            if !line.is_empty() {
                hdrs.push(b'\n');
                hdrs.extend_from_slice(line);
            }
        }
    }
    let raw_path = std::str::from_utf8(req.path.as_bytes()).unwrap_or("");
    let instance = raw_path.split('#').next().unwrap_or(raw_path);
    let body = llm_json::problem_details(status, reason_phrase(status), detail, instance);
    let Some(c) = req.conn_mut() else {
        return 0;
    };
    c_long::from(conn_reply(c, status, Some(&hdrs), body.as_bytes(), false))
}

pub(crate) fn guard_deny_problem_json(req: &mut HttpRequest) -> c_long {
    let mut code = rt::error_code();
    let detail_owned = rt::error_msg();
    let instance = std::str::from_utf8(req.path.as_bytes()).unwrap_or("");
    if !(400..=599).contains(&code) {
        code = 403;
    }
    if !detail_owned.is_empty() {
        eprintln!(
            "http: guard denied {} {} ({}): {}",
            req.method.as_str(),
            instance,
            code,
            detail_owned
        );
    }
    let detail: String = match code {
        401 => "unauthorized".to_string(),
        403 => "forbidden".to_string(),
        _ => reason_phrase(code as c_int).to_ascii_lowercase(),
    };
    reply_problem_json(
        req,
        code as c_int,
        &detail,
        b"Content-Type: application/problem+json",
        false,
        None,
    )
}

pub(crate) fn enter_guard_deny_hook(req_ptr: c_long) -> Option<GuardDenyFn> {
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

pub(crate) fn leave_guard_deny_hook(req_ptr: c_long) {
    with_request(req_ptr, |req| req.in_guard_deny = false);
}
