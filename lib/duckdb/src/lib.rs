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

use llm_db::{DbConn, DbDriver, DbError};
use llm_rt_sys::util::env_long;
use std::sync::{Arc, Mutex};

#[cfg(test)]
extern crate llm_memory;

mod ffi;
mod sql;

use sql::{get_db, DuckHandle};

struct DuckDriver;

impl DbDriver for DuckDriver {
    fn name(&self) -> &'static str {
        "duckdb"
    }

    fn connect(&self, conn_str: &str) -> Result<Arc<dyn DbConn>, DbError> {
        let conn = match get_db(conn_str) {
            Ok(db) => match db.connect() {
                Some(c) => Ok(Arc::new(c)),
                None => Err(DbError::new(503, "duckdb: cannot create a connection")),
            },
            Err(msg) => {
                let code = if msg.contains("option") { 400 } else { 503 };
                Err(DbError::new(code, msg))
            }
        };
        Ok(Arc::new(DuckHandle {
            conn,
            exec_mu: Mutex::new(()),
            max_rows: env_long("DUCKDB_MAX_ROWS", 100000, 1, 100000000),
            timeout_ms: env_long("DUCKDB_STATEMENT_TIMEOUT_MS", 30000, 0, 86400000),
        }))
    }
}

static DUCK_DRIVER: DuckDriver = DuckDriver;

#[no_mangle]
pub extern "C" fn duckdb_component_register() {
    llm_db::register_rust_driver(&DUCK_DRIVER);
}

#[no_mangle]
pub extern "C" fn duckdb_enabled() -> i64 {
    1
}

#[cfg(test)]
mod tests {
    use super::ffi::duck;

    #[test]
    fn duckdb_abi_sizes() {
        assert_eq!(std::mem::size_of::<duck::DuckdbResult>(), 48);
        assert_eq!(std::mem::size_of::<duck::DuckdbStringT>(), 16);
    }
}
