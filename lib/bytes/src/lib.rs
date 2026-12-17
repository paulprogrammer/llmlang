//! core-bytes: length-prefixed, binary-safe buffers.
//!
//! Layout matches `LlmBytes` in `src/runtime/common.h`:
//! `[len: usize][data: [u8; len]][0u8]` allocated with `RT_TYPE_BYTES`.

use llm_rt_sys as rt;
use llm_rt_sys::raw;

#[cfg(test)]
extern crate llm_memory;
use memchr::memmem;
use std::ffi::{c_char, c_int, c_long, c_void, OsStr};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::mem::size_of;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

const HDR_SIZE: usize = size_of::<usize>();

/// Allocates a `Bytes` buffer with capacity `cap`, lets `fill` write into it and
/// return the actual byte length (clamped to `cap`), or drops it and returns null
/// if `fill` returns `None`.
pub fn new_bytes_with<F: FnOnce(&mut [u8]) -> Option<usize>>(cap: usize, fill: F) -> *mut c_void {
    let p = llm_bytes_new(cap);
    if p.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: `llm_bytes_new(cap)` allocates `[len: usize][data: cap + 1 bytes]`.
    let res = {
        let buf = unsafe { std::slice::from_raw_parts_mut((p as *mut u8).add(HDR_SIZE), cap) };
        fill(buf)
    };
    match res {
        Some(n) => {
            let written = n.min(cap);
            // SAFETY: updates the length header and trailing NUL terminator inside the allocation.
            unsafe {
                (p as *mut usize).write_unaligned(written);
                *(p as *mut u8).add(HDR_SIZE + written) = 0;
            }
            p
        }
        None => {
            rt::drop_value(p as i64);
            std::ptr::null_mut()
        }
    }
}

#[inline]
unsafe fn as_bytes_slice<'a>(v: c_long) -> Option<&'a [u8]> {
    if !rt::is_bytes(v as i64) {
        return None;
    }
    let p = v as *const u8;
    let len = (p as *const usize).read_unaligned();
    Some(std::slice::from_raw_parts(p.add(HDR_SIZE), len))
}

#[inline]
unsafe fn view_slice<'a>(v: c_long) -> Option<&'a [u8]> {
    if !rt::maybe_ptr(v as i64) {
        return None;
    }
    if let Some(b) = as_bytes_slice(v) {
        return Some(b);
    }
    rt::cstr_bytes(v as *const c_char)
}

#[no_mangle]
pub extern "C" fn llm_bytes_new(len: usize) -> *mut c_void {
    let Some(total) = HDR_SIZE.checked_add(len).and_then(|n| n.checked_add(1)) else {
        return std::ptr::null_mut();
    };
    // SAFETY: `llm_rt_alloc` returns a writable allocation of `HDR_SIZE + len + 1` bytes or null.
    unsafe {
        let p = raw::llm_rt_alloc(total, rt::RT_TYPE_BYTES);
        if p.is_null() {
            return std::ptr::null_mut();
        }
        (p as *mut usize).write_unaligned(len);
        *(p as *mut u8).add(HDR_SIZE + len) = 0;
        p
    }
}

#[no_mangle]
pub extern "C" fn llm_bytes_from(data: *const c_void, len: usize) -> *mut c_void {
    if len == 0 || data.is_null() {
        return llm_bytes_new(len);
    }
    // SAFETY: caller provides `len` readable bytes at `data`.
    let src = unsafe { std::slice::from_raw_parts(data as *const u8, len) };
    new_bytes_with(len, |dst| {
        dst.copy_from_slice(src);
        Some(len)
    })
}

#[no_mangle]
pub extern "C" fn llm_is_bytes(v: c_long) -> c_int {
    c_int::from(rt::is_type(v as i64, rt::RT_TYPE_BYTES))
}

