use llm_db::{DbConn, DbError, DbParam, DbParams, RowsBuilder};
use llm_rt_sys as rt;
use std::collections::HashMap;
use std::ffi::c_int;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use crate::ffi::duck::{DuckConfig, DuckConn, DuckDb, DuckResult, DuckStmt};
use crate::ffi::{
    DUCKDB_ERROR_BINDER, DUCKDB_ERROR_CATALOG, DUCKDB_ERROR_CONNECTION, DUCKDB_ERROR_CONSTRAINT,
    DUCKDB_ERROR_CONVERSION, DUCKDB_ERROR_DIVIDE_BY_ZERO, DUCKDB_ERROR_INTERRUPT,
    DUCKDB_ERROR_INVALID_INPUT, DUCKDB_ERROR_IO, DUCKDB_ERROR_MISMATCH_TYPE,
    DUCKDB_ERROR_OUT_OF_MEMORY, DUCKDB_ERROR_OUT_OF_RANGE, DUCKDB_ERROR_PARAMETER_NOT_ALLOWED,
    DUCKDB_ERROR_PARAMETER_NOT_RESOLVED, DUCKDB_ERROR_PARSER, DUCKDB_ERROR_PERMISSION,
    DUCKDB_ERROR_SYNTAX, DUCKDB_ERROR_TRANSACTION, DUCKDB_TYPE_BIGINT, DUCKDB_TYPE_BLOB,
    DUCKDB_TYPE_BOOLEAN, DUCKDB_TYPE_INTEGER, DUCKDB_TYPE_SMALLINT, DUCKDB_TYPE_TINYINT,
    DUCKDB_TYPE_UINTEGER, DUCKDB_TYPE_USMALLINT, DUCKDB_TYPE_UTINYINT, DUCKDB_TYPE_VARCHAR,
};

const DUCK_MAX_PARAMS: usize = 256;

fn open_dbs() -> &'static Mutex<HashMap<String, Arc<DuckDb>>> {
    static DBS: OnceLock<Mutex<HashMap<String, Arc<DuckDb>>>> = OnceLock::new();
    DBS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) struct DuckHandle {
    pub conn: Result<Arc<DuckConn>, DbError>,
    pub exec_mu: Mutex<()>,
    pub max_rows: i64,
    pub timeout_ms: i64,
}

