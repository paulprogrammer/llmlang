//! Encapsulated RAII wrappers over DuckDB's C API.

use llm_db::RowsBuilder;
use llm_rt_sys as rt;
use std::ffi::{c_char, c_int, c_void, CString};

pub(crate) const DUCKDB_ERROR: c_int = 1;

pub(crate) const DUCKDB_TYPE_BOOLEAN: c_int = 1;
pub(crate) const DUCKDB_TYPE_TINYINT: c_int = 2;
pub(crate) const DUCKDB_TYPE_SMALLINT: c_int = 3;
pub(crate) const DUCKDB_TYPE_INTEGER: c_int = 4;
pub(crate) const DUCKDB_TYPE_BIGINT: c_int = 5;
pub(crate) const DUCKDB_TYPE_UTINYINT: c_int = 6;
pub(crate) const DUCKDB_TYPE_USMALLINT: c_int = 7;
pub(crate) const DUCKDB_TYPE_UINTEGER: c_int = 8;
pub(crate) const DUCKDB_TYPE_VARCHAR: c_int = 17;
pub(crate) const DUCKDB_TYPE_BLOB: c_int = 18;

pub(crate) const DUCKDB_ERROR_OUT_OF_RANGE: c_int = 1;
pub(crate) const DUCKDB_ERROR_CONVERSION: c_int = 2;
pub(crate) const DUCKDB_ERROR_MISMATCH_TYPE: c_int = 5;
pub(crate) const DUCKDB_ERROR_DIVIDE_BY_ZERO: c_int = 6;
pub(crate) const DUCKDB_ERROR_TRANSACTION: c_int = 10;
pub(crate) const DUCKDB_ERROR_CATALOG: c_int = 13;
pub(crate) const DUCKDB_ERROR_PARSER: c_int = 14;
pub(crate) const DUCKDB_ERROR_CONSTRAINT: c_int = 18;
pub(crate) const DUCKDB_ERROR_CONNECTION: c_int = 21;
pub(crate) const DUCKDB_ERROR_SYNTAX: c_int = 22;
pub(crate) const DUCKDB_ERROR_BINDER: c_int = 24;
pub(crate) const DUCKDB_ERROR_IO: c_int = 28;
pub(crate) const DUCKDB_ERROR_INTERRUPT: c_int = 29;
pub(crate) const DUCKDB_ERROR_INVALID_INPUT: c_int = 32;
pub(crate) const DUCKDB_ERROR_OUT_OF_MEMORY: c_int = 33;
pub(crate) const DUCKDB_ERROR_PERMISSION: c_int = 34;
pub(crate) const DUCKDB_ERROR_PARAMETER_NOT_RESOLVED: c_int = 35;
pub(crate) const DUCKDB_ERROR_PARAMETER_NOT_ALLOWED: c_int = 36;

#[cfg_attr(test, allow(unused_unsafe))]
pub(crate) mod duck {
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

        pub fn push_cell(&self, ty: c_int, row: usize, out: &mut RowsBuilder) {
            assert!(row < self.len);
            // SAFETY: `self.data` holds `self.len` elements matching `ty` for the chunk's lifetime.
            unsafe {
                match ty {
                    DUCKDB_TYPE_BOOLEAN => {
                        out.push_int(i64::from(*(self.data as *const u8).add(row) != 0))
                    }
                    DUCKDB_TYPE_TINYINT => out.push_int((*(self.data as *const i8).add(row)) as i64),
                    DUCKDB_TYPE_SMALLINT => out.push_int((*(self.data as *const i16).add(row)) as i64),
                    DUCKDB_TYPE_INTEGER => out.push_int((*(self.data as *const i32).add(row)) as i64),
                    DUCKDB_TYPE_BIGINT => out.push_int(*(self.data as *const i64).add(row)),
                    DUCKDB_TYPE_UTINYINT => out.push_int((*(self.data as *const u8).add(row)) as i64),
                    DUCKDB_TYPE_USMALLINT => out.push_int((*(self.data as *const u16).add(row)) as i64),
                    DUCKDB_TYPE_UINTEGER => out.push_int((*(self.data as *const u32).add(row)) as i64),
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
                            out.push_bytes(slice);
                        } else {
                            out.push_text_bytes(slice);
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
