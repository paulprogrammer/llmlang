//! Core JSON runtime (`jp`/`ju` SoA packing/unpacking, `json_*` handles, and
//! RFC 9457 Problem Details helper), backed by `serde_json`.
//!
//! Every JSON value a program holds is a managed `RT_TYPE_JSON` handle. A root
//! (from `json_parse`) owns its `serde_json::Value`; a child (from `get_obj`,
//! `get_arr`, `arr_get`) borrows a node inside the tree and holds one reference
//! to the root (`llm_dup`), keeping the tree alive until the child is dropped.

use llm_rt_sys as rt;

#[cfg(test)]
extern crate llm_db;
#[cfg(test)]
extern crate llm_memory;
use serde_json::Value;
use std::ffi::{c_char, c_long};
use std::mem::size_of;

#[repr(C)]
struct LlmJson {
    node: *const Value,
    root: c_long, // 0 for a root; otherwise the root handle (one reference)
}

#[no_mangle]
pub extern "C" fn llm_drop_json(s: c_long) {
    if s == 0 {
        return;
    }
    let _ = std::panic::catch_unwind(|| {
        // SAFETY: called only by `llm_drop` when the `RT_TYPE_JSON` handle refcount reaches zero.
        let j = unsafe { &mut *(s as *mut LlmJson) };
        if j.root != 0 {
            rt::drop_value(j.root as i64);
        } else if !j.node.is_null() {
            // SAFETY: root `LlmJson` uniquely owns `j.node` allocated via `Box::into_raw`.
            drop(unsafe { Box::from_raw(j.node as *mut Value) });
        }
        j.node = std::ptr::null();
        j.root = 0;
    });
}

fn json_handle(node: *const Value, root: c_long) -> i64 {
    let p = rt::rt_alloc(size_of::<LlmJson>(), rt::RT_TYPE_JSON) as *mut LlmJson;
    if p.is_null() {
        return 0;
    }
    // SAFETY: `p` is a freshly allocated `LlmJson` payload.
    unsafe {
        (*p).node = node;
        (*p).root = root;
    }
    p as i64
}

fn json_child(root: i64, item: &Value) -> i64 {
    let dup = rt::dup_value(root) as c_long;
    let h = json_handle(item as *const Value, dup);
    if h == 0 {
        rt::drop_value(dup as i64);
    }
    h
}

fn with_json<R>(handle: i64, f: impl FnOnce(i64, &Value) -> R) -> Option<R> {
    let (ty, owned) = rt::probe_and_dup(handle)?;
    let _guard = if owned { Some(rt::RtVal::from_raw(handle)) } else { None };
    if ty != rt::RT_TYPE_JSON {
        return None;
    }
    // SAFETY: verified live `RT_TYPE_JSON` allocation pinned by `_guard`.
    let (root, node) = unsafe {
        let j = &*(handle as *const LlmJson);
        let root = if j.root != 0 { j.root as i64 } else { handle };
        (root, j.node.as_ref()?)
    };
    Some(f(root, node))
}

// ------------------------------------------------------------ field schema

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum FieldType {
    Int,
    Money,
    F64,
    Bool,
    Str,
    Bytes,
    Json,
}

impl FieldType {
    fn from_tag(tag: &str) -> Option<Self> {
        match tag {
            "int" => Some(FieldType::Int),
            "money" => Some(FieldType::Money),
            "f64" => Some(FieldType::F64),
            "bool" => Some(FieldType::Bool),
            "str" => Some(FieldType::Str),
            "bytes" => Some(FieldType::Bytes),
            "json" => Some(FieldType::Json),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            FieldType::Int => "int",
            FieldType::Money => "money",
            FieldType::F64 => "f64",
            FieldType::Bool => "bool",
            FieldType::Str => "str",
            FieldType::Bytes => "bytes",
            FieldType::Json => "json",
        }
    }
}

