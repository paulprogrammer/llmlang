//! Core JSON runtime (`jp`/`ju` SoA packing/unpacking, `json_*` handles, and
//! RFC 9457 Problem Details helper), backed by `serde_json`.
//!
//! Every JSON value a program holds is a managed `RT_TYPE_JSON` handle. A root
//! (from `json_parse`) owns its `serde_json::Value`; a child (from `get_obj`,
//! `get_arr`, `arr_get`) borrows a node inside the tree and holds one reference
//! to the root (`llm_dup`), keeping the tree alive until the child is dropped.

use llm_rt_sys as rt;
use llm_rt_sys::raw;

#[cfg(test)]
extern crate llm_db;
#[cfg(test)]
extern crate llm_memory;
use serde_json::Value;
use std::ffi::{c_char, c_int, c_long, c_void, CStr};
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
    let _ = std::panic::catch_unwind(|| unsafe {
        let j = &mut *(s as *mut LlmJson);
        if j.root != 0 {
            rt::drop_value(j.root as i64);
        } else if !j.node.is_null() {
            drop(Box::from_raw(j.node as *mut Value));
        }
        j.node = std::ptr::null();
        j.root = 0;
    });
}

fn json_handle(node: *const Value, root: c_long) -> i64 {
    let p = unsafe { raw::llm_rt_alloc(size_of::<LlmJson>(), rt::RT_TYPE_JSON) as *mut LlmJson };
    if p.is_null() {
        return 0;
    }
    unsafe {
        (*p).node = node;
        (*p).root = root;
    }
    p as i64
}

fn json_child(parent: i64, item: &Value) -> i64 {
    let p = unsafe { &*(parent as *const LlmJson) };
    let root = if p.root != 0 { p.root as i64 } else { parent };
    let dup = rt::dup_value(root) as c_long;
    json_handle(item as *const Value, dup)
}

unsafe fn get_node<'a>(handle: i64) -> Option<&'a Value> {
    if !rt::maybe_ptr(handle) || raw::llm_rt_is_type(handle as c_long, rt::RT_TYPE_JSON) == 0 {
        return None;
    }
    let j = &*(handle as *const LlmJson);
    j.node.as_ref()
}

// ------------------------------------------------------------ field schema

const MAX_FIELDS: usize = 32;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum FieldType {
    Untyped,
    Int,
    Money,
    F64,
    Bool,
    Str,
    Bytes,
}

impl FieldType {
    fn from_tag(tag: &str) -> Self {
        match tag {
            "int" => FieldType::Int,
            "money" => FieldType::Money,
            "f64" => FieldType::F64,
            "bool" => FieldType::Bool,
            "str" => FieldType::Str,
            "bytes" => FieldType::Bytes,
            _ => FieldType::Untyped,
        }
    }

    fn name(self) -> &'static str {
        match self {
            FieldType::Untyped => "untyped",
            FieldType::Int => "int",
            FieldType::Money => "money",
            FieldType::F64 => "f64",
            FieldType::Bool => "bool",
            FieldType::Str => "str",
            FieldType::Bytes => "bytes",
        }
    }
}

