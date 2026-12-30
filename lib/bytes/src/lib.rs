//! core-bytes: length-prefixed, binary-safe buffers.
//!
//! Layout matches `LlmBytes` in `src/runtime/common.h`:
//! `[len: usize][data: [u8; len]][0u8]` allocated with `RT_TYPE_BYTES`.

use llm_rt_sys as rt;

mod dict;
mod env_ops;
mod str_eq;
mod str_ops;
pub use dict::*;
pub use env_ops::*;
pub use str_eq::*;
pub use str_ops::*;

#[cfg(test)]
extern crate llm_memory;
use memchr::memmem;
use std::ffi::{c_char, c_int, c_long, c_void, OsStr};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// Allocates a `Bytes` buffer with capacity `cap`, lets `fill` write into it and
/// return the actual byte length (clamped to `cap`), or drops it and returns null
/// if `fill` returns `None`.
pub fn new_bytes_with<F: FnOnce(&mut [u8]) -> Option<usize>>(cap: usize, fill: F) -> *mut c_void {
    rt::new_bytes_with(cap, fill)
}

#[inline]
fn with_bytes_only<R>(v: c_long, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
    if !rt::is_bytes(v as i64) {
        return None;
    }
    rt::with_arg_bytes(v as i64, f)
}

#[no_mangle]
pub extern "C" fn llm_bytes_new(len: usize) -> *mut c_void {
    rt::alloc_bytes(len)
}

