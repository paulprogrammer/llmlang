//! store: URL-addressed object storage with pluggable backends.
//!
//!   store open "file:///srv/acme/uploads"     local directory
//!   store open "gs://acme-invoices/2026"      GCS bucket + prefix (store_gcs)
//!   store open_binding "invoices"             $SERVICE_BINDING_ROOT/invoices/
//!
//! The core validates keys, computes CRC32C, and dispatches to the backend
//! registered for the URL scheme. Backends register at startup through the
//! component init mechanism (the file backend is built in).

pub mod crc32c;
mod file;

use llm_rt_sys as rt;

#[cfg(test)]
extern crate llm_memory;
#[cfg(test)]
extern crate llm_tasks;
use std::ffi::{c_char, c_int, c_long, c_void, CStr, CString};
use std::fs::{self, File};
use std::io;
use std::mem::ManuallyDrop;
use std::os::fd::FromRawFd;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

#[repr(C)]
pub struct LlmStoreBackend {
    pub scheme: *const c_char,
    pub open: extern "C" fn(*const c_char) -> *mut c_void,
    pub close: extern "C" fn(*mut c_void),
    pub put: extern "C" fn(
        *mut c_void,
        *const c_char,
        c_long,
        *const u8,
        usize,
        *const c_char,
        u32,
    ) -> c_int,
    pub get:
        extern "C" fn(*mut c_void, *const c_char, c_long, c_long, c_long, *const c_char) -> c_long,
    pub stat: extern "C" fn(*mut c_void, *const c_char) -> c_long,
    pub list: extern "C" fn(*mut c_void, *const c_char, *const c_char, c_long) -> c_long,
    pub del: extern "C" fn(*mut c_void, *const c_char) -> c_int,
    pub signed_url:
        Option<extern "C" fn(*mut c_void, *const c_char, *const c_char, c_long) -> c_long>,
}

#[derive(Copy, Clone)]
struct BackendPtr(*const LlmStoreBackend);
// SAFETY: Registered `LlmStoreBackend` vtables live in static storage for the process lifetime.
unsafe impl Send for BackendPtr {}
unsafe impl Sync for BackendPtr {}

impl BackendPtr {
    #[inline]
    fn vtable(&self) -> &'static LlmStoreBackend {
        // SAFETY: Registered backends are immutable `'static` vtable structs.
        unsafe { &*self.0 }
    }

    fn scheme_bytes(&self) -> &'static [u8] {
        // SAFETY: `scheme` is a static NUL-terminated C string on the backend vtable.
        unsafe { rt::cstr_bytes(self.vtable().scheme).unwrap_or(&[]) }
    }

    fn scheme_lossy(&self) -> String {
        String::from_utf8_lossy(self.scheme_bytes()).into_owned()
    }
}

fn backends() -> &'static Mutex<Vec<BackendPtr>> {
    static REG: OnceLock<Mutex<Vec<BackendPtr>>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(vec![BackendPtr(file::file_backend())]))
}

#[no_mangle]
pub extern "C" fn llm_store_register_backend(b: *const LlmStoreBackend) {
    if b.is_null() {
        return;
    }
    let bp = BackendPtr(b);
    let scheme = bp.scheme_bytes();
    let mut reg = backends().lock().unwrap_or_else(|e| e.into_inner());
    for slot in reg.iter_mut() {
        if slot.scheme_bytes() == scheme {
            *slot = bp;
            return;
        }
    }
    reg.push(bp);
}

fn find_backend(scheme: &str) -> Option<BackendPtr> {
    let reg = backends().lock().unwrap_or_else(|e| e.into_inner());
    let mut found = None;
    for &slot in reg.iter() {
        if slot.scheme_bytes() == scheme.as_bytes() {
            found = Some(slot);
        }
    }
    found
}

struct LlmStore {
    backend: BackendPtr,
    ctx: *mut c_void,
}

impl Drop for LlmStore {
    fn drop(&mut self) {
        if !self.ctx.is_null() {
            let ctx = self.ctx;
            self.ctx = std::ptr::null_mut();
            (self.backend.vtable().close)(ctx);
        }
    }
}

extern "C" fn store_drop(obj: c_long) {
    // SAFETY: registered as the drop function for `store_type()` (`LlmStore`).
    let _ = unsafe { rt::HandleType::take::<LlmStore>(obj) };
}