/// Accepts either a Bytes value or a string (managed or literal) and exposes
/// it as a `(pointer, length)` pair. Returns 0 when `v` is neither.
#[no_mangle]
pub extern "C" fn llm_bytes_view(v: c_long, data: *mut *const u8, len: *mut usize) -> c_int {
    // SAFETY: caller provides live llmlang value `v` and writable out-pointers `data`, `len`.
    unsafe {
        let Some(slice) = view_slice(v) else {
            return 0;
        };
        *data = slice.as_ptr();
        *len = slice.len();
        1
    }
}

// --- base64 / base64url ---------------------------------------------------

const B64_STD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const B64_URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

pub fn encode_b64_to(inp: &[u8], url: bool, out: &mut [u8]) -> usize {
    let tbl = if url { B64_URL } else { B64_STD };
    let mut o = 0;
    let mut i = 0;
    while i + 2 < inp.len() {
        let v = ((inp[i] as u32) << 16) | ((inp[i + 1] as u32) << 8) | (inp[i + 2] as u32);
        out[o] = tbl[((v >> 18) & 63) as usize];
        out[o + 1] = tbl[((v >> 12) & 63) as usize];
        out[o + 2] = tbl[((v >> 6) & 63) as usize];
        out[o + 3] = tbl[(v & 63) as usize];
        o += 4;
        i += 3;
    }
    let rem = inp.len() - i;
    if rem == 1 {
        let v = (inp[i] as u32) << 16;
        out[o] = tbl[((v >> 18) & 63) as usize];
        out[o + 1] = tbl[((v >> 12) & 63) as usize];
        o += 2;
        if !url {
            out[o] = b'=';
            out[o + 1] = b'=';
            o += 2;
        }
    } else if rem == 2 {
        let v = ((inp[i] as u32) << 16) | ((inp[i + 1] as u32) << 8);
        out[o] = tbl[((v >> 18) & 63) as usize];
        out[o + 1] = tbl[((v >> 12) & 63) as usize];
        out[o + 2] = tbl[((v >> 6) & 63) as usize];
        o += 3;
        if !url {
            out[o] = b'=';
            o += 1;
        }
    }
    o
}

#[inline]
fn b64_val(c: u8, url: bool) -> i32 {
    match c {
        b'A'..=b'Z' => (c - b'A') as i32,
        b'a'..=b'z' => (c - b'a' + 26) as i32,
        b'0'..=b'9' => (c - b'0' + 52) as i32,
        b'-' if url => 62,
        b'_' if url => 63,
        b'+' if !url => 62,
        b'/' if !url => 63,
        _ => -1,
    }
}

/// Strict RFC 4648 decoder: rejects characters outside the chosen alphabet,
/// impossible lengths, and non-canonical trailing bits. Padding is optional.
pub fn decode_b64_strict(mut inp: &[u8], url: bool) -> Option<Vec<u8>> {
    while let Some(&b'=') = inp.last() {
        inp = &inp[..inp.len() - 1];
    }
    if inp.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity((inp.len() * 3) / 4);
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    for &c in inp {
        let v = b64_val(c, url);
        if v < 0 {
            return None;
        }
        acc = (acc << 6) | (v as u32);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((acc >> bits) & 0xFF) as u8);
        }
    }
    if bits > 0 && (acc & ((1u32 << bits) - 1)) != 0 {
        return None;
    }
    Some(out)
}

fn encode_b64_string(slice: &[u8], is_url: bool) -> *mut c_char {
    let out_len = if is_url {
        (slice.len() * 4 + 2) / 3
    } else {
        ((slice.len() + 2) / 3) * 4
    };
    let mut buf = vec![0u8; out_len];
    let written = encode_b64_to(slice, is_url, &mut buf);
    rt::new_string_bytes(&buf[..written]) as *mut c_char
}

#[no_mangle]
pub extern "C" fn llm_b64_encode(inp: *const u8, len: usize, url: c_int) -> *mut c_char {
    let slice = if len == 0 || inp.is_null() {
        &[]
    } else {
        // SAFETY: caller provides `len` readable bytes at `inp`.
        unsafe { std::slice::from_raw_parts(inp, len) }
    };
    encode_b64_string(slice, url != 0)
}

