//! Bindings from Rust components to the llmlang C runtime (`src/runtime`).
//!
//! llmlang values are untyped 64-bit words: integers, or pointers to runtime
//! objects that start 12 bytes after an `LlmRtHeader`. Heap payloads are
//! 16-byte aligned (`LLM_RT_PREFIX` in common.h); string constants emitted
//! by the compiler are not, so reads of a runtime value here still go
//! through `read_unaligned`.
//!
//! Rules for component code (see COMPONENTS_CAPABILITY_MAP.md):
//! - wrap every `extern "C"` export in [`guard`], so panics never unwind into C;
//! - never hold a lock across a call that can park the task ([`fetch`],
//!   [`sleep_ms`], body reads): tasks on one carrier share its thread;
//! - no `thread_local!` for per-request state (it is per carrier).

use std::ffi::{c_char, c_int, c_long, c_uint, c_ulong, c_void, CStr, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};

pub mod raw {
    use super::*;

    #[repr(C)]
    pub struct LlmFetch {
        pub method: *const c_char,
        pub url: *const c_char,
        pub headers: *const *const c_char,
        pub nheaders: c_int,
        pub body: *const u8,
        pub body_len: usize,
        pub upload_fd: c_int,
        pub upload_offset: c_long,
        pub upload_len: c_long,
        pub timeout_ms: c_long,
        pub max_response: usize,
    }

    #[repr(C)]
    pub struct LlmFetchResult {
        pub status: c_long,
        pub body: *mut c_void, // LlmBytes*
        pub headers: *mut c_char,
        pub error: [c_char; 256],
    }

    #[repr(C)]
    pub struct DatabaseDriver {
        pub name: *const c_char,
        pub connect: Option<extern "C" fn(*const c_char) -> c_long>,
        pub query: Option<extern "C" fn(c_long, *const c_char, *const c_char, c_long) -> c_long>,
        pub exec: Option<extern "C" fn(c_long, *const c_char, c_long) -> c_long>,
        pub close: Option<extern "C" fn(c_long)>,
        pub get_error: Option<extern "C" fn(c_long) -> *const c_char>,
        pub error_code: Option<extern "C" fn(c_long) -> c_int>,
        pub next: *mut DatabaseDriver,
    }

    /// Wrapper so a `static` `DatabaseDriver` (whose `next` pointer is mutated
    /// by `db_register_driver`) can live safely in writable static storage.
    pub struct SyncDatabaseDriver(pub std::cell::UnsafeCell<DatabaseDriver>);
    unsafe impl Sync for SyncDatabaseDriver {}

    impl SyncDatabaseDriver {
        pub const fn new(d: DatabaseDriver) -> Self {
            SyncDatabaseDriver(std::cell::UnsafeCell::new(d))
        }
        pub fn as_mut_ptr(&self) -> *mut DatabaseDriver {
            self.0.get()
        }
    }

    #[repr(C)]
    pub struct DbRows {
        pub nfields: c_int,
        pub count: c_long,
        pub cap: c_long,
        pub cells: *mut c_long,
        pub owned_vals: *mut c_long,
        pub n_owned: c_long,
        pub cap_owned: c_long,
    }

    #[repr(C)]
    pub struct LlmDbView {
        pub ty: c_int,
        pub driver: *mut DatabaseDriver,
        pub conn: c_long,
    }

    #[repr(C)]
    pub struct LlmWaitQueue {
        pub head: *mut c_void,
        pub tail: *mut c_void,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct LlmTaskTls {
        pub trap_stack: *mut c_void,
        pub panic_msg: *mut c_char,
        pub err_code: c_int,
        pub err_msg: *mut c_char,
        pub trace_id: c_long,
        pub span_id: c_long,
    }

    impl LlmTaskTls {
        pub const fn zeroed() -> Self {
            LlmTaskTls {
                trap_stack: std::ptr::null_mut(),
                panic_msg: std::ptr::null_mut(),
                err_code: 0,
                err_msg: std::ptr::null_mut(),
                trace_id: 0,
                span_id: 0,
            }
        }
    }

