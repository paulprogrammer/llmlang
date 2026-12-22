//! Dynamic 3rd-party database driver plugin loader (`LlmDriverV1`, `include/llmlang_driver.h`).

use llm_rt_sys as rt;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::mem::size_of;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once};

use crate::ffi::{has_registered_driver, register_dynamic_driver, unregister_dynamic_drivers};
use crate::params::{DbConn, DbDriver, DbError, DbParam, DbParams};
use crate::rows::RowsBuilder;

pub const LLM_DRIVER_ABI_MAGIC: u32 = 0x4C44_5256; // "LDRV"
pub const LLM_DRIVER_ABI_VERSION: u32 = 1;

pub type LlmParamsHandle = *mut c_void;
pub type LlmRowsHandle = *mut c_void;

#[repr(C)]
pub struct LlmHostApiV1 {
    pub magic: u32,
    pub abi_version: u32,
    pub struct_size: u32,
    pub reserved: u32,

    pub new_string: extern "C" fn(*const c_char, usize) -> i64,
    pub new_bytes: extern "C" fn(*const u8, usize) -> i64,
    pub db_null: extern "C" fn() -> i64,
    pub db_is_null: extern "C" fn(i64) -> i32,

    pub set_error: extern "C" fn(i32, *const c_char),
    pub clear_error: extern "C" fn(),

    pub dup_value: extern "C" fn(i64) -> i64,
    pub drop_value: extern "C" fn(i64),

    pub params_row_count: extern "C" fn(LlmParamsHandle) -> usize,
    pub params_col_count: extern "C" fn(LlmParamsHandle) -> usize,
    pub params_col_type: extern "C" fn(LlmParamsHandle, usize) -> u8,
    pub params_get_int: extern "C" fn(LlmParamsHandle, usize) -> i64,
    pub params_get_str: extern "C" fn(LlmParamsHandle, usize, *mut usize) -> *const c_char,
    pub params_get_bytes: extern "C" fn(LlmParamsHandle, usize, *mut usize) -> *const u8,
    pub params_is_null: extern "C" fn(LlmParamsHandle, usize) -> i32,

    pub rows_new: extern "C" fn(*const c_char) -> LlmRowsHandle,
    pub rows_push_int: extern "C" fn(LlmRowsHandle, i64) -> i32,
    pub rows_push_text: extern "C" fn(LlmRowsHandle, *const c_char, usize) -> i32,
    pub rows_push_bytes: extern "C" fn(LlmRowsHandle, *const u8, usize) -> i32,
    pub rows_push_null: extern "C" fn(LlmRowsHandle) -> i32,
    pub rows_end_row: extern "C" fn(LlmRowsHandle) -> i32,
    pub rows_finish: extern "C" fn(LlmRowsHandle) -> i64,
    pub rows_abort: extern "C" fn(LlmRowsHandle),
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct LlmDriverV1 {
    pub magic: u32,
    pub abi_version: u32,
    pub struct_size: u32,
    pub reserved: u32,
    pub name: *const c_char,
    pub aliases: *const *const c_char,
    pub connect: Option<extern "C" fn(*const c_char) -> i64>,
    pub query: Option<extern "C" fn(i64, *const c_char, *const c_char, LlmParamsHandle) -> i64>,
    pub exec: Option<extern "C" fn(i64, *const c_char, LlmParamsHandle) -> i64>,
    pub close: Option<extern "C" fn(i64)>,
    pub get_error: Option<extern "C" fn(i64) -> *const c_char>,
    pub error_code: Option<extern "C" fn(i64) -> i32>,
    pub shutdown: Option<extern "C" fn()>,
}

impl Default for LlmDriverV1 {
    fn default() -> Self {
        LlmDriverV1 {
            magic: 0,
            abi_version: 0,
            struct_size: 0,
            reserved: 0,
            name: std::ptr::null(),
            aliases: std::ptr::null(),
            connect: None,
            query: None,
            exec: None,
            close: None,
            get_error: None,
            error_code: None,
            shutdown: None,
        }
    }
}

// SAFETY: plugin entrypoint adheres to the `LlmDriverV1` C ABI (`include/llmlang_driver.h`).
type LlmDriverInitV1Fn = unsafe extern "C" fn(*const LlmHostApiV1, *mut LlmDriverV1) -> i32;

// ------------------------------------------------------------ Host trampolines

struct PluginParams<'a> {
    inner: &'a DbParams<'a>,
    scratch_strs: Vec<Vec<u8>>,
    scratch_bytes: Vec<Vec<u8>>,
}

