//! DuckDB driver for `I db connect "duckdb" "path?option=value&..."`.
//!
//! DuckDB is an in-process analytical engine: a query is CPU and disk work
//! inside this process, with no socket to wait on. Every statement therefore
//! runs on the runtime's blocking pool (`llm_rt_blocking`), so a long
//! aggregation parks only the calling task and the carrier keeps serving.
//!
//! Databases are opened once per connection string and shared process-wide
//! (DuckDB allows one read-write opener per file, and its database object is
//! thread-safe). Each llmlang handle gets its own `duckdb_connection`, so
//! transactions (`BEGIN`/`COMMIT` through `exec`) are per handle. `":memory:"`
//! or an empty path is one shared in-memory database per connection string.
//!
//! Results follow the driver v2 cell conventions: integer and boolean columns
//! are `i64`, `VARCHAR` is text, `BLOB` is `Bytes`, `NULL` is `llm_db_null()`,
//! and every other type (`DECIMAL`, `DOUBLE`, `DATE`, `TIMESTAMP`, `UUID`,
//! `LIST`, ...) is returned as DuckDB's own text form via a `SELECT #1,
//! CAST(#2 AS VARCHAR), ... FROM (<sql>)` wrapper when possible.

use llm_rt_sys as rt;
use llm_rt_sys::raw::{self, DatabaseDriver, DbRows, SyncDatabaseDriver};

#[cfg(test)]
extern crate llm_db;
#[cfg(test)]
extern crate llm_memory;
use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_long, c_void, CStr, CString};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

const DUCKDB_ERROR: c_int = 1;

const DUCKDB_TYPE_BOOLEAN: c_int = 1;
const DUCKDB_TYPE_TINYINT: c_int = 2;
const DUCKDB_TYPE_SMALLINT: c_int = 3;
const DUCKDB_TYPE_INTEGER: c_int = 4;
const DUCKDB_TYPE_BIGINT: c_int = 5;
const DUCKDB_TYPE_UTINYINT: c_int = 6;
const DUCKDB_TYPE_USMALLINT: c_int = 7;
const DUCKDB_TYPE_UINTEGER: c_int = 8;
const DUCKDB_TYPE_VARCHAR: c_int = 17;
const DUCKDB_TYPE_BLOB: c_int = 18;

const DUCKDB_ERROR_OUT_OF_RANGE: c_int = 1;
const DUCKDB_ERROR_CONVERSION: c_int = 2;
const DUCKDB_ERROR_MISMATCH_TYPE: c_int = 5;
const DUCKDB_ERROR_DIVIDE_BY_ZERO: c_int = 6;
const DUCKDB_ERROR_TRANSACTION: c_int = 10;
const DUCKDB_ERROR_CATALOG: c_int = 13;
const DUCKDB_ERROR_PARSER: c_int = 14;
const DUCKDB_ERROR_CONSTRAINT: c_int = 18;
const DUCKDB_ERROR_CONNECTION: c_int = 21;
const DUCKDB_ERROR_SYNTAX: c_int = 22;
const DUCKDB_ERROR_BINDER: c_int = 24;
const DUCKDB_ERROR_IO: c_int = 28;
const DUCKDB_ERROR_INTERRUPT: c_int = 29;
const DUCKDB_ERROR_INVALID_INPUT: c_int = 32;
const DUCKDB_ERROR_OUT_OF_MEMORY: c_int = 33;
const DUCKDB_ERROR_PERMISSION: c_int = 34;
const DUCKDB_ERROR_PARAMETER_NOT_RESOLVED: c_int = 35;
const DUCKDB_ERROR_PARAMETER_NOT_ALLOWED: c_int = 36;

const DUCK_MAX_PARAMS: usize = 256;

mod ffi {
    use std::ffi::{c_char, c_int, c_void};

    pub type IdxT = u64;
    pub type DuckdbDatabase = *mut c_void;
    pub type DuckdbConnection = *mut c_void;
    pub type DuckdbConfig = *mut c_void;
    pub type DuckdbPreparedStatement = *mut c_void;
    pub type DuckdbDataChunk = *mut c_void;
    pub type DuckdbVector = *mut c_void;

    #[repr(C)]
    #[derive(Copy, Clone)]
    pub struct DuckdbResult {
        pub deprecated_column_count: IdxT,
        pub deprecated_row_count: IdxT,
        pub deprecated_rows_changed: IdxT,
        pub deprecated_columns: *mut c_void,
        pub deprecated_error_message: *mut c_char,
        pub internal_data: *mut c_void,
    }

