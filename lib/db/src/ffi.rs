use llm_rt_sys as rt;
use llm_rt_sys::raw::DatabaseDriver;
use std::ffi::{c_char, c_int, c_long, CString};
use std::mem::size_of;
use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use crate::binding::llm_db_connect_binding;
use crate::params::{DbConn, DbDriver, DbError, DbParams};

const LLM_RT_MAGIC: u32 = 0x4C4C_4D52;
const LLM_RT_IMMORTAL: u32 = 0xFFFF_FFFF;

#[repr(C)]
struct LlmRtHeader {
    magic: u32,
    ty: u32,
    ref_cnt: AtomicU32,
}

#[repr(C)]
struct NullSentinel {
    header: LlmRtHeader,
    text: [u8; 4],
}

/// The NULL sentinel: laid out identically to an `llm_rt_alloc`'d string so
/// text code that ignores NULL sees `""`, and `llm_dup`/`llm_drop` skip it.
static G_NULL: NullSentinel = NullSentinel {
    header: LlmRtHeader {
        magic: LLM_RT_MAGIC,
        ty: rt::RT_TYPE_STRING,
        ref_cnt: AtomicU32::new(LLM_RT_IMMORTAL),
    },
    text: [0, 0, 0, 0],
};

// ------------------------------------------------------------ safe Rust driver API

