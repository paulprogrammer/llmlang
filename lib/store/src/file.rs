//! store file backend: `file:///abs/dir`
//!
//! Objects are files under the base directory. Writes are atomic: content
//! goes to `.llm-tmp/<random>`, is fsynced on the blocking pool, then renamed
//! over the final path; a spool file on the same filesystem is renamed in
//! with no copy. Metadata (content type, size, CRC32C) lives in a sidecar
//! tree, `.llm-meta/<key>.json`. Every path is checked with `canonicalize`
//! (`realpath`) to stay inside the base directory, so a symlink planted in the
//! tree cannot make the store read or delete files elsewhere.

use crate::crc32c::crc32c_b64_string;
use crate::LlmStoreBackend;
use llm_rt_sys as rt;
use std::ffi::{c_char, c_int, c_long, c_void};
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, Write};
use std::mem::ManuallyDrop;
use std::os::fd::FromRawFd;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub struct FileStore {
    base: PathBuf,
}

fn errno_message(err: c_int) -> String {
    io::Error::from_raw_os_error(err)
        .to_string()
        .split(" (os error ")
        .next()
        .unwrap_or("unknown error")
        .to_string()
}

fn io_err_message(e: &io::Error) -> String {
    e.raw_os_error()
        .map(errno_message)
        .unwrap_or_else(|| e.to_string())
}

fn mkdir_mode(path: &Path, mode: u32) {
    let _ = DirBuilder::new().mode(mode).create(path);
}

fn mkdirs_for(path: &Path) -> io::Result<()> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    if parent.as_os_str().is_empty() {
        return Ok(());
    }
    DirBuilder::new().recursive(true).mode(0o750).create(parent)
}

/// The real path of `base/rel` must stay under `base`. For a path that does
/// not exist yet, its nearest existing parent is checked.
fn inside(base: &Path, path: &Path) -> bool {
    let mut probe = path;
    let real = loop {
        match fs::canonicalize(probe) {
            Ok(r) => break r,
            Err(_) => {
                let Some(parent) = probe.parent() else {
                    return false;
                };
                if parent == probe || parent.as_os_str().is_empty() {
                    return false;
                }
                probe = parent;
            }
        }
    };
    real.starts_with(base)
}

fn tmp_path(base: &Path) -> Option<PathBuf> {
    let mut r = [0u8; 12];
    if !rt::fill_random(&mut r) {
        return None;
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut name = String::with_capacity(24);
    for &b in &r {
        name.push(HEX[(b >> 4) as usize] as char);
        name.push(HEX[(b & 0x0f) as usize] as char);
    }
    Some(base.join(".llm-tmp").join(name))
}

fn create_tmp_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o640)
        .open(path)
}

fn write_all_and_fsync(mut file: File, data: &[u8]) -> io::Result<()> {
    file.write_all(data)?;
    file.sync_all()
}

