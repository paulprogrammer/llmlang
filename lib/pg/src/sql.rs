use bytes::BytesMut;
use fallible_iterator::FallibleIterator;
use llm_db::{DbError, DbParam, DbParams, RowsBuilder};
use llm_rt_sys as rt;
use postgres_protocol::message::backend::Message;
use postgres_protocol::message::frontend;
use postgres_protocol::IsNull;
use std::io;

use crate::config::map_sqlstate;
use crate::pool::PgConn;
use crate::wire::{decode_pg_bytea, parse_cmd_tuples, parse_error_body, PgWireConn};

const BOOLOID: u32 = 16;
const BYTEAOID: u32 = 17;
const INT8OID: u32 = 20;
const INT2OID: u32 = 21;
const INT4OID: u32 = 23;
const TEXTOID: u32 = 25;
const OIDOID: u32 = 26;

const PG_USED_CAP: usize = 256;
const PG_MAX_PARAMS: usize = 65535;

// --- placeholders and parameters --------------------------------------------

/// Rewrites SQLite-style `?` placeholders to `$n` (outside literals, quoted
/// identifiers, comments and dollar quotes) so the same SQL runs on both
/// drivers. Numbered `?N` becomes `$N`. SQL that already uses `$n` is left
/// alone (escape hatch for jsonb's `?` operators).
pub(crate) fn scan_sql(sql: &str) -> (String, usize, [bool; PG_USED_CAP]) {
    let bytes = sql.as_bytes();
    let n = bytes.len();
    let mut used = [false; PG_USED_CAP];
    let mut has_dollar_param = false;
    let mut maxn = 0usize;
    let mut q = 0usize;
    let mut q_numbered = 0usize;

    let mut out = String::new();
    for pass in 0..2 {
        if pass == 1 {
            out = String::with_capacity(n + 16);
        }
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
            } else if ch == b'$' && i + 1 < n && bytes[i + 1].is_ascii_digit() {
                let mut k = 0usize;
                i += 1;
                while i < n && bytes[i].is_ascii_digit() {
                    k = k.saturating_mul(10).saturating_add((bytes[i] - b'0') as usize);
                    i += 1;
                }
                has_dollar_param = true;
                if k > maxn {
                    maxn = k;
                }
                if k >= 1 && k <= PG_USED_CAP {
                    used[k - 1] = true;
                }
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
            } else if ch == b'?' && i + 1 < n && bytes[i + 1].is_ascii_digit() {
                let mut k = 0usize;
                i += 1;
                while i < n && bytes[i].is_ascii_digit() {
                    k = k.saturating_mul(10).saturating_add((bytes[i] - b'0') as usize);
                    i += 1;
                }
                if pass == 0 {
                    if k > q_numbered {
                        q_numbered = k;
                    }
                    if k >= 1 && k <= PG_USED_CAP {
                        used[k - 1] = true;
                    }
                } else if !has_dollar_param {
                    out.push('$');
                    out.push_str(&k.to_string());
                    continue;
                }
            } else if ch == b'?' && pass == 1 && !has_dollar_param {
                q += 1;
                out.push('$');
                out.push_str(&q.to_string());
                i += 1;
                continue;
            } else if ch == b'?' && pass == 0 {
                q += 1;
                i += 1;
            } else {
                i += 1;
            }
            if i > n {
                i = n;
            }
            if pass == 1 {
                out.push_str(&sql[start..i]);
            }
        }
        if pass == 0 && has_dollar_param {
            return (sql.to_string(), maxn, used);
        }
        if pass == 0 {
            q = 0;
        }
    }
    (out, q_numbered.max(q), used)
}

// --- executing statements ---------------------------------------------------

pub(crate) struct StmtResult {
    pub col_oids: Vec<u32>,
    pub rows: Vec<Vec<Option<Vec<u8>>>>,
    pub cmd_tag: String,
    pub cmd_tuples: i64,
}