fn parse_fields(csv: &str) -> Vec<(&str, FieldType)> {
    let mut out = Vec::new();
    for tok in csv.split(',') {
        if tok.is_empty() {
            continue;
        }
        if let Some((n, t)) = tok.split_once(':') {
            if let Some(ty) = FieldType::from_tag(t) {
                out.push((n, ty));
            }
        }
    }
    out
}

/// Money is fixed-point with 4 decimals. Rendered exactly (no double
/// rounding), trailing zeros trimmed to 2 places: `612345 -> "61.2345"`,
/// `1000000 -> "100.00"`, `-50 -> "-0.005"`.
fn money_format(v: i64) -> String {
    let neg = v < 0;
    let a = v.unsigned_abs();
    let frac = format!("{:04}", a % 10_000);
    let bytes = frac.as_bytes();
    let mut keep = 4;
    while keep > 2 && bytes[keep - 1] == b'0' {
        keep -= 1;
    }
    format!(
        "{}{}.{}",
        if neg { "-" } else { "" },
        a / 10_000,
        &frac[..keep]
    )
}

/// `"61.2345"`, `"-12"`, `"0.5"` -> fixed-point units. `None` on bad text or
/// more than 4 decimal places.
fn money_parse(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    let mut i = 0usize;
    let neg = if b.first() == Some(&b'-') {
        i += 1;
        true
    } else {
        false
    };
    if i >= b.len() || !b[i].is_ascii_digit() {
        return None;
    }
    let mut whole: i64 = 0;
    while i < b.len() && b[i].is_ascii_digit() {
        if whole > (i64::MAX / 10_000 - 9) / 10 {
            return None;
        }
        whole = whole * 10 + (b[i] - b'0') as i64;
        i += 1;
    }
    let mut frac: i64 = 0;
    let mut places = 0usize;
    if i < b.len() && b[i] == b'.' {
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            places += 1;
            if places > 4 {
                return None;
            }
            frac = frac * 10 + (b[i] - b'0') as i64;
            i += 1;
        }
        if places == 0 {
            return None;
        }
    }
    if i != b.len() {
        return None;
    }
    while places < 4 {
        frac *= 10;
        places += 1;
    }
    let mag = whole * 10_000 + frac;
    Some(if neg { -mag } else { mag })
}

// ------------------------------------------------------------ pack (jp)

fn push_json_str(out: &mut String, s: &str) {
    out.push_str(&serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string()));
}

fn push_f64(out: &mut String, d: f64) {
    if !d.is_finite() {
        out.push_str("null");
    } else if d == 0.0 {
        out.push('0');
    } else if d.fract() == 0.0
        && d >= (i64::MIN as f64)
        && d <= 9007199254740992.0
        && d >= -9007199254740992.0
    {
        out.push_str(&(d as i64).to_string());
    } else {
        out.push_str(&serde_json::to_string(&d).unwrap_or_else(|_| "null".to_string()));
    }
}

fn pack_text_as(t: FieldType, s: &str, out: &mut String) {
    match t {
        FieldType::Int => match s.parse::<i64>() {
            Ok(v) => out.push_str(&v.to_string()),
            Err(_) => out.push_str("null"),
        },
        FieldType::Money => match money_parse(s) {
            Some(v) => out.push_str(&money_format(v)),
            None => out.push_str("null"),
        },
        FieldType::F64 => match s.parse::<f64>() {
            Ok(d) if d.is_finite() => push_f64(out, d),
            _ => out.push_str("null"),
        },
        FieldType::Bool => match s {
            "t" | "true" | "1" => out.push_str("true"),
            "f" | "false" | "0" => out.push_str("false"),
            _ => out.push_str("null"),
        },
        _ => out.push_str("null"),
    }
}