fn parse_fields(csv: &str) -> Vec<(&str, FieldType)> {
    let mut out = Vec::new();
    for tok in csv.split(',') {
        if tok.is_empty() {
            continue;
        }
        if out.len() >= MAX_FIELDS {
            break;
        }
        let (name, ty) = match tok.split_once(':') {
            Some((n, t)) => (n, FieldType::from_tag(t)),
            None => (tok, FieldType::Untyped),
        };
        out.push((name, ty));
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
    } else if d.fract() == 0.0 && d >= (i64::MIN as f64) && d <= 9007199254740992.0 && d >= -9007199254740992.0 {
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

fn pack_cell(t: FieldType, v: c_long, out: &mut String) {
    let is_numeric_or_bool = matches!(
        t,
        FieldType::Int | FieldType::Money | FieldType::F64 | FieldType::Bool
    );
    if is_numeric_or_bool && unsafe { raw::db_param_kind(v) } == rt::DB_PARAM_TEXT {
        let s = unsafe { CStr::from_ptr(v as *const c_char) }.to_string_lossy();
        pack_text_as(t, &s, out);
        return;
    }
    match t {
        FieldType::Int => out.push_str(&(v as i64).to_string()),
        FieldType::Money => out.push_str(&money_format(v as i64)),
        FieldType::F64 => {
            let d = f64::from_bits(v as u64);
            push_f64(out, d);
        }
        FieldType::Bool => out.push_str(if v != 0 { "true" } else { "false" }),
        FieldType::Str => {
            let kind = unsafe { raw::db_param_kind(v) };
            if kind == rt::DB_PARAM_NULL || v == 0 {
                out.push_str("null");
                return;
            }
            if kind == rt::DB_PARAM_INT {
                push_json_str(out, &(v as i64).to_string());
                return;
            }
            let mut d: *const u8 = std::ptr::null();
            let mut n: usize = 0;
            if llm_bytes::llm_bytes_view(v, &mut d, &mut n) != 0 && !d.is_null() {
                let s = unsafe { CStr::from_ptr(d as *const c_char) }.to_string_lossy();
                push_json_str(out, &s);
            } else {
                out.push_str("null");
            }
        }
        FieldType::Bytes => {
            let kind = unsafe { raw::db_param_kind(v) };
            let mut d: *const u8 = std::ptr::null();
            let mut n: usize = 0;
            if (kind != rt::DB_PARAM_BYTES && kind != rt::DB_PARAM_TEXT)
                || llm_bytes::llm_bytes_view(v, &mut d, &mut n) == 0
                || d.is_null()
            {
                out.push_str("null");
                return;
            }
            let slice = unsafe { std::slice::from_raw_parts(d, n) };
            let mut buf = vec![0u8; (n + 2) / 3 * 4];
            let written = llm_bytes::encode_b64_to(slice, false, &mut buf);
            let enc = std::str::from_utf8(&buf[..written]).unwrap_or("");
            push_json_str(out, enc);
        }
        FieldType::Untyped => out.push_str(&(v as i64).to_string()),
    }
}

#[no_mangle]
pub extern "C" fn llm_pack(instance: *mut c_long, fields_csv: *const c_char) -> c_long {
    rt::guard("llm_pack", 0, || {
        if instance.is_null() || fields_csv.is_null() {
            return rt::new_string("{}");
        }
        let count = unsafe { *instance } as usize;
        let csv = unsafe { CStr::from_ptr(fields_csv) }.to_str().unwrap_or("");
        let fields = parse_fields(csv);

        let mut strs_ptr: *mut c_long = std::ptr::null_mut();
        let n_strs = unsafe { raw::llm_soa_adopted_sorted(instance, &mut strs_ptr) } as usize;
        let adopted: &[c_long] = if n_strs > 0 && !strs_ptr.is_null() {
            unsafe { std::slice::from_raw_parts(strs_ptr, n_strs) }
        } else {
            &[]
        };

        let mut out = String::with_capacity(64 + fields.len() * count * 8);
        out.push('{');
        for (i, &(name, ty)) in fields.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            push_json_str(&mut out, name);
            out.push_str(":[");
            let col = unsafe { *instance.add(i + 1) as *const c_long };
            for j in 0..count {
                if j > 0 {
                    out.push(',');
                }
                let v = unsafe { *col.add(j) };
                if ty == FieldType::Untyped
                    && !adopted.is_empty()
                    && adopted.binary_search(&v).is_ok()
                    && unsafe { raw::db_param_kind(v) } == rt::DB_PARAM_TEXT
                {
                    let s = unsafe { CStr::from_ptr(v as *const c_char) }.to_string_lossy();
                    push_json_str(&mut out, &s);
                } else {
                    pack_cell(ty, v, &mut out);
                }
            }
            out.push(']');
        }
        out.push('}');

        if !strs_ptr.is_null() {
            unsafe { libc::free(strs_ptr as *mut c_void) };
        }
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
        FieldType::Untyped => match item {
            Value::Number(n) => {
                let v = n
                    .as_i64()
                    .or_else(|| n.as_f64().map(|d| d as i64))
                    .unwrap_or(0);
                return Ok((v as c_long, false));
            }
            Value::Bool(b) => return Ok((c_long::from(*b), false)),
            Value::String(s) => return Ok((rt::new_string(s) as c_long, true)),
            _ => return Ok((0, false)),
        },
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
                let raw_b = s.as_bytes();
                let mut b = llm_bytes::llm_b64_decode(
                    raw_b.as_ptr() as *const c_char,
                    raw_b.len(),
                    0,
                );
                if b.is_null() {
                    b = llm_bytes::llm_b64_decode(
                        raw_b.as_ptr() as *const c_char,
                        raw_b.len(),
                        1,
                    );
                }
                if !b.is_null() {
                    return Ok((b as c_long, true));
                }
                return Err(format!("ju: field '{}' must be base64 bytes", field));
            }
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
        if json.is_null() || fields_csv.is_null() {
            return 0;
        }
        let json_s = match unsafe { CStr::from_ptr(json) }.to_str() {
            Ok(s) => s,
            Err(_) => {
                rt::set_error(400, "ju: not valid JSON");
                return 0;
            }
        };
        let root: Value = match serde_json::from_str(json_s) {
            Ok(v) => v,
            Err(_) => {
                rt::set_error(400, "ju: not valid JSON");
                return 0;
            }
        };
        let csv = unsafe { CStr::from_ptr(fields_csv) }.to_str().unwrap_or("");
        let fields = parse_fields(csv);

        let count = fields
            .first()
            .and_then(|&(name, _)| root.get(name))
            .and_then(|v| v.as_array())
            .map(|a| a.len())
            .unwrap_or(0);
        if count == 0 {
            return 0;
        }

        let instance =
            unsafe { libc::malloc((fields.len() + 1) * size_of::<c_long>()) as *mut c_long };
        if instance.is_null() {
            return 0;
        }
        unsafe { *instance = count as c_long };

        let mut owned_vals: Vec<c_long> = Vec::new();
        let mut err_msg: Option<String> = None;

        for (i, &(name, ty)) in fields.iter().enumerate() {
            let col = unsafe { libc::calloc(count, size_of::<c_long>()) as *mut c_long };
            unsafe { *instance.add(i + 1) = col as c_long };
            if err_msg.is_some() || col.is_null() {
                continue;
            }
            let Some(arr) = root.get(name).and_then(|v| v.as_array()) else {
                continue;
            };
            for j in 0..count {
                match unpack_cell(ty, name, arr.get(j)) {
                    Ok((val, owned)) => {
                        unsafe { *col.add(j) = val };
                        if owned {
                            owned_vals.push(val);
                        }
                    }
                    Err(msg) => {
                        err_msg = Some(msg);
                        break;
                    }
                }
            }
        }

        if let Some(msg) = err_msg {
            for v in owned_vals {
                rt::drop_value(v as i64);
            }
            for i in 0..fields.len() {
                unsafe { libc::free(*instance.add(i + 1) as *mut c_void) };
            }
            unsafe { libc::free(instance as *mut c_void) };
            rt::set_error(400, &msg);
            return 0;
        }

        if !owned_vals.is_empty() {
            unsafe {
                raw::llm_soa_adopt_cells(
                    instance as *mut c_void,
                    owned_vals.as_ptr(),
                    owned_vals.len() as c_long,
                );
            }
        }
        rt::clear_error();
        instance as i64
    }) as c_long
}

