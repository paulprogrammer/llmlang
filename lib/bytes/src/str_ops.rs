//! String comparison, trimming, repeating, padding, and reverse-find helpers
//! (`I str {cmp, trim, trim_left, trim_right, repeat, pad_left, pad_right, rfind}`).

use llm_rt_sys as rt;
use std::cmp::Ordering;

const MAX_STR_OUT_BYTES: usize = 16 * 1024 * 1024;

#[inline]
fn ord_to_i64(ord: Ordering) -> i64 {
    match ord {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    }
}

/// Three-way unsigned byte-order comparison (`-1`, `0`, `1`).
#[no_mangle]
pub extern "C" fn str_cmp(a: i64, b: i64) -> i64 {
    rt::guard("str_cmp", 0, || {
        let res = rt::with_arg_cstr_bytes(a, |sa| {
            rt::with_arg_cstr_bytes(b, |sb| ord_to_i64(sa.cmp(sb)))
        })
        .flatten();
        match res {
            Some(v) => {
                rt::clear_error();
                v
            }
            None => {
                rt::set_error(400, "str cmp: invalid string argument");
                0
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn str_trim(s: i64) -> i64 {
    rt::guard("str_trim", 0, || {
        match rt::with_arg_cstr_str(s, |text| {
            rt::clear_error();
            rt::new_string(text.trim())
        }) {
            Some(p) => p,
            None => {
                rt::set_error(400, "str trim: invalid string argument");
                rt::empty_string()
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn str_trim_left(s: i64) -> i64 {
    rt::guard("str_trim_left", 0, || {
        match rt::with_arg_cstr_str(s, |text| {
            rt::clear_error();
            rt::new_string(text.trim_start())
        }) {
            Some(p) => p,
            None => {
                rt::set_error(400, "str trim_left: invalid string argument");
                rt::empty_string()
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn str_trim_right(s: i64) -> i64 {
    rt::guard("str_trim_right", 0, || {
        match rt::with_arg_cstr_str(s, |text| {
            rt::clear_error();
            rt::new_string(text.trim_end())
        }) {
            Some(p) => p,
            None => {
                rt::set_error(400, "str trim_right: invalid string argument");
                rt::empty_string()
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn str_repeat(s: i64, n: i64) -> i64 {
    rt::guard("str_repeat", 0, || {
        match rt::with_arg_cstr_str(s, |text| {
            if n <= 0 || text.is_empty() {
                rt::clear_error();
                return rt::empty_string();
            }
            let count = n as usize;
            let Some(total) = text.len().checked_mul(count) else {
                rt::set_error(413, "str repeat: output exceeds maximum length");
                return rt::empty_string();
            };
            if total > MAX_STR_OUT_BYTES {
                rt::set_error(413, "str repeat: output exceeds maximum length");
                return rt::empty_string();
            }
            rt::clear_error();
            rt::new_string(&text.repeat(count))
        }) {
            Some(p) => p,
            None => {
                rt::set_error(400, "str repeat: invalid string argument");
                rt::empty_string()
            }
        }
    })
}

fn pad_str(s: i64, width: i64, left: bool, op: &str) -> i64 {
    match rt::with_arg_cstr_str(s, |text| {
        if width <= 0 {
            rt::clear_error();
            return rt::new_string(text);
        }
        let target = width as usize;
        let cur_chars = text.chars().count();
        if cur_chars >= target {
            rt::clear_error();
            return rt::new_string(text);
        }
        let pad = target - cur_chars;
        let Some(total) = text.len().checked_add(pad) else {
            rt::set_error(413, &format!("str {}: output exceeds maximum length", op));
            return rt::empty_string();
        };
        if total > MAX_STR_OUT_BYTES {
            rt::set_error(413, &format!("str {}: output exceeds maximum length", op));
            return rt::empty_string();
        }
        let mut out = String::with_capacity(total);
        if left {
            for _ in 0..pad {
                out.push(' ');
            }
            out.push_str(text);
        } else {
            out.push_str(text);
            for _ in 0..pad {
                out.push(' ');
            }
        }
        rt::clear_error();
        rt::new_string(&out)
    }) {
        Some(p) => p,
        None => {
            rt::set_error(400, &format!("str {}: invalid string argument", op));
            rt::empty_string()
        }
    }
}

/// Left-pads `s` with ASCII spaces to at least `width` Unicode scalar values (chars).
#[no_mangle]
pub extern "C" fn str_pad_left(s: i64, width: i64) -> i64 {
    rt::guard("str_pad_left", 0, || pad_str(s, width, true, "pad_left"))
}

/// Right-pads `s` with ASCII spaces to at least `width` Unicode scalar values (chars).
#[no_mangle]
pub extern "C" fn str_pad_right(s: i64, width: i64) -> i64 {
    rt::guard("str_pad_right", 0, || pad_str(s, width, false, "pad_right"))
}

/// Returns the byte offset of the last occurrence of `needle` in `hay`, or `-1` if absent.
#[no_mangle]
pub extern "C" fn str_rfind(hay: i64, needle: i64) -> i64 {
    rt::guard("str_rfind", -1, || {
        let res = rt::with_arg_cstr_str(hay, |h| {
            rt::with_arg_cstr_str(needle, |n| h.rfind(n).map(|idx| idx as i64).unwrap_or(-1))
        })
        .flatten();
        match res {
            Some(v) => {
                rt::clear_error();
                v
            }
            None => {
                rt::set_error(400, "str rfind: invalid string argument");
                -1
            }
        }
    })
}

fn str_predicate(
    s: i64,
    pat: i64,
    op: &str,
    pred: impl FnOnce(&[u8], &[u8]) -> bool,
) -> i64 {
    let res = rt::with_arg_cstr_bytes(s, |sa| rt::with_arg_cstr_bytes(pat, |sb| pred(sa, sb)))
        .flatten();
    match res {
        Some(matched) => {
            rt::clear_error();
            i64::from(matched)
        }
        None => {
            rt::set_error(400, &format!("str {}: invalid string argument", op));
            0
        }
    }
}

#[no_mangle]
pub extern "C" fn str_starts_with(s: i64, prefix: i64) -> i64 {
    rt::guard("str_starts_with", 0, || {
        str_predicate(s, prefix, "starts_with", |sa, sb| sa.starts_with(sb))
    })
}

#[no_mangle]
pub extern "C" fn str_ends_with(s: i64, suffix: i64) -> i64 {
    rt::guard("str_ends_with", 0, || {
        str_predicate(s, suffix, "ends_with", |sa, sb| sa.ends_with(sb))
    })
}

#[no_mangle]
pub extern "C" fn str_contains(s: i64, needle: i64) -> i64 {
    rt::guard("str_contains", 0, || {
        str_predicate(s, needle, "contains", |sa, sb| {
            sb.is_empty() || memchr::memmem::find(sa, sb).is_some()
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn take_str(p: i64) -> String {
        let out = rt::with_arg_cstr_str(p, |s| s.to_string()).unwrap_or_default();
        rt::drop_value(p);
        out
    }

    #[test]
    fn str_cmp_handles_prefixes_empty_and_high_bytes() {
        let pairs = [
            ("", "", 0),
            ("", "a", -1),
            ("a", "", 1),
            ("ab", "abc", -1),
            ("abc", "ab", 1),
            ("abc", "abd", -1),
            ("z", "é", -1), // 0x7A < 0xC3 (unsigned byte order)
            ("é", "z", 1),
        ];
        for (a, b, want) in pairs {
            let sa = rt::new_string(a);
            let sb = rt::new_string(b);
            assert_eq!(str_cmp(sa, sb), want, "cmp({:?}, {:?})", a, b);
            assert_eq!(rt::error_code(), 0);
            rt::drop_value(sa);
            rt::drop_value(sb);
        }
        assert_eq!(str_cmp(0, 0), 0);
        assert_eq!(rt::error_code(), 400);
    }

    #[test]
    fn str_trim_repeat_pad_and_rfind() {
        let s = rt::new_string(" \t hello \n ");
        assert_eq!(take_str(str_trim(s)), "hello");
        assert_eq!(take_str(str_trim_left(s)), "hello \n ");
        assert_eq!(take_str(str_trim_right(s)), " \t hello");
        rt::drop_value(s);

        let ab = rt::new_string("ab");
        assert_eq!(take_str(str_repeat(ab, 3)), "ababab");
        assert_eq!(take_str(str_repeat(ab, 0)), "");
        assert_eq!(take_str(str_repeat(ab, -2)), "");
        assert_eq!(take_str(str_repeat(ab, 100_000_000)), "");
        assert_eq!(rt::error_code(), 413);
        rt::drop_value(ab);

        // Padding counts Unicode scalar values (chars), not bytes: "café" is 4 chars, 5 bytes.
        let cafe = rt::new_string("café");
        assert_eq!(take_str(str_pad_left(cafe, 6)), "  café");
        assert_eq!(take_str(str_pad_right(cafe, 6)), "café  ");
        assert_eq!(take_str(str_pad_left(cafe, 3)), "café");
        assert_eq!(take_str(str_pad_right(cafe, -1)), "café");
        rt::drop_value(cafe);

        let hay = rt::new_string("a/b/c/b");
        let nb = rt::new_string("b");
        let nslash = rt::new_string("/");
        let nmiss = rt::new_string("z");
        let nempty = rt::new_string("");
        assert_eq!(str_rfind(hay, nb), 6);
        assert_eq!(str_rfind(hay, nslash), 5);
        assert_eq!(str_rfind(hay, nmiss), -1);
        assert_eq!(str_rfind(hay, nempty), 7);
        for p in [hay, nb, nslash, nmiss, nempty] {
            rt::drop_value(p);
        }
    }

    #[test]
    fn str_starts_with_ends_with_and_contains() {
        let cafe = rt::new_string("café-au-lait");
        let empty = rt::new_string("");
        let p_cafe = rt::new_string("café");
        let p_au = rt::new_string("au");
        let p_lait = rt::new_string("lait");
        let p_miss = rt::new_string("tea");
        let p_long = rt::new_string("café-au-lait-extra");

        rt::set_error(500, "stale");
        assert_eq!(str_starts_with(cafe, p_cafe), 1);
        assert_eq!(rt::error_code(), 0);
        assert_eq!(str_starts_with(cafe, p_lait), 0);
        assert_eq!(str_starts_with(cafe, empty), 1);
        assert_eq!(str_starts_with(empty, empty), 1);
        assert_eq!(str_starts_with(empty, p_cafe), 0);
        assert_eq!(str_starts_with(cafe, p_long), 0);

        rt::set_error(500, "stale");
        assert_eq!(str_ends_with(cafe, p_lait), 1);
        assert_eq!(rt::error_code(), 0);
        assert_eq!(str_ends_with(cafe, p_cafe), 0);
        assert_eq!(str_ends_with(cafe, empty), 1);
        assert_eq!(str_ends_with(empty, empty), 1);
        assert_eq!(str_ends_with(empty, p_lait), 0);
        assert_eq!(str_ends_with(cafe, p_long), 0);

        rt::set_error(500, "stale");
        assert_eq!(str_contains(cafe, p_au), 1);
        assert_eq!(rt::error_code(), 0);
        assert_eq!(str_contains(cafe, p_miss), 0);
        assert_eq!(str_contains(cafe, empty), 1);
        assert_eq!(str_contains(empty, empty), 1);
        assert_eq!(str_contains(empty, p_au), 0);
        assert_eq!(str_contains(cafe, p_long), 0);

        for (a, b) in [(0, p_cafe), (cafe, 0), (42, p_cafe), (cafe, 42)] {
            rt::clear_error();
            assert_eq!(str_starts_with(a, b), 0);
            assert_eq!(rt::error_code(), 400);
            rt::clear_error();
            assert_eq!(str_ends_with(a, b), 0);
            assert_eq!(rt::error_code(), 400);
            rt::clear_error();
            assert_eq!(str_contains(a, b), 0);
            assert_eq!(rt::error_code(), 400);
        }

        for p in [cafe, empty, p_cafe, p_au, p_lait, p_miss, p_long] {
            rt::drop_value(p);
        }
    }
}
