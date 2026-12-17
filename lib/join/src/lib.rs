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
}

fn parse_plan(plan: &str) -> Vec<PlanCol> {
    let mut out = Vec::new();
    for part in plan.split(',') {
        let bytes = part.as_bytes();
        if bytes.len() < 2 {
            continue;
        }
        let is_right = bytes[0] == b'R';
        if let Ok(col) = part[1..].parse::<usize>() {
            out.push(PlanCol { is_right, col });
        }
    }
    out
}

#[derive(Clone, Copy)]
enum JKey<'a> {
    Null,
    Int(i64),
    Text(&'a [u8]),
}

impl<'a> JKey<'a> {
    fn of(v: c_long) -> Self {
        let kind = rt::db_param_kind(v as i64);
        if kind == rt::DB_PARAM_NULL {
            return JKey::Null;
        }
        if kind == rt::DB_PARAM_TEXT || kind == rt::DB_PARAM_BYTES {
            // SAFETY: `v` is a live text or Bytes cell inside the input SoA instance.
            if let Some(bytes) = unsafe { rt::arg_bytes(v as i64) } {
                return JKey::Text(bytes);
            }
        }
        let n = v as i64;
        if n == 0 { JKey::Null } else { JKey::Int(n) }
    }

    fn is_null(&self) -> bool {
        matches!(self, JKey::Null)
    }

    fn hash(&self) -> u64 {
        let mut h: u64 = 1469598103934665603;
        match self {
            JKey::Text(bytes) => {
                for &b in *bytes {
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

#[inline]
unsafe fn soa_len(inst: c_long) -> usize {
    if rt::maybe_ptr(inst as i64) {
        (*(inst as *const c_long)).max(0) as usize
    } else {
        0
    }
}

#[inline]
unsafe fn soa_cell(inst: c_long, col: usize, row: usize) -> c_long {
    let base = inst as *const c_long;
    let col_ptr = *base.add(col + 1) as *const c_long;
    *col_ptr.add(row)
}

#[no_mangle]
pub extern "C" fn llm_shape_join(
    left: c_long,
    right: c_long,
    lkey: c_long,
    rkey: c_long,
    plan_ptr: c_long,
) -> c_long {
    // SAFETY: `plan_ptr` is null or a valid NUL-terminated C string.
    let plan_str = unsafe { rt::arg_cstr_str(plan_ptr as i64) }.unwrap_or("");
    let plan = parse_plan(plan_str);
    let ncols = plan.len();

    // SAFETY: `left` and `right` are SoA shape instances (or 0/null).
    let (nl, nr) = unsafe { (soa_len(left), soa_len(right)) };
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
    for r in 0..nr {
        // SAFETY: `r < nr` and `rkey_col` is validated by the compiler for `right`.
        let k = JKey::of(unsafe { soa_cell(right, rkey_col, r) });
        rk.push(k);
        if k.is_null() {
            continue;
        }
        let b = (k.hash() as usize) & mask;
        if tail[b] < 0 {
            head[b] = r as isize;
        } else {
            next[tail[b] as usize] = r as isize;
        }
        tail[b] = r as isize;
    }

    // Collect matching (left, right) pairs in left order, then right order.
    let mut pairs: Vec<(usize, usize)> = Vec::new();
    for l in 0..nl {
        // SAFETY: `l < nl` and `lkey_col` is validated by the compiler for `left`.
        let k = JKey::of(unsafe { soa_cell(left, lkey_col, l) });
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

    let Some(mut out) = rt::SoaBuilder::new(ncols, pairs.len()) else {
        return 0;
    };
    let mut owned: Vec<c_long> = Vec::new();
    for (c, spec) in plan.iter().enumerate() {
        let src = if spec.is_right { right } else { left };
        for (i, &(l, r)) in pairs.iter().enumerate() {
            let row = if spec.is_right { r } else { l };
            // SAFETY: `row < nl`/`nr` and `spec.col` comes from the compiler-emitted join plan.
            let mut v = unsafe { soa_cell(src, spec.col, row) };
            let kind = rt::db_param_kind(v as i64);
            if kind == rt::DB_PARAM_TEXT || kind == rt::DB_PARAM_BYTES {
                v = rt::dup_value(v as i64) as c_long;
                owned.push(v);
            }
            out.set(c, i, v);
        }
    }
    out.finish(&owned) as c_long
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_join_plan() {
        let p = parse_plan("L0,R2,L1,R10");
        assert_eq!(p.len(), 4);
        assert!(!p[0].is_right && p[0].col == 0);
        assert!(p[1].is_right && p[1].col == 2);
        assert!(!p[2].is_right && p[2].col == 1);
        assert!(p[3].is_right && p[3].col == 10);
        assert!(parse_plan("").is_empty());
    }

    #[test]
    fn key_equality_and_hashing() {
        let a = JKey::Text(b"INV-100");
        let b = JKey::Text(b"INV-100");
        let c = JKey::Int(100);
        assert!(a.eq_key(&b));
        assert_eq!(a.hash(), b.hash());
        assert!(!a.eq_key(&c));
        assert!(JKey::Null.is_null());
        assert!(!JKey::Null.eq_key(&JKey::Null));
    }
}
