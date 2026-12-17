//! SQLite driver (database driver v2) for `I db connect "sqlite" path`.
//!
//! Linked via `I sqlite enabled` or when the source names the `"sqlite"` driver
//! literally (`lib/sqlite/component.toml`).

use llm_rt_sys as rt;
use llm_rt_sys::raw::{DatabaseDriver, SyncDatabaseDriver};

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

/// Encapsulated RAII wrappers over the libsqlite3 C API.
#[cfg_attr(test, allow(unused_unsafe))]
mod sqlite_ffi {
    use super::*;

    #[repr(C)]
    struct Sqlite3 {
        _private: [u8; 0],
    }

    #[repr(C)]
    struct Sqlite3Stmt {
        _private: [u8; 0],
    }

    type DestructorFn = isize;

    #[cfg(not(test))]
    extern "C" {
        fn sqlite3_open_v2(
            filename: *const c_char,
            pp_db: *mut *mut Sqlite3,
            flags: c_int,
            z_vfs: *const c_char,
        ) -> c_int;
        fn sqlite3_close(db: *mut Sqlite3) -> c_int;
        fn sqlite3_close_v2(db: *mut Sqlite3) -> c_int;
        fn sqlite3_errmsg(db: *mut Sqlite3) -> *const c_char;
        fn sqlite3_prepare_v2(
            db: *mut Sqlite3,
            z_sql: *const c_char,
            n_byte: c_int,
            pp_stmt: *mut *mut Sqlite3Stmt,
            pz_tail: *mut *const c_char,
        ) -> c_int;
        fn sqlite3_bind_parameter_count(stmt: *mut Sqlite3Stmt) -> c_int;
        fn sqlite3_bind_null(stmt: *mut Sqlite3Stmt, idx: c_int) -> c_int;
        fn sqlite3_bind_int64(stmt: *mut Sqlite3Stmt, idx: c_int, val: i64) -> c_int;
        fn sqlite3_bind_text(
            stmt: *mut Sqlite3Stmt,
            idx: c_int,
            val: *const c_char,
            n: c_int,
            dtor: DestructorFn,
        ) -> c_int;
        fn sqlite3_bind_blob64(
            stmt: *mut Sqlite3Stmt,
            idx: c_int,
            val: *const c_void,
            n: u64,
            dtor: DestructorFn,
        ) -> c_int;
        fn sqlite3_step(stmt: *mut Sqlite3Stmt) -> c_int;
        fn sqlite3_finalize(stmt: *mut Sqlite3Stmt) -> c_int;
        fn sqlite3_column_count(stmt: *mut Sqlite3Stmt) -> c_int;
        fn sqlite3_column_type(stmt: *mut Sqlite3Stmt, col: c_int) -> c_int;
        fn sqlite3_column_int64(stmt: *mut Sqlite3Stmt, col: c_int) -> i64;
        fn sqlite3_column_blob(stmt: *mut Sqlite3Stmt, col: c_int) -> *const c_void;
        fn sqlite3_column_bytes(stmt: *mut Sqlite3Stmt, col: c_int) -> c_int;
        fn sqlite3_column_text(stmt: *mut Sqlite3Stmt, col: c_int) -> *const u8;
        fn sqlite3_changes(db: *mut Sqlite3) -> c_int;
    }