    pub type DropFn = extern "C" fn(obj: c_long);
    pub type HttpClientHookFn = extern "C" fn(c_long, c_long, c_long) -> c_long;
    pub type TaskFn = extern "C-unwind" fn(*mut c_void);
    pub type TaskPanicHookFn = extern "C" fn(*mut c_void, *const c_char);
    pub type TryBodyFn = extern "C-unwind" fn(*mut c_void) -> c_long;
    pub type TryFallbackFn = extern "C" fn(*mut c_void) -> c_long;

    extern "C" {
        pub static llm_ptr_floor: c_ulong;
        pub static mut llm_http_client_hook: Option<HttpClientHookFn>;
        pub fn llm_rt_alloc(size: usize, ty: c_uint) -> *mut c_void;
        pub fn llm_rt_register_type(name: *const c_char, drop_fn: Option<DropFn>) -> c_uint;
        pub fn llm_rt_is_type(v: c_long, ty: c_uint) -> c_int;
        pub fn llm_rt_probe(v: c_long) -> c_int;
        pub fn llm_rt_is_static_str(v: c_long) -> c_int;
        pub fn llm_rt_register_immortal(ptr: *const c_void, ty: c_uint);
        pub fn llm_rt_strdup(s: *const c_char) -> *mut c_char;
        pub fn llm_drop(v: c_long);
        pub fn llm_dup(v: c_long) -> c_long;
        pub fn llm_bytes_new(len: usize) -> *mut c_void;
        pub fn llm_bytes_from(data: *const c_void, len: usize) -> *mut c_void;
        pub fn llm_is_bytes(v: c_long) -> c_int;
        pub fn llm_bytes_view(v: c_long, data: *mut *const u8, len: *mut usize) -> c_int;
        pub fn llm_set_error(code: c_int, fmt: *const c_char, ...);
        pub fn llm_clear_error();
        pub fn llm_error_code() -> c_int;
        pub fn llm_error_msg() -> *const c_char;
        pub fn llm_fetch(req: *const LlmFetch, res: *mut LlmFetchResult) -> c_int;
        pub fn llm_fetch_header(res: *const LlmFetchResult, name: *const c_char) -> *mut c_char;
        pub fn llm_fetch_free(res: *mut LlmFetchResult);
        pub fn llm_task_sleep_ns(ns: c_long);
        pub fn llm_monotonic_ns() -> c_long;
        pub fn llm_in_task() -> c_int;
        pub fn llm_task_spawn_on(carrier: c_int, fn_: TaskFn, arg: *mut c_void) -> *mut c_void;
        pub fn llm_task_current() -> *mut c_void;
        pub fn llm_task_carrier_count() -> c_int;
        pub fn llm_task_set_panic_hook(hook: TaskPanicHookFn);
        pub fn llm_task_get_data(t: *mut c_void) -> *mut c_void;
        pub fn llm_task_set_data(t: *mut c_void, data: *mut c_void);
        pub fn llm_wait_fd(fd: c_int, events: c_int, deadline_ns: c_long) -> c_int;
        pub fn llm_wait_fds(fds: *mut libc::pollfd, n: c_int, deadline_ns: c_long) -> c_int;
        pub fn llm_waitq_wait(q: *mut LlmWaitQueue, m: *mut libc::pthread_mutex_t, deadline_ns: c_long) -> c_int;
        pub fn llm_waitq_signal(q: *mut LlmWaitQueue) -> c_int;
        pub fn llm_waitq_broadcast(q: *mut LlmWaitQueue);
        pub fn llm_rt_blocking(f: extern "C" fn(*mut c_void) -> c_long, arg: *mut c_void) -> c_long;
        pub fn llm_ctx_swap(save: *mut *mut c_void, next: *mut c_void);
        pub fn llm_ctx_init(base: *mut c_void, size: usize, entry: extern "C" fn()) -> *mut c_void;
        pub fn llm_try(body: TryBodyFn, arg: *mut c_void, fallback: TryFallbackFn, farg: *mut c_void) -> c_long;
        pub fn llm_san_start_switch_fiber(fake_stack_save: *mut *mut c_void, bottom: *const c_void, size: usize);
        pub fn llm_san_finish_switch_fiber(fake_stack_save: *mut c_void, bottom_old: *mut *const c_void, size_old: *mut usize);
        pub fn llm_san_unpoison_region(addr: *const c_void, size: usize);
        pub fn llm_task_tls_enter(task_tls: *const LlmTaskTls, saved: *mut LlmTaskTls);
        pub fn llm_task_tls_leave(task_tls: *mut LlmTaskTls, saved: *const LlmTaskTls);
        pub fn llm_task_panic_msg_get() -> *const c_char;
        pub fn llm_otel_get_ids(trace_id: *mut c_long, span_id: *mut c_long);
        pub fn llm_otel_set_ids(trace_id: c_long, span_id: c_long);
        pub fn llm_http_client(method: c_long, url: c_long, body: c_long) -> c_long;
        pub fn llm_is_http_request(v: c_long) -> c_int;
        pub fn llm_http_req_body_read(req: c_long, buf: *mut u8, cap: usize) -> c_long;
        pub fn llm_http_req_header(req: c_long, name: *const c_char) -> *const c_char;
        pub fn llm_http_req_max_body(req: c_long) -> c_long;
        pub fn llm_json_problem_details(code: c_int, title: *const c_char, detail: *const c_char, instance: *const c_char) -> *mut c_char;
        pub fn db_register_driver(driver: *mut DatabaseDriver);
        pub fn llm_db_null() -> c_long;
        pub fn llm_db_is_null(v: c_long) -> c_int;
        pub fn llm_db_wrap(driver: *mut DatabaseDriver, raw: c_long) -> c_long;
        pub fn db_param(params_soa: c_long, i: c_int) -> c_long;
        pub fn db_param_kind(v: c_long) -> c_int;
        pub fn db_rows_init(r: *mut DbRows, nfields: c_int);
        pub fn db_rows_add(r: *mut DbRows, row: *const c_long, owned: *const u8);
        pub fn db_rows_finish(r: *mut DbRows) -> c_long;
        pub fn db_rows_abort(r: *mut DbRows);
        pub fn llm_soa_adopt_cells(inst: *mut c_void, vals: *const c_long, count: c_long);
        pub fn llm_soa_adopted_sorted(inst: *mut c_long, out: *mut *mut c_long) -> c_long;
        pub fn free(p: *mut c_void);
    }
}

/// RT_TYPE_* constants from common.h.
pub const RT_TYPE_STRING: c_uint = 1;
pub const RT_TYPE_JSON: c_uint = 2;
pub const RT_TYPE_SOCKET: c_uint = 3;
pub const RT_TYPE_DB: c_uint = 4;
pub const RT_TYPE_BYTES: c_uint = 9;

/// LLM_WAIT_* masks from common.h.
pub const LLM_WAIT_READ: c_int = 1;
pub const LLM_WAIT_WRITE: c_int = 2;

/// DB_PARAM_* constants from db.h.
pub const DB_PARAM_INT: c_int = 0;
pub const DB_PARAM_TEXT: c_int = 1;
pub const DB_PARAM_BYTES: c_int = 2;
pub const DB_PARAM_NULL: c_int = 3;

/// True when `v` is above `llm_ptr_floor` and may be a pointer rather than a
/// small integer or file descriptor (`LLM_MAYBE_PTR` in common.h).
#[inline]
pub fn maybe_ptr(v: i64) -> bool {
    (v as c_ulong) >= unsafe { raw::llm_ptr_floor }
}

// ---------------------------------------------------------------- values

/// Borrows the bytes of a string or Bytes argument. `None` for integers.
///
/// # Safety
/// `v` must be a live llmlang value for the duration of the borrow, which
/// holds for the arguments of an `@ffi` call (the caller keeps them alive).
pub unsafe fn arg_bytes<'a>(v: i64) -> Option<&'a [u8]> {
    let mut data: *const u8 = std::ptr::null();
    let mut len: usize = 0;
    if raw::llm_bytes_view(v as c_long, &mut data, &mut len) == 0 || data.is_null() {
        return None;
    }
    Some(std::slice::from_raw_parts(data, len))
}

/// Borrows a string argument as UTF-8 (lossy conversion is not done: invalid
/// UTF-8 yields `None`).
///
/// # Safety
/// As for [`arg_bytes`].
pub unsafe fn arg_str<'a>(v: i64) -> Option<&'a str> {
    arg_bytes(v).and_then(|b| std::str::from_utf8(b).ok())
}

/// A new runtime string the caller owns. Interior NULs are not representable
/// in llmlang strings; they truncate.
pub fn new_string(s: &str) -> i64 {
    let bytes = s.as_bytes();
    let cut = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    let c = CString::new(&bytes[..cut]).expect("no interior NUL after truncation");
    unsafe { raw::llm_rt_strdup(c.as_ptr()) as i64 }
}

/// A new runtime Bytes value the caller owns.
pub fn new_bytes(data: &[u8]) -> i64 {
    unsafe { raw::llm_bytes_from(data.as_ptr() as *const c_void, data.len()) as i64 }
}

pub fn dup_value(v: i64) -> i64 {
    unsafe { raw::llm_dup(v as c_long) as i64 }
}

pub fn drop_value(v: i64) {
    unsafe { raw::llm_drop(v as c_long) }
}

pub fn error_code() -> i32 {
    unsafe { raw::llm_error_code() as i32 }
}

// ---------------------------------------------------------------- errors

/// Sets the per-task last error read by `I err code` / `I err msg`.
pub fn set_error(code: i32, msg: &str) {
    let c = CString::new(msg.replace('\0', " ")).unwrap();
    unsafe { raw::llm_set_error(code as c_int, b"%s\0".as_ptr() as *const c_char, c.as_ptr()) }
}

pub fn clear_error() {
    unsafe { raw::llm_clear_error() }
}

/// Runs an export body, converting a panic into `on_panic` plus a 500 last
/// error. Panics must never unwind into C frames.
pub fn guard<F: FnOnce() -> i64>(export: &str, on_panic: i64, f: F) -> i64 {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(v) => v,
        Err(e) => {
            let what = e
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| e.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".to_string());
            eprintln!("llmlang component: panic in {}: {}", export, what);
            set_error(500, &format!("internal error in {}", export));
            on_panic
        }
    }
}

