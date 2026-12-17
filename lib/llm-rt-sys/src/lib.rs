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

use std::cell::UnsafeCell;
use std::ffi::{c_char, c_int, c_long, c_uint, c_void, CStr, CString};
use std::marker::PhantomData;
use std::ops::{Deref, DerefMut};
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

    pub use llm_memory::DropFn;
    pub type HttpClientHookFn = extern "C" fn(c_long, c_long, c_long) -> c_long;
    pub type TaskFn = extern "C-unwind" fn(*mut c_void);
    pub type TaskPanicHookFn = extern "C" fn(*mut c_void, *const c_char);
    pub type TryBodyFn = extern "C-unwind" fn(*mut c_void) -> c_long;
    pub type TryFallbackFn = extern "C" fn(*mut c_void) -> c_long;

    extern "C" {
        pub fn llm_http_client_register(hook: Option<HttpClientHookFn>);
        pub fn llm_http_client_available() -> c_int;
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
    llm_memory::maybe_ptr(v)
}

#[inline]
pub fn rt_alloc(size: usize, ty: c_uint) -> *mut c_void {
    llm_memory::rt_alloc(size, ty)
}

#[inline]
pub fn register_immortal(ptr: *const c_void, ty: c_uint) {
    llm_memory::rt_register_immortal(ptr, ty);
}

#[inline]
pub fn soa_adopt_cells(inst: *mut c_void, vals: &[c_long]) {
    llm_memory::soa_adopt_slice(inst as usize, vals);
}

#[inline]
pub fn soa_adopted_sorted(inst: *const c_long) -> Vec<c_long> {
    llm_memory::soa_adopted_sorted(inst as usize)
}

// ---------------------------------------------------------------- values

const BYTES_HDR_SIZE: usize = std::mem::size_of::<usize>();

/// Borrow a NUL-terminated C string as bytes, returning `None` for null.
///
/// # Safety
/// If non-null, `p` must point to a valid NUL-terminated C string alive for `'a`.
#[inline]
pub unsafe fn cstr_bytes<'a>(p: *const c_char) -> Option<&'a [u8]> {
    if p.is_null() {
        None
    } else {
        Some(CStr::from_ptr(p).to_bytes())
    }
}

/// Borrow a NUL-terminated C string as UTF-8, returning `None` for null or invalid UTF-8.
///
/// # Safety
/// As for [`cstr_bytes`].
#[inline]
pub unsafe fn cstr_str<'a>(p: *const c_char) -> Option<&'a str> {
    cstr_bytes(p).and_then(|b| std::str::from_utf8(b).ok())
}

/// Convert a possibly-null C string to an owned `String` (empty for null).
///
/// # Safety
/// If non-null, `p` must point to a valid NUL-terminated C string.
#[inline]
pub unsafe fn cstr_lossy(p: *const c_char) -> String {
    if p.is_null() {
        String::new()
    } else {
        CStr::from_ptr(p).to_string_lossy().into_owned()
    }
}

/// Borrow an llmlang string argument as bytes (`None` for integers/null).
///
/// # Safety
/// If `v` is above the pointer floor, it must point to a live NUL-terminated string.
#[inline]
pub unsafe fn arg_cstr_bytes<'a>(v: i64) -> Option<&'a [u8]> {
    if !maybe_ptr(v) {
        None
    } else {
        cstr_bytes(v as *const c_char)
    }
}

/// Borrow an llmlang string argument as UTF-8 (`None` for integers/null/non-UTF-8).
///
/// # Safety
/// As for [`arg_cstr_bytes`].
#[inline]
pub unsafe fn arg_cstr_str<'a>(v: i64) -> Option<&'a str> {
    arg_cstr_bytes(v).and_then(|b| std::str::from_utf8(b).ok())
}

/// Borrows the bytes of a string or Bytes argument. `None` for integers.
///
/// # Safety
/// `v` must be a live llmlang value for the duration of the borrow, which
/// holds for the arguments of an `@ffi` call (the caller keeps them alive).
pub unsafe fn arg_bytes<'a>(v: i64) -> Option<&'a [u8]> {
    if !maybe_ptr(v) {
        return None;
    }
    if is_bytes(v) {
        let p = v as *const u8;
        let len = (p as *const usize).read_unaligned();
        return Some(std::slice::from_raw_parts(p.add(BYTES_HDR_SIZE), len));
    }
    cstr_bytes(v as *const c_char)
}