    impl DuckdbResult {
        pub fn zeroed() -> Self {
            DuckdbResult {
                deprecated_column_count: 0,
                deprecated_row_count: 0,
                deprecated_rows_changed: 0,
                deprecated_columns: std::ptr::null_mut(),
                deprecated_error_message: std::ptr::null_mut(),
                internal_data: std::ptr::null_mut(),
            }
        }
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    pub struct DuckdbStringPointer {
        pub length: u32,
        pub prefix: [u8; 4],
        pub ptr: *const u8,
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    pub struct DuckdbStringInlined {
        pub length: u32,
        pub inlined: [u8; 12],
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    pub union DuckdbStringT {
        pub pointer: DuckdbStringPointer,
        pub inlined: DuckdbStringInlined,
    }

    #[cfg(not(test))]
    extern "C" {
        pub fn duckdb_create_config(out_config: *mut DuckdbConfig) -> c_int;
        pub fn duckdb_set_config(
            config: DuckdbConfig,
            name: *const c_char,
            option: *const c_char,
        ) -> c_int;
        pub fn duckdb_destroy_config(config: *mut DuckdbConfig);
        pub fn duckdb_open_ext(
            path: *const c_char,
            out_database: *mut DuckdbDatabase,
            config: DuckdbConfig,
            out_error: *mut *mut c_char,
        ) -> c_int;
        pub fn duckdb_close(database: *mut DuckdbDatabase);
        pub fn duckdb_connect(
            database: DuckdbDatabase,
            out_connection: *mut DuckdbConnection,
        ) -> c_int;
        pub fn duckdb_disconnect(connection: *mut DuckdbConnection);
        pub fn duckdb_interrupt(connection: DuckdbConnection);
        pub fn duckdb_free(ptr: *mut c_void);

        pub fn duckdb_prepare(
            connection: DuckdbConnection,
            query: *const c_char,
            out_prepared_statement: *mut DuckdbPreparedStatement,
        ) -> c_int;
        pub fn duckdb_prepare_error(prepared_statement: DuckdbPreparedStatement) -> *const c_char;
        pub fn duckdb_destroy_prepare(prepared_statement: *mut DuckdbPreparedStatement);
        pub fn duckdb_prepared_statement_column_count(
            prepared_statement: DuckdbPreparedStatement,
        ) -> IdxT;
        pub fn duckdb_prepared_statement_column_type(
            prepared_statement: DuckdbPreparedStatement,
            col_idx: IdxT,
        ) -> c_int;
        pub fn duckdb_nparams(prepared_statement: DuckdbPreparedStatement) -> IdxT;
        pub fn duckdb_bind_null(
            prepared_statement: DuckdbPreparedStatement,
            param_idx: IdxT,
        ) -> c_int;
        pub fn duckdb_bind_int64(
            prepared_statement: DuckdbPreparedStatement,
            param_idx: IdxT,
            val: i64,
        ) -> c_int;
        pub fn duckdb_bind_varchar_length(
            prepared_statement: DuckdbPreparedStatement,
            param_idx: IdxT,
            val: *const c_char,
            length: IdxT,
        ) -> c_int;
        pub fn duckdb_bind_blob(
            prepared_statement: DuckdbPreparedStatement,
            param_idx: IdxT,
            data: *const c_void,
            length: IdxT,
        ) -> c_int;
        pub fn duckdb_execute_prepared(
            prepared_statement: DuckdbPreparedStatement,
            out_result: *mut DuckdbResult,
        ) -> c_int;

        pub fn duckdb_destroy_result(result: *mut DuckdbResult);
        pub fn duckdb_result_error(result: *mut DuckdbResult) -> *const c_char;
        pub fn duckdb_result_error_type(result: *mut DuckdbResult) -> c_int;
        pub fn duckdb_column_count(result: *mut DuckdbResult) -> IdxT;
        pub fn duckdb_column_type(result: *mut DuckdbResult, col: IdxT) -> c_int;
        pub fn duckdb_column_name(result: *mut DuckdbResult, col: IdxT) -> *const c_char;
        pub fn duckdb_rows_changed(result: *mut DuckdbResult) -> IdxT;
        pub fn duckdb_fetch_chunk(result: DuckdbResult) -> DuckdbDataChunk;
        pub fn duckdb_destroy_data_chunk(chunk: *mut DuckdbDataChunk);
        pub fn duckdb_data_chunk_get_size(chunk: DuckdbDataChunk) -> IdxT;
        pub fn duckdb_data_chunk_get_vector(chunk: DuckdbDataChunk, col_idx: IdxT) -> DuckdbVector;
        pub fn duckdb_vector_get_data(vector: DuckdbVector) -> *mut c_void;
        pub fn duckdb_vector_get_validity(vector: DuckdbVector) -> *mut u64;
        pub fn duckdb_validity_row_is_valid(validity: *mut u64, row: IdxT) -> bool;
        pub fn duckdb_string_t_data(string: *mut DuckdbStringT) -> *const c_char;
    }

    #[cfg(test)]
    pub unsafe fn duckdb_create_config(_: *mut DuckdbConfig) -> c_int { panic!("duckdb stub") }
    #[cfg(test)]
    pub unsafe fn duckdb_set_config(_: DuckdbConfig, _: *const c_char, _: *const c_char) -> c_int { panic!("duckdb stub") }
    #[cfg(test)]
    pub unsafe fn duckdb_destroy_config(_: *mut DuckdbConfig) { panic!("duckdb stub") }
    #[cfg(test)]
    pub unsafe fn duckdb_open_ext(_: *const c_char, _: *mut DuckdbDatabase, _: DuckdbConfig, _: *mut *mut c_char) -> c_int { panic!("duckdb stub") }
    #[cfg(test)]
    pub unsafe fn duckdb_close(_: *mut DuckdbDatabase) { panic!("duckdb stub") }
    #[cfg(test)]
    pub unsafe fn duckdb_connect(_: DuckdbDatabase, _: *mut DuckdbConnection) -> c_int { panic!("duckdb stub") }
    #[cfg(test)]
    pub unsafe fn duckdb_disconnect(_: *mut DuckdbConnection) { panic!("duckdb stub") }
    #[cfg(test)]
    pub unsafe fn duckdb_interrupt(_: DuckdbConnection) { panic!("duckdb stub") }
    #[cfg(test)]
    pub unsafe fn duckdb_free(_: *mut c_void) { panic!("duckdb stub") }
    #[cfg(test)]
    pub unsafe fn duckdb_prepare(_: DuckdbConnection, _: *const c_char, _: *mut DuckdbPreparedStatement) -> c_int { panic!("duckdb stub") }
    #[cfg(test)]
    pub unsafe fn duckdb_prepare_error(_: DuckdbPreparedStatement) -> *const c_char { panic!("duckdb stub") }
    #[cfg(test)]
    pub unsafe fn duckdb_destroy_prepare(_: *mut DuckdbPreparedStatement) { panic!("duckdb stub") }
    #[cfg(test)]
    pub unsafe fn duckdb_prepared_statement_column_count(_: DuckdbPreparedStatement) -> IdxT { panic!("duckdb stub") }
    #[cfg(test)]
    pub unsafe fn duckdb_prepared_statement_column_type(_: DuckdbPreparedStatement, _: IdxT) -> c_int { panic!("duckdb stub") }
    #[cfg(test)]
    pub unsafe fn duckdb_nparams(_: DuckdbPreparedStatement) -> IdxT { panic!("duckdb stub") }
    #[cfg(test)]
    pub unsafe fn duckdb_bind_null(_: DuckdbPreparedStatement, _: IdxT) -> c_int { panic!("duckdb stub") }
    #[cfg(test)]
    pub unsafe fn duckdb_bind_int64(_: DuckdbPreparedStatement, _: IdxT, _: i64) -> c_int { panic!("duckdb stub") }
    #[cfg(test)]
    pub unsafe fn duckdb_bind_varchar_length(_: DuckdbPreparedStatement, _: IdxT, _: *const c_char, _: IdxT) -> c_int { panic!("duckdb stub") }
    #[cfg(test)]
    pub unsafe fn duckdb_bind_blob(_: DuckdbPreparedStatement, _: IdxT, _: *const c_void, _: IdxT) -> c_int { panic!("duckdb stub") }
    #[cfg(test)]
    pub unsafe fn duckdb_execute_prepared(_: DuckdbPreparedStatement, _: *mut DuckdbResult) -> c_int { panic!("duckdb stub") }
    #[cfg(test)]
    pub unsafe fn duckdb_destroy_result(_: *mut DuckdbResult) { panic!("duckdb stub") }
    #[cfg(test)]
    pub unsafe fn duckdb_result_error(_: *mut DuckdbResult) -> *const c_char { panic!("duckdb stub") }
    #[cfg(test)]
    pub unsafe fn duckdb_result_error_type(_: *mut DuckdbResult) -> c_int { panic!("duckdb stub") }
    #[cfg(test)]
    pub unsafe fn duckdb_column_count(_: *mut DuckdbResult) -> IdxT { panic!("duckdb stub") }
    #[cfg(test)]
    pub unsafe fn duckdb_column_type(_: *mut DuckdbResult, _: IdxT) -> c_int { panic!("duckdb stub") }
    #[cfg(test)]
    pub unsafe fn duckdb_column_name(_: *mut DuckdbResult, _: IdxT) -> *const c_char { panic!("duckdb stub") }
    #[cfg(test)]
    pub unsafe fn duckdb_rows_changed(_: *mut DuckdbResult) -> IdxT { panic!("duckdb stub") }
    #[cfg(test)]
    pub unsafe fn duckdb_fetch_chunk(_: DuckdbResult) -> DuckdbDataChunk { panic!("duckdb stub") }
    #[cfg(test)]
    pub unsafe fn duckdb_destroy_data_chunk(_: *mut DuckdbDataChunk) { panic!("duckdb stub") }
    #[cfg(test)]
    pub unsafe fn duckdb_data_chunk_get_size(_: DuckdbDataChunk) -> IdxT { panic!("duckdb stub") }
    #[cfg(test)]
    pub unsafe fn duckdb_data_chunk_get_vector(_: DuckdbDataChunk, _: IdxT) -> DuckdbVector { panic!("duckdb stub") }
    #[cfg(test)]
    pub unsafe fn duckdb_vector_get_data(_: DuckdbVector) -> *mut c_void { panic!("duckdb stub") }
    #[cfg(test)]
    pub unsafe fn duckdb_vector_get_validity(_: DuckdbVector) -> *mut u64 { panic!("duckdb stub") }
    #[cfg(test)]
    pub unsafe fn duckdb_validity_row_is_valid(_: *mut u64, _: IdxT) -> bool { panic!("duckdb stub") }
    #[cfg(test)]
    pub unsafe fn duckdb_string_t_data(_: *mut DuckdbStringT) -> *const c_char { panic!("duckdb stub") }
}

#[derive(Copy, Clone)]
struct DbPtr(ffi::DuckdbDatabase);
unsafe impl Send for DbPtr {}
unsafe impl Sync for DbPtr {}

#[derive(Copy, Clone)]
struct ConnPtr(ffi::DuckdbConnection);
unsafe impl Send for ConnPtr {}
unsafe impl Sync for ConnPtr {}

fn open_dbs() -> &'static Mutex<HashMap<String, DbPtr>> {
    static DBS: OnceLock<Mutex<HashMap<String, DbPtr>>> = OnceLock::new();
    DBS.get_or_init(|| Mutex::new(HashMap::new()))
}

struct DuckState {
    conn: ffi::DuckdbConnection,
    err: Option<CString>,
    err_code: c_int,
    max_rows: i64,
    timeout_ms: i64,
}

impl DuckState {
    fn set_err(&mut self, code: c_int, msg: &str) {
        self.err = Some(CString::new(msg.replace('\0', " ")).unwrap());
        self.err_code = code;
    }
}

struct DuckHandle {
    lock: Mutex<()>,
    state: std::cell::UnsafeCell<DuckState>,
}

fn env_long(name: &str, def: i64, lo: i64, hi: i64) -> i64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|&n| n >= lo && n <= hi)
        .unwrap_or(def)
}

