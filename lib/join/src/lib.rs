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

#[derive(Clone)]
enum JKey {
    Null,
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

    fn is_null(&self) -> bool {
        matches!(self, JKey::Null)
    }

    fn hash(&self) -> u64 {
        let mut h: u64 = 1469598103934665603;
        match self {
            JKey::Text(bytes) => {
                for &b in bytes {
                    h = (h ^ (b as u64)).wrapping_mul(1099511628211);
                }
                h ^ 0x5bd1e995
            }
            JKey::Int(v) => {
                let u = *v as u64;
                for i in 0..8 {
                    h = (h ^ ((u >> (i * 8)) & 0xff)).wrapping_mul(1099511628211);
                }
                h
            }
            JKey::Null => 0,
        }
    }

    fn eq_key(&self, other: &Self) -> bool {
        match (self, other) {
            (JKey::Text(a), JKey::Text(b)) => a == b,
            (JKey::Int(a), JKey::Int(b)) => a == b,
            _ => false,
        }
    }
}

#[no_mangle]
pub extern "C" fn llm_shape_join(
    left: c_long,
    right: c_long,
    lkey: c_long,
    rkey: c_long,
    plan_ptr: c_long,
) -> c_long {
    let (key_is_text, plan) = rt::with_arg_cstr_str(plan_ptr as i64, parse_plan).unwrap_or((false, Vec::new()));

    // SAFETY: `left` and `right` are SoA shape instances (or 0/null).
    let left_soa = unsafe { rt::SoaView::from_raw(left as i64) };
    let right_soa = unsafe { rt::SoaView::from_raw(right as i64) };
    let nr = right_soa.map_or(0, |s| s.len());
    let lkey_col = lkey as usize;
    let rkey_col = rkey as usize;

    // Hash the right side: head/tail chains preserve right-side order.
    let mut nb: usize = 16;
    while nb < nr.saturating_mul(2) {
        nb <<= 1;
    }
    let mask = nb - 1;
    let mut head = vec![-1isize; nb];
    let mut tail = vec![-1isize; nb];
    let mut next = vec![-1isize; nr];
    let mut rk = Vec::with_capacity(nr);
    if let Some(rsoa) = right_soa {
        // SAFETY: `rkey_col` is validated by the compiler for `right`.
        let rcol = unsafe { rsoa.col(rkey_col) };
        for (r, &cell) in rcol.iter().enumerate() {
            let k = JKey::of(cell, key_is_text);
            let is_null = k.is_null();
            let h = k.hash();
            rk.push(k);
            if is_null {
                continue;
            }
            let b = (h as usize) & mask;
            if tail[b] < 0 {
                head[b] = r as isize;
            } else {
                next[tail[b] as usize] = r as isize;
            }
            tail[b] = r as isize;
        }
    }

    // Collect matching (left, right) pairs in left order, then right order.
    let mut pairs: Vec<(usize, usize)> = Vec::new();
    if let Some(lsoa) = left_soa {
        // SAFETY: `lkey_col` is validated by the compiler for `left`.
        let lcol = unsafe { lsoa.col(lkey_col) };
        for (l, &cell) in lcol.iter().enumerate() {
            let k = JKey::of(cell, key_is_text);
            if k.is_null() {
                continue;
            }
            let mut r = head[(k.hash() as usize) & mask];
            while r >= 0 {
                let ru = r as usize;
                if k.eq_key(&rk[ru]) {
                    pairs.push((l, ru));
                }
                r = next[ru];
            }
        }
    }

    let col_types: Vec<u8> = plan
        .iter()
        .map(|spec| {
            let src = if spec.is_right { right_soa } else { left_soa };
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
        // SAFETY: `spec.col` comes from the compiler-emitted join plan.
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
    out.finish() as c_long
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
        let a = JKey::Text(b"INV-100".to_vec());
        let b = JKey::Text(b"INV-100".to_vec());
        let c = JKey::Int(100);
        assert!(a.eq_key(&b));
        assert_eq!(a.hash(), b.hash());
        assert!(!a.eq_key(&c));
        assert!(JKey::Null.is_null());
        assert!(!JKey::Null.eq_key(&JKey::Null));
    }
}
