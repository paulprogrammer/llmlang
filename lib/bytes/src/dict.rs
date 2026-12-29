//! Insertion-ordered O(1) hash map with `str` keys (`I dict ...`, #74).
//!
//! Backed by a `HashMap<String, usize>` index + `Vec<Option<(String, DictVal)>>`
//! slot table with lazy compaction on `key_at`, guarded by a `Mutex` (never held
//! across task parks) and registered via `llm_rt_register_type("dict", dict_drop)`.

use llm_rt_sys as rt;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

enum DictVal {
    Int(i64),
    F64(f64),
    Str(i64),
    Bytes(i64),
}

impl DictVal {
    fn drop_owned(&mut self) {
        match *self {
            DictVal::Str(p) | DictVal::Bytes(p) if p != 0 => {
                rt::drop_value(p);
            }
            _ => {}
        }
    }
}

impl Drop for DictVal {
    fn drop(&mut self) {
        self.drop_owned();
    }
}

struct DictInner {
    index: HashMap<String, usize>,
    entries: Vec<Option<(String, DictVal)>>,
    live_count: usize,
    has_tombstones: bool,
}

impl DictInner {
    fn new() -> Self {
        Self {
            index: HashMap::new(),
            entries: Vec::new(),
            live_count: 0,
            has_tombstones: false,
        }
    }

    fn compact(&mut self) {
        if !self.has_tombstones {
            return;
        }
        let mut new_entries = Vec::with_capacity(self.live_count);
        self.index.clear();
        for slot in self.entries.drain(..) {
            if let Some((k, v)) = slot {
                let idx = new_entries.len();
                self.index.insert(k.clone(), idx);
                new_entries.push(Some((k, v)));
            }
        }
        self.entries = new_entries;
        self.has_tombstones = false;
    }

    fn set(&mut self, key: &str, val: DictVal) {
        if let Some(&slot) = self.index.get(key) {
            if let Some(Some((_, existing))) = self.entries.get_mut(slot) {
                *existing = val; // old DictVal drops here
                return;
            }
        }
        let slot = self.entries.len();
        self.index.insert(key.to_string(), slot);
        self.entries.push(Some((key.to_string(), val)));
        self.live_count += 1;
    }

    fn get(&self, key: &str) -> Option<&DictVal> {
        let &slot = self.index.get(key)?;
        self.entries.get(slot)?.as_ref().map(|(_, v)| v)
    }

    fn remove(&mut self, key: &str) -> bool {
        let Some(slot) = self.index.remove(key) else {
            return false;
        };
        if let Some(entry) = self.entries.get_mut(slot) {
            *entry = None; // drops owned DictVal
            self.live_count = self.live_count.saturating_sub(1);
            self.has_tombstones = true;
            if self.entries.len() > 32 && self.live_count * 2 < self.entries.len() {
                self.compact();
            }
            return true;
        }
        false
    }

    fn clear(&mut self) {
        self.index.clear();
        self.entries.clear();
        self.live_count = 0;
        self.has_tombstones = false;
    }

    fn key_at(&mut self, idx: usize) -> Option<&str> {
        if self.has_tombstones {
            self.compact();
        }
        self.entries.get(idx)?.as_ref().map(|(k, _)| k.as_str())
    }
}

static DICT_TYPE: OnceLock<rt::HandleType<Mutex<DictInner>>> = OnceLock::new();

fn dict_type() -> &'static rt::HandleType<Mutex<DictInner>> {
    DICT_TYPE.get_or_init(|| rt::HandleType::register("dict"))
}

fn with_dict<R>(handle: i64, op: &str, f: impl FnOnce(&mut DictInner) -> R) -> Option<R> {
    let res = dict_type().with_ref(handle, |m| {
        let mut guard = m.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut guard)
    });
    if res.is_none() {
        rt::set_error(400, &format!("dict {}: invalid dict handle", op));
    }
    res
}

#[no_mangle]
pub extern "C" fn dict_new() -> i64 {
    rt::guard("dict_new", 0, || {
        let h = dict_type().wrap(Mutex::new(DictInner::new()));
        if h == 0 {
            rt::set_error(500, "dict new: allocation failed");
            return 0;
        }
        rt::clear_error();
        h
    })
}