fn cstr_lossy(p: *const c_char) -> String {
    if p.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }
}

fn map_error(t: c_int) -> c_int {
    match t {
        DUCKDB_ERROR_CONSTRAINT => 409,
        DUCKDB_ERROR_TRANSACTION
        | DUCKDB_ERROR_OUT_OF_MEMORY
        | DUCKDB_ERROR_IO
        | DUCKDB_ERROR_CONNECTION => 503,
        DUCKDB_ERROR_INTERRUPT => 504,
        DUCKDB_ERROR_PARSER
        | DUCKDB_ERROR_SYNTAX
        | DUCKDB_ERROR_BINDER
        | DUCKDB_ERROR_CATALOG
        | DUCKDB_ERROR_CONVERSION
        | DUCKDB_ERROR_MISMATCH_TYPE
        | DUCKDB_ERROR_INVALID_INPUT
        | DUCKDB_ERROR_OUT_OF_RANGE
        | DUCKDB_ERROR_DIVIDE_BY_ZERO
        | DUCKDB_ERROR_PARAMETER_NOT_RESOLVED
        | DUCKDB_ERROR_PARAMETER_NOT_ALLOWED
        | DUCKDB_ERROR_PERMISSION => 400,
        _ => 500,
    }
}

// --- opening ---------------------------------------------------------------

