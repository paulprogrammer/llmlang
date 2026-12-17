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
use llm_rt_sys::raw::{DatabaseDriver, SyncDatabaseDriver};

#[cfg(test)]
extern crate llm_db;
#[cfg(test)]
extern crate llm_memory;
use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_long, c_void, CString};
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

/// Encapsulated RAII wrappers over DuckDB's C API.
#[cfg_attr(test, allow(unused_unsafe))]
mod duck {
    use super::*;

    pub type IdxT = u64;
    type DuckdbDatabase = *mut c_void;
    type DuckdbConnection = *mut c_void;
    type DuckdbConfig = *mut c_void;
    type DuckdbPreparedStatement = *mut c_void;
    type DuckdbDataChunk = *mut c_void;
    type DuckdbVector = *mut c_void;

    #[repr(C)]
    #[derive(Copy, Clone)]
    pub struct DuckdbResult {
        deprecated_column_count: IdxT,
        deprecated_row_count: IdxT,
        deprecated_rows_changed: IdxT,
        deprecated_columns: *mut c_void,
        deprecated_error_message: *mut c_char,
        internal_data: *mut c_void,
    }

    impl DuckdbResult {
        fn zeroed() -> Self {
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
    struct DuckdbStringPointer {
        length: u32,
        prefix: [u8; 4],
        ptr: *const u8,
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    struct DuckdbStringInlined {
        length: u32,
        inlined: [u8; 12],
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    pub union DuckdbStringT {
        pointer: DuckdbStringPointer,
        inlined: DuckdbStringInlined,
    }

    #[cfg(not(test))]
    extern "C" {
        fn duckdb_create_config(out_config: *mut DuckdbConfig) -> c_int;
        fn duckdb_set_config(config: DuckdbConfig, name: *const c_char, option: *const c_char) -> c_int;
        fn duckdb_destroy_config(config: *mut DuckdbConfig);
        fn duckdb_open_ext(
            path: *const c_char,
            out_database: *mut DuckdbDatabase,
            config: DuckdbConfig,
            out_error: *mut *mut c_char,
        ) -> c_int;
        fn duckdb_close(database: *mut DuckdbDatabase);
        fn duckdb_connect(database: DuckdbDatabase, out_connection: *mut DuckdbConnection) -> c_int;
        fn duckdb_disconnect(connection: *mut DuckdbConnection);
        fn duckdb_interrupt(connection: DuckdbConnection);
        fn duckdb_free(ptr: *mut c_void);

        fn duckdb_prepare(
            connection: DuckdbConnection,
            query: *const c_char,
            out_prepared_statement: *mut DuckdbPreparedStatement,
        ) -> c_int;
        fn duckdb_prepare_error(prepared_statement: DuckdbPreparedStatement) -> *const c_char;
        fn duckdb_destroy_prepare(prepared_statement: *mut DuckdbPreparedStatement);
        fn duckdb_prepared_statement_column_count(prepared_statement: DuckdbPreparedStatement) -> IdxT;
        fn duckdb_prepared_statement_column_type(prepared_statement: DuckdbPreparedStatement, col_idx: IdxT) -> c_int;
        fn duckdb_nparams(prepared_statement: DuckdbPreparedStatement) -> IdxT;
        fn duckdb_bind_null(prepared_statement: DuckdbPreparedStatement, param_idx: IdxT) -> c_int;
        fn duckdb_bind_int64(prepared_statement: DuckdbPreparedStatement, param_idx: IdxT, val: i64) -> c_int;
        fn duckdb_bind_varchar_length(
            prepared_statement: DuckdbPreparedStatement,
            param_idx: IdxT,
            val: *const c_char,
            length: IdxT,
        ) -> c_int;
        fn duckdb_bind_blob(
            prepared_statement: DuckdbPreparedStatement,
            param_idx: IdxT,
            data: *const c_void,
            length: IdxT,
        ) -> c_int;
        fn duckdb_execute_prepared(
            prepared_statement: DuckdbPreparedStatement,
            out_result: *mut DuckdbResult,
        ) -> c_int;

        fn duckdb_destroy_result(result: *mut DuckdbResult);
        fn duckdb_result_error(result: *mut DuckdbResult) -> *const c_char;
        fn duckdb_result_error_type(result: *mut DuckdbResult) -> c_int;
        fn duckdb_column_count(result: *mut DuckdbResult) -> IdxT;
        fn duckdb_column_type(result: *mut DuckdbResult, col: IdxT) -> c_int;
        fn duckdb_column_name(result: *mut DuckdbResult, col: IdxT) -> *const c_char;
        fn duckdb_rows_changed(result: *mut DuckdbResult) -> IdxT;
        fn duckdb_fetch_chunk(result: DuckdbResult) -> DuckdbDataChunk;
        fn duckdb_destroy_data_chunk(chunk: *mut DuckdbDataChunk);
        fn duckdb_data_chunk_get_size(chunk: DuckdbDataChunk) -> IdxT;
        fn duckdb_data_chunk_get_vector(chunk: DuckdbDataChunk, col_idx: IdxT) -> DuckdbVector;
        fn duckdb_vector_get_data(vector: DuckdbVector) -> *mut c_void;
        fn duckdb_vector_get_validity(vector: DuckdbVector) -> *mut u64;
        fn duckdb_validity_row_is_valid(validity: *mut u64, row: IdxT) -> bool;
        fn duckdb_string_t_data(string: *mut DuckdbStringT) -> *const c_char;
    }

    #[cfg(test)]
    mod stubs {
        use super::*;
        pub fn duckdb_create_config(_: *mut DuckdbConfig) -> c_int { panic!("duckdb stub") }
        pub fn duckdb_set_config(_: DuckdbConfig, _: *const c_char, _: *const c_char) -> c_int { panic!("duckdb stub") }
        pub fn duckdb_destroy_config(_: *mut DuckdbConfig) { panic!("duckdb stub") }
        pub fn duckdb_open_ext(_: *const c_char, _: *mut DuckdbDatabase, _: DuckdbConfig, _: *mut *mut c_char) -> c_int { panic!("duckdb stub") }
        pub fn duckdb_close(_: *mut DuckdbDatabase) { panic!("duckdb stub") }
        pub fn duckdb_connect(_: DuckdbDatabase, _: *mut DuckdbConnection) -> c_int { panic!("duckdb stub") }
        pub fn duckdb_disconnect(_: *mut DuckdbConnection) { panic!("duckdb stub") }
        pub fn duckdb_interrupt(_: DuckdbConnection) { panic!("duckdb stub") }
        pub fn duckdb_free(_: *mut c_void) { panic!("duckdb stub") }
        pub fn duckdb_prepare(_: DuckdbConnection, _: *const c_char, _: *mut DuckdbPreparedStatement) -> c_int { panic!("duckdb stub") }
        pub fn duckdb_prepare_error(_: DuckdbPreparedStatement) -> *const c_char { panic!("duckdb stub") }
        pub fn duckdb_destroy_prepare(_: *mut DuckdbPreparedStatement) { panic!("duckdb stub") }
        pub fn duckdb_prepared_statement_column_count(_: DuckdbPreparedStatement) -> IdxT { panic!("duckdb stub") }
        pub fn duckdb_prepared_statement_column_type(_: DuckdbPreparedStatement, _: IdxT) -> c_int { panic!("duckdb stub") }
        pub fn duckdb_nparams(_: DuckdbPreparedStatement) -> IdxT { panic!("duckdb stub") }
        pub fn duckdb_bind_null(_: DuckdbPreparedStatement, _: IdxT) -> c_int { panic!("duckdb stub") }
        pub fn duckdb_bind_int64(_: DuckdbPreparedStatement, _: IdxT, _: i64) -> c_int { panic!("duckdb stub") }
        pub fn duckdb_bind_varchar_length(_: DuckdbPreparedStatement, _: IdxT, _: *const c_char, _: IdxT) -> c_int { panic!("duckdb stub") }
        pub fn duckdb_bind_blob(_: DuckdbPreparedStatement, _: IdxT, _: *const c_void, _: IdxT) -> c_int { panic!("duckdb stub") }
        pub fn duckdb_execute_prepared(_: DuckdbPreparedStatement, _: *mut DuckdbResult) -> c_int { panic!("duckdb stub") }
        pub fn duckdb_destroy_result(_: *mut DuckdbResult) { panic!("duckdb stub") }
        pub fn duckdb_result_error(_: *mut DuckdbResult) -> *const c_char { panic!("duckdb stub") }
        pub fn duckdb_result_error_type(_: *mut DuckdbResult) -> c_int { panic!("duckdb stub") }
        pub fn duckdb_column_count(_: *mut DuckdbResult) -> IdxT { panic!("duckdb stub") }
        pub fn duckdb_column_type(_: *mut DuckdbResult, _: IdxT) -> c_int { panic!("duckdb stub") }
        pub fn duckdb_column_name(_: *mut DuckdbResult, _: IdxT) -> *const c_char { panic!("duckdb stub") }
        pub fn duckdb_rows_changed(_: *mut DuckdbResult) -> IdxT { panic!("duckdb stub") }
        pub fn duckdb_fetch_chunk(_: DuckdbResult) -> DuckdbDataChunk { panic!("duckdb stub") }
        pub fn duckdb_destroy_data_chunk(_: *mut DuckdbDataChunk) { panic!("duckdb stub") }
        pub fn duckdb_data_chunk_get_size(_: DuckdbDataChunk) -> IdxT { panic!("duckdb stub") }
        pub fn duckdb_data_chunk_get_vector(_: DuckdbDataChunk, _: IdxT) -> DuckdbVector { panic!("duckdb stub") }
        pub fn duckdb_vector_get_data(_: DuckdbVector) -> *mut c_void { panic!("duckdb stub") }
        pub fn duckdb_vector_get_validity(_: DuckdbVector) -> *mut u64 { panic!("duckdb stub") }
        pub fn duckdb_validity_row_is_valid(_: *mut u64, _: IdxT) -> bool { panic!("duckdb stub") }
        pub fn duckdb_string_t_data(_: *mut DuckdbStringT) -> *const c_char { panic!("duckdb stub") }
    }
    #[cfg(test)]
    use stubs::*;

    pub struct DuckConfig(DuckdbConfig);

    impl DuckConfig {
        pub fn new() -> Result<Self, String> {
            let mut cfg: DuckdbConfig = std::ptr::null_mut();
            // SAFETY: out-initializes `cfg`.
            if unsafe { duckdb_create_config(&mut cfg) } == DUCKDB_ERROR {
                return Err("duckdb: cannot create a configuration".to_string());
            }
            Ok(DuckConfig(cfg))
        }

        pub fn set(&mut self, k: &str, v: &str) -> Result<(), String> {
            let ck = CString::new(k)
                .map_err(|_| format!("duckdb: unknown or invalid option '{}'", k))?;
            let cv = CString::new(v)
                .map_err(|_| format!("duckdb: unknown or invalid option '{}'", k))?;
            // SAFETY: `self.0` is a live config and `ck`/`cv` are NUL-terminated.
            if unsafe { duckdb_set_config(self.0, ck.as_ptr(), cv.as_ptr()) } == DUCKDB_ERROR {
                return Err(format!("duckdb: unknown or invalid option '{}'", k));
            }
            Ok(())
        }
    }

    impl Drop for DuckConfig {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is owned exclusively by `DuckConfig`.
                unsafe { duckdb_destroy_config(&mut self.0) };
            }
        }
    }

    pub struct DuckDb(DuckdbDatabase);
    // SAFETY: DuckDB documents `duckdb_database` as thread-safe for concurrent `duckdb_connect`.
    unsafe impl Send for DuckDb {}
    unsafe impl Sync for DuckDb {}

    impl DuckDb {
        pub fn open(path: Option<&str>, cfg: &DuckConfig) -> Result<Self, String> {
            let c_path = match path {
                Some(p) => Some(
                    CString::new(p)
                        .map_err(|_| format!("duckdb: cannot open '{}': NUL in path", p))?,
                ),
                None => None,
            };
            let mut db: DuckdbDatabase = std::ptr::null_mut();
            let mut oerr: *mut c_char = std::ptr::null_mut();
            // SAFETY: `c_path` (if any) and `cfg.0` are valid for the duration of `duckdb_open_ext`.
            let rc = unsafe {
                duckdb_open_ext(
                    c_path.as_ref().map(|c| c.as_ptr()).unwrap_or(std::ptr::null()),
                    &mut db,
                    cfg.0,
                    &mut oerr,
                )
            };
            let err_msg = if oerr.is_null() {
                None
            } else {
                // SAFETY: `oerr` was allocated by DuckDB as a NUL-terminated string.
                let s = unsafe { rt::cstr_lossy(oerr) };
                unsafe { duckdb_free(oerr as *mut c_void) };
                Some(s)
            };
            if rc == DUCKDB_ERROR {
                return Err(format!(
                    "duckdb: cannot open '{}': {}",
                    path.unwrap_or(":memory:"),
                    err_msg.as_deref().unwrap_or("unknown error")
                ));
            }
            Ok(DuckDb(db))
        }

        pub fn connect(&self) -> Option<DuckConn> {
            let mut conn: DuckdbConnection = std::ptr::null_mut();
            // SAFETY: `self.0` is a live shared `duckdb_database`.
            if unsafe { duckdb_connect(self.0, &mut conn) } == DUCKDB_ERROR {
                None
            } else {
                Some(DuckConn(conn))
            }
        }
    }

    impl Drop for DuckDb {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is owned by `DuckDb` when dropped (e.g. race winner deduplication).
                unsafe { duckdb_close(&mut self.0) };
            }
        }
    }

