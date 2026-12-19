//! Core memory management, atomic reference counting, exact runtime value
//! tagging, component type registry, and schema-driven SoA allocation/drops.
//!
//! Every heap object allocated via `llm_rt_alloc` or `llm_soa_alloc` carries an
//! `LlmRtHeader` (`magic`, `type`, atomic `ref_cnt`) 12 bytes before its
//! payload. Immortal static strings emitted by the compiler, stdio handles,
//! and DB NULL use `LLM_RT_IMMORTAL` in the same header layout so `llm_dup`,
//! `llm_drop`, `llm_rt_header`, `llm_rt_is_type`, and `llm_rt_probe` operate
//! directly via header loads and atomics without global lock tables.

use std::ffi::{c_char, c_int, c_long, c_uint, c_void, CStr};
use std::mem::{align_of, size_of};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;

pub type DropFn = extern "C" fn(obj: c_long);

pub const LLM_RT_MAGIC: u32 = 0x4C4C_4D52;
pub const LLM_RT_IMMORTAL: u32 = 0xFFFF_FFFF;
pub const LLM_RT_PREFIX: usize = 16;
pub const LLM_SOA_PREFIX: usize = 32;

pub const RT_TYPE_RAW: u32 = 0;
pub const RT_TYPE_STRING: u32 = 1;
pub const RT_TYPE_JSON: u32 = 2;
pub const RT_TYPE_SOCKET: u32 = 3;
pub const RT_TYPE_DB: u32 = 4;
pub const RT_TYPE_FILE: u32 = 5;
pub const RT_TYPE_TLS_CONFIG: u32 = 6;
pub const RT_TYPE_TLS_CTX: u32 = 7;
pub const RT_TYPE_CRYPTO_KEY: u32 = 8;
pub const RT_TYPE_BYTES: u32 = 9;
pub const RT_TYPE_SOA: u32 = 10;
const RT_TYPE_FIRST_DYNAMIC: usize = 64;
const RT_TYPE_MAX: usize = 256;

pub const SOA_COL_INT: u8 = 0;
pub const SOA_COL_F64: u8 = 1;
pub const SOA_COL_STR: u8 = 2;
pub const SOA_COL_BYTES: u8 = 3;

#[inline]
unsafe fn cstr_bytes<'a>(p: *const c_char) -> Option<&'a [u8]> {
    if p.is_null() {
        None
    } else {
        Some(CStr::from_ptr(p).to_bytes())
    }
}

#[repr(C)]
pub struct LlmRtHeader {
    pub magic: u32,
    pub ty: u32,
    pub ref_cnt: AtomicU32,
}

#[repr(C)]
pub struct LlmSoaPrefix {
    pub ptr_mask: u64,
    pub field_count: u32,
    pub flags: u32,
    pub _pad: u32,
    pub header: LlmRtHeader,
}

const _: () = {
    assert!(size_of::<LlmRtHeader>() == 12);
    assert!(size_of::<LlmSoaPrefix>() == LLM_SOA_PREFIX);
    assert!(LLM_SOA_PREFIX - std::mem::offset_of!(LlmSoaPrefix, header) == size_of::<LlmRtHeader>());
};

#[cfg(not(any(test, feature = "stubs")))]
extern "C" {
    fn llm_drop_json(s: c_long);
    fn llm_drop_socket(s: c_long);
    fn llm_drop_db(s: c_long);
}

// ------------------------------------------------------------ open type registry

#[derive(Copy, Clone)]
struct TypeEntry {
    name: [u8; 64],
    has_name: bool,
    drop_fn: Option<DropFn>,
}

impl TypeEntry {
    const fn empty() -> Self {
        TypeEntry {
            name: [0; 64],
            has_name: false,
            drop_fn: None,
        }
    }

    fn set_name(&mut self, s: &[u8]) {
        let n = s.len().min(self.name.len() - 1);
        self.name[..n].copy_from_slice(&s[..n]);
        self.name[n] = 0;
        self.has_name = true;
    }

    fn name_bytes(&self) -> &[u8] {
        let len = self
            .name
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(self.name.len());
        &self.name[..len]
    }
}

struct TypeRegistry {
    entries: [TypeEntry; RT_TYPE_MAX],
    next_type: usize,
}

