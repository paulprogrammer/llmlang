use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use llm_db::{parse_csv_col_types, DbError, DbParam, DbParams, RowsBuilder};
use llm_rt_sys as rt;
use serde_json::{Map, Number, Value};

pub(crate) const MAX_BSON_DOC_SIZE: usize = 16 * 1024 * 1024;
const MAX_BSON_DEPTH: usize = 64;
const PARAM_SENTINEL_KEY: &str = "$__llm_param__";

pub(crate) type BsonDoc = Vec<(String, BsonValue)>;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum BsonValue {
    Double(f64),
    String(String),
    Document(BsonDoc),
    Array(Vec<BsonValue>),
    Binary(u8, Vec<u8>),
    ObjectId([u8; 12]),
    Bool(bool),
    DateTime(i64),
    Null,
    Int32(i32),
    Int64(i64),
    Timestamp(u64),
}

pub(crate) fn doc_get<'a>(doc: &'a BsonDoc, key: &str) -> Option<&'a BsonValue> {
    doc.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

pub(crate) fn doc_get_i64(doc: &BsonDoc, key: &str) -> Option<i64> {
    match doc_get(doc, key)? {
        BsonValue::Int32(n) => Some(*n as i64),
        BsonValue::Int64(n) => Some(*n),
        BsonValue::Double(f) => Some(*f as i64),
        _ => None,
    }
}

pub(crate) fn doc_get_str<'a>(doc: &'a BsonDoc, key: &str) -> Option<&'a str> {
    match doc_get(doc, key)? {
        BsonValue::String(s) => Some(s.as_str()),
        _ => None,
    }
}

pub(crate) fn doc_get_bool(doc: &BsonDoc, key: &str) -> Option<bool> {
    match doc_get(doc, key)? {
        BsonValue::Bool(b) => Some(*b),
        BsonValue::Int32(n) => Some(*n != 0),
        BsonValue::Int64(n) => Some(*n != 0),
        _ => None,
    }
}

fn push_cstring(buf: &mut Vec<u8>, s: &str) -> Result<(), DbError> {
    if s.as_bytes().contains(&0) {
        return Err(DbError::new(400, "mongodb: BSON key cannot contain NUL bytes"));
    }
    buf.extend_from_slice(s.as_bytes());
    buf.push(0);
    Ok(())
}

fn encode_doc_into(doc: &BsonDoc, out: &mut Vec<u8>, depth: usize) -> Result<(), DbError> {
    if depth > MAX_BSON_DEPTH {
        return Err(DbError::new(400, "mongodb: BSON nesting exceeds 64"));
    }
    let start = out.len();
    out.extend_from_slice(&[0u8; 4]);
    for (k, v) in doc {
        match v {
            BsonValue::Double(f) => {
                out.push(0x01);
                push_cstring(out, k)?;
                out.extend_from_slice(&f.to_le_bytes());
            }
            BsonValue::String(s) => {
                out.push(0x02);
                push_cstring(out, k)?;
                let len = i32::try_from(s.len() + 1)
                    .map_err(|_| DbError::new(413, "mongodb: BSON string too large"))?;
                out.extend_from_slice(&len.to_le_bytes());
                out.extend_from_slice(s.as_bytes());
                out.push(0);
            }
            BsonValue::Document(sub) => {
                out.push(0x03);
                push_cstring(out, k)?;
                encode_doc_into(sub, out, depth + 1)?;
            }
            BsonValue::Array(items) => {
                out.push(0x04);
                push_cstring(out, k)?;
                let arr_doc: BsonDoc = items
                    .iter()
                    .enumerate()
                    .map(|(i, item)| (i.to_string(), item.clone()))
                    .collect();
                encode_doc_into(&arr_doc, out, depth + 1)?;
            }
            BsonValue::Binary(subtype, data) => {
                out.push(0x05);
                push_cstring(out, k)?;
                let len = i32::try_from(data.len())
                    .map_err(|_| DbError::new(413, "mongodb: BSON binary too large"))?;
                out.extend_from_slice(&len.to_le_bytes());
                out.push(*subtype);
                out.extend_from_slice(data);
            }
            BsonValue::ObjectId(oid) => {
                out.push(0x07);
                push_cstring(out, k)?;
                out.extend_from_slice(oid);
            }
            BsonValue::Bool(b) => {
                out.push(0x08);
                push_cstring(out, k)?;
                out.push(u8::from(*b));
            }
            BsonValue::DateTime(ms) => {
                out.push(0x09);
                push_cstring(out, k)?;
                out.extend_from_slice(&ms.to_le_bytes());
            }
            BsonValue::Null => {
                out.push(0x0A);
                push_cstring(out, k)?;
            }
            BsonValue::Int32(n) => {
                out.push(0x10);
                push_cstring(out, k)?;
                out.extend_from_slice(&n.to_le_bytes());
            }
            BsonValue::Timestamp(ts) => {
                out.push(0x11);
                push_cstring(out, k)?;
                out.extend_from_slice(&ts.to_le_bytes());
            }
            BsonValue::Int64(n) => {
                out.push(0x12);
                push_cstring(out, k)?;
                out.extend_from_slice(&n.to_le_bytes());
            }
        }
    }
    out.push(0x00);
    let total = out.len() - start;
    if total > MAX_BSON_DOC_SIZE {
        return Err(DbError::new(
            413,
            format!("mongodb: BSON document {} bytes exceeds 16 MiB", total),
        ));
    }
    out[start..start + 4].copy_from_slice(&(total as i32).to_le_bytes());
    Ok(())
}