#[no_mangle]
pub extern "C" fn llm_b64_decode(inp: *const c_char, len: usize, url: c_int) -> *mut c_void {
    let slice = if len == 0 || inp.is_null() {
        &[]
    } else {
        // SAFETY: caller provides `len` readable bytes at `inp`.
        unsafe { std::slice::from_raw_parts(inp as *const u8, len) }
    };
    let Some(decoded) = decode_b64_strict(slice, url != 0) else {
        return std::ptr::null_mut();
    };
    llm_bytes_from(decoded.as_ptr() as *const c_void, decoded.len())
}

// --- hex ------------------------------------------------------------------

const HEX: &[u8; 16] = b"0123456789abcdef";

#[inline]
fn hex_nibble(c: u8) -> i32 {
    match c {
        b'0'..=b'9' => (c - b'0') as i32,
        b'a'..=b'f' => (c - b'a' + 10) as i32,
        b'A'..=b'F' => (c - b'A' + 10) as i32,
        _ => -1,
    }
}

pub fn decode_hex(inp: &[u8]) -> Option<Vec<u8>> {
    if inp.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(inp.len() / 2);
    for pair in inp.chunks_exact(2) {
        let hi = hex_nibble(pair[0]);
        let lo = hex_nibble(pair[1]);
        if hi < 0 || lo < 0 {
            return None;
        }
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

/// Constant-time equality (safe for MACs and tokens).
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= std::hint::black_box(x ^ y);
    }
    diff == 0
}

// --- llmlang-facing API (module `bytes`) ----------------------------------

#[no_mangle]
pub extern "C" fn bytes_from_str(s: c_long) -> c_long {
    // SAFETY: `s` is a live llmlang argument for the duration of this call.
    match unsafe { view_slice(s) } {
        Some(slice) => llm_bytes_from(slice.as_ptr() as *const c_void, slice.len()) as c_long,
        None => llm_bytes_new(0) as c_long,
    }
}

#[no_mangle]
pub extern "C" fn bytes_to_str(b: c_long) -> c_long {
    // SAFETY: `b` is a live llmlang argument for the duration of this call.
    let Some(data) = (unsafe { as_bytes_slice(b) }) else {
        return 0;
    };
    if memchr::memchr(0, data).is_some() {
        return 0;
    }
    rt::new_string_bytes(data) as c_long
}

#[no_mangle]
pub extern "C" fn bytes_len(b: c_long) -> c_long {
    // SAFETY: `b` is a live llmlang argument for the duration of this call.
    unsafe { view_slice(b) }.map(|s| s.len() as c_long).unwrap_or(0)
}

#[no_mangle]
pub extern "C" fn bytes_at(b: c_long, idx: c_long) -> c_long {
    if idx < 0 {
        return -1;
    }
    // SAFETY: `b` is a live llmlang argument for the duration of this call.
    unsafe { as_bytes_slice(b) }
        .and_then(|s| s.get(idx as usize))
        .map(|&byte| byte as c_long)
        .unwrap_or(-1)
}

#[no_mangle]
pub extern "C" fn bytes_slice(b: c_long, off: c_long, len: c_long) -> c_long {
    if off < 0 || len < 0 {
        return 0;
    }
    // SAFETY: `b` is a live llmlang argument for the duration of this call.
    let Some(data) = (unsafe { as_bytes_slice(b) }) else {
        return 0;
    };
    let o = off as usize;
    let n = len as usize;
    let Some(end) = o.checked_add(n) else {
        return 0;
    };
    let Some(sub) = data.get(o..end) else {
        return 0;
    };
    llm_bytes_from(sub.as_ptr() as *const c_void, sub.len()) as c_long
}