// ---------------------------------------------------------------- tasks

pub fn sleep_ms(ms: u64) {
    unsafe { raw::llm_task_sleep_ns((ms.min(3_600_000) * 1_000_000) as c_long) }
}

pub fn monotonic_ms() -> u64 {
    unsafe { (raw::llm_monotonic_ns() / 1_000_000) as u64 }
}

/// Runs `f` on the blocking pool (disk I/O); inside a task the task parks.
pub fn blocking<F: FnOnce() -> R, R>(f: F) -> R {
    struct Slot<F, R> {
        f: Option<F>,
        r: Option<R>,
    }
    extern "C" fn tramp<F: FnOnce() -> R, R>(p: *mut c_void) -> c_long {
        let slot = unsafe { &mut *(p as *mut Slot<F, R>) };
        let f = slot.f.take().unwrap();
        // A panic must not unwind through the C pool thread.
        match catch_unwind(AssertUnwindSafe(f)) {
            Ok(r) => {
                slot.r = Some(r);
                0
            }
            Err(_) => -1,
        }
    }
    let mut slot = Slot { f: Some(f), r: None };
    let rc = unsafe { raw::llm_rt_blocking(tramp::<F, R>, &mut slot as *mut _ as *mut c_void) };
    if rc != 0 {
        panic!("blocking operation panicked");
    }
    slot.r.unwrap()
}