fn copy_fd_and_fsync(mut dst: File, src_fd: c_int) -> io::Result<()> {
    // SAFETY: `src_fd` is borrowed from the caller's live spool handle for this
    // synchronous copy; `ManuallyDrop` ensures we do not close it.
    let src = ManuallyDrop::new(unsafe { File::from_raw_fd(src_fd) });
    let mut buf = [0u8; 65536];
    let mut off = 0u64;
    loop {
        match src.read_at(&mut buf, off) {
            Ok(0) => break,
            Ok(n) => {
                dst.write_all(&buf[..n])?;
                off += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    dst.sync_all()
}

/// Generation of a stored file. Writes are temp file + rename, so every write
/// yields a new inode and mtime; size guards against inode reuse within one
/// mtime tick.
fn generation_of(meta: &fs::Metadata) -> String {
    format!(
        "{}.{}{:09}.{}",
        meta.ino(),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.size()
    )
}

impl FileStore {
    fn open_path(location: &str) -> Result<FileStore, (i32, String)> {
        if !location.starts_with('/') {
            return Err((
                400,
                "store: file URLs need an absolute path (file:///dir)".to_string(),
            ));
        }
        let real = fs::canonicalize(location).map_err(|e| {
            let err = e.raw_os_error().unwrap_or(libc::ENOENT);
            (
                404,
                format!("store: directory {}: {}", location, errno_message(err)),
            )
        })?;
        let meta = fs::metadata(&real)
            .map_err(|_| (400, format!("store: {} is not a directory", location)))?;
        if !meta.is_dir() {
            return Err((400, format!("store: {} is not a directory", location)));
        }
        mkdir_mode(&real.join(".llm-tmp"), 0o700);
        mkdir_mode(&real.join(".llm-meta"), 0o750);
        Ok(FileStore { base: real })
    }

    fn obj_path(&self, key: &str) -> PathBuf {
        self.base.join(key)
    }

    fn meta_path(&self, key: &str) -> PathBuf {
        self.base.join(".llm-meta").join(format!("{}.json", key))
    }

    fn write_meta<R>(
        &self,
        key: &str,
        ctype: &str,
        size: i64,
        crc: u32,
        mut run_blocking: R,
    ) -> Result<(), ()>
    where
        R: FnMut(&mut dyn FnMut() -> io::Result<()>) -> io::Result<()>,
    {
        let mpath = self.meta_path(key);
        if mkdirs_for(&mpath).is_err() {
            return Err(());
        }
        let Some(tpath) = tmp_path(&self.base) else {
            return Err(());
        };
        let crc_b64 = crc32c_b64_string(crc);
        let bytes = serde_json::json!({
            "key": key,
            "size": size,
            "content_type": ctype,
            "crc32c": crc_b64,
        })
        .to_string()
        .into_bytes();
        let Ok(file) = create_tmp_file(&tpath) else {
            return Err(());
        };
        let mut slot = Some(file);
        let rc = run_blocking(&mut || write_all_and_fsync(slot.take().unwrap(), &bytes));
        if rc.is_err() || fs::rename(&tpath, &mpath).is_err() {
            let _ = fs::remove_file(&tpath);
            return Err(());
        }
        Ok(())
    }

    fn put_inner<R>(
        &self,
        key: &str,
        spool: c_long,
        data: &[u8],
        ctype: &str,
        crc: u32,
        mut run_blocking: R,
    ) -> Result<(), (i32, String)>
    where
        R: FnMut(&mut dyn FnMut() -> io::Result<()>) -> io::Result<()>,
    {
        let path = self.obj_path(key);
        if !inside(&self.base, &path) {
            return Err((
                403,
                format!("store: key '{}' resolves outside the store", key),
            ));
        }
        if let Err(e) = mkdirs_for(&path) {
            let err = e.raw_os_error().unwrap_or(0);
            let code = if err == libc::ENOTDIR { 409 } else { 500 };
            return Err((
                code,
                format!(
                    "store: cannot create directories for '{}': {}",
                    key,
                    errno_message(err)
                ),
            ));
        }
        if let Ok(m) = fs::metadata(&path) {
            if m.is_dir() {
                return Err((
                    409,
                    format!("store: key '{}' names a directory of other objects", key),
                ));
            }
        }
        let Some(tpath) = tmp_path(&self.base) else {
            return Err((500, "store: no randomness".to_string()));
        };

        let size: i64;
        if spool != 0 {
            size = llm_spool::llm_spool_size(spool) as i64;
            match llm_spool::rename_to(spool, &tpath) {
                Ok(()) => {
                    let rc = File::open(&tpath).and_then(|f| {
                        let mut slot = Some(f);
                        run_blocking(&mut || slot.take().unwrap().sync_all())
                    });
                    if rc.is_err() {
                        let _ = fs::remove_file(&tpath);
                        return Err((500, format!("store: fsync failed for '{}'", key)));
                    }
                }
                Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
                    let src_fd = llm_spool::llm_spool_fd(spool);
                    let rc = create_tmp_file(&tpath).and_then(|f| {
                        let mut slot = Some(f);
                        run_blocking(&mut || copy_fd_and_fsync(slot.take().unwrap(), src_fd))
                    });
                    if let Err(e) = rc {
                        let _ = fs::remove_file(&tpath);
                        let code = if e.raw_os_error() == Some(libc::ENOSPC) { 507 } else { 500 };
                        return Err((
                            code,
                            format!("store: cannot write '{}': {}", key, io_err_message(&e)),
                        ));
                    }
                }
                Err(e) => {
                    return Err((
                        500,
                        format!("store: cannot move spool file: {}", io_err_message(&e)),
                    ));
                }
            }
            let _ = fs::set_permissions(&tpath, Permissions::from_mode(0o640));
        } else {
            size = data.len() as i64;
            let file = create_tmp_file(&tpath).map_err(|e| {
                (
                    500,
                    format!("store: cannot create temp file: {}", io_err_message(&e)),
                )
            })?;
            let mut slot = Some(file);
            let rc = run_blocking(&mut || write_all_and_fsync(slot.take().unwrap(), data));
            if let Err(e) = rc {
                let _ = fs::remove_file(&tpath);
                let code = if e.raw_os_error() == Some(libc::ENOSPC) { 507 } else { 500 };
                return Err((
                    code,
                    format!("store: cannot write '{}': {}", key, io_err_message(&e)),
                ));
            }
        }

        if let Err(e) = fs::rename(&tpath, &path) {
            let _ = fs::remove_file(&tpath);
            return Err((
                500,
                format!("store: cannot commit '{}': {}", key, io_err_message(&e)),
            ));
        }
        if self.write_meta(key, ctype, size, crc, run_blocking).is_err() {
            return Err((
                500,
                format!("store: stored '{}' but could not write its metadata", key),
            ));
        }
        Ok(())
    }

    fn get_open(
        &self,
        key: &str,
        offset: i64,
        len: i64,
        max: i64,
        generation: Option<&str>,
    ) -> Result<(File, u64, usize), (i32, String)> {
        let path = self.obj_path(key);
        if !inside(&self.base, &path) {
            return Err((
                403,
                format!("store: key '{}' resolves outside the store", key),
            ));
        }
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
            .map_err(|_| (404, format!("store: no object '{}'", key)))?;
        let meta = file
            .metadata()
            .map_err(|_| (404, format!("store: no object '{}'", key)))?;
        if !meta.file_type().is_file() {
            return Err((404, format!("store: no object '{}'", key)));
        }
        if let Some(expected) = generation {
            if !expected.is_empty() {
                let gen = generation_of(&meta);
                if gen != expected {
                    return Err((
                        412,
                        format!(
                            "store: object '{}' changed (generation {}, expected {})",
                            key, gen, expected
                        ),
                    ));
                }
            }
        }
        let file_size = meta.size() as i64;
        let (mut off, mut req_len) = (offset, len);
        if off == -1 {
            off = if req_len >= file_size {
                0
            } else {
                file_size - req_len
            };
            req_len = file_size - off;
        }
        if off > file_size {
            off = file_size;
        }
        let mut want = if req_len < 0 {
            file_size - off
        } else {
            req_len
        };
        if off.saturating_add(want) > file_size {
            want = file_size - off;
        }
        if want > max {
            return Err((
                413,
                format!("store: object '{}' is {} bytes, limit {}", key, want, max),
            ));
        }
        Ok((file, off.max(0) as u64, want.max(0) as usize))
    }

    fn read_range_bytes(
        &self,
        key: &str,
        offset: i64,
        len: i64,
        max: i64,
        generation: Option<&str>,
    ) -> Result<Vec<u8>, (i32, String)> {
        let (file, off, want) = self.get_open(key, offset, len, max, generation)?;
        let mut out = vec![0u8; want];
        let mut got = 0usize;
        while got < want {
            match file.read_at(&mut out[got..], off + got as u64) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        out.truncate(got);
        Ok(out)
    }

    fn stat_json(&self, key: &str) -> Result<String, (i32, String)> {
        let path = self.obj_path(key);
        if !inside(&self.base, &path) {
            return Err((404, format!("store: no object '{}'", key)));
        }
        let meta = fs::symlink_metadata(&path)
            .map_err(|_| (404, format!("store: no object '{}'", key)))?;
        if !meta.file_type().is_file() {
            return Err((404, format!("store: no object '{}'", key)));
        }
        let gen = generation_of(&meta);
        let mpath = self.meta_path(key);
        if let Ok(raw) = fs::read_to_string(&mpath) {
            if let Ok(serde_json::Value::Object(mut obj)) = serde_json::from_str(&raw) {
                obj.insert("generation".to_string(), serde_json::Value::String(gen));
                return Ok(serde_json::Value::Object(obj).to_string());
            }
        }
        // An object placed by hand, without metadata.
        Ok(serde_json::json!({
            "generation": gen,
            "key": key,
            "size": meta.size() as i64,
            "content_type": "application/octet-stream",
            "crc32c": "",
        })
        .to_string())
    }

    fn list_json(&self, prefix: &str, token: &str, max: i64) -> String {
        let mut entries: Vec<(String, i64)> = Vec::new();
        walk_dir(&self.base, "", &mut entries);
        entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));

        let mut items = Vec::new();
        let mut last: Option<&str> = None;
        let mut more = false;
        for (k, sz) in &entries {
            if !k.starts_with(prefix) {
                continue;
            }
            if !token.is_empty() && k.as_bytes() <= token.as_bytes() {
                continue;
            }
            if items.len() as i64 == max {
                more = true;
                break;
            }
            items.push(serde_json::json!({
                "key": k,
                "size": *sz,
            }));
            last = Some(k.as_str());
        }
        let next = if more { last.unwrap_or("") } else { "" };
        serde_json::json!({
            "items": items,
            "next_page_token": next,
        })
        .to_string()
    }

    fn del_key(&self, key: &str) -> Result<(), (i32, String)> {
        let path = self.obj_path(key);
        if !inside(&self.base, &path) {
            return Err((404, format!("store: no object '{}'", key)));
        }
        let meta = fs::symlink_metadata(&path)
            .map_err(|_| (404, format!("store: no object '{}'", key)))?;
        if !meta.file_type().is_file() {
            return Err((404, format!("store: no object '{}'", key)));
        }
        if let Err(e) = fs::remove_file(&path) {
            return Err((
                500,
                format!("store: cannot delete '{}': {}", key, io_err_message(&e)),
            ));
        }
        let _ = fs::remove_file(self.meta_path(key));
        Ok(())
    }
}

fn walk_dir(base: &Path, rel: &str, out: &mut Vec<(String, i64)>) {
    let dir = if rel.is_empty() {
        base.to_path_buf()
    } else {
        base.join(rel)
    };
    let Ok(rd) = fs::read_dir(&dir) else {
        return;
    };
    for entry in rd.flatten() {
        let fname = entry.file_name();
        let Some(name) = fname.to_str() else {
            continue;
        };
        if rel.is_empty() && name.starts_with(".llm-") {
            continue;
        }
        let child = if rel.is_empty() {
            name.to_string()
        } else {
            format!("{}/{}", rel, name)
        };
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        let ft = meta.file_type();
        if ft.is_dir() {
            walk_dir(base, &child, out);
        } else if ft.is_file() {
            out.push((child, meta.len() as i64));
        }
    }
}

// ------------------------------------------------------------ C backend vtable

#[inline]
unsafe fn cstr<'a>(p: *const c_char) -> &'a str {
    rt::cstr_str(p).unwrap_or("")
}

extern "C" fn fstore_open(location: *const c_char) -> *mut c_void {
    rt::guard("store_file open", 0, || {
        // SAFETY: `location` is a C string provided by the backend caller.
        let loc = unsafe { cstr(location) };
        match FileStore::open_path(loc) {
            Ok(fs) => Box::into_raw(Box::new(fs)) as i64,
            Err((code, msg)) => {
                rt::set_error(code, &msg);
                0
            }
        }
    }) as *mut c_void
}

extern "C" fn fstore_close(ctx: *mut c_void) {
    if !ctx.is_null() {
        // SAFETY: `ctx` was allocated by `fstore_open` via `Box::into_raw`.
        let _ = std::panic::catch_unwind(|| drop(unsafe { Box::from_raw(ctx as *mut FileStore) }));
    }
}

extern "C" fn fstore_put(
    ctx: *mut c_void,
    key: *const c_char,
    spool: c_long,
    data: *const u8,
    len: usize,
    ctype: *const c_char,
    crc: u32,
) -> c_int {
    rt::guard("store_file put", -1, || {
        // SAFETY: `ctx`, `key`, `ctype`, and `data[..len]` are valid for this FFI call.
        let (fs, key_s, ctype_s, slice) = unsafe {
            let slice = if len == 0 || data.is_null() {
                &[]
            } else {
                std::slice::from_raw_parts(data, len)
            };
            (&*(ctx as *const FileStore), cstr(key), cstr(ctype), slice)
        };
        match fs.put_inner(key_s, spool, slice, ctype_s, crc, |job| rt::blocking(job)) {
            Ok(()) => 0,
            Err((code, msg)) => {
                rt::set_error(code, &msg);
                -1
            }
        }
    }) as c_int
}

extern "C" fn fstore_get(
    ctx: *mut c_void,
    key: *const c_char,
    offset: c_long,
    len: c_long,
    max: c_long,
    generation: *const c_char,
) -> c_long {
    rt::guard("store_file get", 0, || {
        // SAFETY: `ctx`, `key`, and optional `generation` are valid for this FFI call.
        let (fs, key_s, gen) = unsafe {
            let gen = if generation.is_null() { None } else { Some(cstr(generation)) };
            (&*(ctx as *const FileStore), cstr(key), gen)
        };
        match fs.read_range_bytes(key_s, offset as i64, len as i64, max as i64, gen) {
            Ok(bytes) => rt::new_bytes(&bytes),
            Err((code, msg)) => {
                rt::set_error(code, &msg);
                0
            }
        }
    }) as c_long
}

extern "C" fn fstore_stat(ctx: *mut c_void, key: *const c_char) -> c_long {
    rt::guard("store_file stat", 0, || {
        // SAFETY: `ctx` and `key` are valid for this FFI call.
        let (fs, key_s) = unsafe { (&*(ctx as *const FileStore), cstr(key)) };
        match fs.stat_json(key_s) {
            Ok(s) => rt::new_string(&s),
            Err((code, msg)) => {
                rt::set_error(code, &msg);
                0
            }
        }
    }) as c_long
}

extern "C" fn fstore_list(
    ctx: *mut c_void,
    prefix: *const c_char,
    token: *const c_char,
    max: c_long,
) -> c_long {
    rt::guard("store_file list", 0, || {
        // SAFETY: `ctx`, `prefix`, and `token` are valid for this FFI call.
        let (fs, pref_s, tok_s) =
            unsafe { (&*(ctx as *const FileStore), cstr(prefix), cstr(token)) };
        let json = fs.list_json(pref_s, tok_s, max as i64);
        rt::new_string(&json)
    }) as c_long
}

extern "C" fn fstore_del(ctx: *mut c_void, key: *const c_char) -> c_int {
    rt::guard("store_file del", -1, || {
        // SAFETY: `ctx` and `key` are valid for this FFI call.
        let (fs, key_s) = unsafe { (&*(ctx as *const FileStore), cstr(key)) };
        match fs.del_key(key_s) {
            Ok(()) => 0,
            Err((code, msg)) => {
                rt::set_error(code, &msg);
                -1
            }
        }
    }) as c_int
}

struct SyncBackend(LlmStoreBackend);
// SAFETY: `FILE_BACKEND` contains only stateless function pointers and a static C string.
unsafe impl Sync for SyncBackend {}

static FILE_BACKEND: SyncBackend = SyncBackend(LlmStoreBackend {
    scheme: b"file\0".as_ptr() as *const c_char,
    open: fstore_open,
    close: fstore_close,
    put: fstore_put,
    get: fstore_get,
    stat: fstore_stat,
    list: fstore_list,
    del: fstore_del,
    signed_url: None,
});

pub fn file_backend() -> *const LlmStoreBackend {
    &FILE_BACKEND.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crc32c::crc32c;

    fn temp_store(tag: &str) -> (PathBuf, FileStore) {
        let mut r = [0u8; 8];
        assert!(rt::fill_random(&mut r));
        let hex: String = r.iter().map(|b| format!("{:02x}", b)).collect();
        let dir = std::env::temp_dir().join(format!("llm-store-file-test-{}-{}", tag, hex));
        fs::create_dir_all(&dir).unwrap();
        let store = FileStore::open_path(dir.to_str().unwrap()).unwrap();
        (dir, store)
    }

    #[test]
    fn roundtrip_generation_list_and_delete() {
        let (dir, store) = temp_store("roundtrip");
        let data = b"hello world 0123456789";
        let c = crc32c(0, data);
        store
            .put_inner("a/b.txt", 0, data, "text/plain", c, |job| job())
            .unwrap();
        store
            .put_inner("a/c.txt", 0, b"xyz", "text/plain", crc32c(0, b"xyz"), |job| job())
            .unwrap();
        store
            .put_inner("z.txt", 0, b"tail", "text/plain", crc32c(0, b"tail"), |job| job())
            .unwrap();

        let stat: serde_json::Value = serde_json::from_str(&store.stat_json("a/b.txt").unwrap()).unwrap();
        assert_eq!(stat["key"], "a/b.txt");
        assert_eq!(stat["size"], data.len() as i64);
        assert_eq!(stat["content_type"], "text/plain");
        assert_eq!(stat["crc32c"], crc32c_b64_string(c));
        let gen1 = stat["generation"].as_str().unwrap().to_string();
        assert!(!gen1.is_empty());

        // Range and suffix reads with matching generation.
        assert_eq!(store.read_range_bytes("a/b.txt", 6, 5, 1024, Some(&gen1)).unwrap(), b"world");
        assert_eq!(store.read_range_bytes("a/b.txt", -1, 4, 1024, Some(&gen1)).unwrap(), b"6789");

        // Overwrite changes generation -> 412 with old generation.
        store
            .put_inner("a/b.txt", 0, b"new", "text/plain", crc32c(0, b"new"), |job| job())
            .unwrap();
        let err = store.read_range_bytes("a/b.txt", 0, -1, 1024, Some(&gen1)).unwrap_err();
        assert_eq!(err.0, 412);

        // List with pagination & prefix.
        let p1: serde_json::Value = serde_json::from_str(&store.list_json("a/", "", 1)).unwrap();
        assert_eq!(p1["items"].as_array().unwrap().len(), 1);
        assert_eq!(p1["items"][0]["key"], "a/b.txt");
        let tok = p1["next_page_token"].as_str().unwrap();
        assert_eq!(tok, "a/b.txt");
        let p2: serde_json::Value = serde_json::from_str(&store.list_json("a/", tok, 10)).unwrap();
        assert_eq!(p2["items"].as_array().unwrap().len(), 1);
        assert_eq!(p2["items"][0]["key"], "a/c.txt");
        assert_eq!(p2["next_page_token"], "");

        // Delete.
        store.del_key("a/b.txt").unwrap();
        assert_eq!(store.stat_json("a/b.txt").unwrap_err().0, 404);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn symlink_escape_blocked() {
        let (dir, store) = temp_store("symlink");
        let outside = dir.parent().unwrap().join("llm-store-outside-target");
        fs::write(&outside, b"secret").unwrap();
        let link = dir.join("escape");
        std::os::unix::fs::symlink(&outside, &link).unwrap();

        assert_eq!(store.read_range_bytes("escape", 0, -1, 1024, None).unwrap_err().0, 403);
        assert_eq!(store.stat_json("escape").unwrap_err().0, 404);
        assert_eq!(store.del_key("escape").unwrap_err().0, 404);

        let _ = fs::remove_file(&outside);
        let _ = fs::remove_dir_all(&dir);
    }
}
