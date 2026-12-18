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

pub mod net;

use std::ffi::{c_char, c_int, c_long, c_uint, c_void, CStr, CString};
use std::marker::PhantomData;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::OnceLock;

pub mod raw {
    use super::*;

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

    pub use llm_memory::DropFn;
    pub use llm_tasks::raw::{LlmTaskTls, LlmWaitQueue, TaskFn, TaskPanicHookFn};
    pub use llm_tasks::HttpClientHookFn;

    extern "C" {
        pub fn llm_set_error(code: c_int, fmt: *const c_char, ...);
        pub fn llm_clear_error();
        pub fn llm_error_code() -> c_int;
        pub fn llm_error_msg() -> *const c_char;
        pub fn llm_task_spawn_on(carrier: c_int, fn_: TaskFn, arg: *mut c_void) -> *mut c_void;
        pub fn llm_task_current() -> *mut c_void;
        pub fn llm_task_get_data(t: *mut c_void) -> *mut c_void;
        pub fn llm_task_set_data(t: *mut c_void, data: *mut c_void);
        pub fn db_param_kind(v: c_long) -> c_int;
    }
}

/// RT_TYPE_* constants from common.h.
pub const RT_TYPE_STRING: c_uint = 1;
pub const RT_TYPE_JSON: c_uint = 2;
pub const RT_TYPE_SOCKET: c_uint = 3;
pub const RT_TYPE_DB: c_uint = 4;
pub const RT_TYPE_BYTES: c_uint = 9;

/// LLM_WAIT_* masks from common.h.
pub use llm_tasks::{LLM_WAIT_READ, LLM_WAIT_WRITE};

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

pub use llm_memory::{with_arg_bytes, with_arg_cstr_bytes, with_arg_cstr_str, with_arg_str};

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