fn store_type() -> &'static rt::HandleType {
    static TYPE: OnceLock<rt::HandleType> = OnceLock::new();
    TYPE.get_or_init(|| rt::HandleType::register("store.handle", store_drop))
}

/// A reader pins one version of one object: every read checks the
/// generation captured when the reader was opened.
struct StoreReader {
    store: i64, // reference to the store handle (llm_dup'd)
    key: CString,
    generation: CString,
    size: i64,
    pos: i64,
    chunk: i64,
}

impl Drop for StoreReader {
    fn drop(&mut self) {
        if self.store != 0 {
            rt::drop_value(self.store);
            self.store = 0;
        }
    }
}

extern "C" fn reader_drop(obj: c_long) {
    // SAFETY: registered as the drop function for `reader_type()` (`StoreReader`).
    let _ = unsafe { rt::HandleType::take::<StoreReader>(obj) };
}

fn reader_type() -> &'static rt::HandleType {
    static TYPE: OnceLock<rt::HandleType> = OnceLock::new();
    TYPE.get_or_init(|| rt::HandleType::register("store.reader", reader_drop))
}

/// Keys: 1..1024 bytes of UTF-8, '/'-separated, no empty, "." or ".."
/// segments, no leading '/', no control characters or backslashes, and no
/// segment starting with ".llm-" (reserved by the file backend).
fn validate_key(key: Option<&str>, what: &str) -> Result<(), String> {
    let Some(key) = key else {
        return Err(format!("store: {} must not be empty", what));
    };
    if key.is_empty() {
        return Err(format!("store: {} must not be empty", what));
    }
    if key.len() > 1024 {
        return Err(format!("store: {} longer than 1024 bytes", what));
    }
    if key.starts_with('/') || key.ends_with('/') {
        return Err(format!("store: {} must not start or end with '/'", what));
    }
    for &b in key.as_bytes() {
        if b < 0x20 || b == 0x7f || b == b'\\' {
            return Err(format!(
                "store: {} contains a control character or backslash",
                what
            ));
        }
    }
    for seg in key.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(format!("store: {} has an empty, '.' or '..' segment", what));
        }
        if seg.starts_with(".llm-") {
            return Err(format!(
                "store: {} uses the reserved '.llm-' prefix",
                what
            ));
        }
    }
    Ok(())
}

fn key_ok<'a>(key: Option<&'a CStr>, what: &str) -> Option<&'a CStr> {
    let s = key.and_then(|c| c.to_str().ok());
    if let Err(msg) = validate_key(s, what) {
        rt::set_error(400, &msg);
        return None;
    }
    key
}

fn str_arg<'a>(v: i64) -> Option<&'a CStr> {
    if rt::maybe_ptr(v) && !rt::is_bytes(v) {
        // SAFETY: `v` is a live non-Bytes string argument for this FFI call.
        Some(unsafe { CStr::from_ptr(v as *const c_char) })
    } else {
        None
    }
}

fn get_store_parts(h: i64) -> Option<(&'static LlmStoreBackend, *mut c_void)> {
    let ty = store_type();
    // A 0 handle from a failed open: keep open's error (the root cause).
    if h == 0 && rt::error_code() != 0 {
        return None;
    }
    // SAFETY: `h` is type-checked by `HandleType::get`.
    let Some(s) = (unsafe { ty.get::<LlmStore>(h) }) else {
        rt::set_error(400, "store: not an open store");
        return None;
    };
    if s.ctx.is_null() {
        rt::set_error(400, "store: not an open store");
        return None;
    }
    Some((s.backend.vtable(), s.ctx))
}

fn get_reader<'a>(h: i64) -> Option<&'a mut StoreReader> {
    let ty = reader_type();
    if h == 0 && rt::error_code() != 0 {
        return None;
    }
    // SAFETY: `h` is type-checked by `HandleType::get`.
    match unsafe { ty.get::<StoreReader>(h) } {
        Some(r) => Some(r),
        None => {
            rt::set_error(400, "store: not an open reader");
            None
        }
    }
}