fn pack_cell(t: FieldType, actual_col_type: u8, v: c_long, out: &mut String) {
    let is_numeric_or_bool = matches!(
        t,
        FieldType::Int | FieldType::Money | FieldType::F64 | FieldType::Bool
    );
    if is_numeric_or_bool && actual_col_type == rt::SOA_COL_STR {
        if v == 0 || rt::is_db_null(v as i64) {
            out.push_str("null");
            return;
        }
        let s = rt::with_arg_cstr_bytes(v as i64, |b| String::from_utf8_lossy(b).into_owned())
            .unwrap_or_default();
        pack_text_as(t, &s, out);
        return;
    }
    match t {
        FieldType::Int => {
            if rt::is_db_null(v as i64) {
                out.push_str("null");
            } else {
                out.push_str(&(v as i64).to_string());
            }
        }
        FieldType::Money => {
            if rt::is_db_null(v as i64) {
                out.push_str("null");
            } else {
                out.push_str(&money_format(v as i64));
            }
        }
        FieldType::F64 => {
            if rt::is_db_null(v as i64) {
                out.push_str("null");
            } else {
                let d = f64::from_bits(v as u64);
                push_f64(out, d);
            }
        }
        FieldType::Bool => {
            if rt::is_db_null(v as i64) {
                out.push_str("null");
            } else {
                out.push_str(if v != 0 { "true" } else { "false" });
            }
        }
        FieldType::Str => {
            if v == 0 || rt::is_db_null(v as i64) {
                out.push_str("null");
                return;
            }
            if actual_col_type == rt::SOA_COL_INT {
                push_json_str(out, &(v as i64).to_string());
                return;
            }
            if actual_col_type == rt::SOA_COL_F64 {
                let mut s = String::new();
                push_f64(&mut s, f64::from_bits(v as u64));
                push_json_str(out, &s);
                return;
            }
            if rt::with_arg_bytes(v as i64, |bytes| {
                let cut = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
                push_json_str(out, &String::from_utf8_lossy(&bytes[..cut]));
            })
            .is_none()
            {
                out.push_str("null");
            }
        }
        FieldType::Bytes => {
            if v == 0 || rt::is_db_null(v as i64) {
                out.push_str("null");
                return;
            }
            let encoded =
                if actual_col_type == rt::SOA_COL_BYTES || actual_col_type == rt::SOA_COL_STR {
                    rt::with_arg_bytes(v as i64, |slice| {
                        let mut buf = vec![0u8; (slice.len() + 2) / 3 * 4];
                        let written = llm_bytes::encode_b64_to(slice, false, &mut buf);
                        let enc = std::str::from_utf8(&buf[..written]).unwrap_or("");
                        push_json_str(out, enc);
                    })
                    .is_some()
                } else {
                    false
                };
            if !encoded {
                out.push_str("null");
            }
        }
        FieldType::Json => {
            if v == 0 || rt::is_db_null(v as i64) {
                out.push_str("null");
                return;
            }
            let ok = rt::with_arg_bytes(v as i64, |bytes| {
                let cut = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
                let s = String::from_utf8_lossy(&bytes[..cut]);
                let trimmed = s.trim();
                if !trimmed.is_empty() && serde_json::from_str::<Value>(trimmed).is_ok() {
                    out.push_str(trimmed);
                    true
                } else {
                    false
                }
            })
            .unwrap_or(false);
            if !ok {
                out.push_str("null");
            }
        }
    }
}

struct PreparedCol<'a> {
    key_prefix: String,
    ty: FieldType,
    actual_col_type: u8,
    col: &'a [c_long],
}

fn prepare_cols<'a>(fields: &[(&str, FieldType)], soa: &'a rt::SoaView) -> Vec<PreparedCol<'a>> {
    let n = fields.len().min(soa.nfields());
    fields[..n]
        .iter()
        .enumerate()
        .map(|(i, &(name, ty))| {
            let mut key_prefix = String::with_capacity(name.len() + 3);
            push_json_str(&mut key_prefix, name);
            key_prefix.push(':');
            // SAFETY: `i < n <= soa.nfields()`.
            let col = unsafe { soa.col(i) };
            PreparedCol {
                key_prefix,
                ty,
                actual_col_type: soa.col_type(i),
                col,
            }
        })
        .collect()
}