/// Borrows a string argument as UTF-8 (lossy conversion is not done: invalid
/// UTF-8 yields `None`).
///
/// # Safety
/// As for [`arg_bytes`].
pub unsafe fn arg_str<'a>(v: i64) -> Option<&'a str> {
    arg_bytes(v).and_then(|b| std::str::from_utf8(b).ok())
}

/// Safely borrows the bytes of a runtime `Bytes`, runtime `String`, or
/// compiler-registered static string argument, holding a refcount guard for
/// heap values so `v` cannot be freed during `f`. Returns `None` for integers,
/// other runtime handle types, or unregistered addresses.
pub fn with_arg_bytes<R>(v: i64, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
    if let Some((ty, owned)) = llm_memory::rt_probe_and_dup(v as c_long) {
        let _guard = if owned { Some(RtVal::from_raw(v)) } else { None };
        return match ty {
            RT_TYPE_BYTES => {
                // SAFETY: `v` is a live `RT_TYPE_BYTES` payload `[len: usize][data]` pinned by `_guard`.
                let slice = unsafe {
                    let p = v as *const u8;
                    let len = (p as *const usize).read_unaligned();
                    std::slice::from_raw_parts(p.add(BYTES_HDR_SIZE), len)
                };
                Some(f(slice))
            }
            RT_TYPE_STRING => {
                // SAFETY: `v` is a live NUL-terminated `RT_TYPE_STRING` pinned by `_guard`.
                let slice = unsafe { CStr::from_ptr(v as *const c_char).to_bytes() };
                Some(f(slice))
            }
            _ => None,
        };
    }
    if llm_memory::rt_is_static_str(v as c_long) {
        // SAFETY: `v` is a compiler-registered static NUL-terminated string literal.
        let slice = unsafe { CStr::from_ptr(v as *const c_char).to_bytes() };
        return Some(f(slice));
    }
    None
}

/// Safely borrows a runtime `Bytes`, runtime `String`, or static string as UTF-8.
pub fn with_arg_str<R>(v: i64, f: impl FnOnce(&str) -> R) -> Option<R> {
    with_arg_bytes(v, |b| std::str::from_utf8(b).ok().map(f)).flatten()
}

/// Safely borrows a runtime `String` or static string as bytes (rejects `Bytes`).
pub fn with_arg_cstr_bytes<R>(v: i64, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
    if let Some((ty, owned)) = llm_memory::rt_probe_and_dup(v as c_long) {
        let _guard = if owned { Some(RtVal::from_raw(v)) } else { None };
        if ty == RT_TYPE_STRING {
            // SAFETY: `v` is a live NUL-terminated `RT_TYPE_STRING` pinned by `_guard`.
            let slice = unsafe { CStr::from_ptr(v as *const c_char).to_bytes() };
            return Some(f(slice));
        }
        return None;
    }
    if llm_memory::rt_is_static_str(v as c_long) {
        // SAFETY: `v` is a compiler-registered static NUL-terminated string literal.
        let slice = unsafe { CStr::from_ptr(v as *const c_char).to_bytes() };
        return Some(f(slice));
    }
    None
}

/// Safely borrows a runtime `String` or static string as UTF-8 (rejects `Bytes`).
pub fn with_arg_cstr_str<R>(v: i64, f: impl FnOnce(&str) -> R) -> Option<R> {
    with_arg_cstr_bytes(v, |b| std::str::from_utf8(b).ok().map(f)).flatten()
}

/// Clones a runtime `Bytes`, runtime `String`, or static string into an owned `String`.
pub fn arg_string(v: i64) -> Option<String> {
    with_arg_str(v, str::to_owned)
}

/// Clones a runtime `String` or static string into an owned `String` (rejects `Bytes`).
pub fn arg_cstr_string(v: i64) -> Option<String> {
    with_arg_cstr_str(v, str::to_owned)
}

