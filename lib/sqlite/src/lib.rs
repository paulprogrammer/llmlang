//! SQLite driver (database driver v2) for `I db connect "sqlite" path`.
//!
//! Linked via `I sqlite enabled` or when the source names the `"sqlite"` driver
//! literally (`lib/sqlite/component.toml`).

use llm_rt_sys as rt;
use llm_rt_sys::raw::{self, DatabaseDriver, DbRows, SyncDatabaseDriver};

#[cfg(test)]
extern crate llm_db;
#[cfg(test)]
extern crate llm_memory;
use std::ffi::{c_char, c_int, c_long, c_void, CStr, CString};

const SQLITE_OK: c_int = 0;
const SQLITE_ERROR: c_int = 1;
const SQLITE_BUSY: c_int = 5;
const SQLITE_LOCKED: c_int = 6;
const SQLITE_CONSTRAINT: c_int = 19;
const SQLITE_ROW: c_int = 100;
const SQLITE_DONE: c_int = 101;

const SQLITE_OPEN_READWRITE: c_int = 0x0000_0002;
const SQLITE_OPEN_CREATE: c_int = 0x0000_0004;
const SQLITE_OPEN_FULLMUTEX: c_int = 0x0001_0000;

const SQLITE_INTEGER: c_int = 1;
const SQLITE_BLOB: c_int = 4;
const SQLITE_NULL: c_int = 5;

const SQLITE_TRANSIENT: isize = -1;

mod ffi {
    use std::ffi::{c_char, c_int, c_void};

    #[repr(C)]
    pub struct Sqlite3 {
        _private: [u8; 0],
    }

    #[repr(C)]
    pub struct Sqlite3Stmt {
        _private: [u8; 0],
    }

    pub type DestructorFn = isize;

    #[cfg(not(test))]
    extern "C" {
        pub fn sqlite3_open_v2(
            filename: *const c_char,
            pp_db: *mut *mut Sqlite3,
            flags: c_int,
            z_vfs: *const c_char,
        ) -> c_int;
        pub fn sqlite3_close(db: *mut Sqlite3) -> c_int;
        pub fn sqlite3_close_v2(db: *mut Sqlite3) -> c_int;
        pub fn sqlite3_errmsg(db: *mut Sqlite3) -> *const c_char;
        pub fn sqlite3_prepare_v2(
            db: *mut Sqlite3,
            z_sql: *const c_char,
            n_byte: c_int,
            pp_stmt: *mut *mut Sqlite3Stmt,
            pz_tail: *mut *const c_char,
        ) -> c_int;
        pub fn sqlite3_bind_parameter_count(stmt: *mut Sqlite3Stmt) -> c_int;
        pub fn sqlite3_bind_null(stmt: *mut Sqlite3Stmt, idx: c_int) -> c_int;
        pub fn sqlite3_bind_int64(stmt: *mut Sqlite3Stmt, idx: c_int, val: i64) -> c_int;
        pub fn sqlite3_bind_text(
            stmt: *mut Sqlite3Stmt,
            idx: c_int,
            val: *const c_char,
            n: c_int,
            dtor: DestructorFn,
        ) -> c_int;
        pub fn sqlite3_bind_blob64(
            stmt: *mut Sqlite3Stmt,
            idx: c_int,
            val: *const c_void,
            n: u64,
            dtor: DestructorFn,
        ) -> c_int;
        pub fn sqlite3_step(stmt: *mut Sqlite3Stmt) -> c_int;
        pub fn sqlite3_finalize(stmt: *mut Sqlite3Stmt) -> c_int;
        pub fn sqlite3_column_count(stmt: *mut Sqlite3Stmt) -> c_int;
        pub fn sqlite3_column_type(stmt: *mut Sqlite3Stmt, col: c_int) -> c_int;
        pub fn sqlite3_column_int64(stmt: *mut Sqlite3Stmt, col: c_int) -> i64;
        pub fn sqlite3_column_blob(stmt: *mut Sqlite3Stmt, col: c_int) -> *const c_void;
        pub fn sqlite3_column_bytes(stmt: *mut Sqlite3Stmt, col: c_int) -> c_int;
        pub fn sqlite3_column_text(stmt: *mut Sqlite3Stmt, col: c_int) -> *const u8;
        pub fn sqlite3_changes(db: *mut Sqlite3) -> c_int;
    }