#[no_mangle]
pub extern "C" fn bytes_concat(a: c_long, b: c_long) -> c_long {
    // SAFETY: `a` and `b` are live llmlang arguments for the duration of this call.
    let (Some(da), Some(db)) = (unsafe { view_slice(a) }, unsafe { view_slice(b) }) else {
        return 0;
    };
    let Some(total) = da.len().checked_add(db.len()) else {
        return 0;
    };
    new_bytes_with(total, |dst| {
        dst[..da.len()].copy_from_slice(da);
        dst[da.len()..].copy_from_slice(db);
        Some(total)
    }) as c_long
}

#[no_mangle]
pub extern "C" fn bytes_find(hay: c_long, needle: c_long) -> c_long {
    // SAFETY: `hay` and `needle` are live llmlang arguments for the duration of this call.
    let (Some(h), Some(n)) = (unsafe { view_slice(hay) }, unsafe { view_slice(needle) }) else {
        return -1;
    };
    if n.is_empty() {
        return 0;
    }
    memmem::find(h, n).map(|i| i as c_long).unwrap_or(-1)
}

#[no_mangle]
pub extern "C" fn bytes_rfind(hay: c_long, needle: c_long) -> c_long {
    // SAFETY: `hay` and `needle` are live llmlang arguments for the duration of this call.
    let (Some(h), Some(n)) = (unsafe { view_slice(hay) }, unsafe { view_slice(needle) }) else {
        return -1;
    };
    if n.len() > h.len() {
        return -1;
    }
    if n.is_empty() {
        return h.len() as c_long;
    }
    memmem::rfind(h, n).map(|i| i as c_long).unwrap_or(-1)
}

#[no_mangle]
pub extern "C" fn bytes_eq(a: c_long, b: c_long) -> c_long {
    // SAFETY: `a` and `b` are live llmlang arguments for the duration of this call.
    let (Some(da), Some(db)) = (unsafe { view_slice(a) }, unsafe { view_slice(b) }) else {
        return 0;
    };
    c_long::from(ct_eq(da, db))
}

#[no_mangle]
pub extern "C" fn bytes_b64url(b: c_long) -> c_long {
    // SAFETY: `b` is a live llmlang argument for the duration of this call.
    match unsafe { view_slice(b) } {
        Some(d) => encode_b64_string(d, true) as c_long,
        None => rt::empty_string() as c_long,
    }
}

#[no_mangle]
pub extern "C" fn bytes_b64(b: c_long) -> c_long {
    // SAFETY: `b` is a live llmlang argument for the duration of this call.
    match unsafe { view_slice(b) } {
        Some(d) => encode_b64_string(d, false) as c_long,
        None => rt::empty_string() as c_long,
    }
}

#[no_mangle]
pub extern "C" fn bytes_from_b64url(s: c_long) -> c_long {
    // SAFETY: `s` is a live llmlang string argument (or integer/null).
    let Some(bytes) = (unsafe { rt::arg_cstr_bytes(s as i64) }) else {
        return 0;
    };
    let Some(decoded) = decode_b64_strict(bytes, true) else {
        return 0;
    };
    llm_bytes_from(decoded.as_ptr() as *const c_void, decoded.len()) as c_long
}

#[no_mangle]
pub extern "C" fn bytes_from_b64(s: c_long) -> c_long {
    // SAFETY: `s` is a live llmlang string argument (or integer/null).
    let Some(bytes) = (unsafe { rt::arg_cstr_bytes(s as i64) }) else {
        return 0;
    };
    let Some(decoded) = decode_b64_strict(bytes, false) else {
        return 0;
    };
    llm_bytes_from(decoded.as_ptr() as *const c_void, decoded.len()) as c_long
}

#[no_mangle]
pub extern "C" fn bytes_hex(b: c_long) -> c_long {
    // SAFETY: `b` is a live llmlang argument for the duration of this call.
    let Some(d) = (unsafe { view_slice(b) }) else {
        return rt::empty_string() as c_long;
    };
    let Some(out_len) = d.len().checked_mul(2) else {
        return 0;
    };
    let mut buf = Vec::with_capacity(out_len);
    for &byte in d {
        buf.push(HEX[(byte >> 4) as usize]);
        buf.push(HEX[(byte & 0x0f) as usize]);
    }
    rt::new_string_bytes(&buf) as c_long
}