fn parse_conn_str(conn_str: &str) -> Result<(Option<&str>, Vec<(&str, &str)>), String> {
    let (raw_path, query) = match conn_str.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (conn_str, None),
    };
    let path = if raw_path.is_empty() || raw_path == ":memory:" {
        None
    } else {
        Some(raw_path)
    };
    let mut opts = Vec::new();
    if let Some(q) = query {
        for kv in q.split('&') {
            if kv.is_empty() {
                continue;
            }
            let Some((k, v)) = kv.split_once('=') else {
                return Err(format!("duckdb: option '{}' needs a value", kv));
            };
            opts.push((k, v));
        }
    }
    Ok((path, opts))
}

fn open_db_sync(conn_str: &str) -> Result<DbPtr, String> {
    let (path, opts) = parse_conn_str(conn_str)?;
    let mut cfg: ffi::DuckdbConfig = std::ptr::null_mut();
    if unsafe { ffi::duckdb_create_config(&mut cfg) } == DUCKDB_ERROR {
        return Err("duckdb: cannot create a configuration".to_string());
    }
    for (k, v) in opts {
        let Ok(ck) = CString::new(k) else {
            unsafe { ffi::duckdb_destroy_config(&mut cfg) };
            return Err(format!("duckdb: unknown or invalid option '{}'", k));
        };
        let Ok(cv) = CString::new(v) else {
            unsafe { ffi::duckdb_destroy_config(&mut cfg) };
            return Err(format!("duckdb: unknown or invalid option '{}'", k));
        };
        if unsafe { ffi::duckdb_set_config(cfg, ck.as_ptr(), cv.as_ptr()) } == DUCKDB_ERROR {
            unsafe { ffi::duckdb_destroy_config(&mut cfg) };
            return Err(format!("duckdb: unknown or invalid option '{}'", k));
        }
    }

    let c_path = match path {
        Some(p) => Some(CString::new(p).map_err(|_| {
            unsafe { ffi::duckdb_destroy_config(&mut cfg) };
            format!("duckdb: cannot open '{}': NUL in path", p)
        })?),
        None => None,
    };
    let mut db: ffi::DuckdbDatabase = std::ptr::null_mut();
    let mut oerr: *mut c_char = std::ptr::null_mut();
    let rc = unsafe {
        ffi::duckdb_open_ext(
            c_path.as_ref().map(|c| c.as_ptr()).unwrap_or(std::ptr::null()),
            &mut db,
            cfg,
            &mut oerr,
        )
    };
    unsafe { ffi::duckdb_destroy_config(&mut cfg) };
    if rc == DUCKDB_ERROR {
        let msg = if oerr.is_null() {
            "unknown error".to_string()
        } else {
            cstr_lossy(oerr)
        };
        if !oerr.is_null() {
            unsafe { ffi::duckdb_free(oerr as *mut c_void) };
        }
        return Err(format!(
            "duckdb: cannot open '{}': {}",
            path.unwrap_or(":memory:"),
            msg
        ));
    }
    if !oerr.is_null() {
        unsafe { ffi::duckdb_free(oerr as *mut c_void) };
    }
    Ok(DbPtr(db))
}

fn get_db(conn_str: &str) -> Result<DbPtr, String> {
    {
        let guard = open_dbs().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&db) = guard.get(conn_str) {
            return Ok(db);
        }
    }
    let key = conn_str.to_string();
    let db = rt::blocking(move || open_db_sync(&key))?;
    let mut guard = open_dbs().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&existing) = guard.get(conn_str) {
        drop(guard);
        let mut raw_db = db.0;
        unsafe { ffi::duckdb_close(&mut raw_db) };
        return Ok(existing);
    }
    guard.insert(conn_str.to_string(), db);
    Ok(db)
}

