use llm_rt_sys as rt;
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, OnceLock};

use crate::{crc32c, find_backend, PutSource, StoreBackend, StoreError};

struct LlmStore {
    backend: Arc<dyn StoreBackend>,
}

fn store_type() -> &'static rt::HandleType<LlmStore> {
    static TYPE: OnceLock<rt::HandleType<LlmStore>> = OnceLock::new();
    TYPE.get_or_init(|| rt::HandleType::register("store.handle"))
}

/// A reader pins one version of one object: every read checks the
/// generation captured when the reader was opened.
struct StoreReader {
    backend: Arc<dyn StoreBackend>,
    key: String,
    generation: String,
    size: i64,
    pos: AtomicI64,
    chunk: i64,
}

fn reader_type() -> &'static rt::HandleType<StoreReader> {
    static TYPE: OnceLock<rt::HandleType<StoreReader>> = OnceLock::new();
    TYPE.get_or_init(|| rt::HandleType::register("store.reader"))
}

/// Keys: 1..1024 bytes of UTF-8, '/'-separated, no empty, "." or ".."
/// segments, no leading '/', no control characters or backslashes, and no
/// segment starting with ".llm-" (reserved by the file backend).
pub(crate) fn validate_key(key: Option<&str>, what: &str) -> Result<(), String> {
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

pub(crate) fn str_arg(v: i64) -> Option<String> {
    rt::arg_cstr_string(v)
}

fn key_ok(key: Option<String>, what: &str) -> Option<String> {
    if let Err(msg) = validate_key(key.as_deref(), what) {
        rt::set_error(400, &msg);
        return None;
    }
    key
}

fn get_backend(h: i64) -> Option<Arc<dyn StoreBackend>> {
    // A 0 handle from a failed open: keep open's error (the root cause).
    if h == 0 && rt::error_code() != 0 {
        return None;
    }
    match store_type().with_ref(h, |s| s.backend.clone()) {
        Some(b) => Some(b),
        None => {
            rt::set_error(400, "store: not an open store");
            None
        }
    }
}

fn with_reader<R>(h: i64, f: impl FnOnce(&StoreReader) -> R) -> Option<R> {
    if h == 0 && rt::error_code() != 0 {
        return None;
    }
    match reader_type().with_ref(h, f) {
        Some(r) => Some(r),
        None => {
            rt::set_error(400, "store: not an open reader");
            None
        }
    }
}

fn report_err(e: StoreError) {
    rt::set_error(e.code, &e.msg);
}

pub(crate) fn open_url_str(url: &str) -> i64 {
    let ty = store_type();
    let Some((scheme, loc)) = url.split_once("://") else {
        rt::set_error(
            400,
            "store: expected a URL like file:///path or gs://bucket/prefix",
        );
        return 0;
    };
    let Some(open) = find_backend(scheme) else {
        rt::set_error(
            501,
            &format!(
                "store: no backend for scheme '{}' (gs:// needs I store_gcs ...)",
                scheme
            ),
        );
        return 0;
    };
    match open(loc) {
        Ok(backend) => {
            let h = ty.wrap(LlmStore { backend });
            rt::clear_error();
            h
        }
        Err(e) => {
            report_err(e);
            0
        }
    }
}

#[no_mangle]
pub extern "C" fn store_open(url_ptr: i64) -> i64 {
    rt::guard("store_open", 0, || {
        let Some(url) = str_arg(url_ptr) else {
            rt::set_error(
                400,
                "store: expected a URL like file:///path or gs://bucket/prefix",
            );
            return 0;
        };
        open_url_str(&url)
    })
}

fn crc_file(file: File) -> io::Result<u32> {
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

const DEFAULT_CTYPE: &str = "application/octet-stream";

fn ctype_arg(v: i64) -> String {
    match str_arg(v) {
        Some(s) if !s.is_empty() => s,
        _ => DEFAULT_CTYPE.to_string(),
    }
}

fn validate_ctype(c: &str) -> Result<(), &'static str> {
    let bytes = c.as_bytes();
    for &b in bytes {
        if b < 0x20 || b == 0x7f {
            return Err("store: content type contains control characters");
        }
    }
    if bytes.len() > 255 {
        return Err("store: content type longer than 255 bytes");
    }
    Ok(())
}

fn ctype_ok(c: &str) -> bool {
    match validate_ctype(c) {
        Ok(()) => true,
        Err(msg) => {
            rt::set_error(400, msg);
            false
        }
    }
}

#[no_mangle]
pub extern "C" fn store_put_file(st: i64, key_ptr: i64, spool: i64, ctype_ptr: i64) -> i64 {
    rt::guard("store_put_file", 0, || {
        let Some(backend) = get_backend(st) else {
            return 0;
        };
        let Some(key) = key_ok(str_arg(key_ptr), "key") else {
            return 0;
        };
        let ctype = ctype_arg(ctype_ptr);
        if !ctype_ok(&ctype) {
            return 0;
        }
        if !llm_spool::is_spool(spool) {
            rt::set_error(
                400,
                "store put_file: not a spool handle (or its file was already stored)",
            );
            return 0;
        }
        let Ok(file) = llm_spool::try_clone_file(spool) else {
            rt::set_error(
                400,
                "store put_file: not a spool handle (or its file was already stored)",
            );
            return 0;
        };
        let crc = match rt::blocking(move || crc_file(file)) {
            Ok(c) => c,
            Err(err) => {
                rt::set_error(
                    500,
                    &format!("store put_file: cannot read spool file: {}", err),
                );
                return 0;
            }
        };
        match backend.put(&key, PutSource::Spool(spool), &ctype, crc) {
            Ok(()) => {
                rt::clear_error();
                1
            }
            Err(e) => {
                report_err(e);
                0
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn store_put_bytes(st: i64, key_ptr: i64, data: i64, ctype_ptr: i64) -> i64 {
    rt::guard("store_put_bytes", 0, || {
        let Some(backend) = get_backend(st) else {
            return 0;
        };
        let Some(key) = key_ok(str_arg(key_ptr), "key") else {
            return 0;
        };
        let ctype = ctype_arg(ctype_ptr);
        if !ctype_ok(&ctype) {
            return 0;
        }
        let Some(bytes) = rt::arg_bytes_vec(data) else {
            rt::set_error(400, "store put_bytes: data must be a string or Bytes");
            return 0;
        };
        let crc = crc32c::crc32c(0, &bytes);
        match backend.put(&key, PutSource::Bytes(&bytes), &ctype, crc) {
            Ok(()) => {
                rt::clear_error();
                1
            }
            Err(e) => {
                report_err(e);
                0
            }
        }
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
        let Some(backend) = get_backend(st) else {
            return 0;
        };
        let Some(key) = key_ok(str_arg(key_ptr), "key") else {
            return 0;
        };
        match backend.get(&key, 0, -1, max_download(max), None) {
            Ok(bytes) => rt::new_bytes(&bytes),
            Err(e) => {
                report_err(e);
                0
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn store_get_range(st: i64, key_ptr: i64, offset: i64, len: i64) -> i64 {
    rt::guard("store_get_range", 0, || {
        let Some(backend) = get_backend(st) else {
            return 0;
        };
        let Some(key) = key_ok(str_arg(key_ptr), "key") else {
            return 0;
        };
        if offset < 0 || len <= 0 {
            rt::set_error(400, "store get_range: offset must be >= 0 and len > 0");
            return 0;
        }
        match backend.get(&key, offset, len, max_download(len), None) {
            Ok(bytes) => rt::new_bytes(&bytes),
            Err(e) => {
                report_err(e);
                0
            }
        }
    })
}

fn gen_arg(v: i64) -> Option<String> {
    str_arg(v).filter(|s| !s.is_empty())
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
        let Some(backend) = get_backend(st) else {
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
        let gen = gen_arg(gen_ptr);
        match backend.get(&key, offset, len, max_download(len), gen.as_deref()) {
            Ok(bytes) => rt::new_bytes(&bytes),
            Err(e) => {
                report_err(e);
                0
            }
        }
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
        let Some(backend) = get_backend(st) else {
            return 0;
        };
        let Some(key) = key_ok(str_arg(key_ptr), "key") else {
            return 0;
        };
        let meta_str = match backend.stat(&key) {
            Ok(s) => s,
            Err(e) => {
                report_err(e);
                return 0;
            }
        };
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
                    key
                ),
            );
            return 0;
        };
        let reader = StoreReader {
            backend,
            key,
            generation: gen,
            size,
            pos: AtomicI64::new(0),
            chunk: read_chunk_size(),
        };
        reader_type().wrap(reader)
    })
}

#[no_mangle]
pub extern "C" fn store_next_chunk(h: i64) -> i64 {
    rt::guard("store_next_chunk", 0, || {
        with_reader(h, |r| {
            let pos = r.pos.load(Ordering::Relaxed);
            if pos >= r.size {
                return llm_bytes::llm_bytes_new(0) as i64;
            }
            let want = (r.size - pos).min(r.chunk);
            let bytes = match r
                .backend
                .get(&r.key, pos, want, max_download(want), Some(&r.generation))
            {
                Ok(b) => b,
                Err(e) => {
                    report_err(e);
                    return 0;
                }
            };
            if bytes.len() as i64 != want {
                rt::set_error(
                    502,
                    &format!(
                        "store reader: short read of '{}' at {} ({} of {} bytes)",
                        r.key,
                        pos,
                        bytes.len(),
                        want
                    ),
                );
                return 0;
            }
            r.pos.store(pos + want, Ordering::Relaxed);
            rt::new_bytes(&bytes)
        })
        .unwrap_or(0)
    })
}

#[no_mangle]
pub extern "C" fn store_read_at(h: i64, offset: i64, len: i64) -> i64 {
    rt::guard("store_read_at", 0, || {
        with_reader(h, |r| {
            if offset < 0 || len <= 0 {
                rt::set_error(400, "store read_at: offset must be >= 0 and len > 0");
                return 0;
            }
            match r
                .backend
                .get(&r.key, offset, len, max_download(len), Some(&r.generation))
            {
                Ok(b) => rt::new_bytes(&b),
                Err(e) => {
                    report_err(e);
                    0
                }
            }
        })
        .unwrap_or(0)
    })
}

#[no_mangle]
pub extern "C" fn store_read_tail(h: i64, n: i64) -> i64 {
    rt::guard("store_read_tail", 0, || {
        with_reader(h, |r| {
            if n <= 0 {
                rt::set_error(400, "store read_tail: n must be > 0");
                return 0;
            }
            match r
                .backend
                .get(&r.key, -1, n, max_download(n), Some(&r.generation))
            {
                Ok(b) => rt::new_bytes(&b),
                Err(e) => {
                    report_err(e);
                    0
                }
            }
        })
        .unwrap_or(0)
    })
}

#[no_mangle]
pub extern "C" fn store_reader_size(h: i64) -> i64 {
    rt::guard("store_reader_size", -1, || {
        with_reader(h, |r| r.size).unwrap_or(-1)
    })
}

#[no_mangle]
pub extern "C" fn store_reader_generation(h: i64) -> i64 {
    rt::guard("store_reader_generation", 0, || {
        with_reader(h, |r| rt::new_string(&r.generation)).unwrap_or(0)
    })
}

#[no_mangle]
pub extern "C" fn store_get_file(st: i64, key_ptr: i64) -> i64 {
    rt::guard("store_get_file", 0, || {
        let Some(backend) = get_backend(st) else {
            return 0;
        };
        let Some(key) = key_ok(str_arg(key_ptr), "key") else {
            return 0;
        };
        let bytes = match backend.get(&key, 0, -1, max_download(0), None) {
            Ok(b) => b,
            Err(e) => {
                report_err(e);
                return 0;
            }
        };
        let h = llm_spool::create();
        if h == 0 {
            return 0;
        }
        let h_guard = rt::RtVal::from_raw(h);
        if !llm_spool::write_bytes(h_guard.raw(), &bytes) {
            return 0;
        }
        h_guard.into_raw()
    })
}

#[no_mangle]
pub extern "C" fn store_stat(st: i64, key_ptr: i64) -> i64 {
    rt::guard("store_stat", 0, || {
        let Some(backend) = get_backend(st) else {
            return 0;
        };
        let Some(key) = key_ok(str_arg(key_ptr), "key") else {
            return 0;
        };
        match backend.stat(&key) {
            Ok(s) => rt::new_string(&s),
            Err(e) => {
                report_err(e);
                0
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn store_list(st: i64, prefix_ptr: i64, token_ptr: i64) -> i64 {
    rt::guard("store_list", 0, || {
        let Some(backend) = get_backend(st) else {
            return 0;
        };
        let prefix = str_arg(prefix_ptr).unwrap_or_default();
        let token = str_arg(token_ptr).unwrap_or_default();
        if !prefix.is_empty() {
            let bytes = prefix.as_bytes();
            if bytes.iter().any(|&b| b < 0x20 || b == b'\\') {
                rt::set_error(400, "store list: bad prefix");
                return 0;
            }
            if bytes.windows(2).any(|w| w == b"..") {
                rt::set_error(400, "store list: prefix must not contain '..'");
                return 0;
            }
        }
        let max = std::env::var("LLM_STORE_LIST_PAGE")
            .ok()
            .and_then(|v| v.parse::<i64>().ok())
            .filter(|&n| n > 0 && n < 1000)
            .unwrap_or(1000);
        match backend.list(&prefix, &token, max) {
            Ok(s) => rt::new_string(&s),
            Err(e) => {
                report_err(e);
                0
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn store_delete(st: i64, key_ptr: i64) -> i64 {
    rt::guard("store_delete", 0, || {
        let Some(backend) = get_backend(st) else {
            return 0;
        };
        let Some(key) = key_ok(str_arg(key_ptr), "key") else {
            return 0;
        };
        match backend.delete(&key) {
            Ok(()) => {
                rt::clear_error();
                1
            }
            Err(e) => {
                report_err(e);
                0
            }
        }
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
        let Some(backend) = get_backend(st) else {
            return 0;
        };
        let Some(key) = key_ok(str_arg(key_ptr), "key") else {
            return 0;
        };
        let Some(method) = str_arg(method_ptr) else {
            rt::set_error(400, "store signed_url: method must be GET, PUT or HEAD");
            return 0;
        };
        if !matches!(method.as_str(), "GET" | "PUT" | "HEAD") {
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
        match backend.signed_url(&key, &method, expires_s) {
            Ok(url) => rt::new_string(&url),
            Err(e) => {
                report_err(e);
                0
            }
        }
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
    fn content_type_validation_and_file_backend() {
        assert!(validate_ctype("application/pdf").is_ok());
        assert!(validate_ctype("text/plain\r\nX-Injected: 1").is_err());
        assert!(validate_ctype(&"a".repeat(256)).is_err());
        assert!(find_backend("file").is_some());
    }
}
