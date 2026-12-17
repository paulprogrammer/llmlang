//! spool: managed upload files in a private local directory.
//!
//! Directory: `LLM_SPOOL_DIR`, default `$TMPDIR/llm-spool-<uid>`. Created 0700;
//! an existing directory must be ours and not group/world accessible, or the
//! component refuses to use it (another local user could read uploads or plant
//! symlinks). Files are `up-<32 hex>` created with `O_EXCL|O_NOFOLLOW`, mode
//! 0600. Dropping a handle deletes its file unless a consumer moved it out
//! (`llm_spool_rename_to`). At first use, files older than `LLM_SPOOL_MAX_AGE_S`
//! (default 3600) left by crashed processes are swept.
//!
//! Writes go straight to the page cache from the calling task; fsync is the
//! consumer's call (store does it on the blocking pool).

use llm_rt_sys as rt;

#[cfg(test)]
extern crate llm_memory;
use std::ffi::{c_char, c_int, c_long, c_void, CStr, CString, OsStr};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

struct LlmSpool {
    file: File,
    path: Option<CString>,
    size: i64,
}

impl Drop for LlmSpool {
    fn drop(&mut self) {
        if let Some(p) = self.path.take() {
            let _ = fs::remove_file(OsStr::from_bytes(p.as_bytes()));
        }
    }
}

extern "C" fn spool_drop(obj: c_long) {
    // SAFETY: registered as the drop function for `spool_type()` (`LlmSpool`).
    let _ = unsafe { rt::HandleType::take::<LlmSpool>(obj) };
}

fn spool_type() -> &'static rt::HandleType {
    static TYPE: OnceLock<rt::HandleType> = OnceLock::new();
    TYPE.get_or_init(|| rt::HandleType::register("spool.file", spool_drop))
}

struct SpoolDirState {
    dir: CString,
    err: Option<String>,
}