    #[cfg(test)]
    pub unsafe fn sqlite3_open_v2(_: *const c_char, _: *mut *mut Sqlite3, _: c_int, _: *const c_char) -> c_int { panic!("sqlite stub") }
    #[cfg(test)]
    pub unsafe fn sqlite3_close(_: *mut Sqlite3) -> c_int { panic!("sqlite stub") }
    #[cfg(test)]
    pub unsafe fn sqlite3_close_v2(_: *mut Sqlite3) -> c_int { panic!("sqlite stub") }
    #[cfg(test)]
    pub unsafe fn sqlite3_errmsg(_: *mut Sqlite3) -> *const c_char { panic!("sqlite stub") }
    #[cfg(test)]
    pub unsafe fn sqlite3_prepare_v2(_: *mut Sqlite3, _: *const c_char, _: c_int, _: *mut *mut Sqlite3Stmt, _: *mut *const c_char) -> c_int { panic!("sqlite stub") }
    #[cfg(test)]
    pub unsafe fn sqlite3_bind_parameter_count(_: *mut Sqlite3Stmt) -> c_int { panic!("sqlite stub") }
    #[cfg(test)]
    pub unsafe fn sqlite3_bind_null(_: *mut Sqlite3Stmt, _: c_int) -> c_int { panic!("sqlite stub") }
    #[cfg(test)]
    pub unsafe fn sqlite3_bind_int64(_: *mut Sqlite3Stmt, _: c_int, _: i64) -> c_int { panic!("sqlite stub") }
    #[cfg(test)]
    pub unsafe fn sqlite3_bind_text(_: *mut Sqlite3Stmt, _: c_int, _: *const c_char, _: c_int, _: DestructorFn) -> c_int { panic!("sqlite stub") }
    #[cfg(test)]
    pub unsafe fn sqlite3_bind_blob64(_: *mut Sqlite3Stmt, _: c_int, _: *const c_void, _: u64, _: DestructorFn) -> c_int { panic!("sqlite stub") }
    #[cfg(test)]
    pub unsafe fn sqlite3_step(_: *mut Sqlite3Stmt) -> c_int { panic!("sqlite stub") }
    #[cfg(test)]
    pub unsafe fn sqlite3_finalize(_: *mut Sqlite3Stmt) -> c_int { panic!("sqlite stub") }
    #[cfg(test)]
    pub unsafe fn sqlite3_column_count(_: *mut Sqlite3Stmt) -> c_int { panic!("sqlite stub") }
    #[cfg(test)]
    pub unsafe fn sqlite3_column_type(_: *mut Sqlite3Stmt, _: c_int) -> c_int { panic!("sqlite stub") }
    #[cfg(test)]
    pub unsafe fn sqlite3_column_int64(_: *mut Sqlite3Stmt, _: c_int) -> i64 { panic!("sqlite stub") }
    #[cfg(test)]
    pub unsafe fn sqlite3_column_blob(_: *mut Sqlite3Stmt, _: c_int) -> *const c_void { panic!("sqlite stub") }
    #[cfg(test)]
    pub unsafe fn sqlite3_column_bytes(_: *mut Sqlite3Stmt, _: c_int) -> c_int { panic!("sqlite stub") }
    #[cfg(test)]
    pub unsafe fn sqlite3_column_text(_: *mut Sqlite3Stmt, _: c_int) -> *const u8 { panic!("sqlite stub") }
    #[cfg(test)]
    pub unsafe fn sqlite3_changes(_: *mut Sqlite3) -> c_int { panic!("sqlite stub") }
}

struct SqliteConn {
    db: *mut ffi::Sqlite3,
    err_msg: Option<CString>,
    err_code: c_int,
}

impl SqliteConn {
    fn set_db_error(&mut self, rc: c_int) {
        let p = unsafe { ffi::sqlite3_errmsg(self.db) };
        let msg = if p.is_null() {
            CString::new("").unwrap()
        } else {
            unsafe { CStr::from_ptr(p) }.to_owned()
        };
        self.err_msg = Some(msg);
        self.err_code = map_sqlite_error(rc);
    }
}

fn map_sqlite_error(rc: c_int) -> c_int {
    match rc & 0xff {
        SQLITE_CONSTRAINT => 409,
        SQLITE_BUSY | SQLITE_LOCKED => 503,
        SQLITE_ERROR => 400,
        _ => 500,
    }
}

fn strip_scheme_bytes(b: &[u8]) -> &[u8] {
    b.strip_prefix(b"sqlite://").unwrap_or(b)
}

fn count_fields(fields_csv: &str) -> usize {
    fields_csv
        .split(',')
        .filter(|s| !s.is_empty())
        .take(32)
        .count()
}

