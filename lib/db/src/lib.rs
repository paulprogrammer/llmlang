//! Core database dispatcher, driver registry, driver v2 NULL sentinel,
//! parameter classification, `DbRows` SoA result builder, and service-binding
//! URL construction.

use llm_rt_sys as rt;
use llm_rt_sys::raw::{self, DatabaseDriver, DbRows};
use std::ffi::{c_char, c_int, c_long, c_void, CStr, CString};
use std::fs;
use std::mem::size_of;
use std::path::Path;
use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering};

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

#[repr(C)]
struct LlmDbConn {
    ty: c_int, // 4 = RT_TYPE_DB
    driver: *mut DatabaseDriver,
    conn: c_long,
    last_error: *mut c_char,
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

#[cfg(target_os = "macos")]
extern "C" {
    fn mach_vm_read_overwrite(
        target_task: libc::mach_port_t,
        address: u64,
        size: u64,
        data: u64,
        outsize: *mut u64,
    ) -> c_int;
}

#[no_mangle]
pub extern "C" fn db_param_kind(v: c_long) -> c_int {
    if llm_db_is_null(v) != 0 {
        return rt::DB_PARAM_NULL;
    }
    if !rt::maybe_ptr(v as i64) {
        return rt::DB_PARAM_INT;
    }
    let mut h = [0u32; 3];
    let h_size = size_of::<[u32; 3]>();
    let remote_addr = (v as usize).wrapping_sub(h_size);

    #[cfg(target_os = "linux")]
    {
        let local = libc::iovec {
            iov_base: h.as_mut_ptr() as *mut c_void,
            iov_len: h_size,
        };
        let remote = libc::iovec {
            iov_base: remote_addr as *mut c_void,
            iov_len: h_size,
        };
        let n = unsafe { libc::process_vm_readv(libc::getpid(), &local, 1, &remote, 1, 0) };
        if n != h_size as isize {
            return rt::DB_PARAM_INT;
        }
    }
    #[cfg(target_os = "macos")]
    {
        let mut out_size: u64 = 0;
        let kr = unsafe {
            mach_vm_read_overwrite(
                libc::mach_task_self(),
                remote_addr as u64,
                h_size as u64,
                h.as_mut_ptr() as u64,
                &mut out_size,
            )
        };
        if kr != 0 || out_size != h_size as u64 {
            return rt::DB_PARAM_INT;
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        unsafe {
            std::ptr::copy_nonoverlapping(
                remote_addr as *const u8,
                h.as_mut_ptr() as *mut u8,
                h_size,
            );
        }
    }

    let magic = h[0];
    let ty = h[1];
    if magic == LLM_RT_MAGIC && ty == rt::RT_TYPE_BYTES {
        return rt::DB_PARAM_BYTES;
    }
    if ty == rt::RT_TYPE_STRING && (magic == LLM_RT_MAGIC || magic == 0) {
        return rt::DB_PARAM_TEXT;
    }
    rt::DB_PARAM_INT
}

#[no_mangle]
pub extern "C" fn llm_db_wrap(driver: *mut DatabaseDriver, raw_conn: c_long) -> c_long {
    let conn = unsafe { raw::llm_rt_alloc(size_of::<LlmDbConn>(), rt::RT_TYPE_DB) as *mut LlmDbConn };
    if conn.is_null() {
        return 0;
    }
    unsafe {
        (*conn).ty = 4;
        (*conn).driver = driver;
        (*conn).conn = raw_conn;
        (*conn).last_error = std::ptr::null_mut();
    }
    conn as c_long
}

#[no_mangle]
pub extern "C" fn db_cell_is_string(v: c_long) -> c_int {
    unsafe { raw::llm_rt_is_type(v, rt::RT_TYPE_STRING) }
}

#[no_mangle]
pub extern "C" fn db_param(params_soa: c_long, i: c_int) -> c_long {
    if !rt::maybe_ptr(params_soa as i64) || i < 0 {
        return 0;
    }
    unsafe {
        let inst = params_soa as *const c_long;
        if inst.is_null() || *inst <= 0 {
            return 0;
        }
        let col = *inst.add((i as usize) + 1) as *const c_long;
        if col.is_null() {
            0
        } else {
            *col
        }
    }
}

// ------------------------------------------------------------ DbRows builder

#[no_mangle]
pub extern "C" fn db_rows_init(r: *mut DbRows, nfields: c_int) {
    if r.is_null() {
        return;
    }
    let cols = if nfields > 0 { nfields as usize } else { 1 };
    let cap: usize = 16;
    unsafe {
        (*r).nfields = nfields;
        (*r).count = 0;
        (*r).cap = cap as c_long;
        (*r).cells = libc::malloc(cap * cols * size_of::<c_long>()) as *mut c_long;
        (*r).owned_vals = std::ptr::null_mut();
        (*r).n_owned = 0;
        (*r).cap_owned = 0;
    }
}

#[no_mangle]
pub extern "C" fn db_rows_add(r: *mut DbRows, row: *const c_long, owned: *const u8) {
    if r.is_null() || row.is_null() {
        return;
    }
    unsafe {
        let r = &mut *r;
        let nf = r.nfields.max(0) as usize;
        if !owned.is_null() {
            for c in 0..nf {
                if *owned.add(c) == 0 {
                    continue;
                }
                if r.n_owned == r.cap_owned {
                    r.cap_owned = if r.cap_owned != 0 { r.cap_owned * 2 } else { 64 };
                    r.owned_vals = libc::realloc(
                        r.owned_vals as *mut c_void,
                        (r.cap_owned as usize) * size_of::<c_long>(),
                    ) as *mut c_long;
                }
                *r.owned_vals.add(r.n_owned as usize) = *row.add(c);
                r.n_owned += 1;
            }
        }
        let stride = nf.max(1);
        if r.count == r.cap {
            r.cap *= 2;
            r.cells = libc::realloc(
                r.cells as *mut c_void,
                (r.cap as usize) * stride * size_of::<c_long>(),
            ) as *mut c_long;
        }
        if nf > 0 {
            std::ptr::copy_nonoverlapping(
                row,
                r.cells.add((r.count as usize) * nf),
                nf,
            );
        }
        r.count += 1;
    }
}

#[no_mangle]
pub extern "C" fn db_rows_finish(r: *mut DbRows) -> c_long {
    if r.is_null() {
        return 0;
    }
    unsafe {
        let r = &mut *r;
        let nf = r.nfields.max(0) as usize;
        let count = r.count.max(0) as usize;
        let instance = libc::malloc((nf + 1) * size_of::<c_long>()) as *mut c_long;
        *instance = count as c_long;
        let alloc_rows = count.max(1);
        for c in 0..nf {
            let col = libc::malloc(alloc_rows * size_of::<c_long>()) as *mut c_long;
            for i in 0..count {
                *col.add(i) = *r.cells.add(i * nf + c);
            }
            *instance.add(c + 1) = col as c_long;
        }
        libc::free(r.cells as *mut c_void);
        r.cells = std::ptr::null_mut();
        raw::llm_soa_adopt_cells(instance as *mut c_void, r.owned_vals, r.n_owned);
        libc::free(r.owned_vals as *mut c_void);
        r.owned_vals = std::ptr::null_mut();
        r.n_owned = 0;
        r.cap_owned = 0;
        instance as c_long
    }
}

#[no_mangle]
pub extern "C" fn db_rows_abort(r: *mut DbRows) {
    if r.is_null() {
        return;
    }
    unsafe {
        let r = &mut *r;
        for i in 0..(r.n_owned.max(0) as usize) {
            rt::drop_value(*r.owned_vals.add(i) as i64);
        }
        libc::free(r.owned_vals as *mut c_void);
        r.owned_vals = std::ptr::null_mut();
        r.n_owned = 0;
        r.cap_owned = 0;
        libc::free(r.cells as *mut c_void);
        r.cells = std::ptr::null_mut();
        r.count = 0;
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
        unsafe { (*driver).next = head };
        match G_DRIVERS.compare_exchange_weak(head, driver, Ordering::Release, Ordering::Acquire) {
            Ok(_) => break,
            Err(h) => head = h,
        }
    }
}

#[no_mangle]
pub extern "C" fn db_find_driver(name: *const c_char) -> *mut DatabaseDriver {
    if name.is_null() {
        return std::ptr::null_mut();
    }
    let want = unsafe { CStr::from_ptr(name) }.to_bytes();
    let mut curr = G_DRIVERS.load(Ordering::Acquire);
    while !curr.is_null() {
        let d = unsafe { &*curr };
        if !d.name.is_null() {
            let have = unsafe { CStr::from_ptr(d.name) }.to_bytes();
            if have == want {
                return curr;
            }
        }
        curr = d.next;
    }
    std::ptr::null_mut()
}

fn malloc_cstr(s: *const c_char) -> *mut c_char {
    if s.is_null() {
        return std::ptr::null_mut();
    }
    let bytes = unsafe { CStr::from_ptr(s) }.to_bytes();
    let p = unsafe { libc::malloc(bytes.len() + 1) as *mut u8 };
    if p.is_null() {
        return std::ptr::null_mut();
    }
    unsafe {
        if !bytes.is_empty() {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        }
        *p.add(bytes.len()) = 0;
    }
    p as *mut c_char
}

unsafe fn record_error(conn: &mut LlmDbConn) {
    let drv = &*conn.driver;
    let err = drv
        .get_error
        .map(|f| f(conn.conn))
        .unwrap_or(std::ptr::null());
    if !conn.last_error.is_null() {
        libc::free(conn.last_error as *mut c_void);
        conn.last_error = std::ptr::null_mut();
    }
    conn.last_error = malloc_cstr(err);
    let code = drv.error_code.map(|f| f(conn.conn)).unwrap_or(500);
    let msg = if !err.is_null() && *err != 0 {
        CStr::from_ptr(err).to_string_lossy().into_owned()
    } else {
        "database error".to_string()
    };
    rt::set_error(code, &msg);
}

#[no_mangle]
pub extern "C" fn llm_drop_db(s: c_long) {
    if s == 0 {
        return;
    }
    let _ = std::panic::catch_unwind(|| unsafe {
        let conn = &mut *(s as *mut LlmDbConn);
        if !conn.driver.is_null() {
            if let Some(close_fn) = (*conn.driver).close {
                close_fn(conn.conn);
            }
        }
        if !conn.last_error.is_null() {
            libc::free(conn.last_error as *mut c_void);
            conn.last_error = std::ptr::null_mut();
        }
    });
}

// ------------------------------------------------------------ FFI entry points

fn connect_cstr(driver_name: *const c_char, conn_str: *const c_char) -> i64 {
    if driver_name.is_null() || conn_str.is_null() {
        return 0;
    }
    let drv = db_find_driver(driver_name);
    if drv.is_null() {
        let name_s = unsafe { CStr::from_ptr(driver_name) }.to_string_lossy();
        rt::set_error(
            501,
            &format!(
                "db: no driver '{}' (link it: I sqlite enabled, I pg enabled or I duckdb enabled)",
                name_s
            ),
        );
        return 0;
    }
    let Some(connect_fn) = (unsafe { (*drv).connect }) else {
        rt::set_error(501, "db: driver cannot connect directly");
        return 0;
    };
    let raw_conn = connect_fn(conn_str);
    if raw_conn == 0 {
        if rt::error_code() == 0 {
            let name_s = unsafe { CStr::from_ptr(driver_name) }.to_string_lossy();
            rt::set_error(503, &format!("db: {} connection failed", name_s));
        }
        return 0;
    }
    llm_db_wrap(drv, raw_conn) as i64
}

#[no_mangle]
pub extern "C" fn llm_db_connect(driver_name_ptr: i64, conn_str_ptr: i64) -> i64 {
    rt::guard("llm_db_connect", 0, || {
        connect_cstr(
            driver_name_ptr as *const c_char,
            conn_str_ptr as *const c_char,
        )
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
        let conn = conn_ptr as *mut LlmDbConn;
        let sql = sql_ptr as *const c_char;
        let fields_csv = fields_csv_ptr as *const c_char;
        if conn.is_null()
            || unsafe { (*conn).ty } != 4
            || sql.is_null()
            || fields_csv.is_null()
        {
            if rt::error_code() == 0 {
                rt::set_error(
                    400,
                    "db query: no connection (db connect failed or was not called)",
                );
            }
            return 0;
        }
        let conn = unsafe { &mut *conn };
        let Some(query_fn) = (unsafe { (*conn.driver).query }) else {
            return 0;
        };
        let res = query_fn(conn.conn, sql, fields_csv, params_soa as c_long);
        if res == 0 {
            unsafe { record_error(conn) };
        } else {
            rt::clear_error();
        }
        res as i64
    })
}

#[no_mangle]
pub extern "C" fn llm_db_exec(conn_ptr: i64, sql_ptr: i64, params_soa: i64) -> i64 {
    rt::guard("llm_db_exec", -1, || {
        let conn = conn_ptr as *mut LlmDbConn;
        let sql = sql_ptr as *const c_char;
        if conn.is_null() || unsafe { (*conn).ty } != 4 || sql.is_null() {
            if rt::error_code() == 0 {
                rt::set_error(
                    400,
                    "db exec: no connection (db connect failed or was not called)",
                );
            }
            return -1;
        }
        let conn = unsafe { &mut *conn };
        let Some(exec_fn) = (unsafe { (*conn.driver).exec }) else {
            return -1;
        };
        let res = exec_fn(conn.conn, sql, params_soa as c_long);
        if res < 0 {
            unsafe { record_error(conn) };
        } else {
            rt::clear_error();
        }
        res as i64
    })
}

#[no_mangle]
pub extern "C" fn llm_db_error(conn_ptr: i64) -> i64 {
    rt::guard("llm_db_error", 0, || {
        let conn = conn_ptr as *const LlmDbConn;
        if conn.is_null() || unsafe { (*conn).ty } != 4 {
            return rt::new_string("");
        }
        let err = unsafe { (*conn).last_error };
        if err.is_null() {
            rt::new_string("")
        } else {
            unsafe { raw::llm_rt_strdup(err) as i64 }
        }
    })
}

// ------------------------------------------------------------ service bindings

fn userinfo_encode(inp: &str) -> String {
    let mut out = String::with_capacity(inp.len());
    for &b in inp.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn read_binding_file(dir: &Path, key: &str) -> Option<String> {
    let text = fs::read_to_string(dir.join(key)).ok()?;
    let first = text.lines().next().unwrap_or("");
    let trimmed = first.trim_end_matches(|c| matches!(c, '\n' | '\r' | ' ' | '\t'));
    Some(trimmed.to_string())
}

fn build_binding_conn_str(root: &str, driver_name: &str, binding_name: &str) -> String {
    let dir = Path::new(root).join(binding_name);
    if let Some(url) = read_binding_file(&dir, "url")
        .or_else(|| read_binding_file(&dir, "connection-string"))
    {
        return url;
    }
    if driver_name == "sqlite" {
        if let Some(p) = read_binding_file(&dir, "database")
            .or_else(|| read_binding_file(&dir, "path"))
        {
            return format!("sqlite://{}", p);
        }
        return String::new();
    }
    let Some(host) = read_binding_file(&dir, "host") else {
        return String::new();
    };
    let port = read_binding_file(&dir, "port");
    let username = read_binding_file(&dir, "username")
        .or_else(|| read_binding_file(&dir, "user"))
        .map(|u| userinfo_encode(&u));
    let password = read_binding_file(&dir, "password").map(|p| userinfo_encode(&p));
    let database = read_binding_file(&dir, "database");

    let mut url = format!("{}://", driver_name);
    if let Some(u) = username {
        url.push_str(&u);
        if let Some(p) = password {
            url.push(':');
            url.push_str(&p);
        }
        url.push('@');
    }
    url.push_str(&host);
    if let Some(port) = port {
        url.push(':');
        url.push_str(&port);
    }
    if let Some(db) = database {
        url.push('/');
        url.push_str(&db);
    }
    url
}

#[no_mangle]
pub extern "C" fn llm_db_connect_binding(driver_name_ptr: i64, binding_name_ptr: i64) -> i64 {
    rt::guard("llm_db_connect_binding", 0, || {
        let drv_p = driver_name_ptr as *const c_char;
        let bind_p = binding_name_ptr as *const c_char;
        if drv_p.is_null() || bind_p.is_null() {
            return 0;
        }
        let driver_name = unsafe { CStr::from_ptr(drv_p) }.to_str().unwrap_or("");
        let binding_name = unsafe { CStr::from_ptr(bind_p) }.to_str().unwrap_or("");
        let root = std::env::var("SERVICE_BINDING_ROOT")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "/bindings".to_string());
        let conn_str = build_binding_conn_str(&root, driver_name, binding_name);
        let c_conn = CString::new(conn_str).unwrap_or_else(|_| CString::new("").unwrap());
        connect_cstr(drv_p, c_conn.as_ptr())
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
        let conn = conn_ptr as *mut LlmDbConn;
        let sql = sql_ptr as *const c_char;
        if conn.is_null() || unsafe { (*conn).ty } != 4 || sql.is_null() {
            if rt::error_code() == 0 {
                rt::set_error(
                    400,
                    "db insert: no connection (db connect failed or was not called)",
                );
            }
            return -1;
        }
        if !rt::maybe_ptr(rows_soa) {
            rt::set_error(400, "db insert: no rows");
            return -1;
        }
        let conn = unsafe { &mut *conn };
        let Some(exec_fn) = (unsafe { (*conn.driver).exec }) else {
            return -1;
        };
        let nfields = unsafe { CStr::from_ptr(sql) }
            .to_bytes()
            .iter()
            .filter(|&&b| b == b'?')
            .count();
        let inst = rows_soa as *const c_long;
        let count = unsafe { *inst };
        let mut view = vec![0 as c_long; nfields + 1];
        view[0] = 1;
        let mut done: i64 = 0;
        for r in 0..count {
            for c in 0..nfields {
                let col = unsafe { *inst.add(c + 1) as *const c_long };
                view[c + 1] = unsafe { col.add(r as usize) as c_long };
            }
            let n = exec_fn(conn.conn, sql, view.as_ptr() as c_long);
            if n < 0 {
                unsafe { record_error(conn) };
                let code = match rt::error_code() {
                    0 => 500,
                    c => c,
                };
                let msg = if conn.last_error.is_null() {
                    "failed".to_string()
                } else {
                    unsafe { CStr::from_ptr(conn.last_error) }
                        .to_string_lossy()
                        .into_owned()
                };
                rt::set_error(code, &format!("db insert: row {}: {}", r, msg));
                return -1;
            }
            done += 1;
        }
        rt::clear_error();
        done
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
    fn userinfo_percent_encoding() {
        assert_eq!(userinfo_encode("alice_1-2.3~"), "alice_1-2.3~");
        assert_eq!(
            userinfo_encode("s3cret/with@odd:chars"),
            "s3cret%2Fwith%40odd%3Achars"
        );
    }

    #[test]
    fn binding_url_construction() {
        let base = std::env::temp_dir().join(format!("llm-db-bind-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("pg1")).unwrap();
        fs::write(base.join("pg1/host"), "db.internal\n").unwrap();
        fs::write(base.join("pg1/port"), "5432\n").unwrap();
        fs::write(base.join("pg1/username"), "app").unwrap();
        fs::write(base.join("pg1/password"), "p@ss:word/1").unwrap();
        fs::write(base.join("pg1/database"), "ledger\n").unwrap();

        fs::create_dir_all(base.join("sq1")).unwrap();
        fs::write(base.join("sq1/path"), "/tmp/a.db\n").unwrap();

        fs::create_dir_all(base.join("direct")).unwrap();
        fs::write(base.join("direct/url"), "postgresql://direct/db  \n").unwrap();

        let root = base.to_str().unwrap();
        assert_eq!(
            build_binding_conn_str(root, "postgresql", "pg1"),
            "postgresql://app:p%40ss%3Aword%2F1@db.internal:5432/ledger"
        );
        assert_eq!(
            build_binding_conn_str(root, "sqlite", "sq1"),
            "sqlite:///tmp/a.db"
        );
        assert_eq!(
            build_binding_conn_str(root, "postgresql", "direct"),
            "postgresql://direct/db"
        );

        let _ = fs::remove_dir_all(&base);
    }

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
}