fn open_url_str(url: &str) -> i64 {
    let ty = store_type();
    let Some((scheme, loc)) = url.split_once("://") else {
        rt::set_error(
            400,
            "store: expected a URL like file:///path or gs://bucket/prefix",
        );
        return 0;
    };
    let Some(b) = find_backend(scheme) else {
        rt::set_error(
            501,
            &format!(
                "store: no backend for scheme '{}' (gs:// needs I store_gcs ...)",
                scheme
            ),
        );
        return 0;
    };
    let Ok(c_loc) = CString::new(loc) else {
        rt::set_error(400, "store: URL contains NUL");
        return 0;
    };
    let ctx = (b.vtable().open)(c_loc.as_ptr());
    if ctx.is_null() {
        return 0;
    }
    let h = ty.wrap(LlmStore { backend: b, ctx });
    rt::clear_error();
    h
}

#[no_mangle]
pub extern "C" fn store_open(url_ptr: i64) -> i64 {
    rt::guard("store_open", 0, || {
        let Some(url) = str_arg(url_ptr).and_then(|c| c.to_str().ok()) else {
            rt::set_error(
                400,
                "store: expected a URL like file:///path or gs://bucket/prefix",
            );
            return 0;
        };
        open_url_str(url)
    })
}

fn binding_file(dir: &Path, name: &str) -> Option<String> {
    let bytes = fs::read(dir.join(name)).ok()?;
    let take = bytes.len().min(2047);
    let mut s = String::from_utf8_lossy(&bytes[..take]).into_owned();
    while s.ends_with('\n') || s.ends_with('\r') || s.ends_with(' ') {
        s.pop();
    }
    Some(s)
}

fn resolve_binding_url(root: &str, name: &str) -> Result<String, (i32, String)> {
    if name.is_empty() || name.contains('/') || name == ".." {
        return Err((400, "store: bad binding name".to_string()));
    }
    let dir = Path::new(root).join(name);
    if let Some(url) = binding_file(&dir, "url") {
        return Ok(url);
    }
    if let Some(ty) = binding_file(&dir, "type") {
        if ty == "gcs" || ty == "gs" {
            if let Some(bucket) = binding_file(&dir, "bucket") {
                let prefix = binding_file(&dir, "prefix").unwrap_or_default();
                let cred = dir.join("credentials.json");
                let has_cred = fs::File::open(&cred).is_ok();
                let mut url = format!("gs://{}", bucket);
                if !prefix.is_empty() {
                    url.push('/');
                    url.push_str(&prefix);
                }
                if has_cred {
                    url.push_str("?credentials=");
                    url.push_str(&cred.to_string_lossy());
                }
                return Ok(url);
            }
        } else if ty == "file" {
            if let Some(path) = binding_file(&dir, "path") {
                return Ok(format!("file://{}", path));
            }
        }
    }
    Err((
        404,
        format!(
            "store: binding '{}' has no url (or type with bucket/path) in {}",
            name,
            dir.to_string_lossy()
        ),
    ))
}

/// Service Binding (servicebinding.io): `<root>/<name>/url`, or `type=gcs`
/// with `bucket` `[prefix]` `[credentials.json]`, or `type=file` with `path`.
#[no_mangle]
pub extern "C" fn store_open_binding(name_ptr: i64) -> i64 {
    rt::guard("store_open_binding", 0, || {
        let Some(name) = str_arg(name_ptr).and_then(|c| c.to_str().ok()) else {
            rt::set_error(400, "store: bad binding name");
            return 0;
        };
        let root = std::env::var("SERVICE_BINDING_ROOT")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "/bindings".to_string());
        match resolve_binding_url(&root, name) {
            Ok(url) => open_url_str(&url),
            Err((code, msg)) => {
                rt::set_error(code, &msg);
                0
            }
        }
    })
}

