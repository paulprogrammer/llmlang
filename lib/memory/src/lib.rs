//! Core memory management, atomic reference counting, exact runtime value
//! tagging, component type registry, and schema-driven SoA allocation/drops.
//!
//! Every heap object allocated via `llm_rt_alloc` or `llm_soa_alloc` carries an
//! `LlmRtHeader` (`magic`, `type`, atomic `ref_cnt`) 12 bytes before its
//! payload. Immortal static strings emitted by the compiler, stdio handles,
//! and DB NULL use `LLM_RT_IMMORTAL` in the same header layout so `llm_dup`,
//! `llm_drop`, `llm_rt_header`, `llm_rt_is_type`, and `llm_rt_probe` operate
//! directly via header loads and atomics without global lock tables.

mod registry;
mod soa;

pub use registry::{llm_rt_register_type, llm_rt_set_builtin_drop, llm_rt_type_name, rt_register_type_bytes};
pub use soa::{
    llm_soa_alloc, llm_soa_append, soa_alloc, LlmSoaPrefix, LLM_SOA_PREFIX, SOA_COL_BYTES,
    SOA_COL_F64, SOA_COL_INT, SOA_COL_STR,
};

use registry::{lookup_drop_fn, RT_TYPE_FIRST_DYNAMIC, RT_TYPE_MAX};
use std::ffi::{c_char, c_int, c_long, c_uint, c_void, CStr};
use std::mem::{align_of, size_of};
use std::sync::atomic::{AtomicU32, Ordering};

pub type DropFn = extern "C" fn(obj: c_long);

pub const LLM_RT_MAGIC: u32 = 0x4C4C_4D52;
pub const LLM_RT_IMMORTAL: u32 = 0xFFFF_FFFF;
pub const LLM_RT_PREFIX: usize = 16;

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

// SAFETY: if non-null, `p` must point to a valid NUL-terminated C string alive for `'a`.
#[inline]
pub(crate) unsafe fn cstr_bytes<'a>(p: *const c_char) -> Option<&'a [u8]> {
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

const _: () = {
    assert!(size_of::<LlmRtHeader>() == 12);
};

#[cfg(not(any(test, feature = "stubs")))]
extern "C" {
    fn llm_drop_json(s: c_long);
    fn llm_drop_socket(s: c_long);
    fn llm_drop_db(s: c_long);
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
    // SAFETY: `header_ptr` verified `v` has a valid aligned `LlmRtHeader` with `LLM_RT_MAGIC`.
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

// ------------------------------------------------------------ dup & drop

pub fn dup(s: c_long) -> c_long {
    if let Some(hdr) = header_ptr(s) {
        // SAFETY: `hdr` points to a valid `LlmRtHeader` with `LLM_RT_MAGIC`.
        unsafe {
            let _ = (*hdr)
                .ref_cnt
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                    if cur == LLM_RT_IMMORTAL {
                        None
                    } else if cur >= LLM_RT_IMMORTAL - 1 {
                        Some(LLM_RT_IMMORTAL)
                    } else {
                        Some(cur + 1)
                    }
                });
        }
    }
    s
}

#[no_mangle]
pub extern "C" fn llm_dup(s: c_long) -> c_long {
    dup(s)
}

