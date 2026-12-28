use llm_rt_sys as rt;
use serde_json::Value;
use std::ffi::{c_char, c_long};

use crate::money::{money_parse, parse_fields, FieldType};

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

fn normalize_money_sci(s: &str) -> Option<String> {
    let (mant, exp_str) = s.split_once(['e', 'E'])?;
    let exp: i32 = exp_str.parse().ok()?;
    if !(-30..=30).contains(&exp) {
        return None;
    }
    let (neg, unsigned) = match mant.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, mant.strip_prefix('+').unwrap_or(mant)),
    };
    let (int_part, frac_part) = match unsigned.split_once('.') {
        Some((i, f)) => (i, f),
        None => (unsigned, ""),
    };
    if int_part.is_empty() && frac_part.is_empty() {
        return None;
    }
    if !int_part.bytes().all(|b| b.is_ascii_digit())
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let mut digits = String::with_capacity(int_part.len() + frac_part.len());
    digits.push_str(int_part);
    digits.push_str(frac_part);
    let dec_pos = int_part.len() as i32 + exp;
    let mut out = if neg { String::from("-") } else { String::new() };
    if dec_pos <= 0 {
        out.push_str("0.");
        for _ in 0..(-dec_pos) {
            out.push('0');
        }
        out.push_str(&digits);
    } else if (dec_pos as usize) >= digits.len() {
        out.push_str(&digits);
        for _ in 0..(dec_pos as usize - digits.len()) {
            out.push('0');
        }
    } else {
        let split = dec_pos as usize;
        out.push_str(&digits[..split]);
        out.push('.');
        out.push_str(&digits[split..]);
    }
    Some(out)
}

pub(crate) fn value_to_money(item: &Value) -> Option<i64> {
    if let Value::Number(n) = item {
        let raw = n.to_string();
        if let Some(v) = money_parse(&raw) {
            return Some(v);
        }
        if let Some(norm) = normalize_money_sci(&raw) {
            if let Some(v) = money_parse(&norm) {
                return Some(v);
            }
        }
    }
    if let Value::String(s) = item {
        if let Some(v) = money_parse(s) {
            return Some(v);
        }
    }
    None
}