pub(crate) fn map_error(t: c_int) -> c_int {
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

pub(crate) fn parse_conn_str(conn_str: &str) -> Result<(Option<&str>, Vec<(&str, &str)>), String> {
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

pub(crate) fn get_db(conn_str: &str) -> Result<Arc<DuckDb>, String> {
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

pub(crate) fn trim_sql(sql: &str) -> &str {
    sql.trim_end_matches(|c| matches!(c, ';' | ' ' | '\n' | '\t' | '\r'))
}

/// Renumbers numbered placeholders (`$N` or `?N`) densely in order of first
/// use so DuckDB's C API can bind every parameter even when named `:params`
/// skip earlier fields. Returns `(Some(rewritten), fields)` when numbered
/// placeholders were present, else `(None, vec![])`.
pub(crate) fn renumber(sql: &str) -> (Option<String>, Vec<i32>) {
    let bytes = sql.as_bytes();
    let n = bytes.len();
    let mut out = String::with_capacity(n + 16);
    let mut fields: Vec<i32> = Vec::new();
    let mut i = 0usize;
    while i < n {
        let ch = bytes[i];
        let start = i;
        if (ch == b'E' || ch == b'e')
            && i + 1 < n
            && bytes[i + 1] == b'\''
            && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
        {
            i += 2;
            while i < n {
                if bytes[i] == b'\\' && i + 1 < n {
                    i += 2;
                } else if bytes[i] == b'\'' {
                    if i + 1 < n && bytes[i + 1] == b'\'' {
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
        } else if ch == b'\'' || ch == b'"' {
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
            let mut depth = 1usize;
            while i + 1 < n && depth > 0 {
                if bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if depth > 0 {
                i = n;
            }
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

fn bind_params(st: &mut DuckStmt, params: &DbParams<'_>, fields: &[i32]) -> Result<(), DbError> {
    let n = st.nparams();
    for i in 1..=n {
        let field = if !fields.is_empty() && (i as usize) <= fields.len() {
            fields[(i - 1) as usize]
        } else {
            i as i32
        };
        let ok = if field <= 0 {
            st.bind_int64(i, 0)
        } else {
            match params.get((field - 1) as usize) {
                DbParam::Null => st.bind_null(i),
                DbParam::Bytes(b) => st.bind_blob(i, &b),
                DbParam::Text(s) => st.bind_varchar(i, s.as_bytes()),
                DbParam::Int(v) => st.bind_int64(i, v),
            }
        };
        if !ok {
            return Err(DbError::new(400, format!("duckdb: cannot bind parameter {}", field)));
        }
    }
    Ok(())
}

fn read_rows(res: &mut DuckResult, fields_csv: &str, max_rows: i64) -> Result<i64, DbError> {
    let mut out = RowsBuilder::new_typed(fields_csv);
    let nfields = out.nfields();
    let ncols = res.column_count();
    let mut types = vec![0 as c_int; ncols as usize];
    for c in 0..ncols {
        let t = res.column_type(c);
        types[c as usize] = t;
        if (c as usize) < nfields && !is_native(t) {
            let cname = res.column_name(c);
            return Err(DbError::new(
                400,
                format!(
                    "duckdb: column {} ({}) needs CAST(... AS VARCHAR) in this statement",
                    c + 1,
                    cname
                ),
            ));
        }
    }

    let mut total: i64 = 0;

    while let Some(chunk) = res.fetch_chunk() {
        let n = chunk.size();
        total += n as i64;
        if total > max_rows {
            return Err(DbError::new(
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
                    out.push_null();
                } else {
                    vectors[c].push_cell(types[c], r, &mut out);
                }
            }
            out.end_row();
        }
    }

    Ok(out.finish())
}

fn stmt_sync(
    conn: &Arc<DuckConn>,
    sql: &str,
    fields_csv: Option<&str>,
    params: &DbParams<'_>,
    max_rows: i64,
    timeout_ms: i64,
) -> Result<i64, DbError> {
    let is_query = fields_csv.is_some();
    let trimmed = trim_sql(sql);
    let (dense, fields) = renumber(trimmed);
    let effective = dense.as_deref().unwrap_or(trimmed);

    let mut st = prepare_stmt(conn, effective, is_query).map_err(|(c, m)| DbError::new(c, m))?;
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
                return Err(DbError::new(
                    504,
                    format!(
                        "duckdb: statement exceeded DUCKDB_STATEMENT_TIMEOUT_MS={}",
                        timeout_ms
                    ),
                ));
            } else if t == DUCKDB_ERROR_IO && emsg.contains("No files found") {
                return Err(DbError::new(404, format!("duckdb: {}", emsg)));
            } else {
                let m = if emsg.is_empty() { "statement failed".to_string() } else { emsg };
                return Err(DbError::new(map_error(t), format!("duckdb: {}", m)));
            }
        }
    };

    if let Some(csv) = fields_csv {
        read_rows(&mut res, csv, max_rows)
    } else {
        Ok(res.rows_changed())
    }
}

impl DuckHandle {
    fn run_stmt(
        &self,
        sql: &str,
        fields_csv: Option<&str>,
        params: &DbParams<'_>,
    ) -> Result<i64, DbError> {
        let conn = match &self.conn {
            Ok(c) => c,
            Err(e) => return Err(e.clone()),
        };
        let max_rows = self.max_rows;
        let timeout_ms = self.timeout_ms;
        rt::blocking(|| {
            let _guard = self.exec_mu.lock().unwrap_or_else(|x| x.into_inner());
            stmt_sync(conn, sql, fields_csv, params, max_rows, timeout_ms)
        })
    }
}

impl DbConn for DuckHandle {
    fn query(&self, sql: &str, fields_csv: &str, params: &DbParams<'_>) -> Result<i64, DbError> {
        self.run_stmt(sql, Some(fields_csv), params)
    }

    fn exec(&self, sql: &str, params: &DbParams<'_>) -> Result<i64, DbError> {
        self.run_stmt(sql, None, params)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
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

        let (out, fields) = renumber("SELECT E'it\\'s ?9', /* outer /* ?8 */ ?7 */ ?2");
        assert_eq!(
            out.as_deref(),
            Some("SELECT E'it\\'s ?9', /* outer /* ?8 */ ?7 */ $1")
        );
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
}