fn pack_row_into(cols: &[PreparedCol<'_>], row: usize, out: &mut String) {
    out.push('{');
    for (i, c) in cols.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&c.key_prefix);
        let v = c.col.get(row).copied().unwrap_or(0);
        pack_cell(c.ty, c.actual_col_type, v, out);
    }
    out.push('}');
}

#[no_mangle]
pub extern "C" fn llm_pack(instance: *mut c_long, fields_csv: *const c_char) -> c_long {
    rt::guard("llm_pack", 0, || {
        if instance.is_null() || fields_csv.is_null() {
            return rt::new_string("{}");
        }
        // SAFETY: `instance` is a valid SoA layout `[count, col_0..]`.
        let Some(soa) = (unsafe { rt::SoaView::from_raw(instance as i64) }) else {
            return rt::new_string("{}");
        };
        let count = soa.len();
        let csv = rt::arg_cstr_string(fields_csv as i64).unwrap_or_default();
        let fields = parse_fields(&csv);
        let n = fields.len().min(soa.nfields());

        let mut out = String::with_capacity(64 + n * count * 8);
        out.push('{');
        for (i, &(name, ty)) in fields[..n].iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            push_json_str(&mut out, name);
            out.push_str(":[");
            let actual_col_type = soa.col_type(i);
            // SAFETY: `i < n <= soa.nfields()`.
            let col = unsafe { soa.col(i) };
            for (j, &v) in col.iter().enumerate() {
                if j > 0 {
                    out.push(',');
                }
                pack_cell(ty, actual_col_type, v, &mut out);
            }
            out.push(']');
        }
        out.push('}');
        rt::new_string(&out)
    }) as c_long
}

#[no_mangle]
pub extern "C" fn llm_pack_row(
    instance: *mut c_long,
    fields_csv: *const c_char,
    index: c_long,
) -> c_long {
    rt::guard("llm_pack_row", 0, || {
        if instance.is_null() || fields_csv.is_null() {
            return rt::new_string("null");
        }
        // SAFETY: `instance` is a valid `RT_TYPE_SOA` handle checked by `SoaView::from_raw`.
        let Some(soa) = (unsafe { rt::SoaView::from_raw(instance as i64) }) else {
            return rt::new_string("null");
        };
        if index < 0 || (index as usize) >= soa.len() {
            return rt::new_string("null");
        }
        let csv = rt::arg_cstr_string(fields_csv as i64).unwrap_or_default();
        let fields = parse_fields(&csv);
        let cols = prepare_cols(&fields, &soa);
        let mut out = String::with_capacity(64 + cols.len() * 16);
        pack_row_into(&cols, index as usize, &mut out);
        rt::new_string(&out)
    }) as c_long
}

#[no_mangle]
pub extern "C" fn llm_pack_rows(instance: *mut c_long, fields_csv: *const c_char) -> c_long {
    rt::guard("llm_pack_rows", 0, || {
        if instance.is_null() || fields_csv.is_null() {
            return rt::new_string("[]");
        }
        // SAFETY: `instance` is a valid `RT_TYPE_SOA` handle checked by `SoaView::from_raw`.
        let Some(soa) = (unsafe { rt::SoaView::from_raw(instance as i64) }) else {
            return rt::new_string("[]");
        };
        let count = soa.len();
        if count == 0 {
            return rt::new_string("[]");
        }
        let csv = rt::arg_cstr_string(fields_csv as i64).unwrap_or_default();
        let fields = parse_fields(&csv);
        let cols = prepare_cols(&fields, &soa);
        let mut out = String::with_capacity(64 + cols.len() * count * 16);
        out.push('[');
        for row in 0..count {
            if row > 0 {
                out.push(',');
            }
            pack_row_into(&cols, row, &mut out);
        }
        out.push(']');
        rt::new_string(&out)
    }) as c_long
}