extern "C" fn duck_connect_impl(conn_str: *const c_char) -> c_long {
    rt::guard("duck_connect", 0, || {
        let mut st = DuckState {
            conn: std::ptr::null_mut(),
            err: None,
            err_code: 0,
            max_rows: env_long("DUCKDB_MAX_ROWS", 100000, 1, 100000000),
            timeout_ms: env_long("DUCKDB_STATEMENT_TIMEOUT_MS", 30000, 0, 86400000),
        };
        let cs = if conn_str.is_null() {
            ""
        } else {
            unsafe { CStr::from_ptr(conn_str) }.to_str().unwrap_or("")
        };
        match get_db(cs) {
            Ok(db) => {
                if unsafe { ffi::duckdb_connect(db.0, &mut st.conn) } == DUCKDB_ERROR {
                    st.set_err(503, "duckdb: cannot create a connection");
                }
            }
            Err(err) => {
                let code = if err.contains("option") { 400 } else { 503 };
                st.set_err(code, &err);
            }
        }
        let h = Box::new(DuckHandle {
            lock: Mutex::new(()),
            state: std::cell::UnsafeCell::new(st),
        });
        Box::into_raw(h) as i64
    }) as c_long
}

// --- statements --------------------------------------------------------------

fn is_int_type(t: c_int) -> bool {
    matches!(
        t,
        DUCKDB_TYPE_BOOLEAN
            | DUCKDB_TYPE_TINYINT
            | DUCKDB_TYPE_SMALLINT
            | DUCKDB_TYPE_INTEGER
            | DUCKDB_TYPE_BIGINT
            | DUCKDB_TYPE_UTINYINT
            | DUCKDB_TYPE_USMALLINT
            | DUCKDB_TYPE_UINTEGER
    )
}

fn is_native(t: c_int) -> bool {
    is_int_type(t) || t == DUCKDB_TYPE_VARCHAR || t == DUCKDB_TYPE_BLOB
}

fn trim_sql(sql: &str) -> &str {
    sql.trim_end_matches(|c| matches!(c, ';' | ' ' | '\n' | '\t' | '\r'))
}

/// Renumbers numbered placeholders (`$N` or `?N`) densely in order of first
/// use so DuckDB's C API can bind every parameter even when named `:params`
/// skip earlier fields. Returns `(Some(rewritten), fields)` when numbered
/// placeholders were present, else `(None, vec![])`.
fn renumber(sql: &str) -> (Option<String>, Vec<i32>) {
    let bytes = sql.as_bytes();
    let n = bytes.len();
    let mut out = String::with_capacity(n + 16);
    let mut fields: Vec<i32> = Vec::new();
    let mut i = 0usize;
    while i < n {
        let ch = bytes[i];
        let start = i;
        if ch == b'\'' || ch == b'"' {
            i += 1;
            while i < n && !(bytes[i] == ch && (i + 1 >= n || bytes[i + 1] != ch)) {
                i += if bytes[i] == ch { 2 } else { 1 };
            }
            i += 1;
        } else if ch == b'-' && i + 1 < n && bytes[i + 1] == b'-' {
            while i < n && bytes[i] != b'\n' {
                i += 1;
            }
        } else if ch == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < n && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i += 2;
        } else if (ch == b'?' || ch == b'$') && i + 1 < n && bytes[i + 1].is_ascii_digit() {
            let mut k = 0i32;
            i += 1;
            while i < n && bytes[i].is_ascii_digit() {
                k = k.saturating_mul(10).saturating_add((bytes[i] - b'0') as i32);
                i += 1;
            }
            let slot = match fields.iter().position(|&f| f == k) {
                Some(idx) => idx,
                None if fields.len() < DUCK_MAX_PARAMS => {
                    fields.push(k);
                    fields.len() - 1
                }
                None => fields.len(),
            };
            out.push('$');
            out.push_str(&(slot + 1).to_string());
            continue;
        } else if ch == b'$' {
            let mut t = i + 1;
            while t < n && (bytes[t] == b'_' || bytes[t].is_ascii_alphanumeric()) {
                t += 1;
            }
            if t < n && bytes[t] == b'$' {
                let tag = &bytes[start..=t];
                i = t + 1;
                while i < n && !bytes[i..].starts_with(tag) {
                    i += 1;
                }
                i += tag.len();
            } else {
                i += 1;
            }
        } else {
            i += 1;
        }
        if i > n {
            i = n;
        }
        out.push_str(&sql[start..i]);
    }
    if fields.is_empty() {
        (None, fields)
    } else {
        (Some(out), fields)
    }
}

fn prepare_stmt(
    conn: ffi::DuckdbConnection,
    sql: &str,
    is_query: bool,
) -> Result<ffi::DuckdbPreparedStatement, (c_int, String)> {
    let Ok(c_sql) = CString::new(sql) else {
        return Err((400, "duckdb: SQL contains NUL byte".to_string()));
    };
    let mut st: ffi::DuckdbPreparedStatement = std::ptr::null_mut();
    if unsafe { ffi::duckdb_prepare(conn, c_sql.as_ptr(), &mut st) } == DUCKDB_ERROR {
        let ep = unsafe { ffi::duckdb_prepare_error(st) };
        let msg = if ep.is_null() {
            "cannot prepare statement".to_string()
        } else {
            cstr_lossy(ep)
        };
        unsafe { ffi::duckdb_destroy_prepare(&mut st) };
        return Err((400, format!("duckdb: {}", msg)));
    }
    if !is_query {
        return Ok(st);
    }
    let ncols = unsafe { ffi::duckdb_prepared_statement_column_count(st) };
    let mut needs_convert = false;
    for c in 0..ncols {
        if !is_native(unsafe { ffi::duckdb_prepared_statement_column_type(st, c) }) {
            needs_convert = true;
            break;
        }
    }
    if !needs_convert {
        return Ok(st);
    }
    let mut wrapped = String::with_capacity(sql.len() + 64 + (ncols as usize) * 32);
    wrapped.push_str("SELECT ");
    for c in 0..ncols {
        if c > 0 {
            wrapped.push_str(", ");
        }
        let t = unsafe { ffi::duckdb_prepared_statement_column_type(st, c) };
        if is_native(t) {
            wrapped.push_str(&format!("#{}", c + 1));
        } else {
            wrapped.push_str(&format!("CAST(#{} AS VARCHAR)", c + 1));
        }
    }
    wrapped.push_str(" FROM (");
    wrapped.push_str(sql);
    wrapped.push_str(") AS llm_q");
    if let Ok(c_wrapped) = CString::new(wrapped) {
        let mut st2: ffi::DuckdbPreparedStatement = std::ptr::null_mut();
        if unsafe { ffi::duckdb_prepare(conn, c_wrapped.as_ptr(), &mut st2) } == DUCKDB_ERROR {
            unsafe { ffi::duckdb_destroy_prepare(&mut st2) };
        } else {
            unsafe { ffi::duckdb_destroy_prepare(&mut st) };
            st = st2;
        }
    }
    Ok(st)
}