    #[cfg(test)]
    mod stubs {
        use super::*;
        pub fn sqlite3_open_v2(_: *const c_char, _: *mut *mut Sqlite3, _: c_int, _: *const c_char) -> c_int { panic!("sqlite stub") }
        pub fn sqlite3_close(_: *mut Sqlite3) -> c_int { panic!("sqlite stub") }
        pub fn sqlite3_close_v2(_: *mut Sqlite3) -> c_int { panic!("sqlite stub") }
        pub fn sqlite3_errmsg(_: *mut Sqlite3) -> *const c_char { panic!("sqlite stub") }
        pub fn sqlite3_prepare_v2(_: *mut Sqlite3, _: *const c_char, _: c_int, _: *mut *mut Sqlite3Stmt, _: *mut *const c_char) -> c_int { panic!("sqlite stub") }
        pub fn sqlite3_bind_parameter_count(_: *mut Sqlite3Stmt) -> c_int { panic!("sqlite stub") }
        pub fn sqlite3_bind_null(_: *mut Sqlite3Stmt, _: c_int) -> c_int { panic!("sqlite stub") }
        pub fn sqlite3_bind_int64(_: *mut Sqlite3Stmt, _: c_int, _: i64) -> c_int { panic!("sqlite stub") }
        pub fn sqlite3_bind_text(_: *mut Sqlite3Stmt, _: c_int, _: *const c_char, _: c_int, _: DestructorFn) -> c_int { panic!("sqlite stub") }
        pub fn sqlite3_bind_blob64(_: *mut Sqlite3Stmt, _: c_int, _: *const c_void, _: u64, _: DestructorFn) -> c_int { panic!("sqlite stub") }
        pub fn sqlite3_step(_: *mut Sqlite3Stmt) -> c_int { panic!("sqlite stub") }
        pub fn sqlite3_finalize(_: *mut Sqlite3Stmt) -> c_int { panic!("sqlite stub") }
        pub fn sqlite3_column_count(_: *mut Sqlite3Stmt) -> c_int { panic!("sqlite stub") }
        pub fn sqlite3_column_type(_: *mut Sqlite3Stmt, _: c_int) -> c_int { panic!("sqlite stub") }
        pub fn sqlite3_column_int64(_: *mut Sqlite3Stmt, _: c_int) -> i64 { panic!("sqlite stub") }
        pub fn sqlite3_column_blob(_: *mut Sqlite3Stmt, _: c_int) -> *const c_void { panic!("sqlite stub") }
        pub fn sqlite3_column_bytes(_: *mut Sqlite3Stmt, _: c_int) -> c_int { panic!("sqlite stub") }
        pub fn sqlite3_column_text(_: *mut Sqlite3Stmt, _: c_int) -> *const u8 { panic!("sqlite stub") }
        pub fn sqlite3_changes(_: *mut Sqlite3) -> c_int { panic!("sqlite stub") }
    }
    #[cfg(test)]
    use stubs::*;

    pub struct SqliteDb(*mut Sqlite3);

    impl SqliteDb {
        pub fn open(path: &CStr) -> Option<Self> {
            let mut db: *mut Sqlite3 = std::ptr::null_mut();
            // SAFETY: `path` is a valid NUL-terminated C string; `db` is out-initialized.
            let rc = unsafe {
                sqlite3_open_v2(
                    path.as_ptr(),
                    &mut db,
                    SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_FULLMUTEX,
                    std::ptr::null(),
                )
            };
            if rc != SQLITE_OK {
                if !db.is_null() {
                    // SAFETY: SQLite allocates a handle even on open failure; close it.
                    unsafe { sqlite3_close(db) };
                }
                return None;
            }
            Some(SqliteDb(db))
        }

        pub fn errmsg(&self) -> CString {
            // SAFETY: `self.0` is a live SQLite connection.
            let p = unsafe { sqlite3_errmsg(self.0) };
            let bytes = unsafe { rt::cstr_bytes(p) }.unwrap_or(&[]);
            CString::new(bytes).unwrap_or_default()
        }

        pub fn prepare(&self, sql: &CStr) -> Result<SqliteStmt, c_int> {
            let mut stmt: *mut Sqlite3Stmt = std::ptr::null_mut();
            // SAFETY: `self.0` is live and `sql` is a valid NUL-terminated C string.
            let rc = unsafe {
                sqlite3_prepare_v2(self.0, sql.as_ptr(), -1, &mut stmt, std::ptr::null_mut())
            };
            if rc != SQLITE_OK {
                Err(rc)
            } else {
                Ok(SqliteStmt(stmt))
            }
        }

        pub fn changes(&self) -> i64 {
            // SAFETY: `self.0` is a live SQLite connection.
            unsafe { sqlite3_changes(self.0) as i64 }
        }
    }