/// Clones a runtime `Bytes`, runtime `String`, or static string into an owned `Vec<u8>`.
pub fn arg_bytes_vec(v: i64) -> Option<Vec<u8>> {
    with_arg_bytes(v, <[u8]>::to_vec)
}

/// A new runtime string allocated from arbitrary bytes (NUL-terminated).
pub fn new_string_bytes(bytes: &[u8]) -> i64 {
    llm_memory::alloc_string_bytes(bytes) as i64
}

/// A new runtime string the caller owns. Interior NULs are not representable
/// in llmlang strings; they truncate.
pub fn new_string(s: &str) -> i64 {
    let bytes = s.as_bytes();
    let cut = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    new_string_bytes(&bytes[..cut])
}

/// A newly allocated empty runtime string `""`.
#[inline]
pub fn empty_string() -> i64 {
    new_string_bytes(&[])
}

/// Allocates a NUL-terminated C-heap (`malloc`) copy of `bytes` (for C callers
/// that free the returned pointer with `free()`).
pub fn malloc_cstring(bytes: &[u8]) -> *mut c_char {
    // SAFETY: `libc::malloc` returns a writable allocation of `bytes.len() + 1` bytes or null.
    unsafe {
        let p = libc::malloc(bytes.len() + 1) as *mut u8;
        if p.is_null() {
            return std::ptr::null_mut();
        }
        if !bytes.is_empty() {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        }
        *p.add(bytes.len()) = 0;
        p as *mut c_char
    }
}

/// Allocates an uninitialized `RT_TYPE_BYTES` buffer of length `len` with its
/// length header and trailing NUL initialized.
pub fn alloc_bytes(len: usize) -> *mut c_void {
    let Some(total) = BYTES_HDR_SIZE.checked_add(len).and_then(|n| n.checked_add(1)) else {
        return std::ptr::null_mut();
    };
    let p = llm_memory::rt_alloc(total, RT_TYPE_BYTES);
    if p.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: `p` is a writable allocation of `BYTES_HDR_SIZE + len + 1` bytes.
    unsafe {
        (p as *mut usize).write_unaligned(len);
        *(p as *mut u8).add(BYTES_HDR_SIZE + len) = 0;
    }
    p
}

/// Allocates a `Bytes` buffer with capacity `cap`, lets `fill` write into it and
/// return the actual byte length (clamped to `cap`), or drops it and returns null
/// if `fill` returns `None`.
pub fn new_bytes_with<F: FnOnce(&mut [u8]) -> Option<usize>>(cap: usize, fill: F) -> *mut c_void {
    let p = alloc_bytes(cap);
    if p.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: `alloc_bytes(cap)` allocates `[len: usize][data: cap + 1 bytes]`.
    let res = {
        let buf = unsafe { std::slice::from_raw_parts_mut((p as *mut u8).add(BYTES_HDR_SIZE), cap) };
        fill(buf)
    };
    match res {
        Some(n) => {
            let written = n.min(cap);
            // SAFETY: updates the length header and trailing NUL inside the allocation.
            unsafe {
                (p as *mut usize).write_unaligned(written);
                *(p as *mut u8).add(BYTES_HDR_SIZE + written) = 0;
            }
            p
        }
        None => {
            drop_value(p as i64);
            std::ptr::null_mut()
        }
    }
}

/// A new runtime Bytes value the caller owns.
pub fn new_bytes(data: &[u8]) -> i64 {
    if data.is_empty() {
        return alloc_bytes(0) as i64;
    }
    new_bytes_with(data.len(), |dst| {
        dst.copy_from_slice(data);
        Some(data.len())
    }) as i64
}

pub fn dup_value(v: i64) -> i64 {
    llm_memory::dup(v as c_long) as i64
}

pub fn drop_value(v: i64) {
    llm_memory::drop_val(v as c_long);
}

#[inline]
pub fn is_type(v: i64, ty: c_uint) -> bool {
    llm_memory::rt_is_type(v as c_long, ty)
}

#[inline]
pub fn is_bytes(v: i64) -> bool {
    llm_memory::rt_is_type(v as c_long, RT_TYPE_BYTES)
}

