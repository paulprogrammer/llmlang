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
}