    impl Drop for SqliteDb {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is owned exclusively by `SqliteDb`.
                unsafe { sqlite3_close_v2(self.0) };
            }
        }
    }

    pub struct SqliteStmt(*mut Sqlite3Stmt);

    impl SqliteStmt {
        pub fn param_count(&self) -> i32 {
            // SAFETY: `self.0` is a live prepared statement.
            unsafe { sqlite3_bind_parameter_count(self.0) as i32 }
        }

        pub fn bind_null(&mut self, idx: i32) {
            // SAFETY: `self.0` is live.
            unsafe { sqlite3_bind_null(self.0, idx as c_int) };
        }

        pub fn bind_int64(&mut self, idx: i32, val: i64) {
            // SAFETY: `self.0` is live.
            unsafe { sqlite3_bind_int64(self.0, idx as c_int, val) };
        }

        pub fn bind_text(&mut self, idx: i32, bytes: &[u8]) {
            // SAFETY: `SQLITE_TRANSIENT` copies `bytes` immediately.
            unsafe {
                sqlite3_bind_text(
                    self.0,
                    idx as c_int,
                    bytes.as_ptr() as *const c_char,
                    bytes.len() as c_int,
                    SQLITE_TRANSIENT,
                )
            };
        }

        pub fn bind_blob(&mut self, idx: i32, bytes: &[u8]) {
            // SAFETY: `SQLITE_TRANSIENT` copies `bytes` immediately.
            unsafe {
                sqlite3_bind_blob64(
                    self.0,
                    idx as c_int,
                    bytes.as_ptr() as *const c_void,
                    bytes.len() as u64,
                    SQLITE_TRANSIENT,
                )
            };
        }

        pub fn step(&mut self) -> c_int {
            // SAFETY: `self.0` is live.
            unsafe { sqlite3_step(self.0) }
        }

        pub fn column_count(&self) -> i32 {
            // SAFETY: `self.0` is live.
            unsafe { sqlite3_column_count(self.0) as i32 }
        }

        pub fn column_type(&self, col: i32) -> c_int {
            // SAFETY: `self.0` is live.
            unsafe { sqlite3_column_type(self.0, col as c_int) }
        }

        pub fn column_int64(&self, col: i32) -> i64 {
            // SAFETY: `self.0` is live.
            unsafe { sqlite3_column_int64(self.0, col as c_int) }
        }

        pub fn column_blob(&self, col: i32) -> &[u8] {
            // SAFETY: `sqlite3_column_blob` + `sqlite3_column_bytes` stay valid until next step/finalize.
            unsafe {
                let p = sqlite3_column_blob(self.0, col as c_int) as *const u8;
                let n = sqlite3_column_bytes(self.0, col as c_int).max(0) as usize;
                if p.is_null() || n == 0 {
                    &[]
                } else {
                    std::slice::from_raw_parts(p, n)
                }
            }
        }

        pub fn column_text_bytes(&self, col: i32) -> &[u8] {
            // SAFETY: `sqlite3_column_text` returns a NUL-terminated UTF-8 string valid until next step.
            unsafe {
                let p = sqlite3_column_text(self.0, col as c_int) as *const c_char;
                rt::cstr_bytes(p).unwrap_or(&[])
            }
        }
    }

    impl Drop for SqliteStmt {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is owned exclusively by `SqliteStmt`.
                unsafe { sqlite3_finalize(self.0) };
            }
        }
    }
}

use sqlite_ffi::{SqliteDb, SqliteStmt};

struct SqliteConn {
    db: SqliteDb,
    err_msg: Option<CString>,
    err_code: c_int,
}