// ---------------------------------------------------------------- handles

/// A component handle type: an llmlang value that owns a boxed Rust `T`
/// and frees it from `llm_drop` through the type registry.
pub struct HandleType {
    pub id: c_uint,
}

impl HandleType {
    /// Registers (or looks up) the type. Re-registration by name returns
    /// the same id, so this is safe to call from a `OnceLock`.
    pub fn register(name: &str, drop_fn: raw::DropFn) -> HandleType {
        let c = CString::new(name).unwrap();
        HandleType { id: unsafe { raw::llm_rt_register_type(c.as_ptr(), Some(drop_fn)) } }
    }

    pub fn wrap<T>(&self, value: T) -> i64 {
        let ptr = Box::into_raw(Box::new(value));
        unsafe {
            let obj = raw::llm_rt_alloc(std::mem::size_of::<*mut T>(), self.id) as *mut *mut T;
            if obj.is_null() {
                drop(Box::from_raw(ptr));
                return 0;
            }
            obj.write_unaligned(ptr);
            obj as i64
        }
    }

    /// Borrows the value behind a handle of this type.
    ///
    /// # Safety
    /// The handle must stay alive while the reference is used, and `T` must
    /// be the type it was wrapped with.
    pub unsafe fn get<'a, T>(&self, v: i64) -> Option<&'a mut T> {
        if raw::llm_rt_is_type(v as c_long, self.id) == 0 {
            return None;
        }
        let ptr = (v as *const *mut T).read_unaligned();
        ptr.as_mut()
    }