pub(crate) fn run_stmt(
    c: &mut PgConn,
    sql: &str,
    params: &DbParams<'_>,
    collect_rows: bool,
) -> Result<StmtResult, DbError> {
    let (rewritten, n, used) = scan_sql(sql);
    if n > PG_MAX_PARAMS {
        return Err(DbError::new(
            400,
            format!("pg: statement has {} parameters (max {})", n, PG_MAX_PARAMS),
        ));
    }
    if n > 0 && params.is_absent() {
        return Err(DbError::new(
            400,
            format!(
                "pg: statement has {} parameters but no parameter shape was passed",
                n
            ),
        ));
    }

    let numbered = (0..n.min(PG_USED_CAP)).any(|i| used[i]);
    let mut param_oids: Vec<u32> = Vec::with_capacity(n);
    let mut param_formats: Vec<i16> = Vec::with_capacity(n);
    let mut param_vals: Vec<Option<Vec<u8>>> = Vec::with_capacity(n);

    for i in 0..n {
        if numbered && i < PG_USED_CAP && !used[i] {
            param_oids.push(TEXTOID);
            param_formats.push(0);
            param_vals.push(None);
            continue;
        }
        match params.get(i) {
            DbParam::Null => {
                param_oids.push(0);
                param_formats.push(0);
                param_vals.push(None);
            }
            DbParam::Bytes(b) => {
                param_oids.push(BYTEAOID);
                param_formats.push(1);
                param_vals.push(Some(b));
            }
            DbParam::Text(s) => {
                param_oids.push(0);
                param_formats.push(0);
                param_vals.push(Some(s.into_bytes()));
            }
            DbParam::Int(v) => {
                param_oids.push(0);
                param_formats.push(0);
                param_vals.push(Some(v.to_string().into_bytes()));
            }
        }
    }

    let mut out = BytesMut::with_capacity(256);
    frontend::parse("", &rewritten, param_oids.iter().copied(), &mut out)
        .map_err(|_| DbError::new(400, "pg: SQL contains NUL byte"))?;
    frontend::bind(
        "",
        "",
        param_formats.iter().copied(),
        param_vals.iter(),
        |val, buf| match val {
            None => Ok(IsNull::Yes),
            Some(bytes) => {
                buf.extend_from_slice(bytes);
                Ok(IsNull::No)
            }
        },
        [0i16],
        &mut out,
    )
    .map_err(|_| DbError::new(400, "pg: failed to encode query parameters"))?;
    frontend::describe(b'P', "", &mut out)
        .map_err(|e| DbError::new(500, format!("pg: describe encode failed: {}", e)))?;
    frontend::execute("", 0, &mut out)
        .map_err(|e| DbError::new(500, format!("pg: execute encode failed: {}", e)))?;
    frontend::sync(&mut out);

    let st_ms = c.pool.statement_timeout_ms;
    let deadline = if st_ms > 0 {
        rt::monotonic_ns() + (st_ms + 10_000).saturating_mul(1_000_000)
    } else {
        0
    };
    c.wire.stream.set_deadline(deadline);

    let map_io = |e: io::Error, wire: &mut PgWireConn| -> DbError {
        wire.broken = true;
        if e.kind() == io::ErrorKind::TimedOut {
            DbError::new(
                504,
                format!("pg: no response from the server within {} ms", st_ms + 10_000),
            )
        } else {
            DbError::new(503, format!("pg: connection lost: {}", e))
        }
    };

    if let Err(e) = c.wire.write_all(&out) {
        return Err(map_io(e, &mut c.wire));
    }

    let max_rows = c.pool.max_rows;
    let mut col_oids: Vec<u32> = Vec::new();
    let mut rows: Vec<Vec<Option<Vec<u8>>>> = Vec::new();
    let mut row_count: i64 = 0;
    let mut rows_overflow = false;
    let mut cmd_tag = String::new();
    let mut cmd_tuples: i64 = 0;
    let mut server_err: Option<DbError> = None;

    loop {
        let msg = match c.wire.next_message() {
            Ok(m) => m,
            Err(e) => return Err(map_io(e, &mut c.wire)),
        };
        match msg {
            Message::ParseComplete
            | Message::BindComplete
            | Message::NoData
            | Message::EmptyQueryResponse
            | Message::ParameterStatus(_)
            | Message::NoticeResponse(_)
            | Message::NotificationResponse(_) => {}
            Message::RowDescription(desc) => {
                col_oids.clear();
                let mut fields = desc.fields();
                while let Ok(Some(f)) = fields.next() {
                    col_oids.push(f.type_oid());
                }
            }
            Message::DataRow(row) => {
                row_count += 1;
                if collect_rows {
                    if row_count > max_rows {
                        rows_overflow = true;
                        rows.clear();
                    } else if !rows_overflow {
                        let buf = row.buffer();
                        let mut cols = Vec::with_capacity(col_oids.len());
                        let mut ranges = row.ranges();
                        while let Ok(Some(range)) = ranges.next() {
                            cols.push(range.map(|r| buf[r].to_vec()));
                        }
                        rows.push(cols);
                    }
                }
            }
            Message::CommandComplete(cc) => {
                if let Ok(tag) = cc.tag() {
                    cmd_tuples = parse_cmd_tuples(tag);
                    cmd_tag = tag.to_string();
                }
            }
            Message::ErrorResponse(err) => {
                if server_err.is_none() {
                    let (sqlstate, msg) = parse_error_body(&err);
                    server_err = Some(DbError::new(
                        map_sqlstate(&sqlstate),
                        format!("pg: {}: {}", sqlstate, msg),
                    ));
                }
            }
            Message::CopyInResponse(_) | Message::CopyOutResponse(_) => {
                c.wire.broken = true;
                return Err(DbError::new(400, "pg: COPY is not supported"));
            }
            Message::ReadyForQuery(rfq) => {
                c.wire.tx_status = rfq.status();
                break;
            }
            _ => {}
        }
    }

    if let Some(err) = server_err {
        return Err(err);
    }
    if rows_overflow {
        return Err(DbError::new(
            413,
            format!(
                "pg: {} rows exceed PG_MAX_ROWS={}; add LIMIT/OFFSET",
                row_count, max_rows
            ),
        ));
    }
    Ok(StmtResult {
        col_oids,
        rows,
        cmd_tag,
        cmd_tuples,
    })
}

