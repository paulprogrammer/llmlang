//! SQLite driver (database driver v2) for `I db connect "sqlite" path`.
//!
//! Linked via `I sqlite enabled` or when the source names the `"sqlite"` driver
//! literally (`lib/sqlite/component.toml`).

use llm_db::{register_rust_driver, DbConn, DbDriver, DbError, DbParam, DbParams, RowsBuilder};
use rusqlite::types::{Value, ValueRef};
use rusqlite::{params_from_iter, Connection, OpenFlags};
use std::any::Any;
use std::sync::{Arc, Mutex};

const SQLITE_ERROR: i32 = 1;
const SQLITE_BUSY: i32 = 5;
const SQLITE_LOCKED: i32 = 6;
const SQLITE_CONSTRAINT: i32 = 19;

struct SqliteConn {
    db: Mutex<Connection>,
}

fn map_sqlite_code(rc: i32) -> i32 {
    match rc & 0xff {
        SQLITE_CONSTRAINT => 409,
        SQLITE_BUSY | SQLITE_LOCKED => 503,
        SQLITE_ERROR => 400,
        _ => 500,
    }
}

fn map_rusqlite_err(err: rusqlite::Error) -> DbError {
    match err {
        rusqlite::Error::SqliteFailure(e, msg) => DbError::new(
            map_sqlite_code(e.extended_code),
            msg.unwrap_or_else(|| e.to_string()),
        ),
        other => DbError::new(400, other.to_string()),
    }
}

fn strip_scheme(s: &str) -> &str {
    s.strip_prefix("sqlite://").unwrap_or(s)
}

fn count_fields(fields_csv: &str) -> usize {
    fields_csv
        .split(',')
        .filter(|s| !s.is_empty())
        .take(32)
        .count()
}

fn format_real(f: f64) -> String {
    if f.is_finite() && f.fract() == 0.0 && f.abs() < 1e15 {
        format!("{:.1}", f)
    } else {
        f.to_string()
    }
}

/// Driver v2 binding: Bytes -> BLOB, NULL sentinel -> NULL, string -> TEXT,
/// anything else -> INTEGER.
fn collect_params(param_count: usize, params: &DbParams<'_>) -> Vec<Value> {
    let mut out = Vec::with_capacity(param_count);
    for i in 0..param_count {
        let v = match params.get(i) {
            DbParam::Null => Value::Null,
            DbParam::Int(n) => Value::Integer(n),
            DbParam::Text(s) => Value::Text(s),
            DbParam::Bytes(b) => Value::Blob(b),
        };
        out.push(v);
    }
    out
}

impl DbConn for SqliteConn {
    fn query(&self, sql: &str, fields_csv: &str, params: &DbParams<'_>) -> Result<i64, DbError> {
        let conn = self.db.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = conn.prepare(sql).map_err(map_rusqlite_err)?;
        let bound = collect_params(stmt.parameter_count(), params);
        let field_count = count_fields(fields_csv);
        let ncols = stmt.column_count();

        let mut rows = stmt
            .query(params_from_iter(bound.iter()))
            .map_err(map_rusqlite_err)?;
        let mut builder = RowsBuilder::new(field_count);
        while let Some(row) = rows.next().map_err(map_rusqlite_err)? {
            for c in 0..field_count {
                if c >= ncols {
                    builder.push_null();
                    continue;
                }
                match row.get_ref(c).map_err(map_rusqlite_err)? {
                    ValueRef::Null => builder.push_null(),
                    ValueRef::Integer(n) => builder.push_int(n),
                    ValueRef::Real(f) => builder.push_text(&format_real(f)),
                    ValueRef::Text(b) => builder.push_text_bytes(b),
                    ValueRef::Blob(b) => builder.push_bytes(b),
                }
            }
            builder.end_row();
        }
        Ok(builder.finish())
    }

    fn exec(&self, sql: &str, params: &DbParams<'_>) -> Result<i64, DbError> {
        let conn = self.db.lock().unwrap_or_else(|e| e.into_inner());
        {
            let mut stmt = conn.prepare(sql).map_err(map_rusqlite_err)?;
            let bound = collect_params(stmt.parameter_count(), params);
            // Step via `query` so row-returning statements like `PRAGMA journal_mode=WAL`
            // succeed cleanly without triggering `ExecuteReturnedResults`.
            let mut rows = stmt
                .query(params_from_iter(bound.iter()))
                .map_err(map_rusqlite_err)?;
            while rows.next().map_err(map_rusqlite_err)?.is_some() {}
        }
        Ok(conn.changes() as i64)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

struct SqliteDriver;

impl DbDriver for SqliteDriver {
    fn name(&self) -> &'static str {
        "sqlite"
    }

    fn connect(&self, conn_str: &str) -> Result<Arc<dyn DbConn>, DbError> {
        let path = strip_scheme(conn_str);
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_FULL_MUTEX;
        let conn = Connection::open_with_flags(path, flags).map_err(|e| {
            let err = map_rusqlite_err(e);
            DbError::new(503, err.msg)
        })?;
        Ok(Arc::new(SqliteConn {
            db: Mutex::new(conn),
        }))
    }
}

static SQLITE_DRIVER: SqliteDriver = SqliteDriver;

/// Component init (`lib/sqlite/component.toml`).
#[no_mangle]
pub extern "C" fn sqlite_component_register() {
    register_rust_driver(&SQLITE_DRIVER);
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
        assert_eq!(map_sqlite_code(SQLITE_CONSTRAINT), 409);
        assert_eq!(map_sqlite_code(SQLITE_CONSTRAINT | (2 << 8)), 409);
        assert_eq!(map_sqlite_code(SQLITE_BUSY), 503);
        assert_eq!(map_sqlite_code(SQLITE_LOCKED), 503);
        assert_eq!(map_sqlite_code(SQLITE_ERROR), 400);
        assert_eq!(map_sqlite_code(11), 500);
        assert_eq!(strip_scheme("sqlite://test.db"), "test.db");
        assert_eq!(strip_scheme(":memory:"), ":memory:");
        assert_eq!(count_fields("id,name,amount"), 3);
        assert_eq!(count_fields(""), 0);
        assert_eq!(format_real(19.99), "19.99");
        assert_eq!(format_real(3.0), "3.0");
    }

    #[test]
    fn in_memory_exec_and_constraint_error() {
        let conn = SQLITE_DRIVER.connect(":memory:").unwrap();
        let empty = DbParams::from_slice(&[]);
        assert!(conn
            .exec("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT)", &empty)
            .is_ok());
        assert_eq!(
            conn.exec("INSERT INTO items (id, name) VALUES (1, 'a')", &empty)
                .unwrap(),
            1
        );
        let err = conn
            .exec("INSERT INTO items (id, name) VALUES (1, 'b')", &empty)
            .unwrap_err();
        assert_eq!(err.code, 409);
    }
}