fn set_errno(err: c_int) {
    // SAFETY: `__error` / `__errno_location` returns a valid thread-local pointer.
    unsafe {
        #[cfg(target_os = "macos")]
        {
            *libc::__error() = err;
        }
        #[cfg(not(target_os = "macos"))]
        {
            *libc::__errno_location() = err;
        }
    }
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

fn current_euid() -> u32 {
    // SAFETY: `geteuid` is always safe and cannot fail.
    unsafe { libc::geteuid() }
}

fn sweep_dir(dir: &Path, max_age_s: i64) -> usize {
    let Ok(rd) = fs::read_dir(dir) else {
        return 0;
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let mut swept = 0usize;
    for entry in rd.flatten() {
        let fname = entry.file_name();
        if !fname.as_bytes().starts_with(b"up-") {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_file() && now.saturating_sub(meta.mtime()) > max_age_s {
            if fs::remove_file(&path).is_ok() {
                swept += 1;
            }
        }
    }
    if swept > 0 {
        eprintln!(
            "spool: removed {} stale upload file(s) from {}",
            swept,
            dir.display()
        );
    }
    swept
}

fn check_and_init_dir(dir: &CStr, max_age_s: i64) -> Result<(), String> {
    let dir_path = Path::new(OsStr::from_bytes(dir.to_bytes()));
    let dir_str = dir.to_string_lossy();
    if let Err(e) = DirBuilder::new().mode(0o700).create(dir_path) {
        if e.kind() != io::ErrorKind::AlreadyExists {
            return Err(format!(
                "cannot create spool directory {}: {}",
                dir_str,
                io_err_message(&e)
            ));
        }
    }
    let meta = fs::symlink_metadata(dir_path)
        .map_err(|_| format!("spool path {} is not a directory", dir_str))?;
    if !meta.file_type().is_dir() {
        return Err(format!("spool path {} is not a directory", dir_str));
    }
    let euid = current_euid();
    if meta.uid() != euid || (meta.mode() & 0o077) != 0 {
        return Err(format!(
            "spool directory {} must be owned by uid {} with mode 0700 (is uid {}, mode {:o})",
            dir_str,
            euid,
            meta.uid(),
            meta.mode() & 0o777
        ));
    }
    sweep_dir(dir_path, max_age_s);
    Ok(())
}

fn configured_dir() -> CString {
    let path = match std::env::var_os("LLM_SPOOL_DIR") {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => {
            let tmp = match std::env::var_os("TMPDIR") {
                Some(v) if !v.is_empty() => PathBuf::from(v),
                _ => PathBuf::from("/tmp"),
            };
            tmp.join(format!("llm-spool-{}", current_euid()))
        }
    };
    let bytes = path.as_os_str().as_bytes();
    let cut = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    CString::new(&bytes[..cut]).expect("no interior NUL")
}

fn configured_max_age_s() -> i64 {
    std::env::var("LLM_SPOOL_MAX_AGE_S")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(3600)
}

fn dir_state() -> &'static SpoolDirState {
    static STATE: OnceLock<SpoolDirState> = OnceLock::new();
    STATE.get_or_init(|| {
        let dir = configured_dir();
        let max_age = configured_max_age_s();
        let err = check_and_init_dir(&dir, max_age).err();
        SpoolDirState { dir, err }
    })
}

fn open_unique_file(dir: &CStr) -> Result<(File, CString), (i32, String)> {
    let dir_bytes = dir.to_bytes();
    let mut last_err = 0;
    for _ in 0..4 {
        let mut rnd = [0u8; 16];
        if !rt::fill_random(&mut rnd) {
            return Err((500, "spool: no randomness".to_string()));
        }
        let mut buf = Vec::with_capacity(dir_bytes.len() + 4 + 32);
        buf.extend_from_slice(dir_bytes);
        buf.extend_from_slice(b"/up-");
        const HEX: &[u8; 16] = b"0123456789abcdef";
        for &b in &rnd {
            buf.push(HEX[(b >> 4) as usize]);
            buf.push(HEX[(b & 0x0f) as usize]);
        }
        let cpath = CString::new(buf).expect("hex filename has no NUL");
        let path = Path::new(OsStr::from_bytes(cpath.as_bytes()));
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
        {
            Ok(file) => return Ok((file, cpath)),
            Err(e) => {
                last_err = e.raw_os_error().unwrap_or(libc::EIO);
                if last_err != libc::EEXIST {
                    break;
                }
            }
        }
    }
    let code = if last_err == libc::ENOSPC || last_err == libc::EDQUOT {
        507
    } else {
        500
    };
    Err((
        code,
        format!(
            "spool: cannot create file in {}: {}",
            dir.to_string_lossy(),
            errno_message(last_err)
        ),
    ))
}

fn write_slice(s: &mut LlmSpool, bytes: &[u8]) -> Result<(), (i32, String)> {
    if s.path.is_none() {
        return Err((409, "spool: file was already moved".to_string()));
    }
    if bytes.is_empty() {
        return Ok(());
    }
    let mut off = 0usize;
    while off < bytes.len() {
        match s.file.write(&bytes[off..]) {
            Ok(0) => return Err((500, "spool: write failed: short write".to_string())),
            Ok(n) => {
                off += n;
                s.size += n as i64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                let err = e.raw_os_error().unwrap_or(0);
                let code = if err == libc::ENOSPC || err == libc::EDQUOT {
                    507
                } else {
                    500
                };
                return Err((code, format!("spool: write failed: {}", io_err_message(&e))));
            }
        }
    }
    Ok(())
}

/// Safe Rust helper for `llm-store`: renames the spool file to `dest` and
/// releases spool ownership of the path.
pub fn rename_to(h: c_long, dest: &Path) -> io::Result<()> {
    // SAFETY: `h` is checked against `spool_type()` before dereferencing.
    let Some(s) = (unsafe { spool_type().get::<LlmSpool>(h as i64) }) else {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    };
    let Some(ref path) = s.path else {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    };
    fs::rename(OsStr::from_bytes(path.as_bytes()), dest)?;
    s.path = None;
    Ok(())
}

// ------------------------------------------------------------ C / inter-component API

#[no_mangle]
pub extern "C" fn llm_spool_dir() -> *const c_char {
    dir_state().dir.as_ptr()
}

#[no_mangle]
pub extern "C" fn llm_spool_is(h: c_long) -> c_int {
    c_int::from(rt::is_type(h as i64, spool_type().id))
}

#[no_mangle]
pub extern "C" fn llm_spool_create() -> c_long {
    rt::guard("llm_spool_create", 0, || {
        let ty = spool_type();
        let st = dir_state();
        if let Some(ref err) = st.err {
            eprintln!("spool: {}", err);
            rt::set_error(500, err);
            return 0;
        }
        match open_unique_file(&st.dir) {
            Ok((file, path)) => ty.wrap(LlmSpool {
                file,
                path: Some(path),
                size: 0,
            }),
            Err((code, msg)) => {
                rt::set_error(code, &msg);
                0
            }
        }
    }) as c_long
}

#[no_mangle]
pub extern "C" fn llm_spool_write(h: c_long, data: *const c_void, len: usize) -> c_int {
    rt::guard("llm_spool_write", -1, || {
        // SAFETY: `h` is verified by `HandleType::get`.
        let Some(s) = (unsafe { spool_type().get::<LlmSpool>(h as i64) }) else {
            rt::set_error(400, "spool: not a spool handle");
            return -1;
        };
        if len == 0 {
            return if s.path.is_none() {
                rt::set_error(409, "spool: file was already moved");
                -1
            } else {
                0
            };
        }
        if data.is_null() {
            rt::set_error(400, "spool: null buffer");
            return -1;
        }
        // SAFETY: caller provides a readable buffer of `len` bytes.
        let bytes = unsafe { std::slice::from_raw_parts(data as *const u8, len) };
        match write_slice(s, bytes) {
            Ok(()) => 0,
            Err((code, msg)) => {
                rt::set_error(code, &msg);
                -1
            }
        }
    }) as c_int
}

#[no_mangle]
pub extern "C" fn llm_spool_fd(h: c_long) -> c_int {
    // SAFETY: `h` is verified by `HandleType::get`.
    unsafe { spool_type().get::<LlmSpool>(h as i64) }
        .map(|s| s.file.as_raw_fd())
        .unwrap_or(-1)
}

#[no_mangle]
pub extern "C" fn llm_spool_size(h: c_long) -> c_long {
    // SAFETY: `h` is verified by `HandleType::get`.
    unsafe { spool_type().get::<LlmSpool>(h as i64) }
        .map(|s| s.size as c_long)
        .unwrap_or(-1)
}

#[no_mangle]
pub extern "C" fn llm_spool_path(h: c_long) -> *const c_char {
    // SAFETY: `h` is verified by `HandleType::get`.
    unsafe { spool_type().get::<LlmSpool>(h as i64) }
        .and_then(|s| s.path.as_ref().map(|p| p.as_ptr()))
        .unwrap_or(std::ptr::null())
}

#[no_mangle]
pub extern "C" fn llm_spool_rename_to(h: c_long, dest: *const c_char) -> c_int {
    // SAFETY: `dest` is checked for null inside `cstr_bytes`.
    let Some(dest_bytes) = (unsafe { rt::cstr_bytes(dest) }) else {
        set_errno(libc::EINVAL);
        return -1;
    };
    match rename_to(h, Path::new(OsStr::from_bytes(dest_bytes))) {
        Ok(()) => 0,
        Err(e) => {
            set_errno(e.raw_os_error().unwrap_or(libc::EIO));
            -1
        }
    }
}

// ------------------------------------------------------------ llmlang API

#[no_mangle]
pub extern "C" fn spool_create() -> i64 {
    llm_spool_create() as i64
}

/// Streams the whole request body into a new spool file (bounded by the
/// server's max body). 0 with the last error set (413, 408, 400) on failure.
#[no_mangle]
pub extern "C" fn spool_from_body(req: i64) -> i64 {
    rt::guard("spool_from_body", 0, || {
        let Some(mut reader) = rt::BodyReader::new(req) else {
            rt::set_error(400, "spool from_body: not an HTTP request");
            return 0;
        };
        let h = llm_spool_create();
        if h == 0 {
            return 0;
        }
        let guard = rt::RtVal::from_raw(h as i64);
        let mut buf = [0u8; 65536];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if llm_spool_write(guard.raw() as c_long, buf.as_ptr() as *const c_void, n) != 0
                    {
                        return 0;
                    }
                }
                Err(code) => {
                    let msg = match code {
                        413 => "request body too large",
                        408 => "request body timed out",
                        _ => "malformed request body",
                    };
                    rt::set_error(code, msg);
                    return 0;
                }
            }
        }
        guard.into_raw()
    })
}