// ------------------------------------------------------------ json_* API

#[no_mangle]
pub extern "C" fn json_parse(str_ptr: i64) -> i64 {
    rt::guard("json_parse", 0, || {
        if !rt::maybe_ptr(str_ptr) {
            return 0;
        }
        let Ok(s) = unsafe { CStr::from_ptr(str_ptr as *const c_char) }.to_str() else {
            return 0;
        };
        let Ok(val) = serde_json::from_str::<Value>(s) else {
            return 0;
        };
        let boxed = Box::into_raw(Box::new(val));
        let h = json_handle(boxed, 0);
        if h == 0 {
            drop(unsafe { Box::from_raw(boxed) });
        }
        h
    })
}

#[no_mangle]
pub extern "C" fn json_stringify(handle: i64) -> i64 {
    rt::guard("json_stringify", 0, || {
        let Some(node) = (unsafe { get_node(handle) }) else {
            return rt::new_string("");
        };
        let s = serde_json::to_string(node).unwrap_or_default();
        rt::new_string(&s)
    })
}

#[no_mangle]
pub extern "C" fn json_get_int(handle: i64, key_ptr: i64) -> i64 {
    rt::guard("json_get_int", 0, || {
        if !rt::maybe_ptr(key_ptr) {
            return 0;
        }
        let Some(node) = (unsafe { get_node(handle) }) else {
            return 0;
        };
        let Ok(key) = unsafe { CStr::from_ptr(key_ptr as *const c_char) }.to_str() else {
            return 0;
        };
        match node.get(key) {
            Some(Value::Number(n)) => n
                .as_i64()
                .or_else(|| n.as_f64().map(|d| d as i64))
                .unwrap_or(0),
            _ => 0,
        }
    })
}

#[no_mangle]
pub extern "C" fn json_get_float(handle: i64, key_ptr: i64) -> i64 {
    json_get_int(handle, key_ptr)
}

#[no_mangle]
pub extern "C" fn json_get_str(handle: i64, key_ptr: i64) -> i64 {
    rt::guard("json_get_str", 0, || {
        if !rt::maybe_ptr(key_ptr) {
            return rt::new_string("");
        }
        let Some(node) = (unsafe { get_node(handle) }) else {
            return rt::new_string("");
        };
        let Ok(key) = unsafe { CStr::from_ptr(key_ptr as *const c_char) }.to_str() else {
            return rt::new_string("");
        };
        match node.get(key) {
            Some(Value::String(s)) => rt::new_string(s),
            _ => rt::new_string(""),
        }
    })
}