    /// For drop functions: takes the boxed value back out of the object.
    ///
    /// # Safety
    /// Call once, from the registered drop function, with `T` as wrapped.
    pub unsafe fn take<T>(obj: c_long) -> Option<Box<T>> {
        let slot = obj as *mut *mut T;
        let ptr = slot.read_unaligned();
        if ptr.is_null() {
            return None;
        }
        slot.write_unaligned(std::ptr::null_mut());
        Some(Box::from_raw(ptr))
    }
}

// ---------------------------------------------------------------- HTTP client

pub struct FetchRequest<'a> {
    pub method: &'a str,
    pub url: &'a str,
    pub headers: Vec<String>,
    pub body: Option<&'a [u8]>,
    /// Stream the body from this file range instead (spooled uploads).
    pub upload: Option<(i32, i64, i64)>,
    pub timeout_ms: i64,
    pub max_response: usize,
}

impl<'a> FetchRequest<'a> {
    pub fn new(method: &'a str, url: &'a str) -> Self {
        FetchRequest { method, url, headers: Vec::new(), body: None, upload: None, timeout_ms: 30_000, max_response: 0 }
    }
    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push(format!("{}: {}", name, value));
        self
    }
    pub fn body(mut self, b: &'a [u8]) -> Self {
        self.body = Some(b);
        self
    }
}

#[derive(Debug)]
pub struct FetchResponse {
    pub status: i64,
    pub body: Vec<u8>,
    headers: String,
}

impl FetchResponse {
    /// Case-insensitive lookup; the last occurrence wins.
    pub fn header(&self, name: &str) -> Option<String> {
        let mut found = None;
        for line in self.headers.split("\r\n") {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case(name) {
                    found = Some(v.trim().to_string());
                }
            }
        }
        found
    }
}

/// Performs an HTTP request through the runtime's task-aware client
/// (`llm_fetch`): the calling task parks while the transfer runs on the
/// carrier's reactor. `Err` is a transport failure (no HTTP status).
pub fn fetch(rq: &FetchRequest) -> Result<FetchResponse, String> {
    let method = CString::new(rq.method).map_err(|_| "bad method")?;
    let url = CString::new(rq.url).map_err(|_| "URL contains NUL")?;
    let hdrs: Vec<CString> = rq
        .headers
        .iter()
        .map(|h| CString::new(h.as_str()).map_err(|_| "header contains NUL".to_string()))
        .collect::<Result<_, _>>()?;
    if rq.headers.iter().any(|h| h.contains('\r') || h.contains('\n')) {
        return Err("header contains CR/LF".to_string());
    }
    let hptrs: Vec<*const c_char> = hdrs.iter().map(|h| h.as_ptr()).collect();
    let (fd, off, len) = rq.upload.unwrap_or((-1, 0, 0));
    let req = raw::LlmFetch {
        method: method.as_ptr(),
        url: url.as_ptr(),
        headers: if hptrs.is_empty() { std::ptr::null() } else { hptrs.as_ptr() },
        nheaders: hptrs.len() as c_int,
        body: rq.body.map(|b| b.as_ptr()).unwrap_or(std::ptr::null()),
        body_len: rq.body.map(|b| b.len()).unwrap_or(0),
        upload_fd: fd,
        upload_offset: off as c_long,
        upload_len: len as c_long,
        timeout_ms: rq.timeout_ms as c_long,
        max_response: rq.max_response,
    };
    let mut res = raw::LlmFetchResult { status: 0, body: std::ptr::null_mut(), headers: std::ptr::null_mut(), error: [0; 256] };
    let rc = unsafe { raw::llm_fetch(&req, &mut res) };
    if rc != 0 {
        let msg = unsafe { CStr::from_ptr(res.error.as_ptr()) }.to_string_lossy().into_owned();
        return Err(if msg.is_empty() { "transport failure".to_string() } else { msg });
    }
    let body = unsafe { arg_bytes(res.body as i64) }.map(|b| b.to_vec()).unwrap_or_default();
    let headers = if res.headers.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(res.headers) }.to_string_lossy().into_owned()
    };
    unsafe { raw::llm_fetch_free(&mut res) };
    Ok(FetchResponse { status: res.status as i64, body, headers })
}

