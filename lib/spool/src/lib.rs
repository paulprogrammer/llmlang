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
use llm_rt_sys::raw;

#[cfg(test)]
extern crate llm_memory;
use std::ffi::{c_char, c_int, c_long, c_void, CStr, CString};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::OnceLock;

struct LlmSpool {
    fd: c_int,
    path: Option<CString>,
    size: i64,
}

impl Drop for LlmSpool {
    fn drop(&mut self) {
        if self.fd >= 0 {
            unsafe { libc::close(self.fd) };
            self.fd = -1;
        }
        if let Some(p) = self.path.take() {
            unsafe { libc::unlink(p.as_ptr()) };
        }
    }
}

extern "C" fn spool_drop(obj: c_long) {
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

fn last_errno() -> c_int {
    io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn set_errno(err: c_int) {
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

fn fill_random(buf: &mut [u8]) -> bool {
    #[cfg(target_os = "macos")]
    {
        unsafe { libc::getentropy(buf.as_mut_ptr() as *mut c_void, buf.len()) == 0 }
    }
    #[cfg(target_os = "linux")]
    {
        let mut off = 0;
        while off < buf.len() {
            let n = unsafe {
                libc::getrandom(
                    buf.as_mut_ptr().add(off) as *mut c_void,
                    buf.len() - off,
                    0,
                )
            };
            if n < 0 {
                if last_errno() == libc::EINTR {
                    continue;
                }
                return false;
            }
            off += n as usize;
        }
        true
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        use std::io::Read;
        std::fs::File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(buf))
            .is_ok()
    }
}

fn sweep_dir(dir: &CStr, max_age_s: i64) -> usize {
    let d = unsafe { libc::opendir(dir.as_ptr()) };
    if d.is_null() {
        return 0;
    }
    let dfd = unsafe { libc::dirfd(d) };
    let now = unsafe { libc::time(std::ptr::null_mut()) };
    let mut swept = 0usize;
    loop {
        let e = unsafe { libc::readdir(d) };
        if e.is_null() {
            break;
        }
        let name_ptr = unsafe { (*e).d_name.as_ptr() };
        let name = unsafe { CStr::from_ptr(name_ptr) }.to_bytes();
        if !name.starts_with(b"up-") {
            continue;
        }
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstatat(dfd, name_ptr, &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
            continue;
        }
        if (st.st_mode & libc::S_IFMT) == libc::S_IFREG
            && (now as i64).saturating_sub(st.st_mtime as i64) > max_age_s
        {
            if unsafe { libc::unlinkat(dfd, name_ptr, 0) } == 0 {
                swept += 1;
            }
        }
    }
    unsafe { libc::closedir(d) };
    if swept > 0 {
        eprintln!(
            "spool: removed {} stale upload file(s) from {}",
            swept,
            dir.to_string_lossy()
        );
    }
    swept
}

fn check_and_init_dir(dir: &CStr, max_age_s: i64) -> Result<(), String> {
    let dir_str = dir.to_string_lossy();
    if unsafe { libc::mkdir(dir.as_ptr(), 0o700) } != 0 {
        let err = last_errno();
        if err != libc::EEXIST {
            return Err(format!(
                "cannot create spool directory {}: {}",
                dir_str,
                errno_message(err)
            ));
        }
    }
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::lstat(dir.as_ptr(), &mut st) } != 0
        || (st.st_mode & libc::S_IFMT) != libc::S_IFDIR
    {
        return Err(format!("spool path {} is not a directory", dir_str));
    }
    let euid = unsafe { libc::geteuid() };
    if st.st_uid != euid || (st.st_mode & 0o077) != 0 {
        return Err(format!(
            "spool directory {} must be owned by uid {} with mode 0700 (is uid {}, mode {:o})",
            dir_str,
            euid,
            st.st_uid,
            st.st_mode & 0o777
        ));
    }
    sweep_dir(dir, max_age_s);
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
            let euid = unsafe { libc::geteuid() };
            tmp.join(format!("llm-spool-{}", euid))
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

fn open_unique_file(dir: &CStr) -> Result<(c_int, CString), (i32, String)> {
    let dir_bytes = dir.to_bytes();
    let mut last_err = 0;
    for _ in 0..4 {
        let mut rnd = [0u8; 16];
        if !fill_random(&mut rnd) {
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
        let fd = unsafe {
            libc::open(
                cpath.as_ptr(),
                libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                0o600 as libc::c_uint,
            )
        };
        if fd >= 0 {
            return Ok((fd, cpath));
        }
        last_err = last_errno();
        if last_err != libc::EEXIST {
            break;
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

// ------------------------------------------------------------ C / inter-component API

#[no_mangle]
pub extern "C" fn llm_spool_dir() -> *const c_char {
    dir_state().dir.as_ptr()
}

#[no_mangle]
pub extern "C" fn llm_spool_is(h: c_long) -> c_int {
    if unsafe { raw::llm_rt_is_type(h, spool_type().id) } != 0 {
        1
    } else {
        0
    }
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
            Ok((fd, path)) => ty.wrap(LlmSpool {
                fd,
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
        let Some(s) = (unsafe { spool_type().get::<LlmSpool>(h as i64) }) else {
            rt::set_error(400, "spool: not a spool handle");
            return -1;
        };
        if s.fd < 0 || s.path.is_none() {
            rt::set_error(409, "spool: file was already moved");
            return -1;
        }
        if len == 0 {
            return 0;
        }
        if data.is_null() {
            rt::set_error(400, "spool: null buffer");
            return -1;
        }
        let mut p = data as *const u8;
        let mut rem = len;
        while rem > 0 {
            let n = unsafe { libc::write(s.fd, p as *const c_void, rem) };
            if n < 0 {
                let err = last_errno();
                if err == libc::EINTR {
                    continue;
                }
                let code = if err == libc::ENOSPC || err == libc::EDQUOT {
                    507
                } else {
                    500
                };
                rt::set_error(code, &format!("spool: write failed: {}", errno_message(err)));
                return -1;
            }
            p = unsafe { p.add(n as usize) };
            rem -= n as usize;
            s.size += n as i64;
        }
        0
    }) as c_int
}

#[no_mangle]
pub extern "C" fn llm_spool_fd(h: c_long) -> c_int {
    unsafe { spool_type().get::<LlmSpool>(h as i64) }
        .map(|s| s.fd)
        .unwrap_or(-1)
}

#[no_mangle]
pub extern "C" fn llm_spool_size(h: c_long) -> c_long {
    unsafe { spool_type().get::<LlmSpool>(h as i64) }
        .map(|s| s.size as c_long)
        .unwrap_or(-1)
}

#[no_mangle]
pub extern "C" fn llm_spool_path(h: c_long) -> *const c_char {
    unsafe { spool_type().get::<LlmSpool>(h as i64) }
        .and_then(|s| s.path.as_ref().map(|p| p.as_ptr()))
        .unwrap_or(std::ptr::null())
}

#[no_mangle]
pub extern "C" fn llm_spool_rename_to(h: c_long, dest: *const c_char) -> c_int {
    if dest.is_null() {
        set_errno(libc::EINVAL);
        return -1;
    }
    let Some(s) = (unsafe { spool_type().get::<LlmSpool>(h as i64) }) else {
        set_errno(libc::EINVAL);
        return -1;
    };
    let Some(ref path) = s.path else {
        set_errno(libc::EINVAL);
        return -1;
    };
    if unsafe { libc::rename(path.as_ptr(), dest) } != 0 {
        return -1;
    }
    s.path = None;
    0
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
        let mut buf = [0u8; 65536];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if llm_spool_write(h, buf.as_ptr() as *const c_void, n) != 0 {
                        rt::drop_value(h as i64);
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
                    rt::drop_value(h as i64);
                    return 0;
                }
            }
        }
        h as i64
    })
}

#[no_mangle]
pub extern "C" fn spool_write(h: i64, data: i64) -> i64 {
    rt::guard("spool_write", 0, || {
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
        let p = llm_spool_path(h as c_long);
        if p.is_null() {
            rt::new_string("")
        } else {
            unsafe { raw::llm_rt_strdup(p) as i64 }
        }
    })
}

/// Whole file as Bytes when it is at most `max` bytes; 0 otherwise.
#[no_mangle]
pub extern "C" fn spool_contents(h: i64, max: i64) -> i64 {
    rt::guard("spool_contents", 0, || {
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
        if s.fd < 0 {
            rt::set_error(409, "spool: file was already moved");
            return 0;
        }
        let b = llm_bytes::llm_bytes_new(s.size as usize);
        if b.is_null() {
            rt::set_error(500, "spool contents: allocation failed");
            return 0;
        }
        let data = unsafe { llm_bytes::bytes_data_mut(b) };
        let mut off: i64 = 0;
        while off < s.size {
            let n = unsafe {
                libc::pread(
                    s.fd,
                    data.add(off as usize) as *mut c_void,
                    (s.size - off) as usize,
                    off as libc::off_t,
                )
            };
            if n <= 0 {
                if n < 0 && last_errno() == libc::EINTR {
                    continue;
                }
                rt::drop_value(b as i64);
                rt::set_error(500, "spool contents: read failed");
                return 0;
            }
            off += n as i64;
        }
        unsafe { *data.add(s.size as usize) = 0 };
        b as i64
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn temp_dir(tag: &str) -> PathBuf {
        let mut rnd = [0u8; 8];
        assert!(fill_random(&mut rnd));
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

        let (fd, path) = open_unique_file(&c_dir).unwrap();
        unsafe { libc::close(fd) };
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

        let swept = sweep_dir(&c_dir, 3600);
        assert_eq!(swept, 1);
        assert!(!stale.exists(), "stale upload should be swept");
        assert!(path_buf.exists(), "fresh upload should remain");
        assert!(keep.exists(), "non-up file should remain");

        let _ = fs::remove_dir_all(&base);
    }
}