#[inline]
pub fn probe_value(v: i64) -> i32 {
    llm_memory::rt_probe(v as c_long).map(|t| t as i32).unwrap_or(-1)
}

#[inline]
pub fn probe_and_dup(v: i64) -> Option<(c_uint, bool)> {
    llm_memory::rt_probe_and_dup(v as c_long)
}

#[inline]
pub fn is_static_str(v: i64) -> bool {
    llm_memory::rt_is_static_str(v as c_long)
}

#[inline]
pub fn db_param_kind(v: i64) -> i32 {
    unsafe { raw::db_param_kind(v as c_long) as i32 }
}

#[inline]
pub fn db_null() -> i64 {
    unsafe { raw::llm_db_null() as i64 }
}

#[inline]
pub fn db_is_null(v: i64) -> bool {
    unsafe { raw::llm_db_is_null(v as c_long) != 0 }
}

#[inline]
pub fn db_param(params_soa: i64, i: i32) -> i64 {
    unsafe { raw::db_param(params_soa as c_long, i as c_int) as i64 }
}

#[inline]
pub fn register_db_driver(driver: &'static raw::SyncDatabaseDriver) {
    unsafe { raw::db_register_driver(driver.as_mut_ptr()) }
}

#[inline]
pub fn wrap_db_conn(driver: &'static raw::SyncDatabaseDriver, raw_conn: i64) -> i64 {
    unsafe { raw::llm_db_wrap(driver.as_mut_ptr(), raw_conn as c_long) as i64 }
}

/// RAII wrapper for an owned runtime value: calls `llm_drop` unless transferred
/// with [`RtVal::into_raw`].
pub struct RtVal(i64);

impl RtVal {
    #[inline]
    pub fn from_raw(v: i64) -> Self {
        RtVal(v)
    }
    #[inline]
    pub fn raw(&self) -> i64 {
        self.0
    }
    #[inline]
    pub fn into_raw(self) -> i64 {
        let v = self.0;
        std::mem::forget(self);
        v
    }
}

impl Drop for RtVal {
    fn drop(&mut self) {
        if self.0 != 0 {
            drop_value(self.0);
        }
    }
}

/// RAII wrapper for `raw::DbRows`: calls `db_rows_abort` on drop unless
/// finalized via [`DbRowsBuilder::finish`].
pub struct DbRowsBuilder {
    raw: raw::DbRows,
    finished: bool,
}

impl DbRowsBuilder {
    pub fn new(nfields: i32) -> Self {
        let mut r = raw::DbRows {
            nfields: 0,
            count: 0,
            cap: 0,
            cells: std::ptr::null_mut(),
            owned_vals: std::ptr::null_mut(),
            n_owned: 0,
            cap_owned: 0,
        };
        // SAFETY: `r` is valid stack storage for `db_rows_init`.
        unsafe { raw::db_rows_init(&mut r, nfields as c_int) };
        DbRowsBuilder { raw: r, finished: false }
    }

    pub fn push_row(&mut self, vals: &[c_long], owned: &[u8]) {
        debug_assert!(vals.len() >= self.raw.nfields as usize);
        debug_assert!(owned.len() >= self.raw.nfields as usize);
        // SAFETY: both slices have at least `nfields` elements.
        unsafe { raw::db_rows_add(&mut self.raw, vals.as_ptr(), owned.as_ptr()) };
    }

    pub fn finish(mut self) -> i64 {
        self.finished = true;
        // SAFETY: `self.raw` was initialized by `db_rows_init` and is consumed once.
        unsafe { raw::db_rows_finish(&mut self.raw) as i64 }
    }
}

impl Drop for DbRowsBuilder {
    fn drop(&mut self) {
        if !self.finished {
            // SAFETY: `self.raw` was initialized and not yet finished.
            unsafe { raw::db_rows_abort(&mut self.raw) };
        }
    }
}

/// Borrowed view over a Struct-of-Arrays instance (`[count, col_0, col_1, ...]`).
#[derive(Clone, Copy)]
pub struct SoaView {
    base: *const c_long,
    count: usize,
}