// ------------------------------------------------------------ unpack (ju)

fn json_kind_name(v: &Value) -> &'static str {
    match v {
        Value::String(_) => "a string",
        Value::Number(_) => "a number",
        Value::Bool(_) => "a boolean",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
        Value::Null => "null",
    }
}

fn unpack_cell(
    t: FieldType,
    field: &str,
    item: Option<&Value>,
) -> Result<(c_long, bool), String> {
    let Some(item) = item else {
        return Ok((0, false));
    };
    if item.is_null() {
        return Ok((0, false));
    }
    match t {
        FieldType::Int => {
            if let Value::Number(n) = item {
                if let Some(v) = n.as_i64() {
                    return Ok((v as c_long, false));
                }
                if let Some(d) = n.as_f64() {
                    if d.is_finite() && d == (d as i64) as f64 {
                        return Ok((d as i64 as c_long, false));
                    }
                }
            }
        }
        FieldType::Money => {
            if let Value::Number(n) = item {
                if let Some(v) = money_parse(&n.to_string()) {
                    return Ok((v as c_long, false));
                }
                if let Some(d) = n.as_f64() {
                    let units = d * 10_000.0;
                    let rounded = if units < 0.0 {
                        units - 0.5
                    } else {
                        units + 0.5
                    } as i64;
                    return Ok((rounded as c_long, false));
                }
            }
            if let Value::String(s) = item {
                if let Some(v) = money_parse(s) {
                    return Ok((v as c_long, false));
                }
            }
        }
        FieldType::F64 => {
            if let Value::Number(n) = item {
                if let Some(d) = n.as_f64() {
                    return Ok((d.to_bits() as c_long, false));
                }
            }
        }
        FieldType::Bool => {
            if let Value::Bool(b) = item {
                return Ok((c_long::from(*b), false));
            }
        }
        FieldType::Str => {
            if let Value::String(s) = item {
                return Ok((rt::new_string(s) as c_long, true));
            }
        }
        FieldType::Bytes => {
            if let Value::String(s) = item {
                let decoded = llm_bytes::decode_b64_strict(s.as_bytes(), false)
                    .or_else(|| llm_bytes::decode_b64_strict(s.as_bytes(), true));
                if let Some(bytes) = decoded {
                    let b = rt::new_bytes(&bytes);
                    if b != 0 {
                        return Ok((b as c_long, true));
                    }
                }
                return Err(format!("ju: field '{}' must be base64 bytes", field));
            }
        }
        FieldType::Json => {
            let s = serde_json::to_string(item)
                .map_err(|e| format!("ju: field '{}' json error: {}", field, e))?;
            return Ok((rt::new_string(&s) as c_long, true));
        }
    }
    Err(format!(
        "ju: field '{}' must be {}, got {}",
        field,
        t.name(),
        json_kind_name(item)
    ))
}