#[no_mangle]
pub extern "C" fn llm_bytes_from(data: *const c_void, len: usize) -> *mut c_void {
    if len == 0 {
        return llm_bytes_new(0);
    }
    if data.is_null() {
        return std::ptr::null_mut();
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
    if data.is_null() || len.is_null() {
        return 0;
    }
    let Some((ptr, n)) = rt::with_arg_bytes(v as i64, |slice| (slice.as_ptr(), slice.len())) else {
        return 0;
    };
    // SAFETY: caller provides writable out-pointers `data`, `len` and keeps `v` live.
    unsafe {
        *data = ptr;
        *len = n;
    }
    1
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
/// impossible lengths, invalid '=' padding, and non-canonical trailing bits.
/// Padding is optional, but when present total length must be a multiple of 4
/// with at most two trailing '=' characters.
pub fn decode_b64_strict(mut inp: &[u8], url: bool) -> Option<Vec<u8>> {
    let orig_len = inp.len();
    let mut pad = 0usize;
    while let Some(&b'=') = inp.last() {
        pad += 1;
        if pad > 2 {
            return None;
        }
        inp = &inp[..inp.len() - 1];
    }
    if pad > 0 && orig_len % 4 != 0 {
        return None;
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
    rt::new_bytes(&decoded) as *mut c_void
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
    rt::with_arg_bytes(s as i64, |slice| rt::new_bytes(slice) as c_long)
        .unwrap_or_else(|| llm_bytes_new(0) as c_long)
}

#[no_mangle]
pub extern "C" fn bytes_to_str(b: c_long) -> c_long {
    with_bytes_only(b, |data| {
        if memchr::memchr(0, data).is_some() {
            0
        } else {
            rt::new_string_bytes(data) as c_long
        }
    })
    .unwrap_or(0)
}

#[no_mangle]
pub extern "C" fn bytes_len(b: c_long) -> c_long {
    rt::with_arg_bytes(b as i64, |s| s.len() as c_long).unwrap_or(0)
}

#[no_mangle]
pub extern "C" fn bytes_at(b: c_long, idx: c_long) -> c_long {
    if idx < 0 {
        return -1;
    }
    with_bytes_only(b, |s| s.get(idx as usize).map(|&byte| byte as c_long).unwrap_or(-1))
        .unwrap_or(-1)
}

#[no_mangle]
pub extern "C" fn bytes_slice(b: c_long, off: c_long, len: c_long) -> c_long {
    if off < 0 || len < 0 {
        return 0;
    }
    let o = off as usize;
    let n = len as usize;
    let Some(end) = o.checked_add(n) else {
        return 0;
    };
    with_bytes_only(b, |data| {
        data.get(o..end).map(|sub| rt::new_bytes(sub) as c_long).unwrap_or(0)
    })
    .unwrap_or(0)
}

#[no_mangle]
pub extern "C" fn bytes_concat(a: c_long, b: c_long) -> c_long {
    rt::with_arg_bytes(a as i64, |da| {
        rt::with_arg_bytes(b as i64, |db| {
            let total = da.len().checked_add(db.len())?;
            Some(new_bytes_with(total, |dst| {
                dst[..da.len()].copy_from_slice(da);
                dst[da.len()..].copy_from_slice(db);
                Some(total)
            }) as c_long)
        })
        .flatten()
    })
    .flatten()
    .unwrap_or(0)
}

#[no_mangle]
pub extern "C" fn bytes_find(hay: c_long, needle: c_long) -> c_long {
    rt::with_arg_bytes(hay as i64, |h| {
        rt::with_arg_bytes(needle as i64, |n| {
            if n.is_empty() {
                0
            } else {
                memmem::find(h, n).map(|i| i as c_long).unwrap_or(-1)
            }
        })
    })
    .flatten()
    .unwrap_or(-1)
}

#[no_mangle]
pub extern "C" fn bytes_rfind(hay: c_long, needle: c_long) -> c_long {
    rt::with_arg_bytes(hay as i64, |h| {
        rt::with_arg_bytes(needle as i64, |n| {
            if n.len() > h.len() {
                -1
            } else if n.is_empty() {
                h.len() as c_long
            } else {
                memmem::rfind(h, n).map(|i| i as c_long).unwrap_or(-1)
            }
        })
    })
    .flatten()
    .unwrap_or(-1)
}

#[no_mangle]
pub extern "C" fn llm_bytes_eq(a: c_long, b: c_long) -> c_long {
    if a == b {
        return 1;
    }
    if a == 0 || b == 0 {
        return 0;
    }
    bytes_eq(a, b)
}

#[no_mangle]
pub extern "C" fn bytes_cmp(a: c_long, b: c_long) -> c_long {
    rt::guard("bytes_cmp", 0, || {
        let res = with_bytes_only(a, |da| {
            with_bytes_only(b, |db| match da.cmp(db) {
                std::cmp::Ordering::Less => -1i64,
                std::cmp::Ordering::Equal => 0i64,
                std::cmp::Ordering::Greater => 1i64,
            })
        })
        .flatten();
        match res {
            Some(v) => {
                rt::clear_error();
                v
            }
            None => {
                rt::set_error(400, "bytes cmp: invalid bytes argument");
                0
            }
        }
    }) as c_long
}

#[no_mangle]
pub extern "C" fn bytes_eq(a: c_long, b: c_long) -> c_long {
    rt::with_arg_bytes(a as i64, |da| {
        rt::with_arg_bytes(b as i64, |db| c_long::from(ct_eq(da, db)))
    })
    .flatten()
    .unwrap_or(0)
}

#[no_mangle]
pub extern "C" fn bytes_b64url(b: c_long) -> c_long {
    rt::with_arg_bytes(b as i64, |d| encode_b64_string(d, true) as c_long)
        .unwrap_or_else(|| rt::empty_string() as c_long)
}

#[no_mangle]
pub extern "C" fn bytes_b64(b: c_long) -> c_long {
    rt::with_arg_bytes(b as i64, |d| encode_b64_string(d, false) as c_long)
        .unwrap_or_else(|| rt::empty_string() as c_long)
}

#[no_mangle]
pub extern "C" fn bytes_from_b64url(s: c_long) -> c_long {
    rt::with_arg_cstr_bytes(s as i64, |bytes| {
        decode_b64_strict(bytes, true).map(|decoded| rt::new_bytes(&decoded) as c_long)
    })
    .flatten()
    .unwrap_or(0)
}

#[no_mangle]
pub extern "C" fn bytes_from_b64(s: c_long) -> c_long {
    rt::with_arg_cstr_bytes(s as i64, |bytes| {
        decode_b64_strict(bytes, false).map(|decoded| rt::new_bytes(&decoded) as c_long)
    })
    .flatten()
    .unwrap_or(0)
}

#[no_mangle]
pub extern "C" fn bytes_hex(b: c_long) -> c_long {
    rt::with_arg_bytes(b as i64, |d| {
        let Some(out_len) = d.len().checked_mul(2) else {
            return 0;
        };
        let mut buf = Vec::with_capacity(out_len);
        for &byte in d {
            buf.push(HEX[(byte >> 4) as usize]);
            buf.push(HEX[(byte & 0x0f) as usize]);
        }
        rt::new_string_bytes(&buf) as c_long
    })
    .unwrap_or_else(|| rt::empty_string() as c_long)
}

#[no_mangle]
pub extern "C" fn bytes_from_hex(s: c_long) -> c_long {
    rt::with_arg_cstr_bytes(s as i64, |slice| {
        decode_hex(slice).map(|decoded| rt::new_bytes(&decoded) as c_long)
    })
    .flatten()
    .unwrap_or(0)
}

/// Reads a whole file, refusing anything larger than `max_len` (0 = 64 MiB).
#[no_mangle]
pub extern "C" fn bytes_read_file(path: c_long, max_len: c_long) -> c_long {
    rt::with_arg_cstr_bytes(path as i64, |path_bytes| {
        let cap: usize = if max_len > 0 {
            (max_len as u64).min(usize::MAX as u64) as usize
        } else {
            64 << 20
        };
        let Ok(mut file) = File::open(Path::new(OsStr::from_bytes(path_bytes))) else {
            return 0;
        };
        let Ok(meta) = file.metadata() else {
            return 0;
        };
        if !meta.is_file() || meta.len() > cap as u64 {
            return 0;
        }
        let mut buf = Vec::with_capacity((meta.len() as usize).min(cap));
        let mut chunk = [0u8; 8192];
        loop {
            match file.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if buf.len().saturating_add(n) > cap {
                        return 0;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return 0,
            }
        }
        rt::new_bytes(&buf) as c_long
    })
    .unwrap_or(0)
}

#[no_mangle]
pub extern "C" fn bytes_write_file(path: c_long, b: c_long) -> c_long {
    rt::with_arg_cstr_bytes(path as i64, |path_bytes| {
        rt::with_arg_bytes(b as i64, |d| {
            let Ok(mut file) = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .custom_flags(libc::O_NOFOLLOW)
                .mode(0o644)
                .open(Path::new(OsStr::from_bytes(path_bytes)))
            else {
                return -1;
            };
            if file.write_all(d).is_err() {
                return -1;
            }
            d.len() as c_long
        })
    })
    .flatten()
    .unwrap_or(-1)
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
        // #62: reject invalid '=' padding lengths and excess '=' characters
        assert!(decode_b64_strict(b"===", false).is_none());
        assert!(decode_b64_strict(b"====", false).is_none());
        assert!(decode_b64_strict(b"Zm9v=", false).is_none());
        assert!(decode_b64_strict(b"Zg==========", false).is_none());
        assert!(decode_b64_strict(b"Zg=", false).is_none());
        assert_eq!(decode_b64_strict(b"Zg", false).as_deref(), Some(b"f".as_slice()));
        assert_eq!(decode_b64_strict(b"Zm8", false).as_deref(), Some(b"fo".as_slice()));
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

    #[test]
    fn bytes_from_null_with_nonzero_len_returns_null() {
        assert!(llm_bytes_from(std::ptr::null(), 64).is_null());
        let empty = llm_bytes_from(std::ptr::null(), 0);
        assert!(!empty.is_null());
        rt::drop_value(empty as i64);
    }
}