    /// Borrowed/owned DuckDB connection wrapper; `interrupt()` is safe from a watchdog thread.
    pub struct DuckConn(DuckdbConnection);
    // SAFETY: `DuckConn` is only accessed on one thread at a time (or interrupted via `duckdb_interrupt`).
    unsafe impl Send for DuckConn {}
    unsafe impl Sync for DuckConn {}

    impl DuckConn {
        pub fn interrupt(&self) {
            // SAFETY: DuckDB explicitly supports calling `duckdb_interrupt` from another thread.
            unsafe { duckdb_interrupt(self.0) };
        }

        pub fn prepare(&self, sql: &str) -> Result<DuckStmt, (c_int, String)> {
            let c_sql = CString::new(sql)
                .map_err(|_| (400, "duckdb: SQL contains NUL byte".to_string()))?;
            let mut st: DuckdbPreparedStatement = std::ptr::null_mut();
            // SAFETY: `self.0` is live and `c_sql` is NUL-terminated.
            let rc = unsafe { duckdb_prepare(self.0, c_sql.as_ptr(), &mut st) };
            let stmt = DuckStmt(st);
            if rc == DUCKDB_ERROR {
                let msg = stmt.prepare_error();
                return Err((400, format!("duckdb: {}", msg)));
            }
            Ok(stmt)
        }
    }