enum ResolvedDriver {
    Static(&'static dyn DbDriver),
    Dynamic(Arc<dyn DbDriver>),
}

impl ResolvedDriver {
    fn connect(&self, conn_str: &str) -> Result<Arc<dyn DbConn>, DbError> {
        match self {
            ResolvedDriver::Static(d) => d.connect(conn_str),
            ResolvedDriver::Dynamic(d) => d.connect(conn_str),
        }
    }
}

static STATIC_RUST_DRIVERS: Mutex<[Option<&'static dyn DbDriver>; 16]> = Mutex::new([None; 16]);
static DYNAMIC_DRIVERS: Mutex<Vec<(String, Arc<dyn DbDriver>)>> = Mutex::new(Vec::new());

pub fn register_rust_driver(driver: &'static dyn DbDriver) {
    let mut reg = STATIC_RUST_DRIVERS.lock().unwrap_or_else(|e| e.into_inner());
    for slot in reg.iter_mut() {
        if let Some(existing) = slot {
            if existing.name() == driver.name() {
                *slot = Some(driver);
                return;
            }
        }
    }
    for slot in reg.iter_mut() {
        if slot.is_none() {
            *slot = Some(driver);
            return;
        }
    }
}

pub(crate) fn register_dynamic_driver(name: String, driver: Arc<dyn DbDriver>) {
    let mut reg = DYNAMIC_DRIVERS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(slot) = reg.iter_mut().find(|(n, _)| n == &name) {
        slot.1 = driver;
    } else {
        reg.push((name, driver));
    }
}

pub(crate) fn has_registered_driver(name: &str) -> bool {
    {
        let reg = STATIC_RUST_DRIVERS.lock().unwrap_or_else(|e| e.into_inner());
        if reg.iter().flatten().any(|d| d.name() == name) {
            return true;
        }
    }
    {
        let reg = DYNAMIC_DRIVERS.lock().unwrap_or_else(|e| e.into_inner());
        if reg.iter().any(|(n, _)| n == name) {
            return true;
        }
    }
    if let Ok(cname) = CString::new(name) {
        return !db_find_driver(cname.as_ptr()).is_null();
    }
    false
}

pub(crate) fn unregister_dynamic_drivers(names: &[String]) {
    let mut reg = DYNAMIC_DRIVERS.lock().unwrap_or_else(|e| e.into_inner());
    reg.retain(|(n, _)| !names.iter().any(|drop_name| drop_name == n));
    if reg.is_empty() {
        *reg = Vec::new();
    }
}

fn find_rust_driver(name: &str) -> Option<ResolvedDriver> {
    {
        let reg = STATIC_RUST_DRIVERS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(d) = reg.iter().flatten().find(|d| d.name() == name).copied() {
            return Some(ResolvedDriver::Static(d));
        }
    }
    let reg = DYNAMIC_DRIVERS.lock().unwrap_or_else(|e| e.into_inner());
    reg.iter()
        .find(|(n, _)| n == name)
        .map(|(_, d)| ResolvedDriver::Dynamic(Arc::clone(d)))
}

#[repr(C)]
struct LlmDbConn {
    ty: c_int, // 4 = RT_TYPE_DB
    driver: *mut DatabaseDriver,
    conn: c_long,
    last_error: Mutex<String>,
    rust_conn: Option<Arc<dyn DbConn>>,
}

impl LlmDbConn {
    #[inline]
    fn driver(&self) -> Option<&DatabaseDriver> {
        // SAFETY: registered `DatabaseDriver` descriptors live for `'static`.
        unsafe { self.driver.as_ref() }
    }

    fn set_last_error(&self, msg: &str) {
        let mut g = self.last_error.lock().unwrap_or_else(|e| e.into_inner());
        g.clear();
        g.push_str(msg);
    }

    fn last_error_string(&self) -> String {
        self.last_error.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

fn with_db_conn<R>(conn_ptr: i64, f: impl FnOnce(&LlmDbConn) -> R) -> Option<R> {
    let (ty, owned) = rt::probe_and_dup(conn_ptr)?;
    let _guard = if owned { Some(rt::RtVal::from_raw(conn_ptr)) } else { None };
    if ty != rt::RT_TYPE_DB {
        return None;
    }
    // SAFETY: verified live `RT_TYPE_DB` allocation pinned by `_guard`.
    let conn = unsafe { &*(conn_ptr as *const LlmDbConn) };
    if conn.ty != 4 { None } else { Some(f(conn)) }
}

pub fn wrap_rust_conn(conn: Arc<dyn DbConn>) -> i64 {
    let ptr = rt::rt_alloc(size_of::<LlmDbConn>(), rt::RT_TYPE_DB) as *mut LlmDbConn;
    if ptr.is_null() {
        return 0;
    }
    // SAFETY: `ptr` is freshly allocated storage of `size_of::<LlmDbConn>()` bytes.
    unsafe {
        std::ptr::write(
            ptr,
            LlmDbConn {
                ty: 4,
                driver: std::ptr::null_mut(),
                conn: 0,
                last_error: Mutex::new(String::new()),
                rust_conn: Some(conn),
            },
        );
    }
    ptr as i64
}

pub fn with_rust_conn<T: DbConn + 'static, R>(conn_ptr: i64, f: impl FnOnce(&T) -> R) -> Option<R> {
    let arc = with_db_conn(conn_ptr, |c| c.rust_conn.clone()).flatten()?;
    let concrete = arc.as_any().downcast_ref::<T>()?;
    Some(f(concrete))
}

static G_DRIVERS: AtomicPtr<DatabaseDriver> = AtomicPtr::new(std::ptr::null_mut());

#[no_mangle]
pub extern "C" fn llm_db_null() -> c_long {
    G_NULL.text.as_ptr() as c_long
}

#[no_mangle]
pub extern "C" fn llm_db_is_null(v: c_long) -> c_int {
    c_int::from(v == G_NULL.text.as_ptr() as c_long)
}

#[no_mangle]
pub extern "C" fn db_null() -> i64 {
    llm_db_null() as i64
}

#[no_mangle]
pub extern "C" fn db_is_null(v: i64) -> i64 {
    llm_db_is_null(v as c_long) as i64
}

#[no_mangle]
pub extern "C" fn llm_db_wrap(driver: *mut DatabaseDriver, raw_conn: c_long) -> c_long {
    let conn = rt::rt_alloc(size_of::<LlmDbConn>(), rt::RT_TYPE_DB) as *mut LlmDbConn;
    if conn.is_null() {
        return 0;
    }
    // SAFETY: `conn` is freshly allocated storage of `size_of::<LlmDbConn>()` bytes.
    unsafe {
        std::ptr::write(
            conn,
            LlmDbConn {
                ty: 4,
                driver,
                conn: raw_conn,
                last_error: Mutex::new(String::new()),
                rust_conn: None,
            },
        );
    }
    conn as c_long
}

#[no_mangle]
pub extern "C" fn db_param(params_soa: c_long, i: c_int) -> c_long {
    if i < 0 {
        return 0;
    }
    // SAFETY: `params_soa` is a compiler-emitted SoA layout `[count, col_0..]` with `count > 0`.
    unsafe {
        let Some(soa) = rt::SoaView::from_raw(params_soa as i64) else {
            return 0;
        };
        if soa.is_empty() { 0 } else { soa.cell(i as usize, 0) }
    }
}

// ------------------------------------------------------------ driver registry

#[no_mangle]
pub extern "C" fn db_register_driver(driver: *mut DatabaseDriver) {
    if driver.is_null() {
        return;
    }
    let mut head = G_DRIVERS.load(Ordering::Acquire);
    loop {
        // SAFETY: `driver` is a static driver descriptor not yet published in `G_DRIVERS`.
        unsafe { (*driver).next = head };
        match G_DRIVERS.compare_exchange_weak(head, driver, Ordering::Release, Ordering::Acquire) {
            Ok(_) => break,
            Err(h) => head = h,
        }
    }
}

#[no_mangle]
pub extern "C" fn db_find_driver(name: *const c_char) -> *mut DatabaseDriver {
    // SAFETY: `name` is null or a valid NUL-terminated C string.
    let Some(want) = (unsafe { rt::cstr_bytes(name) }) else {
        return std::ptr::null_mut();
    };
    let mut curr = G_DRIVERS.load(Ordering::Acquire);
    while !curr.is_null() {
        // SAFETY: `G_DRIVERS` entries are `'static` descriptors published with Release ordering.
        let (have, next) = unsafe {
            let d = &*curr;
            (rt::cstr_bytes(d.name), d.next)
        };
        if have == Some(want) {
            return curr;
        }
        curr = next;
    }
    std::ptr::null_mut()
}

fn record_c_error(conn: &LlmDbConn) {
    let Some(drv) = conn.driver() else {
        rt::set_error(500, "database error");
        return;
    };
    let err = drv
        .get_error
        .map(|f| f(conn.conn))
        .unwrap_or(std::ptr::null());
    let code = drv.error_code.map(|f| f(conn.conn)).unwrap_or(500);
    // SAFETY: `get_error` returns null or a valid NUL-terminated C string owned by the driver.
    let err_str = unsafe { rt::cstr_lossy(err) };
    conn.set_last_error(&err_str);
    let msg = if err_str.is_empty() { "database error" } else { &err_str };
    rt::set_error(code, msg);
}

#[no_mangle]
pub extern "C" fn llm_drop_db(s: c_long) {
    if s == 0 {
        return;
    }
    let _ = std::panic::catch_unwind(|| {
        let ptr = s as *mut LlmDbConn;
        // SAFETY: called only by `llm_drop` when the `RT_TYPE_DB` refcount reaches zero.
        unsafe {
            if let Some(drv) = (*ptr).driver() {
                if let Some(close_fn) = drv.close {
                    close_fn((*ptr).conn);
                }
            }
            std::ptr::drop_in_place(ptr);
        }
    });
}

// ------------------------------------------------------------ FFI entry points

pub(crate) fn connect_str(driver_name: &str, conn_str: &str) -> i64 {
    if find_rust_driver(driver_name).is_none() {
        crate::plugin::autoload_env_once();
    }
    if let Some(drv) = find_rust_driver(driver_name) {
        return match drv.connect(conn_str) {
            Ok(conn) => {
                rt::clear_error();
                wrap_rust_conn(conn)
            }
            Err(e) => {
                let code = if e.code != 0 { e.code } else { 503 };
                let msg = if e.msg.is_empty() {
                    format!("db: {} connection failed", driver_name)
                } else {
                    e.msg
                };
                rt::set_error(code, &msg);
                0
            }
        };
    }

    let Ok(c_drv) = CString::new(driver_name) else {
        return 0;
    };
    let Ok(c_conn) = CString::new(conn_str) else {
        return 0;
    };
    let drv = db_find_driver(c_drv.as_ptr());
    if drv.is_null() {
        rt::set_error(
            501,
            &format!(
                "db: no driver '{}' (link it: I sqlite enabled, I pg enabled, I duckdb enabled, I redis enabled or I mongodb enabled)",
                driver_name
            ),
        );
        return 0;
    }
    // SAFETY: `drv` was returned by `db_find_driver` from the `'static` registry.
    let Some(connect_fn) = (unsafe { (*drv).connect }) else {
        rt::set_error(501, "db: driver cannot connect directly");
        return 0;
    };
    let raw_conn = connect_fn(c_conn.as_ptr());
    if raw_conn == 0 {
        if rt::error_code() == 0 {
            rt::set_error(503, &format!("db: {} connection failed", driver_name));
        }
        return 0;
    }
    llm_db_wrap(drv, raw_conn) as i64
}

#[no_mangle]
pub extern "C" fn llm_db_connect(driver_name_ptr: i64, conn_str_ptr: i64) -> i64 {
    rt::guard("llm_db_connect", 0, || {
        let Some(drv) = rt::arg_cstr_string(driver_name_ptr) else {
            return 0;
        };
        let Some(conn) = rt::arg_cstr_string(conn_str_ptr) else {
            return 0;
        };
        connect_str(&drv, &conn)
    })
}

#[no_mangle]
pub extern "C" fn llm_db_query(
    conn_ptr: i64,
    sql_ptr: i64,
    fields_csv_ptr: i64,
    params_soa: i64,
) -> i64 {
    rt::guard("llm_db_query", 0, || {
        let Some(sql) = rt::arg_cstr_string(sql_ptr) else {
            if rt::error_code() == 0 {
                rt::set_error(
                    400,
                    "db query: no connection (db connect failed or was not called)",
                );
            }
            return 0;
        };
        let Some(fields_csv) = rt::arg_cstr_string(fields_csv_ptr) else {
            if rt::error_code() == 0 {
                rt::set_error(
                    400,
                    "db query: no connection (db connect failed or was not called)",
                );
            }
            return 0;
        };
        let Some(res) = with_db_conn(conn_ptr, |conn| {
            if let Some(ref rc) = conn.rust_conn {
                let rc = Arc::clone(rc);
                let params = DbParams::from_soa(params_soa);
                return match rc.query(&sql, &fields_csv, &params) {
                    Ok(soa) => {
                        rt::clear_error();
                        soa
                    }
                    Err(e) => {
                        conn.set_last_error(&e.msg);
                        let code = if e.code != 0 { e.code } else { 500 };
                        let msg = if e.msg.is_empty() { "database error" } else { &e.msg };
                        rt::set_error(code, msg);
                        0
                    }
                };
            }
            let Some(query_fn) = conn.driver().and_then(|d| d.query) else {
                return 0;
            };
            let res = query_fn(
                conn.conn,
                sql_ptr as *const c_char,
                fields_csv_ptr as *const c_char,
                params_soa as c_long,
            );
            if res == 0 {
                record_c_error(conn);
            } else {
                rt::clear_error();
            }
            res as i64
        }) else {
            if rt::error_code() == 0 {
                rt::set_error(
                    400,
                    "db query: no connection (db connect failed or was not called)",
                );
            }
            return 0;
        };
        res
    })
}

#[no_mangle]
pub extern "C" fn llm_db_exec(conn_ptr: i64, sql_ptr: i64, params_soa: i64) -> i64 {
    rt::guard("llm_db_exec", -1, || {
        let Some(sql) = rt::arg_cstr_string(sql_ptr) else {
            if rt::error_code() == 0 {
                rt::set_error(
                    400,
                    "db exec: no connection (db connect failed or was not called)",
                );
            }
            return -1;
        };
        let Some(res) = with_db_conn(conn_ptr, |conn| {
            if let Some(ref rc) = conn.rust_conn {
                let rc = Arc::clone(rc);
                let params = DbParams::from_soa(params_soa);
                return match rc.exec(&sql, &params) {
                    Ok(n) => {
                        rt::clear_error();
                        n
                    }
                    Err(e) => {
                        conn.set_last_error(&e.msg);
                        let code = if e.code != 0 { e.code } else { 500 };
                        let msg = if e.msg.is_empty() { "database error" } else { &e.msg };
                        rt::set_error(code, msg);
                        -1
                    }
                };
            }
            let Some(exec_fn) = conn.driver().and_then(|d| d.exec) else {
                return -1;
            };
            let res = exec_fn(conn.conn, sql_ptr as *const c_char, params_soa as c_long);
            if res < 0 {
                record_c_error(conn);
            } else {
                rt::clear_error();
            }
            res as i64
        }) else {
            if rt::error_code() == 0 {
                rt::set_error(
                    400,
                    "db exec: no connection (db connect failed or was not called)",
                );
            }
            return -1;
        };
        res
    })
}

#[no_mangle]
pub extern "C" fn llm_db_error(conn_ptr: i64) -> i64 {
    rt::guard("llm_db_error", 0, || {
        with_db_conn(conn_ptr, |conn| rt::new_string(&conn.last_error_string()))
            .unwrap_or_else(rt::empty_string)
    })
}

// ------------------------------------------------------------ compiler wrappers

#[no_mangle]
pub extern "C" fn db_connect(driver_name_ptr: i64, conn_str_ptr: i64) -> i64 {
    llm_db_connect(driver_name_ptr, conn_str_ptr)
}

#[no_mangle]
pub extern "C" fn db_connect_binding(driver_name_ptr: i64, binding_name_ptr: i64) -> i64 {
    llm_db_connect_binding(driver_name_ptr, binding_name_ptr)
}

#[no_mangle]
pub extern "C" fn db_query(
    conn_ptr: i64,
    sql_ptr: i64,
    fields_csv_ptr: i64,
    params_soa: i64,
) -> i64 {
    llm_db_query(conn_ptr, sql_ptr, fields_csv_ptr, params_soa)
}

#[no_mangle]
pub extern "C" fn db_exec(conn_ptr: i64, sql_ptr: i64, params_soa: i64) -> i64 {
    llm_db_exec(conn_ptr, sql_ptr, params_soa)
}

#[no_mangle]
pub extern "C" fn db_error(conn_ptr: i64) -> i64 {
    llm_db_error(conn_ptr)
}

#[no_mangle]
pub extern "C" fn db_insert(conn_ptr: i64, sql_ptr: i64, rows_soa: i64) -> i64 {
    rt::guard("db_insert", -1, || {
        let Some(sql) = rt::arg_cstr_string(sql_ptr) else {
            if rt::error_code() == 0 {
                rt::set_error(
                    400,
                    "db insert: no connection (db connect failed or was not called)",
                );
            }
            return -1;
        };
        let Some(res) = with_db_conn(conn_ptr, |conn| {
            // SAFETY: `rows_soa` is a compiler-emitted SoA instance (or integer/null).
            let Some(soa) = (unsafe { rt::SoaView::from_raw(rows_soa) }) else {
                rt::set_error(400, "db insert: no rows");
                return -1;
            };
            let nfields = sql.as_bytes().iter().filter(|&&b| b == b'?').count();
            let count = soa.len();
            if let Some(ref rc) = conn.rust_conn {
                let rc = Arc::clone(rc);
                let mut done: i64 = 0;
                for r in 0..count {
                    let row_params = DbParams::from_soa_row(soa, r);
                    if let Err(e) = rc.exec(&sql, &row_params) {
                        conn.set_last_error(&e.msg);
                        let code = if e.code != 0 { e.code } else { 500 };
                        let msg = if e.msg.is_empty() { "failed" } else { &e.msg };
                        rt::set_error(code, &format!("db insert: row {}: {}", r, msg));
                        return -1;
                    }
                    done += 1;
                }
                rt::clear_error();
                return done;
            }
            let Some(exec_fn) = conn.driver().and_then(|d| d.exec) else {
                return -1;
            };
            let col_types: Vec<u8> = (0..nfields).map(|c| soa.col_type(c)).collect();
            let mut done: i64 = 0;
            for r in 0..count {
                let Some(mut row_soa) = rt::SoaBuilder::new(&col_types, 1) else {
                    rt::set_error(500, "db insert: out of memory");
                    return -1;
                };
                for c in 0..nfields {
                    // SAFETY: `c < nfields` and `r < count`.
                    let mut v = unsafe { soa.cell(c, r) };
                    if (col_types[c] == rt::SOA_COL_STR || col_types[c] == rt::SOA_COL_BYTES)
                        && v != 0
                    {
                        v = rt::dup_value(v as i64) as c_long;
                    }
                    row_soa.set(c, 0, v);
                }
                let n = exec_fn(
                    conn.conn,
                    sql_ptr as *const c_char,
                    row_soa.as_raw() as c_long,
                );
                drop(row_soa);
                if n < 0 {
                    record_c_error(conn);
                    let code = match rt::error_code() {
                        0 => 500,
                        c => c,
                    };
                    let err_str = conn.last_error_string();
                    let msg = if err_str.is_empty() { "failed" } else { &err_str };
                    rt::set_error(code, &format!("db insert: row {}: {}", r, msg));
                    return -1;
                }
                done += 1;
            }
            rt::clear_error();
            done
        }) else {
            if rt::error_code() == 0 {
                rt::set_error(
                    400,
                    "db insert: no connection (db connect failed or was not called)",
                );
            }
            return -1;
        };
        res
    })
}

#[no_mangle]
pub extern "C" fn db_get(
    conn_ptr: i64,
    sql_ptr: i64,
    fields_csv_ptr: i64,
    key_soa: i64,
) -> i64 {
    llm_db_query(conn_ptr, sql_ptr, fields_csv_ptr, key_soa)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_sentinel_layout() {
        let ptr = llm_db_null();
        assert_eq!(llm_db_is_null(ptr), 1);
        assert_eq!(llm_db_is_null(0), 0);
        assert_eq!(size_of::<LlmRtHeader>(), 12);
        let hdr = (ptr as usize - 12) as *const LlmRtHeader;
        unsafe {
            assert_eq!((*hdr).magic, LLM_RT_MAGIC);
            assert_eq!((*hdr).ty, rt::RT_TYPE_STRING);
            assert_eq!((*hdr).ref_cnt.load(Ordering::Relaxed), LLM_RT_IMMORTAL);
        }
    }

    #[test]
    fn unknown_driver_and_null_db_param_guards() {
        assert!(find_rust_driver("no_such_driver").is_none());
        assert_eq!(db_param(0, -1), 0);
        assert_eq!(db_param(0, 0), 0);
        llm_drop_db(0);
    }
}