impl SoaView {
    /// # Safety
    /// If `inst` is above `llm_ptr_floor`, it must point to a live SoA layout
    /// `[count, col_0, ...]` for the duration of any column reads.
    #[inline]
    pub unsafe fn from_raw(inst: i64) -> Option<Self> {
        if !maybe_ptr(inst) {
            return None;
        }
        let base = inst as *const c_long;
        let count = (*base).max(0) as usize;
        Some(SoaView { base, count })
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.count
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// # Safety
    /// `col` must be within the SoA instance's field count.
    #[inline]
    pub unsafe fn col(&self, col: usize) -> &[c_long] {
        if self.count == 0 {
            return &[];
        }
        let p = *self.base.add(col + 1) as *const c_long;
        if p.is_null() {
            &[]
        } else {
            std::slice::from_raw_parts(p, self.count)
        }
    }

    /// # Safety
    /// `col` must be within the SoA instance's field count and `row < self.len()`.
    #[inline]
    pub unsafe fn cell(&self, col: usize, row: usize) -> c_long {
        let p = *self.base.add(col + 1) as *const c_long;
        if p.is_null() {
            0
        } else {
            *p.add(row)
        }
    }
}

/// RAII builder for a Struct-of-Arrays instance (`[count, col_0, col_1, ...]`).
/// Automatically frees all allocated columns and the header on drop unless
/// finalized via [`SoaBuilder::finish`].
pub struct SoaBuilder {
    instance: *mut c_long,
    nfields: usize,
    count: usize,
    cols: Vec<*mut c_long>,
}

impl SoaBuilder {
    pub fn new(nfields: usize, count: usize) -> Option<Self> {
        // SAFETY: allocates header array `[count, col_0..col_{nfields-1}]` and zeroed columns.
        unsafe {
            let instance =
                libc::malloc((nfields + 1) * std::mem::size_of::<c_long>()) as *mut c_long;
            if instance.is_null() {
                return None;
            }
            *instance = count as c_long;
            let mut cols = Vec::with_capacity(nfields);
            let alloc_rows = count.max(1);
            for i in 0..nfields {
                let col = libc::calloc(alloc_rows, std::mem::size_of::<c_long>()) as *mut c_long;
                if col.is_null() {
                    for c in cols {
                        libc::free(c as *mut c_void);
                    }
                    libc::free(instance as *mut c_void);
                    return None;
                }
                *instance.add(i + 1) = col as c_long;
                cols.push(col);
            }
            Some(SoaBuilder { instance, nfields, count, cols })
        }
    }

    #[inline]
    pub fn set(&mut self, col: usize, row: usize, val: c_long) {
        assert!(col < self.nfields && row < self.count);
        // SAFETY: `col < nfields` and `row < count`, and `self.cols[col]` has `count` slots.
        unsafe { *self.cols[col].add(row) = val };
    }

    pub fn finish(mut self, adopted: &[c_long]) -> *mut c_long {
        let inst = self.instance;
        if !adopted.is_empty() {
            soa_adopt_cells(inst as *mut c_void, adopted);
        }
        // Clear `instance` so `Drop` releases only `self.cols`'s Vec buffer, not the SoA allocation.
        self.instance = std::ptr::null_mut();
        inst
    }
}

impl Drop for SoaBuilder {
    fn drop(&mut self) {
        if self.instance.is_null() {
            return;
        }
        // SAFETY: each column and the instance header were allocated by `calloc`/`malloc`.
        unsafe {
            for &c in &self.cols {
                if !c.is_null() {
                    libc::free(c as *mut c_void);
                }
            }
            libc::free(self.instance as *mut c_void);
        }
    }
}

/// Fills `buf` with cryptographically strong random bytes (`getentropy` with
/// `/dev/urandom` fallback).
pub fn fill_random(buf: &mut [u8]) -> bool {
    if buf.is_empty() {
        return true;
    }
    if buf.len() <= 256 {
        // SAFETY: `buf` is valid writable memory of `buf.len()` bytes (<= 256 for getentropy).
        if unsafe { libc::getentropy(buf.as_mut_ptr() as *mut c_void, buf.len()) } == 0 {
            return true;
        }
    }
    use std::io::Read;
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(buf))
        .is_ok()
}