fn bind_params(
    st: ffi::DuckdbPreparedStatement,
    params: c_long,
    fields: &[i32],
) -> Result<(), (c_int, String)> {
    let n = unsafe { ffi::duckdb_nparams(st) };
    for i in 1..=n {
        let field = if !fields.is_empty() && (i as usize) <= fields.len() {
            fields[(i - 1) as usize]
        } else {
            i as i32
        };
        let v = unsafe { raw::db_param(params, field - 1) };
        let rc = match unsafe { raw::db_param_kind(v) } {
            rt::DB_PARAM_NULL => unsafe { ffi::duckdb_bind_null(st, i) },
            rt::DB_PARAM_BYTES => unsafe {
                let mut p: *const u8 = std::ptr::null();
                let mut len: usize = 0;
                llm_bytes::llm_bytes_view(v, &mut p, &mut len);
                ffi::duckdb_bind_blob(st, i, p as *const c_void, len as ffi::IdxT)
            },
            rt::DB_PARAM_TEXT => unsafe {
                let s = CStr::from_ptr(v as *const c_char);
                ffi::duckdb_bind_varchar_length(
                    st,
                    i,
                    v as *const c_char,
                    s.to_bytes().len() as ffi::IdxT,
                )
            },
            _ => unsafe { ffi::duckdb_bind_int64(st, i, v as i64) },
        };
        if rc == DUCKDB_ERROR {
            return Err((400, format!("duckdb: cannot bind parameter {}", field)));
        }
    }
    Ok(())
}

unsafe fn cell(t: c_int, data: *mut c_void, row: usize) -> c_long {
    match t {
        DUCKDB_TYPE_BOOLEAN => i64::from(*(data as *const bool).add(row)) as c_long,
        DUCKDB_TYPE_TINYINT => (*(data as *const i8).add(row)) as c_long,
        DUCKDB_TYPE_SMALLINT => (*(data as *const i16).add(row)) as c_long,
        DUCKDB_TYPE_INTEGER => (*(data as *const i32).add(row)) as c_long,
        DUCKDB_TYPE_BIGINT => (*(data as *const i64).add(row)) as c_long,
        DUCKDB_TYPE_UTINYINT => (*(data as *const u8).add(row)) as c_long,
        DUCKDB_TYPE_USMALLINT => (*(data as *const u16).add(row)) as c_long,
        DUCKDB_TYPE_UINTEGER => (*(data as *const u32).add(row)) as c_long,
        DUCKDB_TYPE_BLOB => {
            let s = (data as *mut ffi::DuckdbStringT).add(row);
            let len = (*s).inlined.length as usize;
            let ptr = ffi::duckdb_string_t_data(s);
            llm_bytes::llm_bytes_from(ptr as *const c_void, len) as c_long
        }
        _ => {
            // VARCHAR
            let s = (data as *mut ffi::DuckdbStringT).add(row);
            let len = (*s).inlined.length as usize;
            let ptr = ffi::duckdb_string_t_data(s) as *const u8;
            let out = raw::llm_rt_alloc(len + 1, rt::RT_TYPE_STRING) as *mut u8;
            if !out.is_null() {
                if len > 0 && !ptr.is_null() {
                    std::ptr::copy_nonoverlapping(ptr, out, len);
                }
                *out.add(len) = 0;
            }
            out as c_long
        }
    }
}