#[no_mangle]
pub extern "C" fn llm_unpack(json: *const c_char, fields_csv: *const c_char) -> c_long {
    rt::guard("llm_unpack", 0, || {
        let Some(csv) = rt::arg_cstr_string(fields_csv as i64) else {
            return 0;
        };
        let Some(root) = rt::with_arg_cstr_str(json as i64, |s| serde_json::from_str::<Value>(s).ok())
            .flatten()
        else {
            if !json.is_null() {
                rt::set_error(400, "ju: not valid JSON");
            }
            return 0;
        };
        let fields = parse_fields(&csv);

        let count = fields
            .first()
            .and_then(|&(name, _)| root.get(name))
            .and_then(|v| v.as_array())
            .map(|a| a.len())
            .unwrap_or(0);
        if count == 0 {
            return 0;
        }

        let col_types: Vec<u8> = fields
            .iter()
            .map(|&(_, ty)| match ty {
                FieldType::F64 => rt::SOA_COL_F64,
                FieldType::Str | FieldType::Json => rt::SOA_COL_STR,
                FieldType::Bytes => rt::SOA_COL_BYTES,
                _ => rt::SOA_COL_INT,
            })
            .collect();
        let Some(mut soa) = rt::SoaBuilder::new(&col_types, count) else {
            return 0;
        };
        let mut err_msg: Option<String> = None;

        'outer: for (i, &(name, ty)) in fields.iter().enumerate() {
            let Some(arr) = root.get(name).and_then(|v| v.as_array()) else {
                continue;
            };
            for j in 0..count {
                match unpack_cell(ty, name, arr.get(j)) {
                    Ok((val, _owned)) => {
                        soa.set(i, j, val);
                    }
                    Err(msg) => {
                        err_msg = Some(msg);
                        break 'outer;
                    }
                }
            }
        }

        if let Some(msg) = err_msg {
            // `soa` drops here and frees all populated cells, columns, and prefix.
            rt::set_error(400, &msg);
            return 0;
        }

        let instance = soa.finish();
        rt::clear_error();
        instance as i64
    }) as c_long
}

// ------------------------------------------------------------ json_* API

#[no_mangle]
pub extern "C" fn json_parse(str_ptr: i64) -> i64 {
    rt::guard("json_parse", 0, || {
        let Some(val) = rt::with_arg_cstr_str(str_ptr, |s| serde_json::from_str::<Value>(s).ok())
            .flatten()
        else {
            return 0;
        };
        let boxed = Box::into_raw(Box::new(val));
        let h = json_handle(boxed, 0);
        if h == 0 {
            // SAFETY: `json_handle` failed so `boxed` is still uniquely owned here.
            drop(unsafe { Box::from_raw(boxed) });
        }
        h
    })
}

#[no_mangle]
pub extern "C" fn json_stringify(handle: i64) -> i64 {
    rt::guard("json_stringify", 0, || {
        with_json(handle, |_, node| {
            let s = serde_json::to_string(node).unwrap_or_default();
            rt::new_string(&s)
        })
        .unwrap_or_else(rt::empty_string)
    })
}

#[no_mangle]
pub extern "C" fn json_get_int(handle: i64, key_ptr: i64) -> i64 {
    rt::guard("json_get_int", 0, || {
        with_json(handle, |_, node| {
            rt::with_arg_cstr_str(key_ptr, |key| match node.get(key) {
                Some(Value::Number(n)) => n
                    .as_i64()
                    .or_else(|| n.as_f64().map(|d| d as i64))
                    .unwrap_or(0),
                _ => 0,
            })
            .unwrap_or(0)
        })
        .unwrap_or(0)
    })
}

#[no_mangle]
pub extern "C" fn json_get_float(handle: i64, key_ptr: i64) -> f64 {
    rt::guard_f64("json_get_float", 0.0, || {
        with_json(handle, |_, node| {
            rt::with_arg_cstr_str(key_ptr, |key| match node.get(key) {
                Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
                _ => 0.0,
            })
            .unwrap_or(0.0)
        })
        .unwrap_or(0.0)
    })
}

#[no_mangle]
pub extern "C" fn json_get_str(handle: i64, key_ptr: i64) -> i64 {
    rt::guard("json_get_str", 0, || {
        with_json(handle, |_, node| {
            rt::with_arg_cstr_str(key_ptr, |key| match node.get(key) {
                Some(Value::String(s)) => rt::new_string(s),
                _ => rt::empty_string(),
            })
            .unwrap_or_else(rt::empty_string)
        })
        .unwrap_or_else(rt::empty_string)
    })
}