    impl Drop for DuckConn {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is owned exclusively by `DuckConn`.
                unsafe { duckdb_disconnect(&mut self.0) };
            }
        }
    }

    pub struct DuckStmt(DuckdbPreparedStatement);

    impl DuckStmt {
        fn prepare_error(&self) -> String {
            // SAFETY: `duckdb_prepare_error` tolerates failed prepare handles.
            let s = unsafe { rt::cstr_lossy(duckdb_prepare_error(self.0)) };
            if s.is_empty() { "cannot prepare statement".to_string() } else { s }
        }

        pub fn column_count(&self) -> IdxT {
            // SAFETY: `self.0` is a live prepared statement.
            unsafe { duckdb_prepared_statement_column_count(self.0) }
        }

        pub fn column_type(&self, col: IdxT) -> c_int {
            // SAFETY: `self.0` is live.
            unsafe { duckdb_prepared_statement_column_type(self.0, col) }
        }

        pub fn nparams(&self) -> IdxT {
            // SAFETY: `self.0` is live.
            unsafe { duckdb_nparams(self.0) }
        }

        pub fn bind_null(&mut self, idx: IdxT) -> bool {
            // SAFETY: `self.0` is live.
            unsafe { duckdb_bind_null(self.0, idx) != DUCKDB_ERROR }
        }

        pub fn bind_int64(&mut self, idx: IdxT, val: i64) -> bool {
            // SAFETY: `self.0` is live.
            unsafe { duckdb_bind_int64(self.0, idx, val) != DUCKDB_ERROR }
        }

        pub fn bind_varchar(&mut self, idx: IdxT, bytes: &[u8]) -> bool {
            // SAFETY: `self.0` is live and DuckDB copies `bytes[..len]`.
            unsafe {
                duckdb_bind_varchar_length(
                    self.0,
                    idx,
                    bytes.as_ptr() as *const c_char,
                    bytes.len() as IdxT,
                ) != DUCKDB_ERROR
            }
        }

        pub fn bind_blob(&mut self, idx: IdxT, bytes: &[u8]) -> bool {
            // SAFETY: `self.0` is live and DuckDB copies `bytes[..len]`.
            unsafe {
                duckdb_bind_blob(self.0, idx, bytes.as_ptr() as *const c_void, bytes.len() as IdxT)
                    != DUCKDB_ERROR
            }
        }

        pub fn execute(&mut self) -> Result<DuckResult, (c_int, String)> {
            let mut raw = DuckdbResult::zeroed();
            // SAFETY: `self.0` is live and `raw` is out-initialized.
            let rc = unsafe { duckdb_execute_prepared(self.0, &mut raw) };
            let mut res = DuckResult(raw);
            if rc == DUCKDB_ERROR {
                let err_ty = res.error_type();
                let err_msg = res.error_message();
                return Err((err_ty, err_msg));
            }
            Ok(res)
        }
    }

    impl Drop for DuckStmt {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is owned exclusively by `DuckStmt`.
                unsafe { duckdb_destroy_prepare(&mut self.0) };
            }
        }
    }

    pub struct DuckResult(DuckdbResult);

    impl DuckResult {
        fn error_type(&mut self) -> c_int {
            // SAFETY: `self.0` is a valid `DuckdbResult`.
            unsafe { duckdb_result_error_type(&mut self.0) }
        }

        fn error_message(&mut self) -> String {
            // SAFETY: `self.0` is a valid `DuckdbResult`.
            unsafe { rt::cstr_lossy(duckdb_result_error(&mut self.0)) }
        }

        pub fn column_count(&mut self) -> IdxT {
            // SAFETY: `self.0` is a live result.
            unsafe { duckdb_column_count(&mut self.0) }
        }

        pub fn column_type(&mut self, col: IdxT) -> c_int {
            // SAFETY: `self.0` is a live result.
            unsafe { duckdb_column_type(&mut self.0, col) }
        }

        pub fn column_name(&mut self, col: IdxT) -> String {
            // SAFETY: `self.0` is a live result.
            unsafe { rt::cstr_lossy(duckdb_column_name(&mut self.0, col)) }
        }

        pub fn rows_changed(&mut self) -> i64 {
            // SAFETY: `self.0` is a live result.
            unsafe { duckdb_rows_changed(&mut self.0) as i64 }
        }

        pub fn fetch_chunk(&mut self) -> Option<DuckChunk> {
            // SAFETY: `self.0` is a live result; returned chunk is owned until `duckdb_destroy_data_chunk`.
            let chunk = unsafe { duckdb_fetch_chunk(self.0) };
            if chunk.is_null() { None } else { Some(DuckChunk(chunk)) }
        }
    }

    impl Drop for DuckResult {
        fn drop(&mut self) {
            // SAFETY: `self.0` is owned exclusively by `DuckResult`.
            unsafe { duckdb_destroy_result(&mut self.0) };
        }
    }

    pub struct DuckChunk(DuckdbDataChunk);

    pub struct DuckVectorView<'a> {
        data: *mut c_void,
        validity: *mut u64,
        len: usize,
        _chunk: std::marker::PhantomData<&'a DuckChunk>,
    }

    impl DuckChunk {
        pub fn size(&self) -> usize {
            // SAFETY: `self.0` is a live data chunk.
            unsafe { duckdb_data_chunk_get_size(self.0) as usize }
        }

        pub fn vector(&self, col: usize, len: usize) -> DuckVectorView<'_> {
            // SAFETY: `self.0` is live for `'a`, and `data`/`validity` borrow from the chunk.
            unsafe {
                let v = duckdb_data_chunk_get_vector(self.0, col as IdxT);
                DuckVectorView {
                    data: duckdb_vector_get_data(v),
                    validity: duckdb_vector_get_validity(v),
                    len,
                    _chunk: std::marker::PhantomData,
                }
            }
        }
    }

    impl<'a> DuckVectorView<'a> {
        pub fn is_valid(&self, row: usize) -> bool {
            assert!(row < self.len);
            if self.validity.is_null() {
                return true;
            }
            // SAFETY: `self.validity` is valid for `0..self.len`.
            unsafe { duckdb_validity_row_is_valid(self.validity, row as IdxT) }
        }

        pub fn read_cell(&self, ty: c_int, row: usize) -> c_long {
            assert!(row < self.len);
            // SAFETY: `self.data` holds `self.len` elements matching `ty` for the chunk's lifetime.
            unsafe {
                match ty {
                    DUCKDB_TYPE_BOOLEAN => i64::from(*(self.data as *const bool).add(row)) as c_long,
                    DUCKDB_TYPE_TINYINT => (*(self.data as *const i8).add(row)) as c_long,
                    DUCKDB_TYPE_SMALLINT => (*(self.data as *const i16).add(row)) as c_long,
                    DUCKDB_TYPE_INTEGER => (*(self.data as *const i32).add(row)) as c_long,
                    DUCKDB_TYPE_BIGINT => (*(self.data as *const i64).add(row)) as c_long,
                    DUCKDB_TYPE_UTINYINT => (*(self.data as *const u8).add(row)) as c_long,
                    DUCKDB_TYPE_USMALLINT => (*(self.data as *const u16).add(row)) as c_long,
                    DUCKDB_TYPE_UINTEGER => (*(self.data as *const u32).add(row)) as c_long,
                    DUCKDB_TYPE_BLOB | DUCKDB_TYPE_VARCHAR | _ => {
                        let s = (self.data as *mut DuckdbStringT).add(row);
                        let len = (*s).inlined.length as usize;
                        let ptr = duckdb_string_t_data(s) as *const u8;
                        let slice = if len == 0 || ptr.is_null() {
                            &[]
                        } else {
                            std::slice::from_raw_parts(ptr, len)
                        };
                        if ty == DUCKDB_TYPE_BLOB {
                            rt::new_bytes(slice) as c_long
                        } else {
                            rt::new_string_bytes(slice) as c_long
                        }
                    }
                }
            }
        }
    }

    impl Drop for DuckChunk {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is owned exclusively by `DuckChunk`.
                unsafe { duckdb_destroy_data_chunk(&mut self.0) };
            }
        }
    }
}