fn read_rows(
    res: &mut ffi::DuckdbResult,
    fields_csv: &str,
    max_rows: i64,
) -> Result<c_long, (c_int, String)> {
    let nfields = if fields_csv.is_empty() {
        0
    } else {
        fields_csv.bytes().filter(|&b| b == b',').count() + 1
    };
    let ncols = unsafe { ffi::duckdb_column_count(res) };
    let mut types = vec![0 as c_int; ncols as usize];
    for c in 0..ncols {
        let t = unsafe { ffi::duckdb_column_type(res, c) };
        types[c as usize] = t;
        if (c as usize) < nfields && !is_native(t) {
            let cname = cstr_lossy(unsafe { ffi::duckdb_column_name(res, c) });
            return Err((
                400,
                format!(
                    "duckdb: column {} ({}) needs CAST(... AS VARCHAR) in this statement",
                    c + 1,
                    cname
                ),
            ));
        }
    }

    let mut out = DbRows {
        nfields: 0,
        count: 0,
        cap: 0,
        cells: std::ptr::null_mut(),
        owned_vals: std::ptr::null_mut(),
        n_owned: 0,
        cap_owned: 0,
    };
    unsafe { raw::db_rows_init(&mut out, nfields as c_int) };
    let mut row = vec![0 as c_long; nfields];
    let mut owned = vec![0u8; nfields];
    let mut total: i64 = 0;

    loop {
        let mut chunk = unsafe { ffi::duckdb_fetch_chunk(*res) };
        if chunk.is_null() {
            break;
        }
        let n = unsafe { ffi::duckdb_data_chunk_get_size(chunk) };
        total += n as i64;
        if total > max_rows {
            unsafe {
                ffi::duckdb_destroy_data_chunk(&mut chunk);
                raw::db_rows_abort(&mut out);
            }
            return Err((
                413,
                format!(
                    "duckdb: more than DUCKDB_MAX_ROWS={} rows; aggregate or add LIMIT/OFFSET",
                    max_rows
                ),
            ));
        }
        let used = (ncols as usize).min(256);
        let mut data = [std::ptr::null_mut::<c_void>(); 256];
        let mut valid = [std::ptr::null_mut::<u64>(); 256];
        for c in 0..used {
            let v = unsafe { ffi::duckdb_data_chunk_get_vector(chunk, c as ffi::IdxT) };
            data[c] = unsafe { ffi::duckdb_vector_get_data(v) };
            valid[c] = unsafe { ffi::duckdb_vector_get_validity(v) };
        }
        for r in 0..n {
            for c in 0..nfields {
                if c >= used
                    || (!valid[c].is_null()
                        && !unsafe { ffi::duckdb_validity_row_is_valid(valid[c], r) })
                {
                    row[c] = unsafe { raw::llm_db_null() };
                    owned[c] = 1;
                } else {
                    row[c] = unsafe { cell(types[c], data[c], r as usize) };
                    owned[c] = u8::from(!is_int_type(types[c]));
                }
            }
            unsafe { raw::db_rows_add(&mut out, row.as_ptr(), owned.as_ptr()) };
        }
        unsafe { ffi::duckdb_destroy_data_chunk(&mut chunk) };
    }

    Ok(unsafe { raw::db_rows_finish(&mut out) })
}

fn stmt_sync(
    conn: ConnPtr,
    sql: &str,
    fields_csv: Option<&str>,
    params: c_long,
    max_rows: i64,
    timeout_ms: i64,
) -> Result<c_long, (c_int, String)> {
    let is_query = fields_csv.is_some();
    let trimmed = trim_sql(sql);
    let (dense, fields) = renumber(trimmed);
    let effective = dense.as_deref().unwrap_or(trimmed);

    let mut st = prepare_stmt(conn.0, effective, is_query)?;
    if let Err(e) = bind_params(st, params, &fields) {
        unsafe { ffi::duckdb_destroy_prepare(&mut st) };
        return Err(e);
    }

    let watchdog = if timeout_ms > 0 {
        let pair = Arc::new((Mutex::new(false), Condvar::new()));
        let pair_bg = Arc::clone(&pair);
        let cptr = conn;
        let handle = std::thread::spawn(move || {
            let cptr = cptr;
            let (mu, cv) = &*pair_bg;
            let done = mu.lock().unwrap_or_else(|e| e.into_inner());
            let (done, _) = cv
                .wait_timeout_while(done, Duration::from_millis(timeout_ms as u64), |&mut d| !d)
                .unwrap_or_else(|e| e.into_inner());
            if !*done {
                unsafe { ffi::duckdb_interrupt(cptr.0) };
            }
        });
        Some((pair, handle))
    } else {
        None
    };

    let mut res = ffi::DuckdbResult::zeroed();
    let rc = unsafe { ffi::duckdb_execute_prepared(st, &mut res) };

    if let Some((pair, handle)) = watchdog {
        let (mu, cv) = &*pair;
        {
            let mut done = mu.lock().unwrap_or_else(|e| e.into_inner());
            *done = true;
            cv.notify_one();
        }
        let _ = handle.join();
    }
    unsafe { ffi::duckdb_destroy_prepare(&mut st) };

    if rc == DUCKDB_ERROR {
        let t = unsafe { ffi::duckdb_result_error_type(&mut res) };
        let ep = unsafe { ffi::duckdb_result_error(&mut res) };
        let emsg = if ep.is_null() {
            String::new()
        } else {
            cstr_lossy(ep)
        };
        unsafe { ffi::duckdb_destroy_result(&mut res) };
        if t == DUCKDB_ERROR_INTERRUPT {
            return Err((
                504,
                format!(
                    "duckdb: statement exceeded DUCKDB_STATEMENT_TIMEOUT_MS={}",
                    timeout_ms
                ),
            ));
        } else if t == DUCKDB_ERROR_IO && emsg.contains("No files found") {
            return Err((404, format!("duckdb: {}", emsg)));
        } else {
            let m = if emsg.is_empty() {
                "statement failed".to_string()
            } else {
                emsg
            };
            return Err((map_error(t), format!("duckdb: {}", m)));
        }
    }

    let out = if let Some(csv) = fields_csv {
        read_rows(&mut res, csv, max_rows)
    } else {
        Ok(unsafe { ffi::duckdb_rows_changed(&mut res) as c_long })
    };
    unsafe { ffi::duckdb_destroy_result(&mut res) };
    out
}

