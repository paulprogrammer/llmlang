use llm_db::{parse_csv_col_types, DbError, DbParam, DbParams, RowsBuilder};
use llm_rt_sys as rt;

use crate::wire::RespValue;

fn tokenize_raw(cmd: &str) -> Result<Vec<(bool, String)>, DbError> {
    let bytes = cmd.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;
    let mut out = Vec::new();
    while i < n {
        while i < n && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= n {
            break;
        }
        let c = bytes[i];
        if c == b'\'' || c == b'"' {
            let quote = c;
            i += 1;
            let mut tok = Vec::new();
            let mut closed = false;
            while i < n {
                let b = bytes[i];
                if b == b'\\' && i + 1 < n {
                    i += 1;
                    match bytes[i] {
                        b'n' => tok.push(b'\n'),
                        b'r' => tok.push(b'\r'),
                        b't' => tok.push(b'\t'),
                        other => tok.push(other),
                    }
                    i += 1;
                } else if b == quote {
                    i += 1;
                    closed = true;
                    break;
                } else {
                    tok.push(b);
                    i += 1;
                }
            }
            if !closed {
                return Err(DbError::new(400, "redis: unterminated quoted argument in command"));
            }
            out.push((true, String::from_utf8_lossy(&tok).into_owned()));
        } else {
            let start = i;
            while i < n && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            out.push((false, cmd[start..i].to_string()));
        }
    }
    if out.is_empty() {
        return Err(DbError::new(400, "redis: empty command"));
    }
    Ok(out)
}

fn param_bytes(params: &DbParams<'_>, idx: usize, col_type: u8) -> Result<Vec<u8>, DbError> {
    if !params.is_absent() && idx >= params.col_count() {
        return Err(DbError::new(
            400,
            format!(
                "redis: parameter index {} out of range (shape has {} fields)",
                idx + 1,
                params.col_count()
            ),
        ));
    }
    let val = match params.get(idx) {
        DbParam::Null => Vec::new(),
        DbParam::Int(n) => {
            if col_type == rt::SOA_COL_F64 {
                f64::from_bits(n as u64).to_string().into_bytes()
            } else {
                n.to_string().into_bytes()
            }
        }
        DbParam::Text(s) => s.into_bytes(),
        DbParam::Bytes(b) => b,
    };
    Ok(val)
}

pub(crate) fn tokenize_and_bind(cmd: &str, params: &DbParams<'_>) -> Result<Vec<Vec<u8>>, DbError> {
    let raw = tokenize_raw(cmd)?;
    let mut seq = 0usize;
    let mut out = Vec::with_capacity(raw.len());
    for (quoted, tok) in raw {
        if !quoted && tok == "?" {
            if params.is_absent() {
                return Err(DbError::new(400, "redis: '?' placeholder requires params"));
            }
            let ct = params.col_type(seq);
            out.push(param_bytes(params, seq, ct)?);
            seq += 1;
        } else if !quoted && (tok.starts_with('?') || tok.starts_with('$')) && tok.len() > 1 {
            if let Ok(one_based) = tok[1..].parse::<usize>() {
                if one_based == 0 {
                    return Err(DbError::new(400, "redis: parameter indices are 1-based"));
                }
                if params.is_absent() {
                    return Err(DbError::new(400, "redis: placeholder requires params"));
                }
                let idx = one_based - 1;
                let ct = params.col_type(idx);
                out.push(param_bytes(params, idx, ct)?);
            } else {
                out.push(tok.into_bytes());
            }
        } else {
            out.push(tok.into_bytes());
        }
    }
    Ok(out)
}

fn push_resp_cell(builder: &mut RowsBuilder, col_type: u8, val: &RespValue) {
    match val {
        RespValue::Null => builder.push_null(),
        RespValue::Int(n) => {
            if col_type == rt::SOA_COL_F64 {
                builder.push_int((*n as f64).to_bits() as i64);
            } else if col_type == rt::SOA_COL_STR {
                builder.push_text(&n.to_string());
            } else {
                builder.push_int(*n);
            }
        }
        RespValue::Simple(s) => match col_type {
            rt::SOA_COL_INT => builder.push_int(s.trim().parse::<i64>().unwrap_or(0)),
            rt::SOA_COL_F64 => {
                let f = s.trim().parse::<f64>().unwrap_or(0.0);
                builder.push_int(f.to_bits() as i64);
            }
            rt::SOA_COL_BYTES => builder.push_bytes(s.as_bytes()),
            _ => builder.push_text(s),
        },
        RespValue::Bulk(b) => match col_type {
            rt::SOA_COL_INT => {
                let s = std::str::from_utf8(b).unwrap_or("");
                builder.push_int(s.trim().parse::<i64>().unwrap_or(0));
            }
            rt::SOA_COL_F64 => {
                let s = std::str::from_utf8(b).unwrap_or("");
                let f = s.trim().parse::<f64>().unwrap_or(0.0);
                builder.push_int(f.to_bits() as i64);
            }
            rt::SOA_COL_BYTES => builder.push_bytes(b),
            _ => builder.push_text_bytes(b),
        },
        RespValue::Array(items) => {
            if items.is_empty() {
                builder.push_null();
            } else {
                push_resp_cell(builder, col_type, &items[0]);
            }
        }
    }
}

pub(crate) fn resp_to_soa(val: &RespValue, fields_csv: &str) -> Result<i64, DbError> {
    let col_types = parse_csv_col_types(fields_csv);
    let mut builder = RowsBuilder::new_typed(fields_csv);
    let nfields = builder.nfields();
    if nfields == 0 {
        return Ok(builder.finish());
    }

    match val {
        RespValue::Null => {}
        RespValue::Simple(_) | RespValue::Bulk(_) | RespValue::Int(_) => {
            push_resp_cell(&mut builder, col_types[0], val);
            for _ in 1..nfields {
                builder.push_null();
            }
            builder.end_row();
        }
        RespValue::Array(items) => {
            if !items.is_empty() {
                if nfields == 1 {
                    for item in items {
                        push_resp_cell(&mut builder, col_types[0], item);
                        builder.end_row();
                    }
                } else if items.iter().any(|it| matches!(it, RespValue::Array(_))) {
                    for item in items {
                        match item {
                            RespValue::Array(sub) => {
                                for c in 0..nfields {
                                    if let Some(cell) = sub.get(c) {
                                        push_resp_cell(&mut builder, col_types[c], cell);
                                    } else {
                                        builder.push_null();
                                    }
                                }
                            }
                            other => {
                                push_resp_cell(&mut builder, col_types[0], other);
                                for _ in 1..nfields {
                                    builder.push_null();
                                }
                            }
                        }
                        builder.end_row();
                    }
                } else {
                    for chunk in items.chunks(nfields) {
                        for c in 0..nfields {
                            if let Some(cell) = chunk.get(c) {
                                push_resp_cell(&mut builder, col_types[c], cell);
                            } else {
                                builder.push_null();
                            }
                        }
                        builder.end_row();
                    }
                }
            }
        }
    }

    Ok(builder.finish())
}