impl SqliteConn {
    fn set_db_error(&mut self, rc: c_int) {
        self.err_msg = Some(self.db.errmsg());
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
fn bind_stmt_params(stmt: &mut SqliteStmt, params_soa: i64) {
    if params_soa == 0 {
        return;
    }
    let param_count = stmt.param_count();
    for i in 0..param_count {
        let val = rt::db_param(params_soa, i);
        match rt::db_param_kind(val) {
            rt::DB_PARAM_NULL => stmt.bind_null(i + 1),
            rt::DB_PARAM_BYTES => {
                // SAFETY: `val` is a live Bytes parameter from the caller's SoA.
                let bytes = unsafe { rt::arg_bytes(val) }.unwrap_or(&[]);
                stmt.bind_blob(i + 1, bytes);
            }
            rt::DB_PARAM_TEXT => {
                // SAFETY: `val` is a live string parameter from the caller's SoA.
                let bytes = unsafe { rt::arg_cstr_bytes(val) }.unwrap_or(&[]);
                stmt.bind_text(i + 1, bytes);
            }
            _ => stmt.bind_int64(i + 1, val),
        }
    }
}

extern "C" fn sqlite_connect_impl(conn_str: *const c_char) -> c_long {
    rt::guard("sqlite_connect", 0, || {
        // SAFETY: `conn_str` is checked for null by `cstr_bytes`.
        let Some(raw_bytes) = (unsafe { rt::cstr_bytes(conn_str) }) else {
            return 0;
        };
        let Ok(path) = CString::new(strip_scheme_bytes(raw_bytes)) else {
            return 0;
        };
        let Some(db) = SqliteDb::open(&path) else {
            return 0;
        };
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
        // SAFETY: `conn_val`, `sql`, and `fields_csv` are provided by `llm-db`.
        let (conn, sql_cstr, csv) = unsafe {
            (
                &mut *(conn_val as *mut SqliteConn),
                CStr::from_ptr(sql),
                rt::cstr_str(fields_csv).unwrap_or(""),
            )
        };
        conn.err_msg = None;

        let mut stmt = match conn.db.prepare(sql_cstr) {
            Ok(s) => s,
            Err(rc) => {
                conn.set_db_error(rc);
                return 0;
            }
        };
        bind_stmt_params(&mut stmt, params_soa as i64);

        let field_count = count_fields(csv);
        let mut rows = rt::DbRowsBuilder::new(field_count as i32);
        let mut row = [0 as c_long; 32];
        let mut owned = [0u8; 32];
        let mut step_rc;
        loop {
            step_rc = stmt.step();
            if step_rc != SQLITE_ROW {
                break;
            }
            let ncols = stmt.column_count();
            for c in 0..field_count {
                let col_type = if (c as i32) < ncols {
                    stmt.column_type(c as i32)
                } else {
                    SQLITE_NULL
                };
                owned[c] = u8::from(col_type != SQLITE_INTEGER);
                row[c] = match col_type {
                    SQLITE_INTEGER => stmt.column_int64(c as i32) as c_long,
                    SQLITE_NULL => rt::db_null() as c_long,
                    SQLITE_BLOB => rt::new_bytes(stmt.column_blob(c as i32)) as c_long,
                    _ => rt::new_string_bytes(stmt.column_text_bytes(c as i32)) as c_long,
                };
            }
            rows.push_row(&row[..field_count], &owned[..field_count]);
        }

        drop(stmt);
        if step_rc != SQLITE_DONE {
            conn.set_db_error(step_rc);
            return 0; // `rows` aborts automatically on drop
        }
        rows.finish()
    }) as c_long
}

extern "C" fn sqlite_exec_impl(conn_val: c_long, sql: *const c_char, params_soa: c_long) -> c_long {
    rt::guard("sqlite_exec", -1, || {
        if conn_val == 0 || sql.is_null() {
            return -1;
        }
        // SAFETY: `conn_val` and `sql` are provided by `llm-db`.
        let (conn, sql_cstr) = unsafe { (&mut *(conn_val as *mut SqliteConn), CStr::from_ptr(sql)) };
        conn.err_msg = None;

        let mut stmt = match conn.db.prepare(sql_cstr) {
            Ok(s) => s,
            Err(rc) => {
                conn.set_db_error(rc);
                return -1;
            }
        };
        bind_stmt_params(&mut stmt, params_soa as i64);
        let step_rc = stmt.step();
        drop(stmt);
        if step_rc != SQLITE_DONE && step_rc != SQLITE_OK && step_rc != SQLITE_ROW {
            conn.set_db_error(step_rc);
            return -1;
        }
        conn.db.changes()
    }) as c_long
}

extern "C" fn sqlite_close_impl(conn_val: c_long) {
    if conn_val == 0 {
        return;
    }
    // SAFETY: `conn_val` was created by `sqlite_connect_impl` via `Box::into_raw`.
    let _ = std::panic::catch_unwind(|| drop(unsafe { Box::from_raw(conn_val as *mut SqliteConn) }));
}

extern "C" fn sqlite_error_code_impl(conn_val: c_long) -> c_int {
    if conn_val == 0 {
        return 500;
    }
    // SAFETY: `conn_val` is a live `SqliteConn` owned by `llm-db`.
    let conn = unsafe { &*(conn_val as *const SqliteConn) };
    if conn.err_code != 0 { conn.err_code } else { 500 }
}

extern "C" fn sqlite_error_impl(conn_val: c_long) -> *const c_char {
    if conn_val == 0 {
        return c"Invalid connection".as_ptr();
    }
    // SAFETY: `conn_val` is a live `SqliteConn` owned by `llm-db`.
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
    rt::register_db_driver(&SQLITE_DRIVER);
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