/// Driver v2 binding: Bytes -> BLOB, NULL sentinel -> NULL, string -> TEXT,
/// anything else -> INTEGER.
unsafe fn bind_stmt_params(stmt: *mut ffi::Sqlite3Stmt, params_soa: c_long) {
    if params_soa == 0 {
        return;
    }
    let param_count = ffi::sqlite3_bind_parameter_count(stmt);
    for i in 0..param_count {
        let val = raw::db_param(params_soa, i);
        match raw::db_param_kind(val) {
            rt::DB_PARAM_NULL => {
                ffi::sqlite3_bind_null(stmt, i + 1);
            }
            rt::DB_PARAM_BYTES => {
                let mut p: *const u8 = std::ptr::null();
                let mut len: usize = 0;
                llm_bytes::llm_bytes_view(val, &mut p, &mut len);
                ffi::sqlite3_bind_blob64(
                    stmt,
                    i + 1,
                    p as *const c_void,
                    len as u64,
                    SQLITE_TRANSIENT,
                );
            }
            rt::DB_PARAM_TEXT => {
                ffi::sqlite3_bind_text(stmt, i + 1, val as *const c_char, -1, SQLITE_TRANSIENT);
            }
            _ => {
                ffi::sqlite3_bind_int64(stmt, i + 1, val as i64);
            }
        }
    }
}

extern "C" fn sqlite_connect_impl(conn_str: *const c_char) -> c_long {
    rt::guard("sqlite_connect", 0, || {
        if conn_str.is_null() {
            return 0;
        }
        let raw_s = unsafe { CStr::from_ptr(conn_str) };
        let stripped = strip_scheme_bytes(raw_s.to_bytes());
        let off = raw_s.to_bytes().len() - stripped.len();
        let path_ptr = unsafe { conn_str.add(off) };
        let mut db: *mut ffi::Sqlite3 = std::ptr::null_mut();
        let rc = unsafe {
            ffi::sqlite3_open_v2(
                path_ptr,
                &mut db,
                SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_FULLMUTEX,
                std::ptr::null(),
            )
        };
        if rc != SQLITE_OK {
            if !db.is_null() {
                unsafe { ffi::sqlite3_close(db) };
            }
            return 0;
        }
        Box::into_raw(Box::new(SqliteConn {
            db,
            err_msg: None,
            err_code: 0,
        })) as i64
    }) as c_long
}

extern "C" fn sqlite_query_impl(
    conn_val: c_long,
    sql: *const c_char,
    fields_csv: *const c_char,
    params_soa: c_long,
) -> c_long {
    rt::guard("sqlite_query", 0, || {
        if conn_val == 0 || sql.is_null() {
            return 0;
        }
        let conn = unsafe { &mut *(conn_val as *mut SqliteConn) };
        conn.err_msg = None;

        let mut stmt: *mut ffi::Sqlite3Stmt = std::ptr::null_mut();
        let rc = unsafe {
            ffi::sqlite3_prepare_v2(conn.db, sql, -1, &mut stmt, std::ptr::null_mut())
        };
        if rc != SQLITE_OK {
            conn.set_db_error(rc);
            return 0;
        }

        unsafe { bind_stmt_params(stmt, params_soa) };

        let csv = if fields_csv.is_null() {
            ""
        } else {
            unsafe { CStr::from_ptr(fields_csv) }.to_str().unwrap_or("")
        };
        let field_count = count_fields(csv);

        let mut rows = DbRows {
            nfields: 0,
            count: 0,
            cap: 0,
            cells: std::ptr::null_mut(),
            owned_vals: std::ptr::null_mut(),
            n_owned: 0,
            cap_owned: 0,
        };
        unsafe { raw::db_rows_init(&mut rows, field_count as c_int) };

        let mut row = [0 as c_long; 32];
        let mut owned = [0u8; 32];
        let mut step_rc;
        loop {
            step_rc = unsafe { ffi::sqlite3_step(stmt) };
            if step_rc != SQLITE_ROW {
                break;
            }
            let ncols = unsafe { ffi::sqlite3_column_count(stmt) };
            for c in 0..field_count {
                let col_type = if (c as c_int) < ncols {
                    unsafe { ffi::sqlite3_column_type(stmt, c as c_int) }
                } else {
                    SQLITE_NULL
                };
                owned[c] = u8::from(col_type != SQLITE_INTEGER);
                row[c] = match col_type {
                    SQLITE_INTEGER => unsafe { ffi::sqlite3_column_int64(stmt, c as c_int) as c_long },
                    SQLITE_NULL => unsafe { raw::llm_db_null() },
                    SQLITE_BLOB => unsafe {
                        let blob = ffi::sqlite3_column_blob(stmt, c as c_int);
                        let nbytes = ffi::sqlite3_column_bytes(stmt, c as c_int) as usize;
                        llm_bytes::llm_bytes_from(blob, nbytes) as c_long
                    },
                    _ => unsafe {
                        // TEXT, and REAL as SQLite's own shortest round-trip text
                        let text = ffi::sqlite3_column_text(stmt, c as c_int);
                        let ptr = if text.is_null() {
                            c"".as_ptr()
                        } else {
                            text as *const c_char
                        };
                        raw::llm_rt_strdup(ptr) as c_long
                    },
                };
            }
            unsafe { raw::db_rows_add(&mut rows, row.as_ptr(), owned.as_ptr()) };
        }

        unsafe { ffi::sqlite3_finalize(stmt) };
        if step_rc != SQLITE_DONE {
            conn.set_db_error(step_rc);
            unsafe { raw::db_rows_abort(&mut rows) };
            return 0;
        }
        unsafe { raw::db_rows_finish(&mut rows) as i64 }
    }) as c_long
}