pub fn error_code() -> i32 {
    unsafe { raw::llm_error_code() as i32 }
}

pub fn error_msg_cstr() -> *const c_char {
    unsafe { raw::llm_error_msg() }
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

#[inline]
pub fn monotonic_ns() -> i64 {
    unsafe { raw::llm_monotonic_ns() as i64 }
}

#[inline]
pub fn sleep_ns(ns: i64) {
    unsafe { raw::llm_task_sleep_ns(ns as c_long) }
}

pub fn sleep_ms(ms: u64) {
    sleep_ns((ms.min(3_600_000) * 1_000_000) as i64);
}

pub fn monotonic_ms() -> u64 {
    (monotonic_ns() / 1_000_000) as u64
}

#[inline]
pub fn in_task() -> bool {
    unsafe { raw::llm_in_task() != 0 }
}

#[inline]
pub fn carrier_count() -> i32 {
    unsafe { raw::llm_task_carrier_count() as i32 }
}

#[inline]
pub fn wait_fd(fd: c_int, events: c_int, deadline_ns: i64) -> i32 {
    unsafe { raw::llm_wait_fd(fd, events, deadline_ns as c_long) as i32 }
}

#[inline]
pub fn wait_fds(fds: &mut [libc::pollfd], deadline_ns: i64) -> i32 {
    if fds.is_empty() {
        return 0;
    }
    unsafe { raw::llm_wait_fds(fds.as_mut_ptr(), fds.len() as c_int, deadline_ns as c_long) as i32 }
}

#[inline]
pub fn register_http_client(hook: raw::HttpClientHookFn) {
    unsafe { raw::llm_http_client_register(Some(hook)) }
}

#[inline]
pub fn has_http_client() -> bool {
    unsafe { raw::llm_http_client_available() != 0 }
}

#[inline]
pub fn call_http_client(method: i64, url: i64, body: i64) -> i64 {
    unsafe { raw::llm_http_client(method as c_long, url as c_long, body as c_long) as i64 }
}

/// Pthread mutex wrapper compatible with [`TaskWaitQueue`] (`llm_waitq_wait`).
/// Must stay at a fixed address once locked (e.g. `static` or inside `Box`/`Arc`).
pub struct TaskMutex<T> {
    mutex: UnsafeCell<libc::pthread_mutex_t>,
    data: UnsafeCell<T>,
}

// SAFETY: `TaskMutex<T>` serializes access to `T` via `pthread_mutex_t`.
unsafe impl<T: Send> Sync for TaskMutex<T> {}
unsafe impl<T: Send> Send for TaskMutex<T> {}

pub struct TaskMutexGuard<'a, T> {
    lock: &'a TaskMutex<T>,
}

impl<T> TaskMutex<T> {
    pub const fn new(value: T) -> Self {
        TaskMutex {
            mutex: UnsafeCell::new(libc::PTHREAD_MUTEX_INITIALIZER),
            data: UnsafeCell::new(value),
        }
    }

    pub fn lock(&self) -> TaskMutexGuard<'_, T> {
        // SAFETY: `self.mutex` is initialized with `PTHREAD_MUTEX_INITIALIZER`.
        unsafe { libc::pthread_mutex_lock(self.mutex.get()) };
        TaskMutexGuard { lock: self }
    }
}

impl<T> Deref for TaskMutexGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: holding the mutex grants shared access to `data`.
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> DerefMut for TaskMutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: holding the mutex grants exclusive access to `data`.
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T> Drop for TaskMutexGuard<'_, T> {
    fn drop(&mut self) {
        // SAFETY: `self` was created by locking `self.lock.mutex`.
        unsafe { libc::pthread_mutex_unlock(self.lock.mutex.get()) };
    }
}

/// Task-aware wait queue paired with a [`TaskMutex`].
pub struct TaskWaitQueue {
    queue: UnsafeCell<raw::LlmWaitQueue>,
}

// SAFETY: all mutations of `queue` require holding a [`TaskMutexGuard`].
unsafe impl Sync for TaskWaitQueue {}
unsafe impl Send for TaskWaitQueue {}

