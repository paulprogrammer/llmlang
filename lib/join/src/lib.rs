//! `jn left right "key" "Out"` (SPEC-db-helpers.md section 2.3): in-memory
//! inner equi-join of two SoA shape instances.
//!
//! Keys compare by content when both are text (string or Bytes), otherwise as
//! integers; 0 and database NULL never match. Output preserves left order,
//! then right order within each matching key. Text/Bytes cells are shared with
//! the inputs (`llm_dup`) and adopted by the output instance.

use llm_rt_sys as rt;

#[cfg(test)]
extern crate llm_db;
#[cfg(test)]
extern crate llm_memory;
use std::collections::HashMap;
use std::ffi::c_long;

#[derive(Clone, Copy)]
struct PlanCol {
    is_right: bool,
    col: usize,
    is_ptr: bool,
}

fn parse_plan(plan: &str) -> (bool, Vec<PlanCol>) {
    let (key_is_text, cols_str) = match plan.split_once(';') {
        Some((k, rest)) => (k == "K:s", rest),
        None => (false, plan),
    };
    let mut out = Vec::new();
    for part in cols_str.split(',') {
        let (spec, kind) = match part.split_once(':') {
            Some((s, k)) => (s, k == "p"),
            None => (part, false),
        };
        let bytes = spec.as_bytes();
        if bytes.len() < 2 {
            continue;
        }
        let is_right = bytes[0] == b'R';
        if let Ok(col) = spec[1..].parse::<usize>() {
            out.push(PlanCol {
                is_right,
                col,
                is_ptr: kind,
            });
        }
    }
    (key_is_text, out)
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum JKey {
    Null,
    Int(i64),
    Text(Vec<u8>),
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum NonNullKey {
    Int(i64),
    Text(Vec<u8>),
}

impl JKey {
    fn of(v: c_long, is_text: bool) -> Self {
        let n = v as i64;
        if n == 0 || rt::is_db_null(n) {
            return JKey::Null;
        }
        if is_text {
            if let Some(bytes) = rt::arg_bytes_vec(n) {
                return JKey::Text(bytes);
            }
            return JKey::Null;
        }
        JKey::Int(n)
    }

    fn into_non_null(self) -> Option<NonNullKey> {
        match self {
            JKey::Int(v) => Some(NonNullKey::Int(v)),
            JKey::Text(b) => Some(NonNullKey::Text(b)),
            JKey::Null => None,
        }
    }
}

fn join_max_rows() -> usize {
    std::env::var("LLM_JOIN_MAX_ROWS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(10_000_000)
}

#[no_mangle]
pub extern "C" fn llm_shape_join(
    left: c_long,
    right: c_long,
    lkey: c_long,
    rkey: c_long,
    plan_ptr: c_long,
) -> c_long {
    shape_join_with_limit(left, right, lkey, rkey, plan_ptr, join_max_rows())
}

fn shape_join_with_limit(
    left: c_long,
    right: c_long,
    lkey: c_long,
    rkey: c_long,
    plan_ptr: c_long,
    max_rows: usize,
) -> c_long {
    rt::guard("llm_shape_join", 0, || {
        let (key_is_text, plan) =
            rt::with_arg_cstr_str(plan_ptr as i64, parse_plan).unwrap_or((false, Vec::new()));

        // SAFETY: `left` and `right` are SoA shape instances (or 0/null).
        let left_soa = unsafe { rt::SoaView::from_raw(left as i64) };
        let right_soa = unsafe { rt::SoaView::from_raw(right as i64) };
        let nr = right_soa.map_or(0, |s| s.len());
        let lkey_col = usize::try_from(lkey).unwrap_or(usize::MAX);
        let rkey_col = usize::try_from(rkey).unwrap_or(usize::MAX);

        // Hash the right side with randomized SipHash: Vec preserves right-side order.
        let mut right_buckets: HashMap<NonNullKey, Vec<usize>> = HashMap::with_capacity(nr);
        if let Some(rsoa) = right_soa {
            if rkey_col >= rsoa.nfields() {
                rt::set_error(400, "jn: right key column out of range");
                return 0;
            }
            // SAFETY: `rkey_col` is bounds-checked against `rsoa.nfields()`.
            let rcol = unsafe { rsoa.col(rkey_col) };
            for (r, &cell) in rcol.iter().enumerate() {
                if let Some(k) = JKey::of(cell, key_is_text).into_non_null() {
                    right_buckets.entry(k).or_default().push(r);
                }
            }
        }

        let mut pairs: Vec<(usize, usize)> = Vec::new();
        if let Some(lsoa) = left_soa {
            if lkey_col >= lsoa.nfields() {
                rt::set_error(400, "jn: left key column out of range");
                return 0;
            }
            // SAFETY: `lkey_col` is bounds-checked against `lsoa.nfields()`.
            let lcol = unsafe { lsoa.col(lkey_col) };
            for (l, &cell) in lcol.iter().enumerate() {
                let Some(k) = JKey::of(cell, key_is_text).into_non_null() else {
                    continue;
                };
                if let Some(matches) = right_buckets.get(&k) {
                    if pairs.len().saturating_add(matches.len()) > max_rows {
                        rt::set_error(
                            413,
                            &format!("jn: join result exceeds LLM_JOIN_MAX_ROWS={}", max_rows),
                        );
                        return 0;
                    }
                    for &ru in matches {
                        pairs.push((l, ru));
                    }
                }
            }
        }

        let col_types: Vec<u8> = plan
            .iter()
            .map(|spec| {
                let src = if spec.is_right { right_soa } else { left_soa };
                let src = src.filter(|s| spec.col < s.nfields());
                if spec.is_ptr {
                    src.map(|s| s.col_type(spec.col))
                        .filter(|&t| t == rt::SOA_COL_STR || t == rt::SOA_COL_BYTES)
                        .unwrap_or(rt::SOA_COL_STR)
                } else {
                    src.map(|s| s.col_type(spec.col)).unwrap_or(rt::SOA_COL_INT)
                }
            })
            .collect();
        let Some(mut out) = rt::SoaBuilder::new(&col_types, pairs.len()) else {
            return 0;
        };
        for (c, spec) in plan.iter().enumerate() {
            let Some(src) = (if spec.is_right { right_soa } else { left_soa }) else {
                continue;
            };
            if spec.col >= src.nfields() {
                continue;
            }
            // SAFETY: `spec.col` is bounds-checked against `src.nfields()`.
            let src_col = unsafe { src.col(spec.col) };
            for (i, &(l, r)) in pairs.iter().enumerate() {
                let row = if spec.is_right { r } else { l };
                let mut v = src_col[row];
                if spec.is_ptr && v != 0 {
                    v = rt::dup_value(v as i64) as c_long;
                }
                out.set(c, i, v);
            }
        }
        rt::clear_error();
        out.finish() as i64
    }) as c_long
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_join_plan() {
        let (key_is_text, p) = parse_plan("K:s;L0:p,R2:s,L1:s,R10:p");
        assert!(key_is_text);
        assert_eq!(p.len(), 4);
        assert!(!p[0].is_right && p[0].col == 0 && p[0].is_ptr);
        assert!(p[1].is_right && p[1].col == 2 && !p[1].is_ptr);
        assert!(!p[2].is_right && p[2].col == 1 && !p[2].is_ptr);
        assert!(p[3].is_right && p[3].col == 10 && p[3].is_ptr);
        assert!(parse_plan("").1.is_empty());
    }

    #[test]
    fn key_equality_and_hashing() {
        let a = JKey::Text(b"INV-100".to_vec()).into_non_null().unwrap();
        let b = JKey::Text(b"INV-100".to_vec()).into_non_null().unwrap();
        let c = JKey::Int(100).into_non_null().unwrap();
        assert!(a == b);
        assert!(a != c);
        assert!(JKey::Null.into_non_null().is_none());
    }

    #[test]
    fn join_enforces_max_rows_cap() {
        let mut lb = rt::SoaBuilder::new(&[rt::SOA_COL_INT], 2).unwrap();
        lb.set(0, 0, 7);
        lb.set(0, 1, 7);
        let l = lb.finish();

        let mut rb = rt::SoaBuilder::new(&[rt::SOA_COL_INT], 2).unwrap();
        rb.set(0, 0, 7);
        rb.set(0, 1, 7);
        let r = rb.finish();

        let plan = rt::new_string("K:i;L0:i,R0:i");
        // 2x2 cartesian match = 4 rows > limit 2 -> error 413
        let res = shape_join_with_limit(l as c_long, r as c_long, 0, 0, plan as c_long, 2);
        assert_eq!(res, 0);
        assert_eq!(rt::error_code(), 413);

        // Limit 4 succeeds and returns 4 rows
        let ok = shape_join_with_limit(l as c_long, r as c_long, 0, 0, plan as c_long, 4);
        assert_ne!(ok, 0);
        rt::drop_value(ok as i64);
        rt::drop_value(plan);
        rt::drop_value(r as i64);
        rt::drop_value(l as i64);
    }
}
