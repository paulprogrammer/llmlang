use llm_rt_sys as rt;
use serde_json::Value;
use std::ffi::{c_char, c_long};

use crate::money::{money_format, money_parse, parse_fields, FieldType};

// ------------------------------------------------------------ pack (jp)

pub(crate) fn push_json_str(out: &mut String, s: &str) {
    out.push_str(&serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string()));
}

pub(crate) fn push_f64(out: &mut String, d: f64) {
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

pub(crate) fn pack_cell(t: FieldType, actual_col_type: u8, v: c_long, out: &mut String) {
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
            let ok = if actual_col_type == rt::SOA_COL_STR || actual_col_type == rt::SOA_COL_BYTES {
                rt::with_arg_bytes(v as i64, |bytes| {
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
                .unwrap_or(false)
            } else {
                false
            };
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::soa_unpack::unpack_cell;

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
    fn pack_non_finite_and_text_coercion() {
        let mut s = String::new();
        push_f64(&mut s, f64::NAN);
        push_f64(&mut s, f64::INFINITY);
        assert_eq!(s, "nullnull");

        s.clear();
        pack_text_as(FieldType::Bool, "true", &mut s);
        pack_text_as(FieldType::Int, "bad", &mut s);
        assert_eq!(s, "truenull");
    }

    #[test]
    fn pack_json_cell_on_numeric_column_does_not_deref() {
        let mut s = String::new();
        pack_cell(FieldType::Json, rt::SOA_COL_INT, 1000, &mut s);
        pack_cell(FieldType::Json, rt::SOA_COL_F64, 1.5f64.to_bits() as c_long, &mut s);
        assert_eq!(s, "nullnull");
    }
}