pub(crate) fn unpack_cell(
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
                    if d.is_finite()
                        && d >= (i64::MIN as f64)
                        && d < 9223372036854775808.0
                        && d == (d as i64) as f64
                    {
                        return Ok((d as i64 as c_long, false));
                    }
                }
            }
        }
        FieldType::Money => {
            if let Some(v) = value_to_money(item) {
                return Ok((v as c_long, false));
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
            rt::set_error(400, "ju: invalid field schema");
            return 0;
        };
        let Some(root) = rt::with_arg_cstr_str(json as i64, |s| serde_json::from_str::<Value>(s).ok())
            .flatten()
        else {
            rt::set_error(400, "ju: not valid JSON");
            return 0;
        };
        let fields = parse_fields(&csv);
        if fields.is_empty() {
            rt::set_error(400, "ju: shape has no fields");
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

        match &root {
            // Row-oriented JSON array of objects: `[{"Path":"a"},{"Path":"b"}]` (jpa format)
            Value::Array(rows) => {
                if rows.is_empty() {
                    rt::set_error(400, "ju: empty JSON array");
                    return 0;
                }
                let Some(mut soa) = rt::SoaBuilder::new(&col_types, rows.len()) else {
                    rt::set_error(500, "ju: allocation failed");
                    return 0;
                };
                for (j, row_val) in rows.iter().enumerate() {
                    let Some(obj) = row_val.as_object() else {
                        rt::set_error(
                            400,
                            &format!("ju: row {} must be an object, got {}", j, json_kind_name(row_val)),
                        );
                        return 0;
                    };
                    for (i, &(name, ty)) in fields.iter().enumerate() {
                        match unpack_cell(ty, name, obj.get(name)) {
                            Ok((val, _owned)) => soa.set(i, j, val),
                            Err(msg) => {
                                rt::set_error(400, &msg);
                                return 0;
                            }
                        }
                    }
                }
                let instance = soa.finish();
                rt::clear_error();
                instance as i64
            }
            // JSON object: either columnar SoA (`{"Path":["a","b"]}`, jp format)
            // or a single row object (`{"Path":"a"}`, jpo / standard JSON object).
            Value::Object(map) => {
                let mut any_present = false;
                let mut any_non_json_present = false;
                let mut all_non_json_arrays = true;
                for &(name, ty) in &fields {
                    if let Some(v) = map.get(name) {
                        any_present = true;
                        if ty != FieldType::Json {
                            any_non_json_present = true;
                            if !v.is_array() {
                                all_non_json_arrays = false;
                            }
                        }
                    }
                }
                if !any_present {
                    rt::set_error(400, "ju: JSON object has none of the expected shape fields");
                    return 0;
                }

                let is_columnar = if any_non_json_present {
                    all_non_json_arrays
                } else {
                    fields
                        .iter()
                        .find_map(|&(name, _)| map.get(name))
                        .is_some_and(|v| v.is_array())
                };

                if is_columnar {
                    let count = fields
                        .iter()
                        .find_map(|&(name, _)| map.get(name).and_then(|v| v.as_array()))
                        .map(|a| a.len())
                        .unwrap_or(0);
                    if count == 0 {
                        rt::set_error(400, "ju: empty column array");
                        return 0;
                    }
                    let Some(mut soa) = rt::SoaBuilder::new(&col_types, count) else {
                        rt::set_error(500, "ju: allocation failed");
                        return 0;
                    };
                    for (i, &(name, ty)) in fields.iter().enumerate() {
                        let Some(val) = map.get(name) else {
                            continue;
                        };
                        let Some(arr) = val.as_array() else {
                            rt::set_error(
                                400,
                                &format!(
                                    "ju: columnar field '{}' must be an array, got {}",
                                    name,
                                    json_kind_name(val)
                                ),
                            );
                            return 0;
                        };
                        for j in 0..count {
                            match unpack_cell(ty, name, arr.get(j)) {
                                Ok((cell, _owned)) => soa.set(i, j, cell),
                                Err(msg) => {
                                    rt::set_error(400, &msg);
                                    return 0;
                                }
                            }
                        }
                    }
                    let instance = soa.finish();
                    rt::clear_error();
                    instance as i64
                } else {
                    // Single row object (`{"Path":"a"}`)
                    let Some(mut soa) = rt::SoaBuilder::new(&col_types, 1) else {
                        rt::set_error(500, "ju: allocation failed");
                        return 0;
                    };
                    for (i, &(name, ty)) in fields.iter().enumerate() {
                        match unpack_cell(ty, name, map.get(name)) {
                            Ok((cell, _owned)) => soa.set(i, 0, cell),
                            Err(msg) => {
                                rt::set_error(400, &msg);
                                return 0;
                            }
                        }
                    }
                    let instance = soa.finish();
                    rt::clear_error();
                    instance as i64
                }
            }
            other => {
                rt::set_error(
                    400,
                    &format!("ju: expected JSON object or array, got {}", json_kind_name(other)),
                );
                0
            }
        }
    }) as c_long
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn money_scientific_and_overflow_rejection() {
        assert_eq!(
            unpack_cell(FieldType::Money, "amt", Some(&serde_json::json!(1.5e2))).unwrap(),
            (1_500_000, false)
        );
        assert!(unpack_cell(FieldType::Money, "amt", Some(&serde_json::json!(1e30))).is_err());
        assert!(unpack_cell(FieldType::Money, "amt", Some(&serde_json::json!(1.00001))).is_err());
    }

    #[test]
    fn unpack_cell_valid_and_type_errors() {
        assert_eq!(unpack_cell(FieldType::Int, "n", Some(&serde_json::json!(42))).unwrap(), (42, false));
        assert_eq!(
            unpack_cell(FieldType::Money, "amt", Some(&serde_json::json!("12.34"))).unwrap(),
            (123_400, false)
        );
        let err = unpack_cell(FieldType::Int, "n", Some(&serde_json::json!("bad"))).unwrap_err();
        assert!(err.contains("must be int, got a string"));
        let b_err = unpack_cell(FieldType::Bytes, "raw", Some(&serde_json::json!("not!b64!"))).unwrap_err();
        assert!(b_err.contains("must be base64 bytes"));
        // Issue #54: 2^63 (9223372036854775808) must not silently saturate to i64::MAX
        let u64_2_63: Value = serde_json::from_str("9223372036854775808").unwrap();
        assert!(unpack_cell(FieldType::Int, "n", Some(&u64_2_63)).is_err());
        let f64_2_63: Value = serde_json::from_str("9223372036854775808.0").unwrap();
        assert!(unpack_cell(FieldType::Int, "n", Some(&f64_2_63)).is_err());
    }

    #[test]
    fn unpack_supports_single_object_row_array_and_sets_errors() {
        let schema = rt::new_string("Path:str,Size:int");
        let read_cell_str = |inst: i64, col: usize, row: usize| -> String {
            unsafe {
                let p = inst as *const i64;
                let col_ptr = *p.add(1 + col) as *const i64;
                let cell = *col_ptr.add(row);
                rt::with_arg_cstr_str(cell, |s| s.to_string()).unwrap_or_default()
            }
        };
        let read_cell_int = |inst: i64, col: usize, row: usize| -> i64 {
            unsafe {
                let p = inst as *const i64;
                let col_ptr = *p.add(1 + col) as *const i64;
                *col_ptr.add(row)
            }
        };
        let row_count = |inst: i64| -> i64 { unsafe { *(inst as *const i64) } };

        let single_j = rt::new_string(r#"{"Path":"a"}"#);
        let inst = llm_unpack(single_j as *const c_char, schema as *const c_char) as i64;
        assert_ne!(inst, 0);
        assert_eq!(rt::error_code(), 0);
        assert_eq!(row_count(inst), 1);
        assert_eq!(read_cell_str(inst, 0, 0), "a");
        assert_eq!(read_cell_int(inst, 1, 0), 0);
        rt::drop_value(inst);
        rt::drop_value(single_j);

        let arr_j = rt::new_string(r#"[{"Path":"a","Size":10},{"Path":"b","Size":20}]"#);
        let inst2 = llm_unpack(arr_j as *const c_char, schema as *const c_char) as i64;
        assert_ne!(inst2, 0);
        assert_eq!(rt::error_code(), 0);
        assert_eq!(row_count(inst2), 2);
        assert_eq!(read_cell_str(inst2, 0, 1), "b");
        assert_eq!(read_cell_int(inst2, 1, 1), 20);
        rt::drop_value(inst2);
        rt::drop_value(arr_j);

        for bad in ["{}", "[]", r#"{"Other":"x"}"#, "42", r#"{"Path":123}"#, r#"[{"Path":"a"},99]"#] {
            let s = rt::new_string(bad);
            rt::clear_error();
            let r = llm_unpack(s as *const c_char, schema as *const c_char);
            assert_eq!(r, 0, "expected 0 for {}", bad);
            assert_eq!(rt::error_code(), 400, "expected error 400 for {}", bad);
            rt::drop_value(s);
        }

        rt::drop_value(schema);
    }
}