use duck::{DuckConfig, DuckConn, DuckDb, DuckResult, DuckStmt};

fn open_dbs() -> &'static Mutex<HashMap<String, Arc<DuckDb>>> {
    static DBS: OnceLock<Mutex<HashMap<String, Arc<DuckDb>>>> = OnceLock::new();
    DBS.get_or_init(|| Mutex::new(HashMap::new()))
}

struct DuckErr {
    msg: Option<CString>,
    code: c_int,
}

impl DuckErr {
    fn set(&mut self, code: c_int, msg: &str) {
        self.msg = Some(CString::new(msg.replace('\0', " ")).unwrap());
        self.code = code;
    }

    fn clear(&mut self) {
        self.msg = None;
        self.code = 0;
    }
}

struct DuckHandle {
    conn: Option<Arc<DuckConn>>,
    exec_mu: Arc<Mutex<()>>,
    max_rows: i64,
    timeout_ms: i64,
    err: Mutex<DuckErr>,
}

fn env_long(name: &str, def: i64, lo: i64, hi: i64) -> i64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|&n| n >= lo && n <= hi)
        .unwrap_or(def)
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

fn open_db_sync(conn_str: &str) -> Result<DuckDb, String> {
    let (path, opts) = parse_conn_str(conn_str)?;
    let mut cfg = DuckConfig::new()?;
    for (k, v) in opts {
        cfg.set(k, v)?;
    }
    DuckDb::open(path, &cfg)
}