pub fn drop_val(s: c_long) {
    let Some(header) = header_ptr(s) else {
        return;
    };
    let addr = s as usize;
    // SAFETY: `header` points to a valid `LlmRtHeader`; atomic `fetch_sub` ensures exclusive drop on ref_cnt 1 -> 0.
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
        unsafe { soa::drop_soa_payload(addr) };
        return;
    }

    match ty {
        RT_TYPE_JSON => {
            // SAFETY: `s` has ref_cnt 0 and type `RT_TYPE_JSON`.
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
            // SAFETY: `s` has ref_cnt 0 and type `RT_TYPE_SOCKET`.
            #[cfg(not(any(test, feature = "stubs")))]
            unsafe {
                llm_drop_socket(s);
            }
            #[cfg(any(test, feature = "stubs"))]
            if let Some(f) = lookup_drop_fn(ty) {
                f(s);
            }
        }
        // SAFETY: `addr` points to an `RT_TYPE_FILE` payload matching `LlmFile` in `common.h`.
        RT_TYPE_FILE => unsafe {
            #[repr(C)]
            struct LlmFileLayout {
                fp: *mut libc::FILE,
                lock: libc::pthread_mutex_t,
            }
            let lf = addr as *mut LlmFileLayout;
            if !(*lf).fp.is_null() {
                libc::fclose((*lf).fp);
                (*lf).fp = std::ptr::null_mut();
            }
            libc::pthread_mutex_destroy(&mut (*lf).lock);
        },
        RT_TYPE_TLS_CONFIG | RT_TYPE_TLS_CTX | RT_TYPE_CRYPTO_KEY => {
            if let Some(f) = lookup_drop_fn(ty) {
                f(s);
            }
        }
        RT_TYPE_DB => {
            // SAFETY: `s` has ref_cnt 0 and type `RT_TYPE_DB`.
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

    // SAFETY: `addr - LLM_RT_PREFIX` is the original allocation base from `rt_alloc`.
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
            unsafe { CStr::from_ptr(v as *const c_char).to_bytes() }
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

    #[test]
    fn negative_zero_refcnt_and_bad_soa_alloc_rejected() {
        let s = StaticTestStr {
            header: LlmRtHeader {
                magic: LLM_RT_MAGIC,
                ty: RT_TYPE_STRING,
                ref_cnt: AtomicU32::new(0),
            },
            bytes: *b"dead\0",
        };
        assert_eq!(rt_probe_and_dup(s.bytes.as_ptr() as c_long), None);
        assert!(llm_soa_alloc(-1, 1, std::ptr::null()).is_null());
        assert!(llm_soa_alloc(1, -1, std::ptr::null()).is_null());
        assert_eq!(llm_soa_append(std::ptr::null_mut()), -1);
    }

    #[test]
    fn soa_append_grows_geometrically_and_preserves_cells() {
        let col_types = [SOA_COL_INT, SOA_COL_STR, SOA_COL_F64];
        let inst = soa_alloc(0, &col_types);
        assert!(!inst.is_null());
        let prefix = unsafe { &*((inst as usize - LLM_SOA_PREFIX) as *const LlmSoaPrefix) };
        assert_eq!(unsafe { *inst }, 0);
        assert_eq!(prefix.capacity, 1);

        // Hold a second reference while appending across multiple geometric doublings.
        dup(inst as c_long);

        let mut kept_strs: Vec<c_long> = Vec::new();
        for i in 0..20usize {
            let idx = llm_soa_append(inst);
            assert_eq!(idx, i as c_long);
            assert_eq!(unsafe { *inst }, (i + 1) as c_long);
            unsafe {
                let col0 = *inst.add(1) as *mut c_long;
                let col1 = *inst.add(2) as *mut c_long;
                let col2 = *inst.add(3) as *mut f64;
                // Newly appended row must be zeroed.
                assert_eq!(*col0.add(i), 0);
                assert_eq!(*col1.add(i), 0);
                assert_eq!(*col2.add(i), 0.0);

                *col0.add(i) = (i as c_long) * 10 + 7;
                let s = alloc_string_bytes(format!("row-{}", i).as_bytes()) as c_long;
                dup(s); // extra ref so we can verify ref_cnt == 2 before drop
                *col1.add(i) = s;
                kept_strs.push(s);
                *col2.add(i) = (i as f64) * 1.5;
            }
        }
        assert!(prefix.capacity >= 20);
        assert_eq!(prefix.capacity, 32);

        // Verify all earlier rows survived every column reallocation intact.
        for i in 0..20usize {
            unsafe {
                let col0 = *inst.add(1) as *const c_long;
                let col1 = *inst.add(2) as *const c_long;
                let col2 = *inst.add(3) as *const f64;
                assert_eq!(*col0.add(i), (i as c_long) * 10 + 7);
                assert_eq!(*col1.add(i), kept_strs[i]);
                assert_eq!(*col2.add(i), (i as f64) * 1.5);
            }
        }

        // First drop leaves ref_cnt == 1, so all cell strings still have ref_cnt == 2.
        drop_val(inst as c_long);
        for &s in &kept_strs {
            let hdr = llm_rt_header(s);
            assert!(!hdr.is_null());
            unsafe {
                assert_eq!((*hdr).ref_cnt.load(Ordering::Relaxed), 2);
            }
        }
        // Final drop releases all 20 rows' strings once.
        drop_val(inst as c_long);
        for &s in &kept_strs {
            let hdr = llm_rt_header(s);
            assert!(!hdr.is_null());
            unsafe {
                assert_eq!((*hdr).ref_cnt.load(Ordering::Relaxed), 1);
            }
            drop_val(s);
        }
    }
}