impl<'a> PluginParams<'a> {
    fn new(inner: &'a DbParams<'a>) -> Self {
        PluginParams {
            inner,
            scratch_strs: Vec::new(),
            scratch_bytes: Vec::new(),
        }
    }
}

extern "C" fn host_new_string(data: *const c_char, len: usize) -> i64 {
    rt::guard("host_new_string", 0, || {
        if data.is_null() {
            return rt::empty_string();
        }
        // SAFETY: plugin passed readable `[data..data + len]`.
        let slice = unsafe { std::slice::from_raw_parts(data as *const u8, len) };
        let cut = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
        rt::new_string_bytes(&slice[..cut])
    })
}

extern "C" fn host_new_bytes(data: *const u8, len: usize) -> i64 {
    rt::guard("host_new_bytes", 0, || {
        if data.is_null() || len == 0 {
            return rt::new_bytes(&[]);
        }
        // SAFETY: plugin passed readable `[data..data + len]`.
        let slice = unsafe { std::slice::from_raw_parts(data, len) };
        rt::new_bytes(slice)
    })
}

extern "C" fn host_db_null() -> i64 {
    crate::llm_db_null() as i64
}

extern "C" fn host_db_is_null(v: i64) -> i32 {
    crate::llm_db_is_null(v as std::ffi::c_long) as i32
}

extern "C" fn host_set_error(code: i32, msg: *const c_char) {
    let _ = rt::guard("host_set_error", 0, || {
        // SAFETY: `msg` is null or a valid NUL-terminated C string.
        let s = unsafe { rt::cstr_lossy(msg) };
        let effective = if code == 0 { 500 } else { code };
        rt::set_error(effective, if s.is_empty() { "driver error" } else { &s });
        0
    });
}

extern "C" fn host_clear_error() {
    rt::clear_error();
}

extern "C" fn host_dup_value(v: i64) -> i64 {
    rt::dup_value(v)
}

extern "C" fn host_drop_value(v: i64) {
    rt::drop_value(v);
}

extern "C" fn host_params_row_count(h: LlmParamsHandle) -> usize {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if h.is_null() {
            return 0;
        }
        // SAFETY: `h` points to a stack-pinned `PluginParams` for this synchronous call.
        let p = unsafe { &*(h as *const PluginParams<'_>) };
        p.inner.row_count()
    }))
    .unwrap_or(0)
}

extern "C" fn host_params_col_count(h: LlmParamsHandle) -> usize {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if h.is_null() {
            return 0;
        }
        // SAFETY: `h` points to a stack-pinned `PluginParams` for this synchronous call.
        let p = unsafe { &*(h as *const PluginParams<'_>) };
        p.inner.col_count()
    }))
    .unwrap_or(0)
}

extern "C" fn host_params_col_type(h: LlmParamsHandle, col: usize) -> u8 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if h.is_null() {
            return rt::SOA_COL_INT;
        }
        // SAFETY: `h` points to a stack-pinned `PluginParams` for this synchronous call.
        let p = unsafe { &*(h as *const PluginParams<'_>) };
        p.inner.col_type(col)
    }))
    .unwrap_or(rt::SOA_COL_INT)
}