fn get_db(conn_str: &str) -> Result<Arc<DuckDb>, String> {
    {
        let guard = open_dbs().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(db) = guard.get(conn_str) {
            return Ok(Arc::clone(db));
        }
    }
    let key = conn_str.to_string();
    let db = Arc::new(rt::blocking(move || open_db_sync(&key))?);
    let mut guard = open_dbs().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = guard.get(conn_str) {
        return Ok(Arc::clone(existing)); // `db` closes automatically on drop
    }
    guard.insert(conn_str.to_string(), Arc::clone(&db));
    Ok(db)
}

extern "C" fn duck_connect_impl(conn_str: *const c_char) -> c_long {
    rt::guard("duck_connect", 0, || {
        // SAFETY: `conn_str` is checked for null by `cstr_str`.
        let cs = unsafe { rt::cstr_str(conn_str) }.unwrap_or("");
        let mut err = DuckErr { msg: None, code: 0 };
        let conn = match get_db(cs) {
            Ok(db) => match db.connect() {
                Some(c) => Some(Arc::new(c)),
                None => {
                    err.set(503, "duckdb: cannot create a connection");
                    None
                }
            },
            Err(msg) => {
                let code = if msg.contains("option") { 400 } else { 503 };
                err.set(code, &msg);
                None
            }
        };
        let h = Box::new(DuckHandle {
            conn,
            exec_mu: Arc::new(Mutex::new(())),
            max_rows: env_long("DUCKDB_MAX_ROWS", 100000, 1, 100000000),
            timeout_ms: env_long("DUCKDB_STATEMENT_TIMEOUT_MS", 30000, 0, 86400000),
            err: Mutex::new(err),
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
    if fields.is_empty() { (None, fields) } else { (Some(out), fields) }
}

fn prepare_stmt(conn: &DuckConn, sql: &str, is_query: bool) -> Result<DuckStmt, (c_int, String)> {
    let st = conn.prepare(sql)?;
    if !is_query {
        return Ok(st);
    }
    let ncols = st.column_count();
    let mut needs_convert = false;
    for c in 0..ncols {
        if !is_native(st.column_type(c)) {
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
        if is_native(st.column_type(c)) {
            wrapped.push_str(&format!("#{}", c + 1));
        } else {
            wrapped.push_str(&format!("CAST(#{} AS VARCHAR)", c + 1));
        }
    }
    wrapped.push_str(" FROM (");
    wrapped.push_str(sql);
    wrapped.push_str(") AS llm_q");
    if let Ok(st2) = conn.prepare(&wrapped) {
        return Ok(st2);
    }
    Ok(st)
}

fn bind_params(st: &mut DuckStmt, params: i64, fields: &[i32]) -> Result<(), (c_int, String)> {
    let n = st.nparams();
    for i in 1..=n {
        let field = if !fields.is_empty() && (i as usize) <= fields.len() {
            fields[(i - 1) as usize]
        } else {
            i as i32
        };
        let v = rt::db_param(params, field - 1);
        let ok = match rt::db_param_kind(v) {
            rt::DB_PARAM_NULL => st.bind_null(i),
            rt::DB_PARAM_BYTES => {
                // SAFETY: `v` is a live Bytes parameter from the caller's SoA.
                let bytes = unsafe { rt::arg_bytes(v) }.unwrap_or(&[]);
                st.bind_blob(i, bytes)
            }
            rt::DB_PARAM_TEXT => {
                // SAFETY: `v` is a live string parameter from the caller's SoA.
                let bytes = unsafe { rt::arg_cstr_bytes(v) }.unwrap_or(&[]);
                st.bind_varchar(i, bytes)
            }
            _ => st.bind_int64(i, v),
        };
        if !ok {
            return Err((400, format!("duckdb: cannot bind parameter {}", field)));
        }
    }
    Ok(())
}

fn read_rows(
    res: &mut DuckResult,
    fields_csv: &str,
    max_rows: i64,
) -> Result<c_long, (c_int, String)> {
    let nfields = if fields_csv.is_empty() {
        0
    } else {
        fields_csv.bytes().filter(|&b| b == b',').count() + 1
    };
    let ncols = res.column_count();
    let mut types = vec![0 as c_int; ncols as usize];
    for c in 0..ncols {
        let t = res.column_type(c);
        types[c as usize] = t;
        if (c as usize) < nfields && !is_native(t) {
            let cname = res.column_name(c);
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

    let mut out = rt::DbRowsBuilder::new(nfields as i32);
    let mut row = vec![0 as c_long; nfields];
    let mut owned = vec![0u8; nfields];
    let mut total: i64 = 0;

    while let Some(chunk) = res.fetch_chunk() {
        let n = chunk.size();
        total += n as i64;
        if total > max_rows {
            return Err((
                413,
                format!(
                    "duckdb: more than DUCKDB_MAX_ROWS={} rows; aggregate or add LIMIT/OFFSET",
                    max_rows
                ),
            ));
        }
        let used = (ncols as usize).min(256);
        let vectors: Vec<_> = (0..used).map(|c| chunk.vector(c, n)).collect();
        for r in 0..n {
            for c in 0..nfields {
                if c >= used || !vectors[c].is_valid(r) {
                    row[c] = rt::db_null() as c_long;
                    owned[c] = 1;
                } else {
                    row[c] = vectors[c].read_cell(types[c], r);
                    owned[c] = u8::from(!is_int_type(types[c]));
                }
            }
            out.push_row(&row, &owned);
        }
    }

    Ok(out.finish() as c_long)
}

fn stmt_sync(
    conn: &Arc<DuckConn>,
    sql: &str,
    fields_csv: Option<&str>,
    params: i64,
    max_rows: i64,
    timeout_ms: i64,
) -> Result<c_long, (c_int, String)> {
    let is_query = fields_csv.is_some();
    let trimmed = trim_sql(sql);
    let (dense, fields) = renumber(trimmed);
    let effective = dense.as_deref().unwrap_or(trimmed);

    let mut st = prepare_stmt(conn, effective, is_query)?;
    bind_params(&mut st, params, &fields)?;

    let watchdog = if timeout_ms > 0 {
        let pair = Arc::new((Mutex::new(false), Condvar::new()));
        let pair_bg = Arc::clone(&pair);
        let conn_bg = Arc::clone(conn);
        let handle = std::thread::spawn(move || {
            let (mu, cv) = &*pair_bg;
            let done = mu.lock().unwrap_or_else(|e| e.into_inner());
            let (done, _) = cv
                .wait_timeout_while(done, Duration::from_millis(timeout_ms as u64), |&mut d| !d)
                .unwrap_or_else(|e| e.into_inner());
            if !*done {
                conn_bg.interrupt();
            }
        });
        Some((pair, handle))
    } else {
        None
    };

    let exec_res = st.execute();
    if let Some((pair, handle)) = watchdog {
        let (mu, cv) = &*pair;
        {
            let mut done = mu.lock().unwrap_or_else(|e| e.into_inner());
            *done = true;
            cv.notify_one();
        }
        let _ = handle.join();
    }
    drop(st);

    let mut res = match exec_res {
        Ok(r) => r,
        Err((t, emsg)) => {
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
                let m = if emsg.is_empty() { "statement failed".to_string() } else { emsg };
                return Err((map_error(t), format!("duckdb: {}", m)));
            }
        }
    };

    if let Some(csv) = fields_csv {
        read_rows(&mut res, csv, max_rows)
    } else {
        Ok(res.rows_changed() as c_long)
    }
}

fn run_stmt(hv: c_long, sql: *const c_char, fields_csv: Option<&str>, params: c_long) -> c_long {
    let fail_val: c_long = if fields_csv.is_some() { 0 } else { -1 };
    if hv == 0 {
        return fail_val;
    }
    // SAFETY: `hv` is a live `DuckHandle` owned by `llm-db`.
    let h = unsafe { &*(hv as *const DuckHandle) };
    let Some(conn) = h.conn.as_ref().map(Arc::clone) else {
        let mut e = h.err.lock().unwrap_or_else(|x| x.into_inner());
        if e.msg.is_none() {
            e.set(503, "duckdb: not connected");
        }
        return fail_val;
    };
    h.err.lock().unwrap_or_else(|x| x.into_inner()).clear();

    // SAFETY: `sql` is checked for null by `cstr_str`.
    let sql_s = unsafe { rt::cstr_str(sql) }.unwrap_or("").to_string();
    let csv_owned = fields_csv.map(|s| s.to_string());
    let max_rows = h.max_rows;
    let timeout_ms = h.timeout_ms;

    let exec_mu = Arc::clone(&h.exec_mu);
    let res = rt::blocking(move || {
        let _guard = exec_mu.lock().unwrap_or_else(|x| x.into_inner());
        stmt_sync(&conn, &sql_s, csv_owned.as_deref(), params as i64, max_rows, timeout_ms)
    });
    match res {
        Ok(v) => v,
        Err((code, msg)) => {
            h.err.lock().unwrap_or_else(|x| x.into_inner()).set(code, &msg);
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
        // SAFETY: `fields_csv` is checked for null by `cstr_str`.
        let csv = unsafe { rt::cstr_str(fields_csv) }.unwrap_or("");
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
    // SAFETY: `hv` was allocated by `duck_connect_impl` via `Box::into_raw`.
    let _ = std::panic::catch_unwind(|| drop(unsafe { Box::from_raw(hv as *mut DuckHandle) }));
}

extern "C" fn duck_error_impl(hv: c_long) -> *const c_char {
    if hv == 0 {
        return c"".as_ptr();
    }
    // SAFETY: `hv` is a live `DuckHandle`; `CString` buffer stays pinned until the next call.
    let h = unsafe { &*(hv as *const DuckHandle) };
    let e = h.err.lock().unwrap_or_else(|x| x.into_inner());
    e.msg.as_ref().map(|s| s.as_ptr()).unwrap_or(c"".as_ptr())
}

extern "C" fn duck_error_code_impl(hv: c_long) -> c_int {
    if hv == 0 {
        return 500;
    }
    // SAFETY: `hv` is a live `DuckHandle`.
    let h = unsafe { &*(hv as *const DuckHandle) };
    let code = h.err.lock().unwrap_or_else(|x| x.into_inner()).code;
    if code != 0 { code } else { 500 }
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
    rt::register_db_driver(&DUCK_DRIVER);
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
        assert_eq!(std::mem::size_of::<duck::DuckdbResult>(), 48);
        assert_eq!(std::mem::size_of::<duck::DuckdbStringT>(), 16);
    }
}