pub(crate) fn encode_doc(doc: &BsonDoc) -> Result<Vec<u8>, DbError> {
    let mut out = Vec::with_capacity(64);
    encode_doc_into(doc, &mut out, 0)?;
    Ok(out)
}

struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], DbError> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| DbError::new(502, "mongodb: BSON integer overflow"))?;
        if end > self.data.len() {
            return Err(DbError::new(502, "mongodb: truncated BSON payload"));
        }
        let s = &self.data[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    fn read_u8(&mut self) -> Result<u8, DbError> {
        Ok(self.take(1)?[0])
    }

    fn read_i32(&mut self) -> Result<i32, DbError> {
        Ok(i32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn read_i64(&mut self) -> Result<i64, DbError> {
        Ok(i64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn read_u64(&mut self) -> Result<u64, DbError> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn read_f64(&mut self) -> Result<f64, DbError> {
        Ok(f64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn read_cstring(&mut self) -> Result<String, DbError> {
        let rest = &self.data[self.pos..];
        let rel = rest
            .iter()
            .position(|&b| b == 0)
            .ok_or_else(|| DbError::new(502, "mongodb: unterminated BSON cstring"))?;
        let s = std::str::from_utf8(&rest[..rel])
            .map_err(|_| DbError::new(502, "mongodb: invalid UTF-8 in BSON cstring"))?
            .to_string();
        self.pos += rel + 1;
        Ok(s)
    }

    fn read_bson_string(&mut self) -> Result<String, DbError> {
        let len = self.read_i32()?;
        if len < 1 {
            return Err(DbError::new(502, "mongodb: invalid BSON string length"));
        }
        let ulen = len as usize;
        let bytes = self.take(ulen)?;
        if bytes[ulen - 1] != 0 {
            return Err(DbError::new(502, "mongodb: missing NUL terminator in BSON string"));
        }
        std::str::from_utf8(&bytes[..ulen - 1])
            .map(|s| s.to_string())
            .map_err(|_| DbError::new(502, "mongodb: invalid UTF-8 in BSON string"))
    }
}

fn decode_doc_cursor(cur: &mut Cursor<'_>, depth: usize) -> Result<BsonDoc, DbError> {
    if depth > MAX_BSON_DEPTH {
        return Err(DbError::new(502, "mongodb: BSON nesting exceeds 64"));
    }
    let start = cur.pos;
    let total_len = cur.read_i32()?;
    if total_len < 5 || (total_len as usize) > MAX_BSON_DOC_SIZE {
        return Err(DbError::new(502, "mongodb: invalid BSON document size"));
    }
    let end = start + (total_len as usize);
    if end > cur.data.len() {
        return Err(DbError::new(502, "mongodb: truncated BSON document"));
    }

    let mut sub = Cursor {
        data: &cur.data[..end],
        pos: cur.pos,
    };
    let mut fields = Vec::new();
    while sub.pos < end - 1 {
        let tag = sub.read_u8()?;
        if tag == 0x00 {
            return Err(DbError::new(502, "mongodb: unexpected early end of BSON document"));
        }
        let key = sub.read_cstring()?;
        let val = match tag {
            0x01 => BsonValue::Double(sub.read_f64()?),
            0x02 | 0x0D | 0x0E => BsonValue::String(sub.read_bson_string()?),
            0x03 => BsonValue::Document(decode_doc_cursor(&mut sub, depth + 1)?),
            0x04 => {
                let doc = decode_doc_cursor(&mut sub, depth + 1)?;
                BsonValue::Array(doc.into_iter().map(|(_, v)| v).collect())
            }
            0x05 => {
                let len = sub.read_i32()?;
                if len < 0 {
                    return Err(DbError::new(502, "mongodb: invalid BSON binary length"));
                }
                let subtype = sub.read_u8()?;
                let data = sub.take(len as usize)?.to_vec();
                BsonValue::Binary(subtype, data)
            }
            0x06 | 0x0A | 0x7F | 0xFF => BsonValue::Null,
            0x07 => {
                let raw = sub.take(12)?;
                let mut oid = [0u8; 12];
                oid.copy_from_slice(raw);
                BsonValue::ObjectId(oid)
            }
            0x08 => BsonValue::Bool(sub.read_u8()? != 0),
            0x09 => BsonValue::DateTime(sub.read_i64()?),
            0x10 => BsonValue::Int32(sub.read_i32()?),
            0x11 => BsonValue::Timestamp(sub.read_u64()?),
            0x12 => BsonValue::Int64(sub.read_i64()?),
            0x13 => {
                let _ = sub.take(16)?;
                BsonValue::Null
            }
            other => {
                return Err(DbError::new(
                    502,
                    format!("mongodb: unsupported BSON type 0x{:02x}", other),
                ));
            }
        };
        fields.push((key, val));
    }
    if sub.pos != end - 1 || cur.data[end - 1] != 0x00 {
        return Err(DbError::new(502, "mongodb: malformed BSON document terminator"));
    }
    cur.pos = end;
    Ok(fields)
}

pub(crate) fn decode_doc(bytes: &[u8]) -> Result<(BsonDoc, usize), DbError> {
    let mut cur = Cursor { data: bytes, pos: 0 };
    let doc = decode_doc_cursor(&mut cur, 0)?;
    Ok((doc, cur.pos))
}

fn rewrite_json_placeholders(raw: &str) -> Result<String, DbError> {
    if raw.contains(PARAM_SENTINEL_KEY) {
        return Err(DbError::new(
            400,
            "mongodb: reserved $__llm_param__ sentinel is not allowed in command",
        ));
    }
    let bytes = raw.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;
    let mut seq = 0usize;
    let mut out = String::with_capacity(n + 32);
    while i < n {
        let b = bytes[i];
        if b == b'"' {
            let start = i;
            i += 1;
            while i < n {
                if bytes[i] == b'\\' && i + 1 < n {
                    i += 2;
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            out.push_str(&raw[start..i]);
        } else if b == b'?' {
            i += 1;
            let num_start = i;
            while i < n && bytes[i].is_ascii_digit() {
                i += 1;
            }
            let idx = if i > num_start {
                let one_based = raw[num_start..i]
                    .parse::<usize>()
                    .map_err(|_| DbError::new(400, "mongodb: invalid parameter index"))?;
                if one_based == 0 {
                    return Err(DbError::new(400, "mongodb: parameter indices are 1-based"));
                }
                one_based - 1
            } else {
                let cur = seq;
                seq += 1;
                cur
            };
            out.push_str(&format!("{{\"{}\": {}}}", PARAM_SENTINEL_KEY, idx));
        } else {
            let ch = raw[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    Ok(out)
}

fn param_to_bson(params: &DbParams<'_>, idx: usize) -> Result<BsonValue, DbError> {
    if params.is_absent() {
        return Err(DbError::new(400, "mongodb: placeholder requires params shape"));
    }
    if idx >= params.col_count() {
        return Err(DbError::new(
            400,
            format!(
                "mongodb: parameter index {} out of range (shape has {} fields)",
                idx + 1,
                params.col_count()
            ),
        ));
    }
    let ct = params.col_type(idx);
    let val = match params.get(idx) {
        DbParam::Null => BsonValue::Null,
        DbParam::Int(n) => {
            if ct == rt::SOA_COL_F64 {
                BsonValue::Double(f64::from_bits(n as u64))
            } else {
                BsonValue::Int64(n)
            }
        }
        DbParam::Text(s) => BsonValue::String(s),
        DbParam::Bytes(b) => BsonValue::Binary(0, b),
    };
    Ok(val)
}

fn json_to_bson_value(v: &Value, params: &DbParams<'_>) -> Result<BsonValue, DbError> {
    match v {
        Value::Null => Ok(BsonValue::Null),
        Value::Bool(b) => Ok(BsonValue::Bool(*b)),
        Value::Number(num) => {
            if let Some(i) = num.as_i64() {
                if let Ok(i32v) = i32::try_from(i) {
                    Ok(BsonValue::Int32(i32v))
                } else {
                    Ok(BsonValue::Int64(i))
                }
            } else if let Some(u) = num.as_u64() {
                if u <= i64::MAX as u64 {
                    Ok(BsonValue::Int64(u as i64))
                } else {
                    Ok(BsonValue::Double(u as f64))
                }
            } else if let Some(f) = num.as_f64() {
                Ok(BsonValue::Double(f))
            } else {
                Err(DbError::new(400, "mongodb: invalid JSON number"))
            }
        }
        Value::String(s) => Ok(BsonValue::String(s.clone())),
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(json_to_bson_value(item, params)?);
            }
            Ok(BsonValue::Array(out))
        }
        Value::Object(map) => {
            if map.len() == 1 {
                if let Some(idx_val) = map.get(PARAM_SENTINEL_KEY) {
                    let idx = idx_val
                        .as_u64()
                        .ok_or_else(|| DbError::new(400, "mongodb: invalid parameter marker"))?
                        as usize;
                    return param_to_bson(params, idx);
                }
            }
            let mut doc = Vec::with_capacity(map.len());
            for (k, val) in map {
                doc.push((k.clone(), json_to_bson_value(val, params)?));
            }
            Ok(BsonValue::Document(doc))
        }
    }
}

pub(crate) fn parse_command_template(
    cmd_json: &str,
    params: &DbParams<'_>,
) -> Result<BsonDoc, DbError> {
    let rewritten = rewrite_json_placeholders(cmd_json)?;
    let parsed: Value = serde_json::from_str(&rewritten)
        .map_err(|e| DbError::new(400, format!("mongodb: invalid JSON command: {}", e)))?;
    match json_to_bson_value(&parsed, params)? {
        BsonValue::Document(doc) => Ok(doc),
        _ => Err(DbError::new(400, "mongodb: command must be a JSON object")),
    }
}

fn hex_oid(oid: &[u8; 12]) -> String {
    let mut s = String::with_capacity(24);
    for b in oid {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

pub(crate) fn bson_to_json(val: &BsonValue) -> Value {
    match val {
        BsonValue::Double(f) => Number::from_f64(*f).map(Value::Number).unwrap_or(Value::Null),
        BsonValue::String(s) => Value::String(s.clone()),
        BsonValue::Document(doc) => {
            let mut m = Map::with_capacity(doc.len());
            for (k, v) in doc {
                m.insert(k.clone(), bson_to_json(v));
            }
            Value::Object(m)
        }
        BsonValue::Array(items) => Value::Array(items.iter().map(bson_to_json).collect()),
        BsonValue::Binary(_, b) => Value::String(B64.encode(b)),
        BsonValue::ObjectId(oid) => Value::String(hex_oid(oid)),
        BsonValue::Bool(b) => Value::Bool(*b),
        BsonValue::DateTime(ms) => Value::Number(Number::from(*ms)),
        BsonValue::Null => Value::Null,
        BsonValue::Int32(n) => Value::Number(Number::from(*n)),
        BsonValue::Int64(n) => Value::Number(Number::from(*n)),
        BsonValue::Timestamp(ts) => Value::Number(Number::from(*ts)),
    }
}

pub(crate) fn doc_to_json_string(doc: &BsonDoc) -> String {
    let mut m = Map::with_capacity(doc.len());
    for (k, v) in doc {
        m.insert(k.clone(), bson_to_json(v));
    }
    serde_json::to_string(&Value::Object(m)).unwrap_or_else(|_| "{}".to_string())
}

fn lookup_field<'a>(doc: &'a BsonDoc, path: &str) -> Option<&'a BsonValue> {
    if let Some(v) = doc_get(doc, path) {
        return Some(v);
    }
    if !path.contains('.') {
        return None;
    }
    let mut cur_doc = doc;
    let mut parts = path.split('.').peekable();
    while let Some(part) = parts.next() {
        let v = doc_get(cur_doc, part)?;
        if parts.peek().is_none() {
            return Some(v);
        }
        match v {
            BsonValue::Document(sub) => cur_doc = sub,
            _ => return None,
        }
    }
    None
}

pub(crate) fn project_docs_to_soa(docs: &[BsonDoc], fields_csv: &str) -> i64 {
    let col_types = parse_csv_col_types(fields_csv);
    let field_names: Vec<&str> = if fields_csv.is_empty() {
        Vec::new()
    } else {
        fields_csv
            .split(',')
            .map(|p| p.rsplit_once(':').map(|(n, _)| n).unwrap_or(p).trim())
            .collect()
    };
    let mut builder = RowsBuilder::new_typed(fields_csv);
    let nfields = builder.nfields();

    for doc in docs {
        for c in 0..nfields {
            let Some(val) = lookup_field(doc, field_names[c]) else {
                builder.push_null();
                continue;
            };
            match col_types[c] {
                rt::SOA_COL_F64 => match val {
                    BsonValue::Double(f) => builder.push_int(f.to_bits() as i64),
                    BsonValue::Int32(n) => builder.push_int((*n as f64).to_bits() as i64),
                    BsonValue::Int64(n) => builder.push_int((*n as f64).to_bits() as i64),
                    BsonValue::Null => builder.push_null(),
                    _ => builder.push_null(),
                },
                rt::SOA_COL_INT => match val {
                    BsonValue::Int32(n) => builder.push_int(*n as i64),
                    BsonValue::Int64(n) => builder.push_int(*n),
                    BsonValue::Bool(b) => builder.push_int(i64::from(*b)),
                    BsonValue::DateTime(ms) => builder.push_int(*ms),
                    BsonValue::Double(f) => builder.push_int(*f as i64),
                    BsonValue::Timestamp(ts) => builder.push_int(*ts as i64),
                    BsonValue::Null => builder.push_null(),
                    _ => builder.push_null(),
                },
                rt::SOA_COL_BYTES => match val {
                    BsonValue::Binary(_, b) => builder.push_bytes(b),
                    BsonValue::String(s) => builder.push_bytes(s.as_bytes()),
                    BsonValue::ObjectId(oid) => builder.push_bytes(oid),
                    BsonValue::Null => builder.push_null(),
                    _ => builder.push_null(),
                },
                _ => match val {
                    BsonValue::String(s) => builder.push_text(s),
                    BsonValue::Int32(n) => builder.push_text(&n.to_string()),
                    BsonValue::Int64(n) => builder.push_text(&n.to_string()),
                    BsonValue::Double(f) => builder.push_text(&f.to_string()),
                    BsonValue::Bool(b) => builder.push_text(if *b { "true" } else { "false" }),
                    BsonValue::DateTime(ms) => builder.push_text(&ms.to_string()),
                    BsonValue::Timestamp(ts) => builder.push_text(&ts.to_string()),
                    BsonValue::ObjectId(oid) => builder.push_text(&hex_oid(oid)),
                    BsonValue::Binary(_, b) => builder.push_text(&B64.encode(b)),
                    BsonValue::Document(_) | BsonValue::Array(_) => {
                        let s = serde_json::to_string(&bson_to_json(val)).unwrap_or_default();
                        builder.push_text(&s);
                    }
                    BsonValue::Null => builder.push_null(),
                },
            }
        }
        builder.end_row();
    }

    builder.finish()
}