impl TypeRegistry {
    const fn new() -> Self {
        TypeRegistry {
            entries: [TypeEntry::empty(); RT_TYPE_MAX],
            next_type: RT_TYPE_FIRST_DYNAMIC,
        }
    }
}

static TYPES: Mutex<TypeRegistry> = Mutex::new(TypeRegistry::new());

static BUILTIN_NAMES: [&CStr; 11] = [
    c"raw",
    c"string",
    c"json",
    c"socket",
    c"db",
    c"file",
    c"tls_config",
    c"tls_ctx",
    c"crypto_key",
    c"bytes",
    c"soa",
];

#[no_mangle]
pub extern "C" fn llm_rt_set_builtin_drop(ty: c_uint, name: *const c_char, drop_fn: Option<DropFn>) {
    let t = ty as usize;
    if t == 0 || t >= RT_TYPE_FIRST_DYNAMIC {
        return;
    }
    let mut reg = TYPES.lock().unwrap_or_else(|e| e.into_inner());
    if !reg.entries[t].has_name {
        // SAFETY: `name` is null or a valid NUL-terminated C string.
        if let Some(bytes) = unsafe { cstr_bytes(name) } {
            reg.entries[t].set_name(bytes);
        }
    }
    reg.entries[t].drop_fn = drop_fn;
}

pub fn rt_register_type_bytes(bytes: &[u8], drop_fn: Option<DropFn>) -> u32 {
    let mut reg = TYPES.lock().unwrap_or_else(|e| e.into_inner());
    for t in RT_TYPE_FIRST_DYNAMIC..reg.next_type {
        if reg.entries[t].has_name && reg.entries[t].name_bytes() == bytes {
            return t as u32;
        }
    }
    if reg.next_type >= RT_TYPE_MAX {
        eprintln!(
            "llmlang runtime: type registry full, cannot register '{}'",
            String::from_utf8_lossy(bytes)
        );
        std::process::abort();
    }
    let t = reg.next_type;
    reg.next_type += 1;
    reg.entries[t].set_name(bytes);
    reg.entries[t].drop_fn = drop_fn;
    t as u32
}

#[no_mangle]
pub extern "C" fn llm_rt_register_type(name: *const c_char, drop_fn: Option<DropFn>) -> c_uint {
    // SAFETY: `name` is null or a valid NUL-terminated C string.
    let bytes = unsafe { cstr_bytes(name) }.unwrap_or(&[]);
    rt_register_type_bytes(bytes, drop_fn) as c_uint
}

#[no_mangle]
pub extern "C" fn llm_rt_type_name(ty: c_uint) -> *const c_char {
    let t = ty as usize;
    if t < BUILTIN_NAMES.len() {
        return BUILTIN_NAMES[t].as_ptr();
    }
    let reg = TYPES.lock().unwrap_or_else(|e| e.into_inner());
    if t < RT_TYPE_MAX && reg.entries[t].has_name {
        // Entries are append-only in static storage and never overwritten.
        return reg.entries[t].name.as_ptr() as *const c_char;
    }
    c"unknown".as_ptr()
}

// ------------------------------------------------------------ direct headers & allocation

#[inline]
fn header_ptr(v: c_long) -> Option<*mut LlmRtHeader> {
    if v == 0 {
        return None;
    }
    let addr = v as usize;
    if addr < size_of::<LlmRtHeader>() || addr % align_of::<LlmRtHeader>() != 0 {
        return None;
    }
    let hdr = (addr - size_of::<LlmRtHeader>()) as *mut LlmRtHeader;
    // SAFETY: compiler type discipline guarantees any non-zero managed
    // value points immediately after a 4-byte-aligned `LlmRtHeader`.
    unsafe {
        if (*hdr).magic == LLM_RT_MAGIC {
            Some(hdr)
        } else {
            None
        }
    }
}

pub fn rt_probe(v: c_long) -> Option<u32> {
    header_ptr(v).map(|h| unsafe { (*h).ty })
}

/// Atomically checks whether `v` has a valid header and acquires a reference.
/// Returns `Some((ty, needs_drop))` where `needs_drop` is `false` for immortal
/// objects and `true` when the caller now owns one reference to release via
/// [`drop_val`].
pub fn rt_probe_and_dup(v: c_long) -> Option<(u32, bool)> {
    let hdr = header_ptr(v)?;
    // SAFETY: `hdr` points to a valid `LlmRtHeader` with `LLM_RT_MAGIC`.
    unsafe {
        let ty = (*hdr).ty;
        let mut rc = (*hdr).ref_cnt.load(Ordering::Acquire);
        loop {
            if rc == LLM_RT_IMMORTAL {
                return Some((ty, false));
            }
            if rc == 0 {
                return None;
            }
            match (*hdr).ref_cnt.compare_exchange_weak(
                rc,
                rc + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some((ty, true)),
                Err(cur) => rc = cur,
            }
        }
    }
}