#[no_mangle]
pub extern "C" fn json_get_obj(handle: i64, key_ptr: i64) -> i64 {
    rt::guard("json_get_obj", 0, || {
        with_json(handle, |root, node| {
            rt::with_arg_cstr_str(key_ptr, |key| match node.get(key) {
                Some(item) if item.is_object() => json_child(root, item),
                _ => 0,
            })
            .unwrap_or(0)
        })
        .unwrap_or(0)
    })
}

#[no_mangle]
pub extern "C" fn json_get_arr(handle: i64, key_ptr: i64) -> i64 {
    rt::guard("json_get_arr", 0, || {
        with_json(handle, |root, node| {
            rt::with_arg_cstr_str(key_ptr, |key| match node.get(key) {
                Some(item) if item.is_array() => json_child(root, item),
                _ => 0,
            })
            .unwrap_or(0)
        })
        .unwrap_or(0)
    })
}

#[no_mangle]
pub extern "C" fn json_arr_len(handle: i64) -> i64 {
    rt::guard("json_arr_len", 0, || {
        with_json(handle, |_, node| node.as_array().map(|a| a.len() as i64).unwrap_or(0))
            .unwrap_or(0)
    })
}

#[no_mangle]
pub extern "C" fn json_arr_get(handle: i64, index: i64) -> i64 {
    rt::guard("json_arr_get", 0, || {
        if index < 0 {
            return 0;
        }
        with_json(handle, |root, node| {
            match node.as_array().and_then(|a| a.get(index as usize)) {
                Some(item) => json_child(root, item),
                None => 0,
            }
        })
        .unwrap_or(0)
    })
}

// ------------------------------------------------------------ RFC 9457 helper