#[no_mangle]
pub extern "C" fn spool_write(h: i64, data: i64) -> i64 {
    rt::guard("spool_write", 0, || {
        // SAFETY: `data` is a live argument for this FFI call.
        let Some(bytes) = (unsafe { rt::arg_bytes(data) }) else {
            rt::set_error(400, "spool write: data must be a string or Bytes");
            return 0;
        };
        if llm_spool_write(h as c_long, bytes.as_ptr() as *const c_void, bytes.len()) == 0 {
            bytes.len() as i64
        } else {
            0
        }
    })
}

#[no_mangle]
pub extern "C" fn spool_size(h: i64) -> i64 {
    llm_spool_size(h as c_long) as i64
}

#[no_mangle]
pub extern "C" fn spool_path(h: i64) -> i64 {
    rt::guard("spool_path", 0, || {
        // SAFETY: `h` is verified by `HandleType::get`.
        let bytes = unsafe { spool_type().get::<LlmSpool>(h) }
            .and_then(|s| s.path.as_ref().map(|p| p.as_bytes()))
            .unwrap_or(&[]);
        rt::new_string_bytes(bytes)
    })
}

/// Whole file as Bytes when it is at most `max` bytes; 0 otherwise.
#[no_mangle]
pub extern "C" fn spool_contents(h: i64, max: i64) -> i64 {
    rt::guard("spool_contents", 0, || {
        // SAFETY: `h` is verified by `HandleType::get`.
        let Some(s) = (unsafe { spool_type().get::<LlmSpool>(h) }) else {
            rt::set_error(400, "spool contents: not a spool handle");
            return 0;
        };
        let max = if max <= 0 { 64i64 << 20 } else { max };
        if s.size > max {
            rt::set_error(
                413,
                &format!("spool contents: file is {} bytes, limit {}", s.size, max),
            );
            return 0;
        }
        let want = s.size.max(0) as usize;
        let mut buf = vec![0u8; want];
        let mut off = 0usize;
        while off < want {
            match s.file.read_at(&mut buf[off..], off as u64) {
                Ok(0) => {
                    rt::set_error(500, "spool contents: read failed");
                    return 0;
                }
                Ok(n) => off += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    rt::set_error(500, "spool contents: read failed");
                    return 0;
                }
            }
        }
        rt::new_bytes(&buf)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn temp_dir(tag: &str) -> PathBuf {
        let mut rnd = [0u8; 8];
        assert!(rt::fill_random(&mut rnd));
        let hex: String = rnd.iter().map(|b| format!("{:02x}", b)).collect();
        let p = std::env::temp_dir().join(format!("llm-spool-test-{}-{}", tag, hex));
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn dir_permissions_and_symlink_checks() {
        let base = temp_dir("perm");
        let good = base.join("priv");
        let c_good = CString::new(good.as_os_str().as_bytes()).unwrap();
        assert!(check_and_init_dir(&c_good, 3600).is_ok());

        // Group/world-readable directory must be rejected.
        fs::set_permissions(&good, fs::Permissions::from_mode(0o755)).unwrap();
        let err = check_and_init_dir(&c_good, 3600).unwrap_err();
        assert!(err.contains("mode 0700"), "unexpected error: {}", err);

        // Symlink to a 0700 dir must be rejected (lstat check).
        fs::set_permissions(&good, fs::Permissions::from_mode(0o700)).unwrap();
        let link = base.join("link");
        std::os::unix::fs::symlink(&good, &link).unwrap();
        let c_link = CString::new(link.as_os_str().as_bytes()).unwrap();
        let err = check_and_init_dir(&c_link, 3600).unwrap_err();
        assert!(err.contains("not a directory"), "unexpected error: {}", err);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn unique_file_and_stale_sweep() {
        let base = temp_dir("sweep");
        let dir = base.join("spool");
        let c_dir = CString::new(dir.as_os_str().as_bytes()).unwrap();
        check_and_init_dir(&c_dir, 3600).unwrap();

        let (file, path) = open_unique_file(&c_dir).unwrap();
        drop(file);
        let path_buf = PathBuf::from(path.to_str().unwrap());
        assert!(path_buf.exists());

        // Create a non-up file and an old up- file.
        let keep = dir.join("other-file");
        fs::write(&keep, b"keep").unwrap();
        let stale = dir.join("up-00000000000000000000000000000000");
        fs::write(&stale, b"stale").unwrap();
        let c_stale = CString::new(stale.as_os_str().as_bytes()).unwrap();
        let old = [
            libc::timespec { tv_sec: 1000, tv_nsec: 0 },
            libc::timespec { tv_sec: 1000, tv_nsec: 0 },
        ];
        assert_eq!(
            unsafe { libc::utimensat(libc::AT_FDCWD, c_stale.as_ptr(), old.as_ptr(), 0) },
            0
        );

        let swept = sweep_dir(&dir, 3600);
        assert_eq!(swept, 1);
        assert!(!stale.exists(), "stale upload should be swept");
        assert!(path_buf.exists(), "fresh upload should remain");
        assert!(keep.exists(), "non-up file should remain");

        let _ = fs::remove_dir_all(&base);
    }
}