// ---------------------------------------------------------------- HTTP server requests

/// Pull-style reader over a request body (`llm_http_req_body_read`).
pub struct BodyReader {
    req: i64,
}

impl BodyReader {
    /// `None` when `v` is not an HTTP request.
    pub fn new(v: i64) -> Option<BodyReader> {
        if unsafe { raw::llm_is_http_request(v as c_long) } == 0 {
            return None;
        }
        Some(BodyReader { req: v })
    }

    /// Ok(0) at the end of the body; Err(status) when the transport failed
    /// (400 malformed, 408 timeout, 413 too large).
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize, i32> {
        let n = unsafe { raw::llm_http_req_body_read(self.req as c_long, buf.as_mut_ptr(), buf.len()) };
        if n < 0 {
            // body_error is the first int after the fields read by C; ask C.
            return Err(request_body_error(self.req));
        }
        Ok(n as usize)
    }

    pub fn header(&self, name: &str) -> Option<String> {
        let c = CString::new(name).ok()?;
        let p = unsafe { raw::llm_http_req_header(self.req as c_long, c.as_ptr()) };
        if p.is_null() {
            return None;
        }
        Some(unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned())
    }

    pub fn max_body(&self) -> i64 {
        unsafe { raw::llm_http_req_max_body(self.req as c_long) as i64 }
    }
}

extern "C" {
    fn http_body_error(req: c_long) -> c_long;
}

fn request_body_error(req: i64) -> i32 {
    let code = unsafe { http_body_error(req as c_long) } as i32;
    if code == 0 {
        400
    } else {
        code
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn fetch_struct_layout_matches_common_h() {
        // common.h LlmFetch on LP64: 8 pointer/long/size_t fields plus two
        // ints that pad to 8 each.
        assert_eq!(std::mem::size_of::<super::raw::LlmFetch>(), 88);
        assert_eq!(std::mem::size_of::<super::raw::LlmFetchResult>(), 24 + 256);
    }
}

/// Link-only stand-ins for unit tests (feature `stubs`). Any call panics:
/// tests must exercise pure logic and never reach the runtime.
#[cfg(feature = "stubs")]
pub mod stubs {
    use std::ffi::{c_char, c_int, c_long, c_void};
    macro_rules! stub {
        ($($name:ident ( $($a:ident : $t:ty),* ) -> $r:ty;)*) => {
            $(#[no_mangle] pub extern "C" fn $name($(_: $t),*) -> $r { panic!(concat!("C runtime stub called: ", stringify!($name))) })*
        };
    }
    stub! {
        llm_set_error(a: c_int, b: *const c_char, c: *const c_char) -> ();
        llm_clear_error() -> ();
        llm_error_code() -> c_int;
        llm_error_msg() -> *const c_char;
        llm_ctx_swap(a: *mut *mut c_void, b: *mut c_void) -> ();
        llm_ctx_init(a: *mut c_void, b: usize, c: extern "C" fn()) -> *mut c_void;
        llm_try(a: super::raw::TryBodyFn, b: *mut c_void, c: super::raw::TryFallbackFn, d: *mut c_void) -> c_long;
        llm_san_start_switch_fiber(a: *mut *mut c_void, b: *const c_void, c: usize) -> ();
        llm_san_finish_switch_fiber(a: *mut c_void, b: *mut *const c_void, c: *mut usize) -> ();
        llm_san_unpoison_region(a: *const c_void, b: usize) -> ();
        llm_task_tls_enter(a: *const super::raw::LlmTaskTls, b: *mut super::raw::LlmTaskTls) -> ();
        llm_task_tls_leave(a: *mut super::raw::LlmTaskTls, b: *const super::raw::LlmTaskTls) -> ();
        llm_task_panic_msg_get() -> *const c_char;
        llm_otel_get_ids(a: *mut c_long, b: *mut c_long) -> ();
        llm_otel_set_ids(a: c_long, b: c_long) -> ();
    }
}