impl TaskWaitQueue {
    pub const fn new() -> Self {
        TaskWaitQueue {
            queue: UnsafeCell::new(raw::LlmWaitQueue {
                head: std::ptr::null_mut(),
                tail: std::ptr::null_mut(),
            }),
        }
    }

    /// Releases `guard`'s mutex while parked/waiting and re-acquires it before returning.
    /// Returns `true` when signaled, `false` on timeout.
    pub fn wait<T>(&self, guard: &mut TaskMutexGuard<'_, T>, deadline_ns: i64) -> bool {
        // SAFETY: caller holds `guard`'s mutex; `llm_waitq_wait` unlocks, waits, and relocks.
        unsafe {
            raw::llm_waitq_wait(self.queue.get(), guard.lock.mutex.get(), deadline_ns as c_long)
                != 0
        }
    }

    /// Wakes one waiter (FIFO). Caller must hold the associated mutex.
    pub fn signal<T>(&self, _guard: &TaskMutexGuard<'_, T>) -> bool {
        // SAFETY: caller holds the mutex protecting `self.queue`.
        unsafe { raw::llm_waitq_signal(self.queue.get()) != 0 }
    }

    /// Wakes all waiters. Caller must hold the associated mutex.
    pub fn broadcast<T>(&self, _guard: &TaskMutexGuard<'_, T>) {
        // SAFETY: caller holds the mutex protecting `self.queue`.
        unsafe { raw::llm_waitq_broadcast(self.queue.get()) };
    }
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

/// A typed component handle: an llmlang value that owns a boxed Rust `T`
/// and frees it automatically from `llm_drop` through the type registry.
pub struct HandleType<T: 'static> {
    pub id: c_uint,
    _marker: PhantomData<fn() -> T>,
}

impl<T: 'static> HandleType<T> {
    extern "C" fn drop_impl(obj: c_long) {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            if obj == 0 {
                return;
            }
            // SAFETY: `drop_impl` is registered exclusively for `Self::id`,
            // whose payload is a single `*mut T` written by `HandleType::<T>::wrap`.
            unsafe {
                let slot = obj as *mut *mut T;
                let ptr = slot.read_unaligned();
                if !ptr.is_null() {
                    slot.write_unaligned(std::ptr::null_mut());
                    drop(Box::from_raw(ptr));
                }
            }
        }));
    }

    /// Registers (or looks up) the type. Re-registration by name returns
    /// the same id, so this is safe to call from a `OnceLock`.
    pub fn register(name: &str) -> HandleType<T> {
        let id = llm_memory::rt_register_type_bytes(name.as_bytes(), Some(Self::drop_impl));
        HandleType { id, _marker: PhantomData }
    }

    #[inline]
    pub fn is(&self, v: i64) -> bool {
        is_type(v, self.id)
    }

    pub fn wrap(&self, value: T) -> i64 {
        let ptr = Box::into_raw(Box::new(value));
        let obj = llm_memory::rt_alloc(std::mem::size_of::<*mut T>(), self.id) as *mut *mut T;
        // SAFETY: `obj` is either null or a freshly allocated pointer-sized payload for `self.id`.
        unsafe {
            if obj.is_null() {
                drop(Box::from_raw(ptr));
                return 0;
            }
            obj.write_unaligned(ptr);
            obj as i64
        }
    }

    /// Borrows `&T` for the duration of `f` while holding an `RtVal` refcount guard
    /// so the handle cannot be freed concurrently during `f`.
    pub fn with_ref<R>(&self, v: i64, f: impl FnOnce(&T) -> R) -> Option<R> {
        let (ty, owned) = llm_memory::rt_probe_and_dup(v as c_long)?;
        let _guard = if owned { Some(RtVal::from_raw(v)) } else { None };
        if ty != self.id {
            return None;
        }
        // SAFETY: `ty == self.id` guarantees `v` is a live `HandleType<T>` payload,
        // and `_guard` keeps its refcount >= 1 until `f` returns.
        let ptr = unsafe { (v as *const *const T).read_unaligned() };
        let r = unsafe { ptr.as_ref()? };
        Some(f(r))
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
    let body = arg_bytes_vec(res.body as i64).unwrap_or_default();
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