#[no_mangle]
pub extern "C" fn json_get_obj(handle: i64, key_ptr: i64) -> i64 {
    rt::guard("json_get_obj", 0, || {
        if !rt::maybe_ptr(key_ptr) {
            return 0;
        }
        let Some(node) = (unsafe { get_node(handle) }) else {
            return 0;
        };
        let Ok(key) = unsafe { CStr::from_ptr(key_ptr as *const c_char) }.to_str() else {
            return 0;
        };
        match node.get(key) {
            Some(item) if item.is_object() => json_child(handle, item),
            _ => 0,
        }
    })
}

#[no_mangle]
pub extern "C" fn json_get_arr(handle: i64, key_ptr: i64) -> i64 {
    rt::guard("json_get_arr", 0, || {
        if !rt::maybe_ptr(key_ptr) {
            return 0;
        }
        let Some(node) = (unsafe { get_node(handle) }) else {
            return 0;
        };
        let Ok(key) = unsafe { CStr::from_ptr(key_ptr as *const c_char) }.to_str() else {
            return 0;
        };
        match node.get(key) {
            Some(item) if item.is_array() => json_child(handle, item),
            _ => 0,
        }
    })
}

#[no_mangle]
pub extern "C" fn json_arr_len(handle: i64) -> i64 {
    rt::guard("json_arr_len", 0, || {
        let Some(node) = (unsafe { get_node(handle) }) else {
            return 0;
        };
        node.as_array().map(|a| a.len() as i64).unwrap_or(0)
    })
}

#[no_mangle]
pub extern "C" fn json_arr_get(handle: i64, index: i64) -> i64 {
    rt::guard("json_arr_get", 0, || {
        if index < 0 {
            return 0;
        }
        let Some(node) = (unsafe { get_node(handle) }) else {
            return 0;
        };
        match node.as_array().and_then(|a| a.get(index as usize)) {
            Some(item) => json_child(handle, item),
            None => 0,
        }
    })
}

// ------------------------------------------------------------ RFC 9457 helper

/// Builds an RFC 9457 Problem Details JSON object as a `malloc`'d C string for
/// `http_server.c`'s `guard_deny_problem_json`.
#[no_mangle]
pub extern "C" fn llm_json_problem_details(
    code: c_int,
    title: *const c_char,
    detail: *const c_char,
    instance: *const c_char,
) -> *mut c_char {
    let title_s = if title.is_null() {
        ""
    } else {
        unsafe { CStr::from_ptr(title) }.to_str().unwrap_or("")
    };
    let detail_s = if detail.is_null() {
        ""
    } else {
        unsafe { CStr::from_ptr(detail) }.to_str().unwrap_or("")
    };
    let mut out = String::with_capacity(128);
    out.push_str("{\"type\":\"about:blank\",\"title\":");
    push_json_str(&mut out, title_s);
    out.push_str(",\"status\":");
    out.push_str(&code.to_string());
    out.push_str(",\"detail\":");
    push_json_str(&mut out, detail_s);
    if !instance.is_null() {
        let inst_s = unsafe { CStr::from_ptr(instance) }.to_str().unwrap_or("");
        if !inst_s.is_empty() {
            let path = inst_s.split('?').next().unwrap_or(inst_s);
            out.push_str(",\"instance\":");
            push_json_str(&mut out, path);
        }
    }
    out.push('}');
    let bytes = out.as_bytes();
    let p = unsafe { libc::malloc(bytes.len() + 1) as *mut u8 };
    if p.is_null() {
        return std::ptr::null_mut();
    }
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        *p.add(bytes.len()) = 0;
    }
    p as *mut c_char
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
    fn parse_fields_typed_and_untyped() {
        let f = parse_fields("vendor:str,cents:money,qty:int,ok:bool,fx:f64,raw:bytes,memo");
        assert_eq!(
            f,
            vec![
                ("vendor", FieldType::Str),
                ("cents", FieldType::Money),
                ("qty", FieldType::Int),
                ("ok", FieldType::Bool),
                ("fx", FieldType::F64),
                ("raw", FieldType::Bytes),
                ("memo", FieldType::Untyped),
            ]
        );
    }

    #[test]
    fn problem_details_strips_query_and_escapes() {
        let p = llm_json_problem_details(
            403,
            c"Forbidden".as_ptr(),
            c"bad \"quote\"".as_ptr(),
            c"/invoices/1?token=secret".as_ptr(),
        );
        let s = unsafe { CStr::from_ptr(p) }.to_str().unwrap().to_string();
        unsafe { libc::free(p as *mut c_void) };
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["type"], "about:blank");
        assert_eq!(v["title"], "Forbidden");
        assert_eq!(v["status"], 403);
        assert_eq!(v["detail"], "bad \"quote\"");
        assert_eq!(v["instance"], "/invoices/1");
    }
}