extern "C" fn host_params_get_int(h: LlmParamsHandle, col: usize) -> i64 {
    rt::guard("host_params_get_int", 0, || {
        if h.is_null() {
            return 0;
        }
        // SAFETY: `h` points to a stack-pinned `PluginParams` for this synchronous call.
        let p = unsafe { &*(h as *const PluginParams<'_>) };
        match p.inner.get(col) {
            DbParam::Int(n) => n,
            DbParam::Text(s) => s.parse::<i64>().unwrap_or(0),
            _ => 0,
        }
    })
}

extern "C" fn host_params_get_str(
    h: LlmParamsHandle,
    col: usize,
    out_len: *mut usize,
) -> *const c_char {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if h.is_null() {
            if !out_len.is_null() {
                // SAFETY: caller supplied `out_len` pointer.
                unsafe { *out_len = 0 };
            }
            return std::ptr::null();
        }
        // SAFETY: `h` is a unique `&mut PluginParams` during synchronous query/exec dispatch.
        let p = unsafe { &mut *(h as *mut PluginParams<'_>) };
        let text = match p.inner.get(col) {
            DbParam::Null => {
                if !out_len.is_null() {
                    unsafe { *out_len = 0 };
                }
                return std::ptr::null();
            }
            DbParam::Text(s) => s,
            DbParam::Int(n) => n.to_string(),
            DbParam::Bytes(b) => String::from_utf8_lossy(&b).into_owned(),
        };
        let mut buf = text.into_bytes();
        let len = buf.len();
        buf.push(0);
        p.scratch_strs.push(buf);
        let ptr = p.scratch_strs.last().unwrap().as_ptr() as *const c_char;
        if !out_len.is_null() {
            // SAFETY: caller supplied `out_len` pointer.
            unsafe { *out_len = len };
        }
        ptr
    }))
    .unwrap_or(std::ptr::null())
}

extern "C" fn host_params_get_bytes(
    h: LlmParamsHandle,
    col: usize,
    out_len: *mut usize,
) -> *const u8 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if h.is_null() {
            if !out_len.is_null() {
                // SAFETY: caller supplied `out_len` pointer.
                unsafe { *out_len = 0 };
            }
            return std::ptr::null();
        }
        // SAFETY: `h` is a unique `&mut PluginParams` during synchronous query/exec dispatch.
        let p = unsafe { &mut *(h as *mut PluginParams<'_>) };
        let bytes = match p.inner.get(col) {
            DbParam::Null => {
                if !out_len.is_null() {
                    unsafe { *out_len = 0 };
                }
                return std::ptr::null();
            }
            DbParam::Bytes(b) => b,
            DbParam::Text(s) => s.into_bytes(),
            DbParam::Int(n) => n.to_string().into_bytes(),
        };
        let len = bytes.len();
        p.scratch_bytes.push(bytes);
        let ptr = p.scratch_bytes.last().unwrap().as_ptr();
        if !out_len.is_null() {
            // SAFETY: caller supplied `out_len` pointer.
            unsafe { *out_len = len };
        }
        ptr
    }))
    .unwrap_or(std::ptr::null())
}

extern "C" fn host_params_is_null(h: LlmParamsHandle, col: usize) -> i32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if h.is_null() {
            return 1;
        }
        // SAFETY: `h` points to a stack-pinned `PluginParams` for this synchronous call.
        let p = unsafe { &*(h as *const PluginParams<'_>) };
        i32::from(matches!(p.inner.get(col), DbParam::Null))
    }))
    .unwrap_or(1)
}

extern "C" fn host_rows_new(fields_csv: *const c_char) -> LlmRowsHandle {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: `fields_csv` is null or valid NUL-terminated UTF-8 string.
        let csv = unsafe { rt::cstr_lossy(fields_csv) };
        Box::into_raw(Box::new(RowsBuilder::new_typed(&csv))) as LlmRowsHandle
    }))
    .unwrap_or(std::ptr::null_mut())
}

extern "C" fn host_rows_push_int(h: LlmRowsHandle, val: i64) -> i32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if h.is_null() {
            return -1;
        }
        // SAFETY: `h` was returned by `host_rows_new` and not yet consumed.
        let b = unsafe { &mut *(h as *mut RowsBuilder) };
        b.push_int(val);
        0
    }))
    .unwrap_or(-1)
}

extern "C" fn host_rows_push_text(h: LlmRowsHandle, data: *const c_char, len: usize) -> i32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if h.is_null() {
            return -1;
        }
        // SAFETY: `h` was returned by `host_rows_new` and not yet consumed.
        let b = unsafe { &mut *(h as *mut RowsBuilder) };
        if data.is_null() {
            b.push_null();
            return 0;
        }
        // SAFETY: plugin passed readable `[data..data + len]`.
        let slice = unsafe { std::slice::from_raw_parts(data as *const u8, len) };
        b.push_text_bytes(slice);
        0
    }))
    .unwrap_or(-1)
}

extern "C" fn host_rows_push_bytes(h: LlmRowsHandle, data: *const u8, len: usize) -> i32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if h.is_null() {
            return -1;
        }
        // SAFETY: `h` was returned by `host_rows_new` and not yet consumed.
        let b = unsafe { &mut *(h as *mut RowsBuilder) };
        if data.is_null() {
            b.push_bytes(&[]);
            return 0;
        }
        // SAFETY: plugin passed readable `[data..data + len]`.
        let slice = unsafe { std::slice::from_raw_parts(data, len) };
        b.push_bytes(slice);
        0
    }))
    .unwrap_or(-1)
}