#[no_mangle]
pub extern "C" fn llm_rt_probe(v: c_long) -> c_int {
    match rt_probe(v) {
        Some(ty) => ty as c_int,
        None => -1,
    }
}

#[no_mangle]
pub extern "C" fn llm_rt_header(v: c_long) -> *mut LlmRtHeader {
    header_ptr(v).unwrap_or(std::ptr::null_mut())
}

pub fn rt_is_type(v: c_long, ty: u32) -> bool {
    rt_probe(v) == Some(ty)
}

#[no_mangle]
pub extern "C" fn llm_rt_is_type(v: c_long, ty: c_uint) -> c_int {
    c_int::from(rt_is_type(v, ty))
}

pub fn rt_alloc(size: usize, ty: u32) -> *mut c_void {
    let Some(total) = LLM_RT_PREFIX.checked_add(size) else {
        return std::ptr::null_mut();
    };
    // SAFETY: allocates `LLM_RT_PREFIX + size` bytes and initializes the `LlmRtHeader` prefix.
    unsafe {
        let base = libc::malloc(total) as *mut u8;
        if base.is_null() {
            return std::ptr::null_mut();
        }
        let payload = base.add(LLM_RT_PREFIX);
        let header = (payload as usize - size_of::<LlmRtHeader>()) as *mut LlmRtHeader;
        (*header).magic = LLM_RT_MAGIC;
        (*header).ty = ty;
        (*header).ref_cnt = AtomicU32::new(1);
        payload as *mut c_void
    }
}

#[no_mangle]
pub extern "C" fn llm_rt_alloc(size: usize, ty: c_uint) -> *mut c_void {
    rt_alloc(size, ty)
}

pub fn alloc_string_bytes(bytes: &[u8]) -> *mut c_char {
    let Some(alloc_len) = bytes.len().checked_add(1) else {
        return std::ptr::null_mut();
    };
    let p = rt_alloc(alloc_len, RT_TYPE_STRING) as *mut u8;
    if p.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: `p` is a writable buffer of `bytes.len() + 1` bytes.
    unsafe {
        if !bytes.is_empty() {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        }
        *p.add(bytes.len()) = 0;
    }
    p as *mut c_char
}

#[no_mangle]
pub extern "C" fn llm_rt_strdup(s: *const c_char) -> *mut c_char {
    // SAFETY: `s` is null or a valid NUL-terminated C string.
    let Some(bytes) = (unsafe { cstr_bytes(s) }) else {
        return std::ptr::null_mut();
    };
    alloc_string_bytes(bytes)
}

unsafe fn alloc_soa_inner(count: c_long, nfields: usize, col_types: *const u8) -> *mut c_long {
    let nrows = count.max(0) as usize;
    let Some(desc_bytes) = nfields
        .checked_add(1)
        .and_then(|n| n.checked_mul(size_of::<c_long>()))
    else {
        return std::ptr::null_mut();
    };
    let Some(total) = LLM_SOA_PREFIX
        .checked_add(desc_bytes)
        .and_then(|n| n.checked_add(nfields))
    else {
        return std::ptr::null_mut();
    };
    let base = libc::malloc(total) as *mut u8;
    if base.is_null() {
        return std::ptr::null_mut();
    }

    let mut ptr_mask: u64 = 0;
    if !col_types.is_null() {
        for c in 0..nfields.min(64) {
            let ct = *col_types.add(c);
            if ct == SOA_COL_STR || ct == SOA_COL_BYTES {
                ptr_mask |= 1u64 << c;
            }
        }
    }

    let prefix = base as *mut LlmSoaPrefix;
    std::ptr::write(
        prefix,
        LlmSoaPrefix {
            ptr_mask,
            field_count: nfields as u32,
            flags: 0,
            _pad: 0,
            header: LlmRtHeader {
                magic: LLM_RT_MAGIC,
                ty: RT_TYPE_SOA,
                ref_cnt: AtomicU32::new(1),
            },
        },
    );

    let payload = base.add(LLM_SOA_PREFIX) as *mut c_long;
    *payload = nrows as c_long;
    let col_types_dst = (payload as *mut u8).add(desc_bytes);
    if !col_types.is_null() {
        if nfields > 0 {
            std::ptr::copy_nonoverlapping(col_types, col_types_dst, nfields);
        }
    } else if nfields > 0 {
        std::ptr::write_bytes(col_types_dst, SOA_COL_INT, nfields);
    }

    let alloc_rows = nrows.max(1);
    let Some(col_bytes) = alloc_rows.checked_mul(size_of::<c_long>()) else {
        libc::free(base as *mut c_void);
        return std::ptr::null_mut();
    };
    for c in 0..nfields {
        let mut col: *mut c_void = std::ptr::null_mut();
        if libc::posix_memalign(&mut col, 64, col_bytes) != 0 || col.is_null() {
            for prev in 0..c {
                libc::free(*payload.add(1 + prev) as *mut c_void);
            }
            libc::free(base as *mut c_void);
            return std::ptr::null_mut();
        }
        std::ptr::write_bytes(col as *mut u8, 0, col_bytes);
        *payload.add(1 + c) = col as c_long;
    }

    payload
}