fn crc_fd(fd: c_int) -> io::Result<u32> {
    // SAFETY: `fd` is borrowed from the caller's live spool handle; `ManuallyDrop`
    // prevents closing it.
    let file = ManuallyDrop::new(unsafe { File::from_raw_fd(fd) });
    let mut buf = [0u8; 65536];
    let mut crc = 0u32;
    let mut off = 0u64;
    loop {
        match file.read_at(&mut buf, off) {
            Ok(0) => break,
            Ok(n) => {
                crc = crc32c::crc32c(crc, &buf[..n]);
                off += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(crc)
}

const DEFAULT_CTYPE: &CStr = c"application/octet-stream";

fn ctype_arg<'a>(v: i64) -> &'a CStr {
    match str_arg(v) {
        Some(c) if !c.to_bytes().is_empty() => c,
        _ => DEFAULT_CTYPE,
    }
}

fn ctype_ok(c: &CStr) -> bool {
    let bytes = c.to_bytes();
    for &b in bytes {
        if b < 0x20 || b == 0x7f {
            rt::set_error(400, "store: content type contains control characters");
            return false;
        }
    }
    if bytes.len() > 255 {
        rt::set_error(400, "store: content type longer than 255 bytes");
        return false;
    }
    true
}

#[no_mangle]
pub extern "C" fn store_put_file(st: i64, key_ptr: i64, spool: i64, ctype_ptr: i64) -> i64 {
    rt::guard("store_put_file", 0, || {
        let Some((backend, ctx)) = get_store_parts(st) else {
            return 0;
        };
        let Some(key) = key_ok(str_arg(key_ptr), "key") else {
            return 0;
        };
        let ctype = ctype_arg(ctype_ptr);
        if !ctype_ok(ctype) {
            return 0;
        }
        let fd = llm_spool::llm_spool_fd(spool as c_long);
        if llm_spool::llm_spool_is(spool as c_long) == 0 || fd < 0 {
            rt::set_error(
                400,
                "store put_file: not a spool handle (or its file was already stored)",
            );
            return 0;
        }
        let crc = match rt::blocking(move || crc_fd(fd)) {
            Ok(c) => c,
            Err(err) => {
                rt::set_error(
                    500,
                    &format!("store put_file: cannot read spool file: {}", err),
                );
                return 0;
            }
        };
        if (backend.put)(
            ctx,
            key.as_ptr(),
            spool as c_long,
            std::ptr::null(),
            0,
            ctype.as_ptr(),
            crc,
        ) != 0
        {
            return 0;
        }
        rt::clear_error();
        1
    })
}

#[no_mangle]
pub extern "C" fn store_put_bytes(st: i64, key_ptr: i64, data: i64, ctype_ptr: i64) -> i64 {
    rt::guard("store_put_bytes", 0, || {
        let Some((backend, ctx)) = get_store_parts(st) else {
            return 0;
        };
        let Some(key) = key_ok(str_arg(key_ptr), "key") else {
            return 0;
        };
        let ctype = ctype_arg(ctype_ptr);
        if !ctype_ok(ctype) {
            return 0;
        }
        // SAFETY: `data` is a live argument for this FFI call.
        let Some(bytes) = (unsafe { rt::arg_bytes(data) }) else {
            rt::set_error(400, "store put_bytes: data must be a string or Bytes");
            return 0;
        };
        let crc = crc32c::crc32c(0, bytes);
        if (backend.put)(
            ctx,
            key.as_ptr(),
            0,
            bytes.as_ptr(),
            bytes.len(),
            ctype.as_ptr(),
            crc,
        ) != 0
        {
            return 0;
        }
        rt::clear_error();
        1
    })
}

fn max_download(max: i64) -> i64 {
    let cap = std::env::var("LLM_STORE_MAX_DOWNLOAD")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(64i64 << 20);
    if max <= 0 || max > cap {
        cap
    } else {
        max
    }
}

#[no_mangle]
pub extern "C" fn store_get_bytes(st: i64, key_ptr: i64, max: i64) -> i64 {
    rt::guard("store_get_bytes", 0, || {
        let Some((backend, ctx)) = get_store_parts(st) else {
            return 0;
        };
        let Some(key) = key_ok(str_arg(key_ptr), "key") else {
            return 0;
        };
        (backend.get)(
            ctx,
            key.as_ptr(),
            0,
            -1,
            max_download(max) as c_long,
            std::ptr::null(),
        ) as i64
    })
}

#[no_mangle]
pub extern "C" fn store_get_range(st: i64, key_ptr: i64, offset: i64, len: i64) -> i64 {
    rt::guard("store_get_range", 0, || {
        let Some((backend, ctx)) = get_store_parts(st) else {
            return 0;
        };
        let Some(key) = key_ok(str_arg(key_ptr), "key") else {
            return 0;
        };
        if offset < 0 || len <= 0 {
            rt::set_error(400, "store get_range: offset must be >= 0 and len > 0");
            return 0;
        }
        (backend.get)(
            ctx,
            key.as_ptr(),
            offset as c_long,
            len as c_long,
            max_download(len) as c_long,
            std::ptr::null(),
        ) as i64
    })
}

fn gen_arg<'a>(v: i64) -> *const c_char {
    match str_arg(v) {
        Some(c) if !c.to_bytes().is_empty() => c.as_ptr(),
        _ => std::ptr::null(),
    }
}

#[no_mangle]
pub extern "C" fn store_get_range_at(
    st: i64,
    key_ptr: i64,
    offset: i64,
    len: i64,
    gen_ptr: i64,
) -> i64 {
    rt::guard("store_get_range_at", 0, || {
        let Some((backend, ctx)) = get_store_parts(st) else {
            return 0;
        };
        let Some(key) = key_ok(str_arg(key_ptr), "key") else {
            return 0;
        };
        if offset < -1 || len <= 0 {
            rt::set_error(
                400,
                "store get_range_at: offset must be >= 0 (or -1 for the last len bytes) and len > 0",
            );
            return 0;
        }
        (backend.get)(
            ctx,
            key.as_ptr(),
            offset as c_long,
            len as c_long,
            max_download(len) as c_long,
            gen_arg(gen_ptr),
        ) as i64
    })
}

#[no_mangle]
pub extern "C" fn store_get_tail(st: i64, key_ptr: i64, n: i64) -> i64 {
    store_get_range_at(st, key_ptr, -1, n, 0)
}

// ------------------------------------------------------------------ readers

fn read_chunk_size() -> i64 {
    let mut chunk = std::env::var("LLM_STORE_READ_CHUNK")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(1i64 << 20);
    if chunk < 4096 {
        chunk = 4096;
    }
    let cap = max_download(0);
    chunk.min(cap)
}

#[no_mangle]
pub extern "C" fn store_reader(st: i64, key_ptr: i64) -> i64 {
    rt::guard("store_reader", 0, || {
        let Some((backend, ctx)) = get_store_parts(st) else {
            return 0;
        };
        let Some(key) = key_ok(str_arg(key_ptr), "key") else {
            return 0;
        };
        let meta = (backend.stat)(ctx, key.as_ptr()) as i64;
        if meta == 0 {
            return 0;
        }
        let meta_guard = rt::RtVal::from_raw(meta);
        // SAFETY: `meta` is a freshly returned runtime string kept alive by `meta_guard`.
        let meta_str = unsafe { rt::cstr_str(meta_guard.raw() as *const c_char) }
            .unwrap_or("")
            .to_string();
        drop(meta_guard);
        let parsed: Option<(i64, String)> = serde_json::from_str::<serde_json::Value>(&meta_str)
            .ok()
            .and_then(|v| {
                let sz = v
                    .get("size")
                    .and_then(|s| s.as_i64().or_else(|| s.as_f64().map(|f| f as i64)))?;
                let gen = v.get("generation").and_then(|g| g.as_str())?;
                if gen.is_empty() {
                    return None;
                }
                Some((sz, gen.to_string()))
            });
        let Some((size, gen)) = parsed else {
            rt::set_error(
                502,
                &format!(
                    "store reader: backend returned no size or generation for '{}'",
                    key.to_string_lossy()
                ),
            );
            return 0;
        };
        let Ok(c_gen) = CString::new(gen) else {
            rt::set_error(502, "store reader: generation contains NUL");
            return 0;
        };
        let reader = StoreReader {
            store: rt::dup_value(st),
            key: key.to_owned(),
            generation: c_gen,
            size,
            pos: 0,
            chunk: read_chunk_size(),
        };
        reader_type().wrap(reader)
    })
}

fn reader_get(r: &StoreReader, offset: i64, len: i64) -> i64 {
    // SAFETY: `r.store` is type-checked by `HandleType::get`.
    let Some(s) = (unsafe { store_type().get::<LlmStore>(r.store) }) else {
        rt::set_error(400, "store reader: the store is closed");
        return 0;
    };
    if s.ctx.is_null() {
        rt::set_error(400, "store reader: the store is closed");
        return 0;
    }
    (s.backend.vtable().get)(
        s.ctx,
        r.key.as_ptr(),
        offset as c_long,
        len as c_long,
        max_download(len) as c_long,
        r.generation.as_ptr(),
    ) as i64
}

#[no_mangle]
pub extern "C" fn store_next_chunk(h: i64) -> i64 {
    rt::guard("store_next_chunk", 0, || {
        let Some(r) = get_reader(h) else {
            return 0;
        };
        if r.pos >= r.size {
            return llm_bytes::llm_bytes_new(0) as i64;
        }
        let want = (r.size - r.pos).min(r.chunk);
        let b = reader_get(r, r.pos, want);
        if b == 0 {
            return 0;
        }
        let n = unsafe { rt::arg_bytes(b) }.map(|s| s.len()).unwrap_or(0);
        if n as i64 != want {
            rt::drop_value(b);
            rt::set_error(
                502,
                &format!(
                    "store reader: short read of '{}' at {} ({} of {} bytes)",
                    r.key.to_string_lossy(),
                    r.pos,
                    n,
                    want
                ),
            );
            return 0;
        }
        r.pos += want;
        b
    })
}

#[no_mangle]
pub extern "C" fn store_read_at(h: i64, offset: i64, len: i64) -> i64 {
    rt::guard("store_read_at", 0, || {
        let Some(r) = get_reader(h) else {
            return 0;
        };
        if offset < 0 || len <= 0 {
            rt::set_error(400, "store read_at: offset must be >= 0 and len > 0");
            return 0;
        }
        reader_get(r, offset, len)
    })
}

#[no_mangle]
pub extern "C" fn store_read_tail(h: i64, n: i64) -> i64 {
    rt::guard("store_read_tail", 0, || {
        let Some(r) = get_reader(h) else {
            return 0;
        };
        if n <= 0 {
            rt::set_error(400, "store read_tail: n must be > 0");
            return 0;
        }
        reader_get(r, -1, n)
    })
}

#[no_mangle]
pub extern "C" fn store_reader_size(h: i64) -> i64 {
    rt::guard("store_reader_size", -1, || {
        get_reader(h).map(|r| r.size).unwrap_or(-1)
    })
}

#[no_mangle]
pub extern "C" fn store_reader_generation(h: i64) -> i64 {
    rt::guard("store_reader_generation", 0, || {
        get_reader(h)
            .map(|r| rt::new_string_bytes(r.generation.as_bytes()))
            .unwrap_or(0)
    })
}

#[no_mangle]
pub extern "C" fn store_get_file(st: i64, key_ptr: i64) -> i64 {
    rt::guard("store_get_file", 0, || {
        let b = store_get_bytes(st, key_ptr, 0);
        if b == 0 {
            return 0;
        }
        let b_guard = rt::RtVal::from_raw(b);
        // SAFETY: `b_guard` keeps the Bytes value alive for this scope.
        let bytes = unsafe { rt::arg_bytes(b_guard.raw()) }.unwrap_or(&[]);
        let h = llm_spool::llm_spool_create() as i64;
        if h == 0 {
            return 0;
        }
        let h_guard = rt::RtVal::from_raw(h);
        if llm_spool::llm_spool_write(
            h_guard.raw() as c_long,
            bytes.as_ptr() as *const c_void,
            bytes.len(),
        ) != 0
        {
            return 0;
        }
        h_guard.into_raw()
    })
}

#[no_mangle]
pub extern "C" fn store_stat(st: i64, key_ptr: i64) -> i64 {
    rt::guard("store_stat", 0, || {
        let Some((backend, ctx)) = get_store_parts(st) else {
            return 0;
        };
        let Some(key) = key_ok(str_arg(key_ptr), "key") else {
            return 0;
        };
        (backend.stat)(ctx, key.as_ptr()) as i64
    })
}

#[no_mangle]
pub extern "C" fn store_list(st: i64, prefix_ptr: i64, token_ptr: i64) -> i64 {
    rt::guard("store_list", 0, || {
        let Some((backend, ctx)) = get_store_parts(st) else {
            return 0;
        };
        let prefix = str_arg(prefix_ptr);
        let token = str_arg(token_ptr);
        if let Some(p) = prefix {
            let bytes = p.to_bytes();
            if !bytes.is_empty() {
                if bytes.iter().any(|&b| b < 0x20 || b == b'\\') {
                    rt::set_error(400, "store list: bad prefix");
                    return 0;
                }
                if bytes.windows(2).any(|w| w == b"..") {
                    rt::set_error(400, "store list: prefix must not contain '..'");
                    return 0;
                }
            }
        }
        let max = std::env::var("LLM_STORE_LIST_PAGE")
            .ok()
            .and_then(|v| v.parse::<i64>().ok())
            .filter(|&n| n > 0 && n < 1000)
            .unwrap_or(1000);
        (backend.list)(
            ctx,
            prefix.map(|c| c.as_ptr()).unwrap_or(c"".as_ptr()),
            token.map(|c| c.as_ptr()).unwrap_or(c"".as_ptr()),
            max as c_long,
        ) as i64
    })
}

#[no_mangle]
pub extern "C" fn store_delete(st: i64, key_ptr: i64) -> i64 {
    rt::guard("store_delete", 0, || {
        let Some((backend, ctx)) = get_store_parts(st) else {
            return 0;
        };
        let Some(key) = key_ok(str_arg(key_ptr), "key") else {
            return 0;
        };
        if (backend.del)(ctx, key.as_ptr()) != 0 {
            return 0;
        }
        rt::clear_error();
        1
    })
}

#[no_mangle]
pub extern "C" fn store_signed_url(
    st: i64,
    key_ptr: i64,
    method_ptr: i64,
    expires_s: i64,
) -> i64 {
    rt::guard("store_signed_url", 0, || {
        let Some((backend, ctx)) = get_store_parts(st) else {
            return 0;
        };
        let Some(key) = key_ok(str_arg(key_ptr), "key") else {
            return 0;
        };
        let Some(method) = str_arg(method_ptr) else {
            rt::set_error(400, "store signed_url: method must be GET, PUT or HEAD");
            return 0;
        };
        if !matches!(method.to_bytes(), b"GET" | b"PUT" | b"HEAD") {
            rt::set_error(400, "store signed_url: method must be GET, PUT or HEAD");
            return 0;
        }
        if expires_s <= 0 || expires_s > 604800 {
            rt::set_error(
                400,
                "store signed_url: expiry must be 1..604800 seconds",
            );
            return 0;
        }
        let Some(sign_fn) = backend.signed_url else {
            let scheme = BackendPtr(backend as *const LlmStoreBackend).scheme_lossy();
            rt::set_error(501, &format!("store: the {} backend cannot sign URLs", scheme));
            return 0;
        };
        sign_fn(ctx, key.as_ptr(), method.as_ptr(), expires_s as c_long) as i64
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_validation() {
        assert!(validate_key(Some("a/b/c.pdf"), "key").is_ok());
        assert!(validate_key(Some(""), "key").is_err());
        assert!(validate_key(None, "key").is_err());
        assert!(validate_key(Some("/leading"), "key").is_err());
        assert!(validate_key(Some("trailing/"), "key").is_err());
        assert!(validate_key(Some("a//b"), "key").is_err());
        assert!(validate_key(Some("a/./b"), "key").is_err());
        assert!(validate_key(Some("a/../b"), "key").is_err());
        assert!(validate_key(Some("a/.llm-meta/x"), "key").is_err());
        assert!(validate_key(Some("a\\b"), "key").is_err());
        assert!(validate_key(Some("a\nb"), "key").is_err());
        assert!(validate_key(Some(&"a".repeat(1025)), "key").is_err());
        assert!(validate_key(Some(&"a".repeat(1024)), "key").is_ok());
    }

    #[test]
    fn binding_resolution() {
        let base = std::env::temp_dir().join(format!(
            "llm-store-binding-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("direct")).unwrap();
        fs::write(base.join("direct/url"), "file:///srv/direct\n").unwrap();

        fs::create_dir_all(base.join("gcsbind")).unwrap();
        fs::write(base.join("gcsbind/type"), "gcs\n").unwrap();
        fs::write(base.join("gcsbind/bucket"), "my-bucket\n").unwrap();
        fs::write(base.join("gcsbind/prefix"), "2026\n").unwrap();
        fs::write(base.join("gcsbind/credentials.json"), "{}").unwrap();

        fs::create_dir_all(base.join("filebind")).unwrap();
        fs::write(base.join("filebind/type"), "file\n").unwrap();
        fs::write(base.join("filebind/path"), "/var/data\n").unwrap();

        let root = base.to_str().unwrap();
        assert_eq!(resolve_binding_url(root, "direct").unwrap(), "file:///srv/direct");
        assert_eq!(resolve_binding_url(root, "filebind").unwrap(), "file:///var/data");
        let gcs = resolve_binding_url(root, "gcsbind").unwrap();
        assert!(gcs.starts_with("gs://my-bucket/2026?credentials="));
        assert!(gcs.ends_with("/gcsbind/credentials.json"));
        assert_eq!(resolve_binding_url(root, "../bad").unwrap_err().0, 400);
        assert_eq!(resolve_binding_url(root, "missing").unwrap_err().0, 404);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn builtin_file_backend_registered() {
        assert!(find_backend("file").is_some());
    }
}