extern "C" fn host_rows_push_null(h: LlmRowsHandle) -> i32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if h.is_null() {
            return -1;
        }
        // SAFETY: `h` was returned by `host_rows_new` and not yet consumed.
        let b = unsafe { &mut *(h as *mut RowsBuilder) };
        b.push_null();
        0
    }))
    .unwrap_or(-1)
}

extern "C" fn host_rows_end_row(h: LlmRowsHandle) -> i32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if h.is_null() {
            return -1;
        }
        // SAFETY: `h` was returned by `host_rows_new` and not yet consumed.
        let b = unsafe { &mut *(h as *mut RowsBuilder) };
        b.end_row();
        0
    }))
    .unwrap_or(-1)
}

extern "C" fn host_rows_finish(h: LlmRowsHandle) -> i64 {
    rt::guard("host_rows_finish", 0, || {
        if h.is_null() {
            return 0;
        }
        // SAFETY: `h` was allocated by `Box::into_raw` in `host_rows_new`; consumes ownership.
        let b = unsafe { Box::from_raw(h as *mut RowsBuilder) };
        b.finish()
    })
}

extern "C" fn host_rows_abort(h: LlmRowsHandle) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if h.is_null() {
            return;
        }
        // SAFETY: `h` was allocated by `Box::into_raw` in `host_rows_new`; consumes ownership.
        unsafe { drop(Box::from_raw(h as *mut RowsBuilder)) };
    }));
}

static HOST_API_V1: LlmHostApiV1 = LlmHostApiV1 {
    magic: LLM_DRIVER_ABI_MAGIC,
    abi_version: LLM_DRIVER_ABI_VERSION,
    struct_size: size_of::<LlmHostApiV1>() as u32,
    reserved: 0,
    new_string: host_new_string,
    new_bytes: host_new_bytes,
    db_null: host_db_null,
    db_is_null: host_db_is_null,
    set_error: host_set_error,
    clear_error: host_clear_error,
    dup_value: host_dup_value,
    drop_value: host_drop_value,
    params_row_count: host_params_row_count,
    params_col_count: host_params_col_count,
    params_col_type: host_params_col_type,
    params_get_int: host_params_get_int,
    params_get_str: host_params_get_str,
    params_get_bytes: host_params_get_bytes,
    params_is_null: host_params_is_null,
    rows_new: host_rows_new,
    rows_push_int: host_rows_push_int,
    rows_push_text: host_rows_push_text,
    rows_push_bytes: host_rows_push_bytes,
    rows_push_null: host_rows_push_null,
    rows_end_row: host_rows_end_row,
    rows_finish: host_rows_finish,
    rows_abort: host_rows_abort,
};

// ------------------------------------------------------------ Plugin wrapper

struct LoadedPlugin {
    canonical_path: PathBuf,
    dl_handle: *mut c_void,
    names: Vec<String>,
    shutdown: Option<extern "C" fn()>,
}

// SAFETY: `dl_handle` is only opened once under `PLUGIN_REGISTRY` mutex and
// closed once at process shutdown after worker/carrier threads stop.
unsafe impl Send for LoadedPlugin {}
unsafe impl Sync for LoadedPlugin {}

static PLUGIN_REGISTRY: Mutex<Vec<LoadedPlugin>> = Mutex::new(Vec::new());
static SHUTDOWN_REGISTERED: Once = Once::new();
static ENV_AUTOLOADED: AtomicBool = AtomicBool::new(false);

struct PluginDriver {
    vtable: LlmDriverV1,
}

// SAFETY: plugin vtable function pointers live until process exit (`unload_all_plugins`),
// and plugins are documented thread-safe across connections.
unsafe impl Send for PluginDriver {}
unsafe impl Sync for PluginDriver {}

struct PluginConn {
    vtable: LlmDriverV1,
    raw: i64,
}

// SAFETY: opaque plugin connection handles are passed synchronously through FFI.
unsafe impl Send for PluginConn {}
unsafe impl Sync for PluginConn {}