pub fn soa_alloc(count: usize, col_types: &[u8]) -> *mut c_long {
    // SAFETY: `col_types` is valid for `col_types.len()` bytes.
    unsafe { alloc_soa_inner(count as c_long, col_types.len(), col_types.as_ptr()) }
}

#[no_mangle]
pub extern "C" fn llm_soa_alloc(
    count: c_long,
    field_count: c_long,
    col_types: *const u8,
) -> *mut c_long {
    if count < 0 || field_count < 0 {
        return std::ptr::null_mut();
    }
    // SAFETY: caller guarantees `col_types` is null or readable for `field_count` bytes.
    let ptr = unsafe { alloc_soa_inner(count, field_count as usize, col_types) };
    if ptr.is_null() {
        eprintln!("llmlang: out of memory allocating a shape instance");
        std::process::abort();
    }
    ptr
}

// ------------------------------------------------------------ dup & drop

pub fn dup(s: c_long) -> c_long {
    if let Some(hdr) = header_ptr(s) {
        // SAFETY: `hdr` points to a valid `LlmRtHeader` with `LLM_RT_MAGIC`.
        unsafe {
            if (*hdr).ref_cnt.load(Ordering::Relaxed) != LLM_RT_IMMORTAL {
                (*hdr).ref_cnt.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    s
}

#[no_mangle]
pub extern "C" fn llm_dup(s: c_long) -> c_long {
    dup(s)
}

fn lookup_drop_fn(ty: u32) -> Option<DropFn> {
    let t = ty as usize;
    if t >= RT_TYPE_MAX {
        return None;
    }
    let reg = TYPES.lock().unwrap_or_else(|e| e.into_inner());
    reg.entries[t].drop_fn
}

unsafe fn drop_soa_payload(addr: usize) {
    let prefix = (addr - LLM_SOA_PREFIX) as *const LlmSoaPrefix;
    let nfields = (*prefix).field_count as usize;
    let base = addr as *const c_long;
    let count = (*base).max(0) as usize;
    let col_types = (addr + (1 + nfields) * size_of::<c_long>()) as *const u8;
    for c in 0..nfields {
        let col_ptr = *base.add(1 + c) as *mut c_long;
        if !col_ptr.is_null() {
            let ct = *col_types.add(c);
            if ct == SOA_COL_STR || ct == SOA_COL_BYTES {
                for r in 0..count {
                    let cell = *col_ptr.add(r);
                    if cell != 0 {
                        drop_val(cell);
                    }
                }
            }
            libc::free(col_ptr as *mut c_void);
        }
    }
    libc::free(prefix as *mut c_void);
}

pub fn drop_val(s: c_long) {
    let Some(header) = header_ptr(s) else {
        return;
    };
    let addr = s as usize;
    let ty = unsafe {
        if (*header).ref_cnt.load(Ordering::Relaxed) == LLM_RT_IMMORTAL {
            return;
        }
        if (*header).ref_cnt.fetch_sub(1, Ordering::AcqRel) != 1 {
            return;
        }
        let ty = (*header).ty;
        (*header).magic = 0;
        ty
    };

    if ty == RT_TYPE_SOA {
        // SAFETY: `addr` is an `RT_TYPE_SOA` payload allocated by `llm_soa_alloc` with refcount 0.
        unsafe { drop_soa_payload(addr) };
        return;
    }

    match ty {
        RT_TYPE_JSON => {
            #[cfg(not(any(test, feature = "stubs")))]
            unsafe {
                llm_drop_json(s);
            }
            #[cfg(any(test, feature = "stubs"))]
            if let Some(f) = lookup_drop_fn(ty) {
                f(s);
            }
        }
        RT_TYPE_SOCKET => {
            #[cfg(not(any(test, feature = "stubs")))]
            unsafe {
                llm_drop_socket(s);
            }
            #[cfg(any(test, feature = "stubs"))]
            if let Some(f) = lookup_drop_fn(ty) {
                f(s);
            }
        }
        RT_TYPE_FILE => unsafe {
            let fp_slot = addr as *mut *mut libc::FILE;
            if !(*fp_slot).is_null() {
                libc::fclose(*fp_slot);
                *fp_slot = std::ptr::null_mut();
            }
        },
        RT_TYPE_TLS_CONFIG | RT_TYPE_TLS_CTX | RT_TYPE_CRYPTO_KEY => {
            if let Some(f) = lookup_drop_fn(ty) {
                f(s);
            }
        }
        RT_TYPE_DB => {
            #[cfg(not(any(test, feature = "stubs")))]
            unsafe {
                llm_drop_db(s);
            }
            #[cfg(any(test, feature = "stubs"))]
            if let Some(f) = lookup_drop_fn(ty) {
                f(s);
            }
        }
        RT_TYPE_STRING | RT_TYPE_RAW | RT_TYPE_BYTES => {}
        _ => {
            if (ty as usize) >= RT_TYPE_FIRST_DYNAMIC && (ty as usize) < RT_TYPE_MAX {
                if let Some(f) = lookup_drop_fn(ty) {
                    f(s);
                }
            }
        }
    }

    unsafe {
        libc::free((addr - LLM_RT_PREFIX) as *mut c_void);
    }
}

#[no_mangle]
pub extern "C" fn llm_drop(s: c_long) {
    drop_val(s);
}

const BYTES_HDR_SIZE: usize = size_of::<usize>();

struct DropGuard(c_long);
impl Drop for DropGuard {
    fn drop(&mut self) {
        if self.0 != 0 {
            drop_val(self.0);
        }
    }
}

fn with_arg_slice<R>(v: i64, allow_bytes: bool, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
    let (ty, owned) = rt_probe_and_dup(v as c_long)?;
    let _guard = if owned { Some(DropGuard(v as c_long)) } else { None };
    let slice = match ty {
        RT_TYPE_BYTES if allow_bytes => {
            // SAFETY: `v` is a live `RT_TYPE_BYTES` payload `[len: usize][data]` pinned by `_guard`.
            unsafe {
                let p = v as *const u8;
                let len = (p as *const usize).read_unaligned();
                std::slice::from_raw_parts(p.add(BYTES_HDR_SIZE), len)
            }
        }
        RT_TYPE_STRING => {
            // SAFETY: `v` is a live NUL-terminated `RT_TYPE_STRING` pinned by `_guard`.
            unsafe { std::ffi::CStr::from_ptr(v as *const c_char).to_bytes() }
        }
        _ => return None,
    };
    Some(f(slice))
}

/// Safely borrows the bytes of a runtime `Bytes`, runtime `String`, or
/// compiler-registered static string argument, holding a refcount guard for
/// heap values so `v` cannot be freed during `f`. Returns `None` for integers,
/// other runtime handle types, or unregistered addresses.
pub fn with_arg_bytes<R>(v: i64, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
    with_arg_slice(v, true, f)
}

/// Safely borrows a runtime `Bytes`, runtime `String`, or static string as UTF-8.
pub fn with_arg_str<R>(v: i64, f: impl FnOnce(&str) -> R) -> Option<R> {
    with_arg_bytes(v, |b| std::str::from_utf8(b).ok().map(f)).flatten()
}

/// Safely borrows a runtime `String` or static string as bytes (rejects `Bytes`).
pub fn with_arg_cstr_bytes<R>(v: i64, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
    with_arg_slice(v, false, f)
}

/// Safely borrows a runtime `String` or static string as UTF-8 (rejects `Bytes`).
pub fn with_arg_cstr_str<R>(v: i64, f: impl FnOnce(&str) -> R) -> Option<R> {
    with_arg_cstr_bytes(v, |b| std::str::from_utf8(b).ok().map(f)).flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[repr(C, align(4))]
    struct StaticTestStr<const N: usize> {
        header: LlmRtHeader,
        bytes: [u8; N],
    }

    #[test]
    fn null_and_misaligned_are_rejected() {
        for v in [0i64, 1, 2, 3, 5, 7] {
            assert_eq!(llm_rt_probe(v as c_long), -1);
            assert!(llm_rt_header(v as c_long).is_null());
            assert_eq!(llm_rt_is_type(v as c_long, RT_TYPE_STRING), 0);
            assert_eq!(llm_dup(v as c_long), v as c_long);
            llm_drop(v as c_long);
        }
    }

    #[test]
    fn immortal_static_str_direct_header() {
        let s = StaticTestStr {
            header: LlmRtHeader {
                magic: LLM_RT_MAGIC,
                ty: RT_TYPE_STRING,
                ref_cnt: AtomicU32::new(LLM_RT_IMMORTAL),
            },
            bytes: *b"alpha\0",
        };
        let p = s.bytes.as_ptr() as c_long;
        assert_eq!(llm_rt_probe(p), RT_TYPE_STRING as c_int);
        assert_eq!(rt_probe_and_dup(p), Some((RT_TYPE_STRING, false)));
        assert_eq!(llm_dup(p), p);
        llm_drop(p);
        assert_eq!(llm_rt_probe(p), RT_TYPE_STRING as c_int);
        assert_eq!(with_arg_str(p as i64, |t| t == "alpha"), Some(true));
    }

    #[test]
    fn multithreaded_refcount_and_alloc_stress() {
        let s = llm_rt_strdup(c"stress-object".as_ptr()) as c_long;
        assert_eq!(llm_rt_probe(s), RT_TYPE_STRING as c_int);
        let mut handles = Vec::new();
        for _ in 0..8 {
            handles.push(std::thread::spawn(move || {
                for _ in 0..50_000 {
                    llm_dup(s);
                    llm_drop(s);
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let hdr = llm_rt_header(s);
        assert!(!hdr.is_null());
        unsafe {
            assert_eq!((*hdr).magic, LLM_RT_MAGIC);
            assert_eq!((*hdr).ref_cnt.load(Ordering::Relaxed), 1);
        }
        llm_drop(s);
    }

    #[test]
    fn probe_and_dup_acquires_ref_and_releases() {
        let s = alloc_string_bytes(b"hello") as c_long;
        assert_eq!(rt_probe_and_dup(s), Some((RT_TYPE_STRING, true)));
        assert_eq!(rt_probe_and_dup(0), None);
        drop_val(s);
        assert_eq!(rt_probe(s), Some(RT_TYPE_STRING));
        drop_val(s);
    }

    #[test]
    fn soa_alloc_and_schema_driven_drop() {
        let s = alloc_string_bytes(b"owned-cell") as c_long;
        dup(s);
        let col_types = [SOA_COL_INT, SOA_COL_STR, SOA_COL_F64];
        let inst = soa_alloc(2, &col_types);
        assert!(!inst.is_null());
        assert_eq!(rt_probe(inst as c_long), Some(RT_TYPE_SOA));
        unsafe {
            let col0 = *inst.add(1) as *mut c_long;
            let col1 = *inst.add(2) as *mut c_long;
            *col0.add(0) = 612_345;
            *col0.add(1) = 999_999;
            *col1.add(0) = s;
            *col1.add(1) = 0;
        }
        dup(inst as c_long);
        drop_val(inst as c_long);
        // Second ref to inst still holds `s` alive (ref_cnt == 2).
        let hdr = llm_rt_header(s);
        assert!(!hdr.is_null());
        unsafe {
            assert_eq!((*hdr).ref_cnt.load(Ordering::Relaxed), 2);
        }
        drop_val(inst as c_long);
        // After final inst drop, only our outer `s` ref remains (ref_cnt == 1).
        unsafe {
            assert_eq!((*hdr).ref_cnt.load(Ordering::Relaxed), 1);
        }
        drop_val(s);
    }
}