#[no_mangle]
pub extern "C" fn bytes_from_hex(s: c_long) -> c_long {
    // SAFETY: `s` is a live llmlang string argument (or integer/null).
    let Some(slice) = (unsafe { rt::arg_cstr_bytes(s as i64) }) else {
        return 0;
    };
    let Some(decoded) = decode_hex(slice) else {
        return 0;
    };
    llm_bytes_from(decoded.as_ptr() as *const c_void, decoded.len()) as c_long
}

/// Reads a whole file, refusing anything larger than `max_len` (0 = 64 MiB).
#[no_mangle]
pub extern "C" fn bytes_read_file(path: c_long, max_len: c_long) -> c_long {
    // SAFETY: `path` is a live llmlang string argument (or integer/null).
    let Some(path_bytes) = (unsafe { rt::arg_cstr_bytes(path as i64) }) else {
        return 0;
    };
    let cap: u64 = if max_len > 0 { max_len as u64 } else { 64 << 20 };
    let Ok(mut file) = File::open(Path::new(OsStr::from_bytes(path_bytes))) else {
        return 0;
    };
    let Ok(meta) = file.metadata() else {
        return 0;
    };
    if !meta.is_file() || meta.len() > cap {
        return 0;
    }
    let want = meta.len() as usize;
    new_bytes_with(want, |dst| {
        let mut got = 0usize;
        while got < want {
            match file.read(&mut dst[got..]) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        Some(got)
    }) as c_long
}

#[no_mangle]
pub extern "C" fn bytes_write_file(path: c_long, b: c_long) -> c_long {
    // SAFETY: `path` and `b` are live llmlang arguments for the duration of this call.
    let (Some(path_bytes), Some(d)) =
        (unsafe { rt::arg_cstr_bytes(path as i64) }, unsafe { view_slice(b) })
    else {
        return -1;
    };
    let Ok(mut file) = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o644)
        .open(Path::new(OsStr::from_bytes(path_bytes)))
    else {
        return -1;
    };
    if file.write_all(d).is_err() {
        return -1;
    }
    d.len() as c_long
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc4648_and_strict_b64() {
        let vectors = [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ];
        for (plain, expected) in vectors {
            let mut buf = vec![0u8; ((plain.len() + 2) / 3) * 4];
            let n = encode_b64_to(plain.as_bytes(), false, &mut buf);
            assert_eq!(&buf[..n], expected.as_bytes());
            assert_eq!(decode_b64_strict(expected.as_bytes(), false).as_deref(), Some(plain.as_bytes()));
        }
        let raw = [0x30u8, 0x45, 0x02, 0x21, 0x00, 0xff, 0x00, 0x7f, 0x80, 0x00];
        let mut url_buf = vec![0u8; (raw.len() * 4 + 2) / 3];
        let n = encode_b64_to(&raw, true, &mut url_buf);
        assert_eq!(&url_buf[..n], b"MEUCIQD_AH-AAA");
        assert_eq!(decode_b64_strict(&url_buf[..n], true).as_deref(), Some(raw.as_slice()));
        assert!(decode_b64_strict(b"ab$c", true).is_none());
        assert!(decode_b64_strict(b"abcde", true).is_none());
        assert!(decode_b64_strict(b"Zh", true).is_none());
        assert!(decode_b64_strict(b"Zm9v+A", true).is_none());
        assert!(decode_b64_strict(b"Zm9v-A", false).is_none());
    }

    #[test]
    fn hex_and_ct_eq() {
        assert_eq!(decode_hex(b"89504e4700ff"), Some(vec![0x89, 0x50, 0x4e, 0x47, 0x00, 0xff]));
        assert!(decode_hex(b"abc").is_none());
        assert!(decode_hex(b"zz").is_none());
        assert!(ct_eq(b"secret", b"secret"));
        assert!(!ct_eq(b"secret", b"secreT"));
        assert!(!ct_eq(b"secret", b"sec"));
    }
}