extern "C" fn sqlite_exec_impl(conn_val: c_long, sql: *const c_char, params_soa: c_long) -> c_long {
    rt::guard("sqlite_exec", -1, || {
        if conn_val == 0 || sql.is_null() {
            return -1;
        }
        let conn = unsafe { &mut *(conn_val as *mut SqliteConn) };
        conn.err_msg = None;

        let mut stmt: *mut ffi::Sqlite3Stmt = std::ptr::null_mut();
        let rc = unsafe {
            ffi::sqlite3_prepare_v2(conn.db, sql, -1, &mut stmt, std::ptr::null_mut())
        };
        if rc != SQLITE_OK {
            conn.set_db_error(rc);
            return -1;
        }
        unsafe { bind_stmt_params(stmt, params_soa) };
        let step_rc = unsafe { ffi::sqlite3_step(stmt) };
        unsafe { ffi::sqlite3_finalize(stmt) };
        if step_rc != SQLITE_DONE && step_rc != SQLITE_OK && step_rc != SQLITE_ROW {
            conn.set_db_error(step_rc);
            return -1;
        }
        unsafe { ffi::sqlite3_changes(conn.db) as i64 }
    }) as c_long
}

extern "C" fn sqlite_close_impl(conn_val: c_long) {
    if conn_val == 0 {
        return;
    }
    let _ = std::panic::catch_unwind(|| {
        let conn = unsafe { Box::from_raw(conn_val as *mut SqliteConn) };
        if !conn.db.is_null() {
            unsafe { ffi::sqlite3_close_v2(conn.db) };
        }
    });
}

extern "C" fn sqlite_error_code_impl(conn_val: c_long) -> c_int {
    if conn_val == 0 {
        return 500;
    }
    let conn = unsafe { &*(conn_val as *const SqliteConn) };
    if conn.err_code != 0 {
        conn.err_code
    } else {
        500
    }
}

extern "C" fn sqlite_error_impl(conn_val: c_long) -> *const c_char {
    if conn_val == 0 {
        return c"Invalid connection".as_ptr();
    }
    let conn = unsafe { &*(conn_val as *const SqliteConn) };
    conn.err_msg
        .as_ref()
        .map(|s| s.as_ptr())
        .unwrap_or(c"".as_ptr())
}

static SQLITE_DRIVER: SyncDatabaseDriver = SyncDatabaseDriver::new(DatabaseDriver {
    name: c"sqlite".as_ptr(),
    connect: Some(sqlite_connect_impl),
    query: Some(sqlite_query_impl),
    exec: Some(sqlite_exec_impl),
    close: Some(sqlite_close_impl),
    get_error: Some(sqlite_error_impl),
    error_code: Some(sqlite_error_code_impl),
    next: std::ptr::null_mut(),
});

/// Component init (`lib/sqlite/component.toml`).
#[no_mangle]
pub extern "C" fn sqlite_component_register() {
    unsafe { raw::db_register_driver(SQLITE_DRIVER.as_mut_ptr()) };
}

#[no_mangle]
pub extern "C" fn sqlite_enabled() -> i64 {
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_mapping_and_helpers() {
        assert_eq!(map_sqlite_error(SQLITE_CONSTRAINT), 409);
        assert_eq!(map_sqlite_error(SQLITE_CONSTRAINT | (2 << 8)), 409);
        assert_eq!(map_sqlite_error(SQLITE_BUSY), 503);
        assert_eq!(map_sqlite_error(SQLITE_LOCKED), 503);
        assert_eq!(map_sqlite_error(SQLITE_ERROR), 400);
        assert_eq!(map_sqlite_error(11), 500);
        assert_eq!(strip_scheme_bytes(b"sqlite://test.db"), b"test.db");
        assert_eq!(strip_scheme_bytes(b":memory:"), b":memory:");
        assert_eq!(count_fields("id,name,amount"), 3);
        assert_eq!(count_fields(""), 0);
    }
}
