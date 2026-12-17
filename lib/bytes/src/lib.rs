//! core-bytes: length-prefixed, binary-safe buffers.
//!
//! Layout matches `LlmBytes` in `src/runtime/common.h`:
//! `[len: usize][data: [u8; len]][0u8]` allocated with `RT_TYPE_BYTES`.

use llm_rt_sys as rt;
use llm_rt_sys::raw;

#[cfg(test)]
extern crate llm_memory;
use memchr::memmem;
use std::ffi::{c_char, c_int, c_long, c_void, CStr};
use std::mem::size_of;

const HDR_SIZE: usize = size_of::<usize>();

#[inline]
unsafe fn bytes_len_raw(ptr: *const c_void) -> usize {
    (ptr as *const usize).read_unaligned()
}

#[inline]
unsafe fn bytes_data_ptr(ptr: *const c_void) -> *const u8 {
    (ptr as *const u8).add(HDR_SIZE)
}

#[inline]
pub unsafe fn bytes_data_mut(ptr: *mut c_void) -> *mut u8 {
    (ptr as *mut u8).add(HDR_SIZE)
}

#[no_mangle]
pub extern "C" fn llm_bytes_new(len: usize) -> *mut c_void {
    let Some(total) = HDR_SIZE.checked_add(len).and_then(|n| n.checked_add(1)) else {
        return std::ptr::null_mut();
    };
    unsafe {
        let p = raw::llm_rt_alloc(total, rt::RT_TYPE_BYTES);
        if p.is_null() {
            return std::ptr::null_mut();
        }
        (p as *mut usize).write_unaligned(len);
        *bytes_data_mut(p).add(len) = 0;
        p
    }
}

#[no_mangle]
pub extern "C" fn llm_bytes_from(data: *const c_void, len: usize) -> *mut c_void {
    let p = llm_bytes_new(len);
    if p.is_null() {
        return std::ptr::null_mut();
    }
    if len > 0 && !data.is_null() {
        unsafe {
            std::ptr::copy_nonoverlapping(data as *const u8, bytes_data_mut(p), len);
        }
    }
    p
}

#[no_mangle]
pub extern "C" fn llm_is_bytes(v: c_long) -> c_int {
    unsafe { raw::llm_rt_is_type(v, rt::RT_TYPE_BYTES) }
}

/// Accepts either a Bytes value or a string (managed or literal) and exposes
/// it as a `(pointer, length)` pair. Returns 0 when `v` is neither.
#[no_mangle]
pub extern "C" fn llm_bytes_view(v: c_long, data: *mut *const u8, len: *mut usize) -> c_int {
    if !rt::maybe_ptr(v as i64) {
        return 0;
    }
    unsafe {
        if llm_is_bytes(v) != 0 {
            let p = v as *const c_void;
            *data = bytes_data_ptr(p);
            *len = bytes_len_raw(p);
            return 1;
        }
        let s = v as *const c_char;
        let bytes = CStr::from_ptr(s).to_bytes();
        *data = bytes.as_ptr();
        *len = bytes.len();
        1
    }
}

#[inline]
unsafe fn view_slice<'a>(v: c_long) -> Option<&'a [u8]> {
    let mut data: *const u8 = std::ptr::null();
    let mut len: usize = 0;
    if llm_bytes_view(v, &mut data, &mut len) == 0 || data.is_null() {
        return None;
    }
    Some(std::slice::from_raw_parts(data, len))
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

#[no_mangle]
pub extern "C" fn llm_b64_encode(inp: *const u8, len: usize, url: c_int) -> *mut c_char {
    let slice = if len == 0 || inp.is_null() {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(inp, len) }
    };
    let is_url = url != 0;
    let out_len = if is_url {
        (slice.len() * 4 + 2) / 3
    } else {
        ((slice.len() + 2) / 3) * 4
    };
    unsafe {
        let p = raw::llm_rt_alloc(out_len + 1, rt::RT_TYPE_STRING) as *mut u8;
        if p.is_null() {
            return std::ptr::null_mut();
        }
        let buf = std::slice::from_raw_parts_mut(p, out_len + 1);
        let written = encode_b64_to(slice, is_url, &mut buf[..out_len]);
        buf[written] = 0;
        p as *mut c_char
    }
}