/// Fills `buf` with cryptographically strong random bytes (`getrandom` on
/// Linux — works on both glibc and musl — `getentropy` elsewhere, with
/// `/dev/urandom` fallback).
pub fn fill_random(buf: &mut [u8]) -> bool {
    if buf.is_empty() {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        let mut done = 0;
        while done < buf.len() {
            // SAFETY: `buf[done..]` is valid writable memory of `buf.len() - done` bytes.
            let n = unsafe {
                libc::getrandom(buf[done..].as_mut_ptr() as *mut c_void, buf.len() - done, 0)
            };
            if n > 0 {
                done += n as usize;
            } else if n < 0
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
            {
                continue;
            } else {
                break;
            }
        }
        if done == buf.len() {
            return true;
        }
    }
    #[cfg(not(target_os = "linux"))]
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

pub fn error_msg() -> String {
    // SAFETY: `llm_error_msg` returns a valid NUL-terminated C string in thread-local storage.
    unsafe { cstr_lossy(raw::llm_error_msg()) }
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
pub fn guard_val<T, F: FnOnce() -> T>(export: &str, on_panic: T, f: F) -> T {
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

/// Runs an `i64`-returning export body, converting a panic into `on_panic`
/// plus a 500 last error.
pub fn guard<F: FnOnce() -> i64>(export: &str, on_panic: i64, f: F) -> i64 {
    guard_val(export, on_panic, f)
}

/// Runs an `f64`-returning export body, converting a panic into `on_panic`
/// plus a 500 last error.
pub fn guard_f64<F: FnOnce() -> f64>(export: &str, on_panic: f64, f: F) -> f64 {
    guard_val(export, on_panic, f)
}

// ---------------------------------------------------------------- tasks

pub use llm_tasks::{blocking, TaskMutex, TaskWaitQueue};

#[inline]
pub fn monotonic_ns() -> i64 {
    llm_tasks::llm_monotonic_ns() as i64
}

#[inline]
pub fn sleep_ns(ns: i64) {
    llm_tasks::llm_task_sleep_ns(ns as c_long);
}

pub fn sleep_ms(ms: u64) {
    sleep_ns((ms.min(3_600_000) * 1_000_000) as i64);
}

pub fn monotonic_ms() -> u64 {
    (monotonic_ns() / 1_000_000) as u64
}

#[inline]
pub fn in_task() -> bool {
    llm_tasks::llm_in_task() != 0
}

#[inline]
pub fn carrier_count() -> i32 {
    llm_tasks::llm_task_carrier_count() as i32
}

#[inline]
pub fn set_task_panic_hook(hook: raw::TaskPanicHookFn) {
    llm_tasks::llm_task_set_panic_hook(Some(hook));
}

#[inline]
pub fn wait_fd(fd: c_int, events: c_int, deadline_ns: i64) -> i32 {
    llm_tasks::llm_wait_fd(fd, events, deadline_ns as c_long) as i32
}

#[inline]
pub fn wait_fds(fds: &mut [libc::pollfd], deadline_ns: i64) -> i32 {
    llm_tasks::wait_fds(fds, deadline_ns)
}

#[inline]
pub fn register_http_client(hook: raw::HttpClientHookFn) {
    llm_tasks::register_http_client(hook);
}

#[inline]
pub fn has_http_client() -> bool {
    llm_tasks::http_client_hook().is_some()
}

#[inline]
pub fn call_http_client(method: i64, url: i64, body: i64) -> i64 {
    match llm_tasks::http_client_hook() {
        Some(f) => f(method as c_long, url as c_long, body as c_long) as i64,
        None => {
            set_error(501, "http: outbound HTTP needs the fetch component");
            0
        }
    }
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
        let r = unsafe { (v as *const *const T).read_unaligned().as_ref()? };
        Some(f(r))
    }
}

// ---------------------------------------------------------------- HTTP client

pub struct UploadRange<'a> {
    pub file: &'a std::fs::File,
    pub offset: u64,
    pub len: u64,
}

pub struct FetchRequest<'a> {
    pub method: &'a str,
    pub url: &'a str,
    pub headers: Vec<String>,
    pub body: Option<&'a [u8]>,
    /// Stream the body from this file range instead (spooled uploads).
    pub upload: Option<UploadRange<'a>>,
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
    pub fn new(status: i64, body: Vec<u8>, headers: String) -> Self {
        FetchResponse { status, body, headers }
    }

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

pub type FetchHandler = fn(&FetchRequest<'_>) -> Result<FetchResponse, String>;

static FETCH_HANDLER: OnceLock<FetchHandler> = OnceLock::new();

pub fn register_fetch_handler(handler: FetchHandler) {
    let _ = FETCH_HANDLER.set(handler);
}

/// Performs an HTTP request through the runtime's task-aware client:
/// the calling task parks while the transfer runs on the carrier's reactor.
/// `Err` is a transport failure (no HTTP status).
pub fn fetch(rq: &FetchRequest<'_>) -> Result<FetchResponse, String> {
    if rq.headers.iter().any(|h| h.contains('\r') || h.contains('\n')) {
        return Err("header contains CR/LF".to_string());
    }
    let Some(handler) = FETCH_HANDLER.get() else {
        return Err("fetch component is not linked".to_string());
    };
    handler(rq)
}

#[cfg(test)]
mod tests {
    #[test]
    fn fetch_response_header_lookup_last_wins() {
        let resp = super::FetchResponse::new(
            200,
            Vec::new(),
            "X-Test: first\r\nContent-Type: application/json\r\nx-test: second\r\n".to_string(),
        );
        assert_eq!(resp.header("X-Test").as_deref(), Some("second"));
        assert_eq!(resp.header("content-type").as_deref(), Some("application/json"));
        assert_eq!(resp.header("missing"), None);
    }
}

/// Link-only stand-ins for unit tests (feature `stubs`). Any call panics:
/// tests must exercise pure logic and never reach the runtime.
#[cfg(feature = "stubs")]
pub mod stubs {
    use std::ffi::{c_char, c_int};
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
    }
}