impl Drop for PluginConn {
    fn drop(&mut self) {
        if self.raw != 0 {
            if let Some(close_fn) = self.vtable.close {
                close_fn(self.raw);
            }
            self.raw = 0;
        }
    }
}

impl PluginConn {
    fn last_error(&self, default_code: i32) -> DbError {
        let code = self
            .vtable
            .error_code
            .map(|f| f(self.raw))
            .filter(|&c| c != 0)
            .unwrap_or_else(|| {
                let ec = rt::error_code();
                if ec != 0 { ec } else { default_code }
            });
        let msg = self
            .vtable
            .get_error
            // SAFETY: driver `get_error` returns null or a valid NUL-terminated error string.
            .map(|f| unsafe { rt::cstr_lossy(f(self.raw)) })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                let em = rt::error_msg();
                if em.is_empty() { "driver error".to_string() } else { em }
            });
        DbError::new(code, msg)
    }
}

impl DbConn for PluginConn {
    fn query(&self, sql: &str, fields_csv: &str, params: &DbParams<'_>) -> Result<i64, DbError> {
        let Ok(c_sql) = CString::new(sql) else {
            return Err(DbError::new(400, "sql contains NUL byte"));
        };
        let Ok(c_csv) = CString::new(fields_csv) else {
            return Err(DbError::new(400, "fields_csv contains NUL byte"));
        };
        let Some(qfn) = self.vtable.query else {
            return Err(DbError::new(501, "driver does not implement query"));
        };
        let mut pp = PluginParams::new(params);
        rt::clear_error();
        let res = qfn(
            self.raw,
            c_sql.as_ptr(),
            c_csv.as_ptr(),
            (&mut pp as *mut PluginParams<'_>) as LlmParamsHandle,
        );
        if res == 0 {
            Err(self.last_error(500))
        } else {
            Ok(res)
        }
    }

    fn exec(&self, sql: &str, params: &DbParams<'_>) -> Result<i64, DbError> {
        let Ok(c_sql) = CString::new(sql) else {
            return Err(DbError::new(400, "sql contains NUL byte"));
        };
        let Some(efn) = self.vtable.exec else {
            return Err(DbError::new(501, "driver does not implement exec"));
        };
        let mut pp = PluginParams::new(params);
        rt::clear_error();
        let res = efn(
            self.raw,
            c_sql.as_ptr(),
            (&mut pp as *mut PluginParams<'_>) as LlmParamsHandle,
        );
        if res < 0 {
            Err(self.last_error(500))
        } else {
            Ok(res)
        }
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl DbDriver for PluginDriver {
    fn name(&self) -> &'static str {
        "plugin"
    }

    fn connect(&self, conn_str: &str) -> Result<Arc<dyn DbConn>, DbError> {
        let Ok(c_conn) = CString::new(conn_str) else {
            return Err(DbError::new(400, "connection string contains NUL byte"));
        };
        let Some(cfn) = self.vtable.connect else {
            return Err(DbError::new(501, "driver does not implement connect"));
        };
        rt::clear_error();
        let raw = cfn(c_conn.as_ptr());
        if raw == 0 {
            let code = match rt::error_code() {
                0 => 503,
                c => c,
            };
            let em = rt::error_msg();
            let msg = if em.is_empty() { "driver connect failed".to_string() } else { em };
            return Err(DbError::new(code, msg));
        }
        Ok(Arc::new(PluginConn {
            vtable: self.vtable,
            raw,
        }))
    }
}

fn is_valid_driver_ident(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn validate_plugin_path(raw: &str) -> Result<PathBuf, (i32, String)> {
    if raw.is_empty() {
        return Err((400, "db load_driver: empty driver path".to_string()));
    }
    let p = Path::new(raw);
    if !p.is_absolute() {
        return Err((
            403,
            format!("db load_driver: path must be absolute: '{}'", raw),
        ));
    }
    if p.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err((
            403,
            format!("db load_driver: '..' segments not permitted in '{}'", raw),
        ));
    }
    let pre_meta = match std::fs::metadata(p) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err((404, format!("db load_driver: driver not found: '{}'", raw)))
        }
        Err(e) => return Err((400, format!("db load_driver: {}: {}", raw, e))),
    };
    if !pre_meta.file_type().is_file() {
        return Err((
            400,
            format!("db load_driver: not a regular file: '{}'", raw),
        ));
    }
    let canonical =
        std::fs::canonicalize(p).map_err(|e| (400, format!("db load_driver: {}: {}", raw, e)))?;
    let meta =
        std::fs::metadata(&canonical).map_err(|e| (400, format!("db load_driver: {}: {}", raw, e)))?;
    if !meta.file_type().is_file() {
        return Err((
            400,
            format!("db load_driver: not a regular file: '{}'", raw),
        ));
    }
    // SAFETY: `geteuid` is always safe and side-effect free.
    let euid = unsafe { libc::geteuid() };
    if meta.uid() != euid && meta.uid() != 0 {
        return Err((
            403,
            format!("db load_driver: refusing untrusted owner for driver '{}'", raw),
        ));
    }
    if (meta.permissions().mode() & 0o002) != 0 {
        return Err((
            403,
            format!("db load_driver: refusing world-writable driver '{}'", raw),
        ));
    }
    if let Some(parent) = canonical.parent() {
        if let Ok(pm) = std::fs::metadata(parent) {
            if pm.uid() != euid && pm.uid() != 0 {
                return Err((
                    403,
                    format!(
                        "db load_driver: refusing driver in directory owned by untrusted user '{}'",
                        parent.display()
                    ),
                ));
            }
            if (pm.permissions().mode() & 0o002) != 0 {
                return Err((
                    403,
                    format!(
                        "db load_driver: refusing driver in world-writable directory '{}'",
                        parent.display()
                    ),
                ));
            }
        }
    }
    Ok(canonical)
}

fn validate_driver_vtable(desc: &LlmDriverV1) -> Result<Vec<String>, (i32, String)> {
    if desc.magic != LLM_DRIVER_ABI_MAGIC {
        return Err((
            400,
            format!(
                "db load_driver: bad ABI magic 0x{:08x} (expected 0x{:08x})",
                desc.magic, LLM_DRIVER_ABI_MAGIC
            ),
        ));
    }
    if desc.abi_version != LLM_DRIVER_ABI_VERSION {
        return Err((
            400,
            format!(
                "db load_driver: unsupported ABI version {} (expected {})",
                desc.abi_version, LLM_DRIVER_ABI_VERSION
            ),
        ));
    }
    if (desc.struct_size as usize) < size_of::<LlmDriverV1>() {
        return Err((
            400,
            format!(
                "db load_driver: LlmDriverV1 struct_size {} too small (expected >= {})",
                desc.struct_size,
                size_of::<LlmDriverV1>()
            ),
        ));
    }
    if desc.name.is_null() {
        return Err((400, "db load_driver: driver name is NULL".to_string()));
    }
    // SAFETY: validated non-null C string returned from init function.
    let primary = unsafe { CStr::from_ptr(desc.name) }
        .to_str()
        .map_err(|_| (400, "db load_driver: driver name is not valid UTF-8".to_string()))?
        .to_string();
    if !is_valid_driver_ident(&primary) {
        return Err((
            400,
            format!("db load_driver: invalid driver name '{}'", primary),
        ));
    }
    if desc.connect.is_none()
        || desc.query.is_none()
        || desc.exec.is_none()
        || desc.close.is_none()
    {
        return Err((
            400,
            format!(
                "db load_driver: driver '{}' missing required connect/query/exec/close callbacks",
                primary
            ),
        ));
    }
    let mut names = vec![primary];
    if !desc.aliases.is_null() {
        for idx in 0..16 {
            // SAFETY: null-terminated pointer array capped at 16 aliases.
            let a_ptr = unsafe { *desc.aliases.add(idx) };
            if a_ptr.is_null() {
                break;
            }
            let alias = unsafe { CStr::from_ptr(a_ptr) }
                .to_str()
                .map_err(|_| (400, "db load_driver: alias is not valid UTF-8".to_string()))?
                .to_string();
            if !is_valid_driver_ident(&alias) {
                return Err((400, format!("db load_driver: invalid alias '{}'", alias)));
            }
            if !names.contains(&alias) {
                names.push(alias);
            }
        }
    }
    Ok(names)
}

fn dlerror_string() -> String {
    // SAFETY: `dlerror` returns null or a static/TLS NUL-terminated error message.
    let ptr = unsafe { libc::dlerror() };
    if ptr.is_null() {
        "dlopen failed".to_string()
    } else {
        unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned()
    }
}

const RESERVED_BUILTIN_DRIVERS: &[&str] = &["sqlite", "postgresql", "postgres", "duckdb"];

pub fn load_driver_path(path: &str) -> Result<(), (i32, String)> {
    let canonical = validate_plugin_path(path)?;
    {
        let reg = PLUGIN_REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
        if reg.iter().any(|p| p.canonical_path == canonical) {
            return Ok(());
        }
    }

    let cpath = CString::new(canonical.to_string_lossy().as_bytes())
        .map_err(|_| (400, "db load_driver: path contains NUL byte".to_string()))?;

    // SAFETY: `cpath` is a canonicalized regular file checked against world-write permissions.
    let handle = unsafe { libc::dlopen(cpath.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    if handle.is_null() {
        return Err((400, format!("db load_driver: {}", dlerror_string())));
    }

    let sym_name = c"llm_db_driver_init_v1";
    // SAFETY: `handle` is an open shared object from `dlopen` above.
    let sym = unsafe { libc::dlsym(handle, sym_name.as_ptr()) };
    if sym.is_null() {
        let err = dlerror_string();
        // SAFETY: `handle` is a valid non-null `dlopen` handle not registered in `PLUGIN_REGISTRY`.
        unsafe { libc::dlclose(handle) };
        return Err((
            400,
            format!(
                "db load_driver: symbol 'llm_db_driver_init_v1' not found: {}",
                err
            ),
        ));
    }

    // SAFETY: `sym` resolved cleanly from `dlsym` matching `LlmDriverInitV1Fn` signature.
    let init_fn: LlmDriverInitV1Fn = unsafe { std::mem::transmute(sym) };
    let mut desc = LlmDriverV1::default();
    rt::clear_error();
    let rc = unsafe { init_fn(&HOST_API_V1, &mut desc) };
    if rc != 0 {
        let ec = rt::error_code();
        let em = rt::error_msg();
        // SAFETY: `handle` is a valid non-null `dlopen` handle; init failed so unload it.
        unsafe { libc::dlclose(handle) };
        let code = if ec != 0 {
            ec
        } else if (400..=599).contains(&rc) {
            rc
        } else {
            400
        };
        let msg = if em.is_empty() {
            format!("db load_driver: driver init returned {}", rc)
        } else {
            em
        };
        return Err((code, msg));
    }

    let names = match validate_driver_vtable(&desc) {
        Ok(n) => n,
        Err(e) => {
            if let Some(sh) = desc.shutdown {
                sh();
            }
            // SAFETY: `handle` is valid and `validate_driver_vtable` rejected registration.
            unsafe { libc::dlclose(handle) };
            return Err(e);
        }
    };

    for n in &names {
        if RESERVED_BUILTIN_DRIVERS.contains(&n.as_str()) || has_registered_driver(n) {
            if let Some(sh) = desc.shutdown {
                sh();
            }
            // SAFETY: `handle` is valid and registration was rejected due to name conflict.
            unsafe { libc::dlclose(handle) };
            return Err((
                409,
                format!(
                    "db load_driver: driver '{}' conflicts with an existing or built-in driver",
                    n
                ),
            ));
        }
    }

    let driver = Arc::new(PluginDriver { vtable: desc });
    let mut reg = PLUGIN_REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    for n in &names {
        register_dynamic_driver(n.clone(), Arc::clone(&driver) as Arc<dyn DbDriver>);
    }
    reg.push(LoadedPlugin {
        canonical_path: canonical,
        dl_handle: handle,
        names,
        shutdown: desc.shutdown,
    });
    SHUTDOWN_REGISTERED.call_once(|| rt::register_shutdown_hook(unload_all_plugins));
    Ok(())
}

pub fn autoload_env_once() {
    if ENV_AUTOLOADED.swap(true, Ordering::AcqRel) {
        return;
    }
    let Ok(raw) = std::env::var("LLM_DB_DRIVER_PATH") else {
        return;
    };
    let ext = if cfg!(target_os = "macos") { ".dylib" } else { ".so" };
    for entry in raw.split(':').map(str::trim).filter(|s| !s.is_empty()) {
        let p = Path::new(entry);
        if p.is_file() {
            if let Err((code, msg)) = load_driver_path(entry) {
                eprintln!("llmlang: LLM_DB_DRIVER_PATH skipped '{}' ({}): {}", entry, code, msg);
            }
        } else if p.is_dir() {
            if let Ok(rd) = std::fs::read_dir(p) {
                let mut candidates: Vec<PathBuf> = rd
                    .filter_map(|e| e.ok().map(|x| x.path()))
                    .filter(|cand| {
                        cand.file_name()
                            .and_then(|n| n.to_str())
                            .map(|s| s.starts_with("libllm_driver_") && s.ends_with(ext))
                            .unwrap_or(false)
                    })
                    .collect();
                candidates.sort();
                for cand in candidates {
                    let s = cand.to_string_lossy();
                    if let Err((code, msg)) = load_driver_path(&s) {
                        eprintln!("llmlang: LLM_DB_DRIVER_PATH skipped '{}' ({}): {}", s, code, msg);
                    }
                }
            }
        }
    }
}

pub fn unload_all_plugins() {
    let plugins: Vec<LoadedPlugin> = {
        let mut reg = PLUGIN_REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *reg)
    };
    for p in plugins.into_iter().rev() {
        unregister_dynamic_drivers(&p.names);
        if let Some(sh) = p.shutdown {
            sh();
        }
        // SAFETY: `p.dl_handle` was opened by `dlopen` in `load_driver_path` and unregistered above.
        unsafe { libc::dlclose(p.dl_handle) };
    }
}

#[no_mangle]
pub extern "C" fn llm_db_load_driver(path_ptr: i64) -> i64 {
    rt::guard("llm_db_load_driver", 0, || {
        let Some(path) = rt::arg_cstr_string(path_ptr) else {
            rt::set_error(400, "db load_driver: null path");
            return 0;
        };
        match load_driver_path(&path) {
            Ok(()) => {
                rt::clear_error();
                1
            }
            Err((code, msg)) => {
                rt::set_error(code, &msg);
                0
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn db_load_driver(path_ptr: i64) -> i64 {
    llm_db_load_driver(path_ptr)
}

#[no_mangle]
pub extern "C" fn llm_db_load_driver_cstr(path: *const c_char) -> c_int {
    if path.is_null() {
        rt::set_error(400, "db load_driver: null path");
        return 0;
    }
    // SAFETY: called from compiler-generated constructor with a C string literal.
    let s = unsafe { CStr::from_ptr(path) }.to_string_lossy();
    match load_driver_path(&s) {
        Ok(()) => {
            rt::clear_error();
            1
        }
        Err((code, msg)) => {
            eprintln!("llmlang: failed to load driver plugin '{}': {}", s, msg);
            rt::set_error(code, &msg);
            0
        }
    }
}

#[no_mangle]
pub extern "C" fn llm_db_unload_plugins() {
    unload_all_plugins();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::offset_of;

    #[test]
    fn host_and_driver_v1_abi_layout() {
        assert_eq!(HOST_API_V1.magic, LLM_DRIVER_ABI_MAGIC);
        assert_eq!(HOST_API_V1.abi_version, LLM_DRIVER_ABI_VERSION);
        assert_eq!(HOST_API_V1.struct_size as usize, size_of::<LlmHostApiV1>());
        assert_eq!(offset_of!(LlmHostApiV1, new_string), 16);
        assert_eq!(offset_of!(LlmDriverV1, name), 16);
        assert_eq!(offset_of!(LlmDriverV1, connect), 32);
    }

    #[test]
    fn path_security_and_abi_validation_errors() {
        assert_eq!(load_driver_path("").unwrap_err().0, 400);
        assert_eq!(load_driver_path("relative/drv.so").unwrap_err().0, 403);
        assert_eq!(load_driver_path("/tmp/../etc/passwd").unwrap_err().0, 403);
        assert_eq!(load_driver_path("/nonexistent/dir/libmissing_drv.so").unwrap_err().0, 404);

        let mut bad = LlmDriverV1::default();
        assert_eq!(validate_driver_vtable(&bad).unwrap_err().0, 400);
        bad.magic = LLM_DRIVER_ABI_MAGIC;
        bad.abi_version = 99;
        assert_eq!(validate_driver_vtable(&bad).unwrap_err().0, 400);
        bad.abi_version = LLM_DRIVER_ABI_VERSION;
        bad.struct_size = 8;
        assert_eq!(validate_driver_vtable(&bad).unwrap_err().0, 400);
    }
}