pub(crate) fn build_soa(res: &StmtResult, fields_csv: &str) -> i64 {
    let ncols = res.col_oids.len();
    let mut builder = RowsBuilder::new_typed(fields_csv);
    let nfields = builder.nfields();
    for row in &res.rows {
        for c in 0..nfields {
            if c >= ncols || c >= row.len() {
                builder.push_null();
                continue;
            }
            let Some(ref raw) = row[c] else {
                builder.push_null();
                continue;
            };
            match res.col_oids[c] {
                INT2OID | INT4OID | INT8OID | OIDOID => {
                    let s = std::str::from_utf8(raw).unwrap_or("");
                    builder.push_int(s.trim().parse::<i64>().unwrap_or(0));
                }
                BOOLOID => {
                    builder.push_int(i64::from(raw.first() == Some(&b't')));
                }
                BYTEAOID => {
                    let decoded = decode_pg_bytea(raw);
                    builder.push_bytes(&decoded);
                }
                _ => {
                    builder.push_text_bytes(raw);
                }
            }
        }
        builder.end_row();
    }
    builder.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_sql_rewrites_and_preserves_quotes_and_dollar_params() {
        let (out, n, _) = scan_sql("SELECT * FROM t WHERE a = ? AND b = '?' AND c = ?");
        assert_eq!(out, "SELECT * FROM t WHERE a = $1 AND b = '?' AND c = $2");
        assert_eq!(n, 2);

        let (out, n, used) = scan_sql("SELECT ?3, ?1 -- ?2\n/* ?4 */");
        assert_eq!(out, "SELECT $3, $1 -- ?2\n/* ?4 */");
        assert_eq!(n, 3);
        assert!(used[0]);
        assert!(!used[1]);
        assert!(used[2]);

        // Dollar-quoted strings and existing $n (jsonb ? escape hatch)
        let sql = "SELECT data ? 'k', $tag$?$tag$ FROM t WHERE id = $1";
        let (out, n, used) = scan_sql(sql);
        assert_eq!(out, sql);
        assert_eq!(n, 1);
        assert!(used[0]);

        // E'...' escapes and nested block comments do not trigger parameter rewrites
        let esc_sql = "SELECT E'it\\'s ? still literal', /* outer /* nested ? */ still comment */ ? FROM t";
        let (out, n, _) = scan_sql(esc_sql);
        assert_eq!(n, 1);
        assert!(out.ends_with("still comment */ $1 FROM t"), "{}", out);

        // Huge placeholder number saturates instead of overflowing usize
        let (_, big_n, _) = scan_sql("SELECT $99999999999999999999999");
        assert!(big_n > PG_MAX_PARAMS);
    }
}