#[no_mangle]
pub extern "C" fn llm_b64_decode(inp: *const c_char, len: usize, url: c_int) -> *mut c_void {
    let slice = if len == 0 || inp.is_null() {
        &[]
    } else {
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
    if !rt::maybe_ptr(s as i64) {
        return llm_bytes_new(0) as c_long;
    }
    unsafe {
        if llm_is_bytes(s) != 0 {
            let p = s as *const c_void;
            return llm_bytes_from(bytes_data_ptr(p) as *const c_void, bytes_len_raw(p)) as c_long;
        }
        let cstr = CStr::from_ptr(s as *const c_char).to_bytes();
        llm_bytes_from(cstr.as_ptr() as *const c_void, cstr.len()) as c_long
    }
}

#[no_mangle]
pub extern "C" fn bytes_to_str(b: c_long) -> c_long {
    if llm_is_bytes(b) == 0 {
        return 0;
    }
    unsafe {
        let p = b as *const c_void;
        let len = bytes_len_raw(p);
        let data = std::slice::from_raw_parts(bytes_data_ptr(p), len);
        if memchr::memchr(0, data).is_some() {
            return 0;
        }
        let out = raw::llm_rt_alloc(len + 1, rt::RT_TYPE_STRING) as *mut u8;
        if out.is_null() {
            return 0;
        }
        if len > 0 {
            std::ptr::copy_nonoverlapping(data.as_ptr(), out, len);
        }
        *out.add(len) = 0;
        out as c_long
    }
}

#[no_mangle]
pub extern "C" fn bytes_len(b: c_long) -> c_long {
    unsafe { view_slice(b).map(|s| s.len() as c_long).unwrap_or(0) }
}

#[no_mangle]
pub extern "C" fn bytes_at(b: c_long, idx: c_long) -> c_long {
    if llm_is_bytes(b) == 0 || idx < 0 {
        return -1;
    }
    unsafe {
        let p = b as *const c_void;
        let len = bytes_len_raw(p);
        let i = idx as usize;
        if i >= len {
            return -1;
        }
        *bytes_data_ptr(p).add(i) as c_long
    }
}

#[no_mangle]
pub extern "C" fn bytes_slice(b: c_long, off: c_long, len: c_long) -> c_long {
    if llm_is_bytes(b) == 0 || off < 0 || len < 0 {
        return 0;
    }
    unsafe {
        let p = b as *const c_void;
        let total = bytes_len_raw(p);
        let o = off as usize;
        let n = len as usize;
        if o > total || n > total - o {
            return 0;
        }
        llm_bytes_from(bytes_data_ptr(p).add(o) as *const c_void, n) as c_long
    }
}

#[no_mangle]
pub extern "C" fn bytes_concat(a: c_long, b: c_long) -> c_long {
    let (da, db) = unsafe {
        match (view_slice(a), view_slice(b)) {
            (Some(x), Some(y)) => (x, y),
            _ => return 0,
        }
    };
    let Some(total) = da.len().checked_add(db.len()) else {
        return 0;
    };
    let out = llm_bytes_new(total);
    if out.is_null() {
        return 0;
    }
    unsafe {
        let dst = bytes_data_mut(out);
        if !da.is_empty() {
            std::ptr::copy_nonoverlapping(da.as_ptr(), dst, da.len());
        }
        if !db.is_empty() {
            std::ptr::copy_nonoverlapping(db.as_ptr(), dst.add(da.len()), db.len());
        }
    }
    out as c_long
}

#[no_mangle]
pub extern "C" fn bytes_find(hay: c_long, needle: c_long) -> c_long {
    let (h, n) = unsafe {
        match (view_slice(hay), view_slice(needle)) {
            (Some(x), Some(y)) => (x, y),
            _ => return -1,
        }
    };
    if n.is_empty() {
        return 0;
    }
    memmem::find(h, n).map(|i| i as c_long).unwrap_or(-1)
}

#[no_mangle]
pub extern "C" fn bytes_rfind(hay: c_long, needle: c_long) -> c_long {
    let (h, n) = unsafe {
        match (view_slice(hay), view_slice(needle)) {
            (Some(x), Some(y)) => (x, y),
            _ => return -1,
        }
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
    let (da, db) = unsafe {
        match (view_slice(a), view_slice(b)) {
            (Some(x), Some(y)) => (x, y),
            _ => return 0,
        }
    };
    if ct_eq(da, db) { 1 } else { 0 }
}

#[no_mangle]
pub extern "C" fn bytes_b64url(b: c_long) -> c_long {
    unsafe {
        match view_slice(b) {
            Some(d) => llm_b64_encode(d.as_ptr(), d.len(), 1) as c_long,
            None => raw::llm_rt_strdup(b"\0".as_ptr() as *const c_char) as c_long,
        }
    }
}

#[no_mangle]
pub extern "C" fn bytes_b64(b: c_long) -> c_long {
    unsafe {
        match view_slice(b) {
            Some(d) => llm_b64_encode(d.as_ptr(), d.len(), 0) as c_long,
            None => raw::llm_rt_strdup(b"\0".as_ptr() as *const c_char) as c_long,
        }
    }
}

#[no_mangle]
pub extern "C" fn bytes_from_b64url(s: c_long) -> c_long {
    if !rt::maybe_ptr(s as i64) {
        return 0;
    }
    unsafe {
        let cs = CStr::from_ptr(s as *const c_char);
        llm_b64_decode(cs.as_ptr(), cs.to_bytes().len(), 1) as c_long
    }
}

#[no_mangle]
pub extern "C" fn bytes_from_b64(s: c_long) -> c_long {
    if !rt::maybe_ptr(s as i64) {
        return 0;
    }
    unsafe {
        let cs = CStr::from_ptr(s as *const c_char);
        llm_b64_decode(cs.as_ptr(), cs.to_bytes().len(), 0) as c_long
    }
}

#[no_mangle]
pub extern "C" fn bytes_hex(b: c_long) -> c_long {
    unsafe {
        let Some(d) = view_slice(b) else {
            return raw::llm_rt_strdup(b"\0".as_ptr() as *const c_char) as c_long;
        };
        let Some(out_len) = d.len().checked_mul(2).and_then(|n| n.checked_add(1)) else {
            return 0;
        };
        let out = raw::llm_rt_alloc(out_len, rt::RT_TYPE_STRING) as *mut u8;
        if out.is_null() {
            return 0;
        }
        let buf = std::slice::from_raw_parts_mut(out, out_len);
        for (i, &byte) in d.iter().enumerate() {
            buf[i * 2] = HEX[(byte >> 4) as usize];
            buf[i * 2 + 1] = HEX[(byte & 0x0f) as usize];
        }
        buf[d.len() * 2] = 0;
        out as c_long
    }
}

#[no_mangle]
pub extern "C" fn bytes_from_hex(s: c_long) -> c_long {
    if !rt::maybe_ptr(s as i64) {
        return 0;
    }
    let slice = unsafe { CStr::from_ptr(s as *const c_char).to_bytes() };
    let Some(decoded) = decode_hex(slice) else {
        return 0;
    };
    llm_bytes_from(decoded.as_ptr() as *const c_void, decoded.len()) as c_long
}

/// Reads a whole file, refusing anything larger than `max_len` (0 = 64 MiB).
#[no_mangle]
pub extern "C" fn bytes_read_file(path: c_long, max_len: c_long) -> c_long {
    if !rt::maybe_ptr(path as i64) {
        return 0;
    }
    let cap: usize = if max_len > 0 { max_len as usize } else { 64 << 20 };
    unsafe {
        let fd = libc::open(path as *const c_char, libc::O_RDONLY | libc::O_CLOEXEC);
        if fd < 0 {
            return 0;
        }
        let mut st: libc::stat = std::mem::zeroed();
        if libc::fstat(fd, &mut st) != 0
            || (st.st_mode & libc::S_IFMT) != libc::S_IFREG
            || st.st_size < 0
            || (st.st_size as usize) > cap
        {
            libc::close(fd);
            return 0;
        }
        let want = st.st_size as usize;
        let b = llm_bytes_new(want);
        if b.is_null() {
            libc::close(fd);
            return 0;
        }
        let dst = bytes_data_mut(b);
        let mut got: usize = 0;
        while got < want {
            let r = libc::read(fd, dst.add(got) as *mut c_void, want - got);
            if r < 0 {
                let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                if err == libc::EINTR {
                    continue;
                }
                break;
            }
            if r == 0 {
                break;
            }
            got += r as usize;
        }
        libc::close(fd);
        (b as *mut usize).write_unaligned(got);
        *dst.add(got) = 0;
        b as c_long
    }
}

#[no_mangle]
pub extern "C" fn bytes_write_file(path: c_long, b: c_long) -> c_long {
    if !rt::maybe_ptr(path as i64) {
        return -1;
    }
    let d = unsafe {
        match view_slice(b) {
            Some(s) => s,
            None => return -1,
        }
    };
    unsafe {
        let fd = libc::open(
            path as *const c_char,
            libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_CLOEXEC,
            0o644 as libc::c_uint,
        );
        if fd < 0 {
            return -1;
        }
        let mut put: usize = 0;
        while put < d.len() {
            let w = libc::write(fd, d.as_ptr().add(put) as *const c_void, d.len() - put);
            if w < 0 {
                let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                if err == libc::EINTR {
                    continue;
                }
                libc::close(fd);
                return -1;
            }
            if w == 0 {
                libc::close(fd);
                return -1;
            }
            put += w as usize;
        }
        libc::close(fd);
        d.len() as c_long
    }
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