/// Builds an RFC 9457 Problem Details JSON object.
pub fn problem_details(code: i32, title: &str, detail: &str, instance: &str) -> String {
    let mut out = String::with_capacity(128);
    out.push_str("{\"type\":\"about:blank\",\"title\":");
    push_json_str(&mut out, title);
    out.push_str(",\"status\":");
    out.push_str(&code.to_string());
    out.push_str(",\"detail\":");
    push_json_str(&mut out, detail);
    if !instance.is_empty() {
        let path = instance.split('?').next().unwrap_or(instance);
        out.push_str(",\"instance\":");
        push_json_str(&mut out, path);
    }
    out.push('}');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn money_format_and_parse_roundtrip() {
        assert_eq!(money_format(612345), "61.2345");
        assert_eq!(money_format(1_000_000), "100.00");
        assert_eq!(money_format(-50), "-0.005");
        assert_eq!(money_format(0), "0.00");

        assert_eq!(money_parse("61.2345"), Some(612345));
        assert_eq!(money_parse("1250.00"), Some(12_500_000));
        assert_eq!(money_parse("-12"), Some(-120_000));
        assert_eq!(money_parse("0.5"), Some(5000));
        assert_eq!(money_parse("1.23456"), None);
        assert_eq!(money_parse("1."), None);
        assert_eq!(money_parse("twelve"), None);
    }

    #[test]
    fn parse_fields_typed() {
        let f = parse_fields("vendor:str,cents:money,qty:int,ok:bool,fx:f64,raw:bytes,meta:json,ignored");
        assert_eq!(
            f,
            vec![
                ("vendor", FieldType::Str),
                ("cents", FieldType::Money),
                ("qty", FieldType::Int),
                ("ok", FieldType::Bool),
                ("fx", FieldType::F64),
                ("raw", FieldType::Bytes),
                ("meta", FieldType::Json),
            ]
        );
    }

    #[test]
    fn pack_row_and_rows_with_json_fields() {
        let col_types = [
            rt::SOA_COL_STR,
            rt::SOA_COL_INT,
            rt::SOA_COL_INT,
            rt::SOA_COL_INT,
            rt::SOA_COL_F64,
            rt::SOA_COL_BYTES,
            rt::SOA_COL_STR,
        ];
        let csv = "id:str,qty:int,active:bool,cents:money,fx:f64,raw:bytes,meta:json";
        let mut soa = rt::SoaBuilder::new(&col_types, 2).unwrap();
        soa.set(0, 0, rt::new_string("t\"1") as c_long);
        soa.set(1, 0, 7);
        soa.set(2, 0, 1);
        soa.set(3, 0, 125_000);
        soa.set(4, 0, 1.5f64.to_bits() as c_long);
        soa.set(5, 0, rt::new_bytes(&[1, 2]) as c_long);
        soa.set(6, 0, rt::new_string("{\"ok\":true,\"items\":[1,2]}") as c_long);
        soa.set(0, 1, rt::new_string("t2") as c_long);
        soa.set(1, 1, 0);
        soa.set(2, 1, 0);
        soa.set(3, 1, -50);
        soa.set(4, 1, 2.0f64.to_bits() as c_long);
        soa.set(6, 1, rt::new_string("{not json") as c_long);

        let inst = soa.finish();
        let csv_p = rt::new_string(csv);
        let r0 = llm_pack_row(inst, csv_p as *const c_char, 0);
        let r_oob = llm_pack_row(inst, csv_p as *const c_char, 5);
        let all = llm_pack_rows(inst, csv_p as *const c_char);

        let s0 = rt::arg_cstr_string(r0 as i64).unwrap();
        let s_oob = rt::arg_cstr_string(r_oob as i64).unwrap();
        let s_all = rt::arg_cstr_string(all as i64).unwrap();
        assert_eq!(
            s0,
            "{\"id\":\"t\\\"1\",\"qty\":7,\"active\":true,\"cents\":12.50,\"fx\":1.5,\"raw\":\"AQI=\",\"meta\":{\"ok\":true,\"items\":[1,2]}}"
        );
        assert_eq!(s_oob, "null");
        assert_eq!(
            s_all,
            format!(
                "[{},{{\"id\":\"t2\",\"qty\":0,\"active\":false,\"cents\":-0.005,\"fx\":2,\"raw\":null,\"meta\":null}}]",
                s0
            )
        );
        rt::drop_value(r0 as i64);
        rt::drop_value(r_oob as i64);
        rt::drop_value(all as i64);

        let empty = rt::SoaBuilder::new(&[rt::SOA_COL_INT], 0).unwrap().finish();
        let empty_csv = rt::new_string("id:int");
        let e_row = llm_pack_row(empty, empty_csv as *const c_char, 0);
        let e_rows = llm_pack_rows(empty, empty_csv as *const c_char);
        assert_eq!(rt::arg_cstr_string(e_row as i64).unwrap(), "null");
        assert_eq!(rt::arg_cstr_string(e_rows as i64).unwrap(), "[]");
        rt::drop_value(e_row as i64);
        rt::drop_value(e_rows as i64);
        rt::drop_value(empty_csv);
        rt::drop_value(empty as i64);

        // `unpack_cell` preserves nested JSON as serialized JSON string for `:json` fields.
        let nested_val = serde_json::json!({"k": 1});
        let (cell_ptr, owned) = unpack_cell(FieldType::Json, "meta", Some(&nested_val)).unwrap();
        assert!(owned);
        let mut s_out = String::new();
        pack_cell(FieldType::Json, rt::SOA_COL_STR, cell_ptr, &mut s_out);
        assert_eq!(s_out, "{\"k\":1}");
        rt::drop_value(cell_ptr as i64);
        rt::drop_value(csv_p);
        rt::drop_value(inst as i64);
    }

    #[test]
    fn problem_details_strips_query_and_escapes() {
        let s = problem_details(403, "Forbidden", "bad \"quote\"", "/invoices/1?token=secret");
        assert_eq!(
            s,
            "{\"type\":\"about:blank\",\"title\":\"Forbidden\",\"status\":403,\"detail\":\"bad \\\"quote\\\"\",\"instance\":\"/invoices/1\"}"
        );
    }
}