#[no_mangle]
pub extern "C" fn dict_len(handle: i64) -> i64 {
    rt::guard("dict_len", 0, || {
        match with_dict(handle, "len", |d| {
            rt::clear_error();
            d.live_count as i64
        }) {
            Some(v) => v,
            None => {
                if rt::error_code() == 0 {
                    rt::set_error(400, "dict len: invalid dict handle");
                }
                0
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn dict_has(handle: i64, key_ptr: i64) -> i64 {
    rt::guard("dict_has", 0, || {
        match with_dict(handle, "has", |d| {
            match rt::with_arg_cstr_str(key_ptr, |k| {
                rt::clear_error();
                i64::from(d.index.contains_key(k))
            }) {
                Some(v) => v,
                None => {
                    rt::set_error(400, "dict has: invalid key");
                    0
                }
            }
        }) {
            Some(v) => v,
            None => {
                if rt::error_code() == 0 {
                    rt::set_error(400, "dict has: invalid dict handle");
                }
                0
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn dict_remove(handle: i64, key_ptr: i64) -> i64 {
    rt::guard("dict_remove", 0, || {
        match with_dict(handle, "remove", |d| {
            match rt::with_arg_cstr_str(key_ptr, |k| {
                rt::clear_error();
                i64::from(d.remove(k))
            }) {
                Some(v) => v,
                None => {
                    rt::set_error(400, "dict remove: invalid key");
                    0
                }
            }
        }) {
            Some(v) => v,
            None => {
                if rt::error_code() == 0 {
                    rt::set_error(400, "dict remove: invalid dict handle");
                }
                0
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn dict_clear(handle: i64) -> i64 {
    rt::guard("dict_clear", 0, || {
        match with_dict(handle, "clear", |d| {
            d.clear();
            rt::clear_error();
            0
        }) {
            Some(v) => v,
            None => {
                if rt::error_code() == 0 {
                    rt::set_error(400, "dict clear: invalid dict handle");
                }
                0
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn dict_key_at(handle: i64, idx: i64) -> i64 {
    rt::guard("dict_key_at", 0, || {
        if idx < 0 {
            rt::set_error(400, "dict key_at: negative index");
            return rt::empty_string();
        }
        match with_dict(handle, "key_at", |d| match d.key_at(idx as usize) {
            Some(k) => {
                rt::clear_error();
                rt::new_string(k)
            }
            None => {
                rt::set_error(400, "dict key_at: index out of bounds");
                rt::empty_string()
            }
        }) {
            Some(s) => s,
            None => {
                if rt::error_code() == 0 {
                    rt::set_error(400, "dict key_at: invalid dict handle");
                }
                rt::empty_string()
            }
        }
    })
}

fn dict_set_val(handle: i64, key_ptr: i64, op: &str, make_val: impl FnOnce() -> Option<DictVal>) -> i64 {
    match with_dict(handle, op, |d| {
        match rt::with_arg_cstr_str(key_ptr, |k| {
            let Some(val) = make_val() else {
                rt::set_error(400, &format!("dict {}: invalid value", op));
                return 0;
            };
            d.set(k, val);
            rt::clear_error();
            1
        }) {
            Some(v) => v,
            None => {
                rt::set_error(400, &format!("dict {}: invalid key", op));
                0
            }
        }
    }) {
        Some(v) => v,
        None => {
            if rt::error_code() == 0 {
                rt::set_error(400, &format!("dict {}: invalid dict handle", op));
            }
            0
        }
    }
}

#[no_mangle]
pub extern "C" fn dict_set_int(handle: i64, key_ptr: i64, val: i64) -> i64 {
    rt::guard("dict_set_int", 0, || {
        dict_set_val(handle, key_ptr, "set_int", || Some(DictVal::Int(val)))
    })
}

#[no_mangle]
pub extern "C" fn dict_set_money(handle: i64, key_ptr: i64, val: i64) -> i64 {
    rt::guard("dict_set_money", 0, || {
        dict_set_val(handle, key_ptr, "set_money", || Some(DictVal::Int(val)))
    })
}

#[no_mangle]
pub extern "C" fn dict_set_float(handle: i64, key_ptr: i64, val: f64) -> i64 {
    rt::guard("dict_set_float", 0, || {
        dict_set_val(handle, key_ptr, "set_float", || Some(DictVal::F64(val)))
    })
}

#[no_mangle]
pub extern "C" fn dict_set_str(handle: i64, key_ptr: i64, val: i64) -> i64 {
    rt::guard("dict_set_str", 0, || {
        dict_set_val(handle, key_ptr, "set_str", || {
            if val == 0 {
                return Some(DictVal::Str(0));
            }
            if !rt::is_type(val, rt::RT_TYPE_STRING) {
                return None;
            }
            Some(DictVal::Str(rt::dup_value(val)))
        })
    })
}

#[no_mangle]
pub extern "C" fn dict_set_bytes(handle: i64, key_ptr: i64, val: i64) -> i64 {
    rt::guard("dict_set_bytes", 0, || {
        dict_set_val(handle, key_ptr, "set_bytes", || {
            if val == 0 {
                return Some(DictVal::Bytes(0));
            }
            if !rt::is_bytes(val) {
                return None;
            }
            Some(DictVal::Bytes(rt::dup_value(val)))
        })
    })
}

fn dict_get_int_common(handle: i64, key_ptr: i64, fb: i64, op: &str, set_not_found: bool) -> i64 {
    match with_dict(handle, op, |d| {
        match rt::with_arg_cstr_str(key_ptr, |k| match d.get(k) {
            Some(DictVal::Int(v)) => {
                rt::clear_error();
                *v
            }
            Some(_) => {
                rt::set_error(400, &format!("dict {}: type mismatch", op));
                fb
            }
            None => {
                if set_not_found {
                    rt::set_error(404, &format!("dict {}: key '{}' not found", op, k));
                } else {
                    rt::clear_error();
                }
                fb
            }
        }) {
            Some(v) => v,
            None => {
                rt::set_error(400, &format!("dict {}: invalid key", op));
                fb
            }
        }
    }) {
        Some(v) => v,
        None => {
            if rt::error_code() == 0 {
                rt::set_error(400, &format!("dict {}: invalid dict handle", op));
            }
            fb
        }
    }
}

#[no_mangle]
pub extern "C" fn dict_get_int(handle: i64, key_ptr: i64) -> i64 {
    rt::guard("dict_get_int", 0, || dict_get_int_common(handle, key_ptr, 0, "get_int", true))
}

#[no_mangle]
pub extern "C" fn dict_get_int_or(handle: i64, key_ptr: i64, fb: i64) -> i64 {
    rt::guard("dict_get_int_or", fb, || dict_get_int_common(handle, key_ptr, fb, "get_int_or", false))
}

#[no_mangle]
pub extern "C" fn dict_get_money(handle: i64, key_ptr: i64) -> i64 {
    rt::guard("dict_get_money", 0, || dict_get_int_common(handle, key_ptr, 0, "get_money", true))
}

#[no_mangle]
pub extern "C" fn dict_get_money_or(handle: i64, key_ptr: i64, fb: i64) -> i64 {
    rt::guard("dict_get_money_or", fb, || dict_get_int_common(handle, key_ptr, fb, "get_money_or", false))
}

fn dict_get_f64_common(handle: i64, key_ptr: i64, fb: f64, op: &str, set_not_found: bool) -> f64 {
    match with_dict(handle, op, |d| {
        match rt::with_arg_cstr_str(key_ptr, |k| match d.get(k) {
            Some(DictVal::F64(v)) => {
                rt::clear_error();
                *v
            }
            Some(_) => {
                rt::set_error(400, &format!("dict {}: type mismatch", op));
                fb
            }
            None => {
                if set_not_found {
                    rt::set_error(404, &format!("dict {}: key '{}' not found", op, k));
                } else {
                    rt::clear_error();
                }
                fb
            }
        }) {
            Some(v) => v,
            None => {
                rt::set_error(400, &format!("dict {}: invalid key", op));
                fb
            }
        }
    }) {
        Some(v) => v,
        None => {
            if rt::error_code() == 0 {
                rt::set_error(400, &format!("dict {}: invalid dict handle", op));
            }
            fb
        }
    }
}

#[no_mangle]
pub extern "C" fn dict_get_float(handle: i64, key_ptr: i64) -> f64 {
    rt::guard_f64("dict_get_float", 0.0, || dict_get_f64_common(handle, key_ptr, 0.0, "get_float", true))
}

#[no_mangle]
pub extern "C" fn dict_get_float_or(handle: i64, key_ptr: i64, fb: f64) -> f64 {
    rt::guard_f64("dict_get_float_or", fb, || dict_get_f64_common(handle, key_ptr, fb, "get_float_or", false))
}

fn dict_get_str_common(handle: i64, key_ptr: i64, fb_ptr: i64, op: &str, set_not_found: bool) -> i64 {
    let dup_fb = || -> i64 {
        if fb_ptr != 0 && rt::is_type(fb_ptr, rt::RT_TYPE_STRING) {
            rt::dup_value(fb_ptr)
        } else {
            rt::empty_string()
        }
    };
    match with_dict(handle, op, |d| {
        match rt::with_arg_cstr_str(key_ptr, |k| match d.get(k) {
            Some(DictVal::Str(p)) => {
                rt::clear_error();
                if *p == 0 {
                    rt::empty_string()
                } else {
                    rt::dup_value(*p)
                }
            }
            Some(_) => {
                rt::set_error(400, &format!("dict {}: type mismatch", op));
                dup_fb()
            }
            None => {
                if set_not_found {
                    rt::set_error(404, &format!("dict {}: key '{}' not found", op, k));
                } else {
                    rt::clear_error();
                }
                dup_fb()
            }
        }) {
            Some(v) => v,
            None => {
                rt::set_error(400, &format!("dict {}: invalid key", op));
                dup_fb()
            }
        }
    }) {
        Some(v) => v,
        None => {
            if rt::error_code() == 0 {
                rt::set_error(400, &format!("dict {}: invalid dict handle", op));
            }
            dup_fb()
        }
    }
}

#[no_mangle]
pub extern "C" fn dict_get_str(handle: i64, key_ptr: i64) -> i64 {
    rt::guard("dict_get_str", 0, || dict_get_str_common(handle, key_ptr, 0, "get_str", true))
}

#[no_mangle]
pub extern "C" fn dict_get_str_or(handle: i64, key_ptr: i64, fb_ptr: i64) -> i64 {
    rt::guard("dict_get_str_or", 0, || dict_get_str_common(handle, key_ptr, fb_ptr, "get_str_or", false))
}

#[no_mangle]
pub extern "C" fn dict_get_bytes(handle: i64, key_ptr: i64) -> i64 {
    rt::guard("dict_get_bytes", 0, || {
        match with_dict(handle, "get_bytes", |d| {
            match rt::with_arg_cstr_str(key_ptr, |k| match d.get(k) {
                Some(DictVal::Bytes(p)) => {
                    rt::clear_error();
                    if *p == 0 {
                        0
                    } else {
                        rt::dup_value(*p)
                    }
                }
                Some(_) => {
                    rt::set_error(400, "dict get_bytes: type mismatch");
                    0
                }
                None => {
                    rt::set_error(404, &format!("dict get_bytes: key '{}' not found", k));
                    0
                }
            }) {
                Some(v) => v,
                None => {
                    rt::set_error(400, "dict get_bytes: invalid key");
                    0
                }
            }
        }) {
            Some(v) => v,
            None => {
                if rt::error_code() == 0 {
                    rt::set_error(400, "dict get_bytes: invalid dict handle");
                }
                0
            }
        }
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
    fn dict_crud_insertion_order_and_errors() {
        let d = dict_new();
        assert_ne!(d, 0);
        assert_eq!(dict_len(d), 0);

        let k1 = rt::new_string("cash");
        let k2 = rt::new_string("rent");
        let k3 = rt::new_string("memo");
        let k4 = rt::new_string("rate");
        let v_memo = rt::new_string("paid");
        let v_memo2 = rt::new_string("updated");
        let fb = rt::new_string("none");

        assert_eq!(dict_set_int(d, k1, 100), 1);
        assert_eq!(dict_set_money(d, k2, 250_000), 1);
        assert_eq!(dict_set_str(d, k3, v_memo), 1);
        assert_eq!(dict_set_float(d, k4, 1.25), 1);
        assert_eq!(dict_len(d), 4);
        assert_eq!(dict_has(d, k1), 1);

        // Overwrite preserves insertion order and drops old string
        assert_eq!(dict_set_str(d, k3, v_memo2), 1);
        assert_eq!(dict_len(d), 4);
        assert_eq!(take_str(dict_get_str(d, k3)), "updated");
        assert_eq!(dict_get_int(d, k1), 100);
        assert_eq!(dict_get_money(d, k2), 250_000);
        assert!((dict_get_float(d, k4) - 1.25).abs() < 1e-9);

        // Insertion order preserved
        assert_eq!(take_str(dict_key_at(d, 0)), "cash");
        assert_eq!(take_str(dict_key_at(d, 1)), "rent");
        assert_eq!(take_str(dict_key_at(d, 2)), "memo");
        assert_eq!(take_str(dict_key_at(d, 3)), "rate");

        // Remove middle key and verify compaction preserves remaining order
        assert_eq!(dict_remove(d, k2), 1);
        assert_eq!(dict_remove(d, k2), 0);
        assert_eq!(dict_len(d), 3);
        assert_eq!(take_str(dict_key_at(d, 0)), "cash");
        assert_eq!(take_str(dict_key_at(d, 1)), "memo");
        assert_eq!(take_str(dict_key_at(d, 2)), "rate");

        // Fallback vs 404 vs 400 type mismatch
        assert_eq!(dict_get_int_or(d, k2, -1), -1);
        assert_eq!(rt::error_code(), 0);
        assert_eq!(take_str(dict_get_str_or(d, k2, fb)), "none");
        assert_eq!(rt::error_code(), 0);
        assert_eq!(dict_get_int(d, k2), 0);
        assert_eq!(rt::error_code(), 404);
        assert_eq!(dict_get_int(d, k3), 0);
        assert_eq!(rt::error_code(), 400);

        for p in [k1, k2, k3, k4, v_memo, v_memo2, fb, d] {
            rt::drop_value(p);
        }
    }
}