fn run_stmt(hv: c_long, sql: *const c_char, fields_csv: Option<&str>, params: c_long) -> c_long {
    let fail_val: c_long = if fields_csv.is_some() { 0 } else { -1 };
    if hv == 0 {
        return fail_val;
    }
    let h = unsafe { &*(hv as *const DuckHandle) };
    let _guard = h.lock.lock().unwrap_or_else(|e| e.into_inner());
    let st = unsafe { &mut *h.state.get() };
    if st.conn.is_null() {
        if st.err.is_none() {
            st.set_err(503, "duckdb: not connected");
        }
        return fail_val;
    }
    st.err = None;
    st.err_code = 0;

    let conn = ConnPtr(st.conn);
    let sql_s = if sql.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(sql) }.to_str().unwrap_or("").to_string()
    };
    let csv_owned = fields_csv.map(|s| s.to_string());
    let max_rows = st.max_rows;
    let timeout_ms = st.timeout_ms;

    let res = rt::blocking(move || {
        stmt_sync(
            conn,
            &sql_s,
            csv_owned.as_deref(),
            params,
            max_rows,
            timeout_ms,
        )
    });
    match res {
        Ok(v) => v,
        Err((code, msg)) => {
            st.set_err(code, &msg);
            fail_val
        }
    }
}

extern "C" fn duck_query_impl(
    hv: c_long,
    sql: *const c_char,
    fields_csv: *const c_char,
    params: c_long,
) -> c_long {
    rt::guard("duck_query", 0, || {
        let csv = if fields_csv.is_null() {
            ""
        } else {
            unsafe { CStr::from_ptr(fields_csv) }.to_str().unwrap_or("")
        };
        run_stmt(hv, sql, Some(csv), params) as i64
    }) as c_long
}

extern "C" fn duck_exec_impl(hv: c_long, sql: *const c_char, params: c_long) -> c_long {
    rt::guard("duck_exec", -1, || run_stmt(hv, sql, None, params) as i64) as c_long
}

extern "C" fn duck_close_impl(hv: c_long) {
    if hv == 0 {
        return;
    }
    let _ = std::panic::catch_unwind(|| {
        let h = unsafe { Box::from_raw(hv as *mut DuckHandle) };
        let st = h.state.into_inner();
        let mut conn = st.conn;
        if !conn.is_null() {
            unsafe { ffi::duckdb_disconnect(&mut conn) };
        }
    });
}

extern "C" fn duck_error_impl(hv: c_long) -> *const c_char {
    if hv == 0 {
        return c"".as_ptr();
    }
    let h = unsafe { &*(hv as *const DuckHandle) };
    let st = unsafe { &*h.state.get() };
    st.err.as_ref().map(|s| s.as_ptr()).unwrap_or(c"".as_ptr())
}

extern "C" fn duck_error_code_impl(hv: c_long) -> c_int {
    if hv == 0 {
        return 500;
    }
    let h = unsafe { &*(hv as *const DuckHandle) };
    let st = unsafe { &*h.state.get() };
    if st.err_code != 0 {
        st.err_code
    } else {
        500
    }
}

static DUCK_DRIVER: SyncDatabaseDriver = SyncDatabaseDriver::new(DatabaseDriver {
    name: c"duckdb".as_ptr(),
    connect: Some(duck_connect_impl),
    query: Some(duck_query_impl),
    exec: Some(duck_exec_impl),
    close: Some(duck_close_impl),
    get_error: Some(duck_error_impl),
    error_code: Some(duck_error_code_impl),
    next: std::ptr::null_mut(),
});

#[no_mangle]
pub extern "C" fn duckdb_component_register() {
    unsafe { raw::db_register_driver(DUCK_DRIVER.as_mut_ptr()) };
}

#[no_mangle]
pub extern "C" fn duckdb_enabled() -> i64 {
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renumber_dense_and_preserves_quotes() {
        let (out, fields) = renumber("SELECT ?3, ?1, ?3, '?2' -- ?4\n");
        assert_eq!(out.as_deref(), Some("SELECT $1, $2, $1, '?2' -- ?4\n"));
        assert_eq!(fields, vec![3, 1]);

        let (out, fields) = renumber("SELECT * FROM t WHERE a = ? AND b = ?");
        assert_eq!(out, None);
        assert!(fields.is_empty());

        let (out, fields) = renumber("SELECT $tag$?5$tag$, $2");
        assert_eq!(out.as_deref(), Some("SELECT $tag$?5$tag$, $1"));
        assert_eq!(fields, vec![2]);
    }

    #[test]
    fn parse_conn_str_and_errors() {
        assert_eq!(parse_conn_str(":memory:").unwrap(), (None, vec![]));
        assert_eq!(parse_conn_str("").unwrap(), (None, vec![]));
        assert_eq!(
            parse_conn_str("/tmp/a.duckdb?access_mode=READ_ONLY&threads=2").unwrap(),
            (
                Some("/tmp/a.duckdb"),
                vec![("access_mode", "READ_ONLY"), ("threads", "2")]
            )
        );
        assert!(parse_conn_str(":memory:?badopt").unwrap_err().contains("needs a value"));
        assert_eq!(map_error(DUCKDB_ERROR_CONSTRAINT), 409);
        assert_eq!(map_error(DUCKDB_ERROR_INTERRUPT), 504);
        assert_eq!(map_error(DUCKDB_ERROR_IO), 503);
        assert_eq!(map_error(DUCKDB_ERROR_BINDER), 400);
        assert_eq!(trim_sql("SELECT 1; \n\t"), "SELECT 1");
    }

    #[test]
    fn duckdb_abi_sizes() {
        assert_eq!(std::mem::size_of::<ffi::DuckdbResult>(), 48);
        assert_eq!(std::mem::size_of::<ffi::DuckdbStringT>(), 16);
    }
}
