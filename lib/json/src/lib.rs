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
use std::ffi::c_long;
use std::mem::size_of;

mod money;
mod soa_pack;
mod soa_unpack;

use soa_pack::push_json_str;

pub use soa_pack::{llm_pack, llm_pack_row, llm_pack_rows};
pub use soa_unpack::llm_unpack;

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

// ------------------------------------------------------------ json_* API

#[no_mangle]
pub extern "C" fn json_parse(str_ptr: i64) -> i64 {
    rt::guard("json_parse", 0, || {
        let parsed = rt::with_arg_cstr_str(str_ptr, |s| serde_json::from_str::<Value>(s));
        let val = match parsed {
            Some(Ok(v)) => v,
            Some(Err(e)) => {
                rt::set_error(400, &format!("json parse: {}", e));
                return 0;
            }
            None => {
                rt::set_error(400, "json parse: null or invalid utf-8 input");
                return 0;
            }
        };
        let boxed = Box::into_raw(Box::new(val));
        let h = json_handle(boxed, 0);
        if h == 0 {
            // SAFETY: `json_handle` failed so `boxed` is still uniquely owned here.
            drop(unsafe { Box::from_raw(boxed) });
            rt::set_error(500, "json parse: allocation failed");
            return 0;
        }
        rt::clear_error();
        h
    })
}

#[no_mangle]
pub extern "C" fn json_stringify(handle: i64) -> i64 {
    rt::guard("json_stringify", 0, || {
        match with_json(handle, |_, node| {
            let s = serde_json::to_string(node).unwrap_or_default();
            rt::clear_error();
            rt::new_string(&s)
        }) {
            Some(s) => s,
            None => {
                rt::set_error(400, "json stringify: invalid handle");
                rt::empty_string()
            }
        }
    })
}

fn with_obj_field<R>(
    op: &str,
    handle: i64,
    key_ptr: i64,
    default: impl FnOnce() -> R,
    f: impl FnOnce(i64, &Value) -> R,
) -> R {
    let Some(res) = with_json(handle, |root, node| {
        let Some(obj) = node.as_object() else {
            rt::set_error(400, &format!("json {}: value is not an object", op));
            return None;
        };
        let Some(key_res) = rt::with_arg_cstr_str(key_ptr, |key| match obj.get(key) {
            Some(item) => Some(f(root, item)),
            None => {
                rt::set_error(404, &format!("json {}: key '{}' not found", op, key));
                None
            }
        }) else {
            rt::set_error(400, &format!("json {}: invalid key", op));
            return None;
        };
        key_res
    }) else {
        rt::set_error(400, &format!("json {}: invalid handle", op));
        return default();
    };
    match res {
        Some(v) => v,
        None => default(),
    }
}

fn value_as_int(node: &Value) -> Option<i64> {
    match node {
        Value::Number(n) => n.as_i64().or_else(|| {
            n.as_f64().and_then(|d| {
                if d.is_finite() {
                    Some(d as i64)
                } else {
                    None
                }
            })
        }),
        _ => None,
    }
}

#[no_mangle]
pub extern "C" fn json_get(handle: i64, key_ptr: i64) -> i64 {
    rt::guard("json_get", 0, || {
        with_obj_field("get", handle, key_ptr, || 0, |root, item| {
            let h = json_child(root, item);
            if h == 0 {
                rt::set_error(500, "json get: allocation failed");
            } else {
                rt::clear_error();
            }
            h
        })
    })
}

#[no_mangle]
pub extern "C" fn json_get_int(handle: i64, key_ptr: i64) -> i64 {
    rt::guard("json_get_int", 0, || {
        with_obj_field("get_int", handle, key_ptr, || 0, |_, item| {
            if let Some(v) = value_as_int(item) {
                rt::clear_error();
                v
            } else {
                rt::set_error(400, "json get_int: expected number");
                0
            }
        })
    })
}

#[no_mangle]
pub extern "C" fn json_get_float(handle: i64, key_ptr: i64) -> f64 {
    rt::guard_f64("json_get_float", 0.0, || {
        with_obj_field("get_float", handle, key_ptr, || 0.0, |_, item| {
            if let Some(v) = item.as_f64() {
                rt::clear_error();
                v
            } else {
                rt::set_error(400, "json get_float: expected number");
                0.0
            }
        })
    })
}

#[no_mangle]
pub extern "C" fn json_get_bool(handle: i64, key_ptr: i64) -> i64 {
    rt::guard("json_get_bool", 0, || {
        with_obj_field("get_bool", handle, key_ptr, || 0, |_, item| {
            if let Some(b) = item.as_bool() {
                rt::clear_error();
                i64::from(b)
            } else {
                rt::set_error(400, "json get_bool: expected bool");
                0
            }
        })
    })
}

#[no_mangle]
pub extern "C" fn json_get_money(handle: i64, key_ptr: i64) -> i64 {
    rt::guard("json_get_money", 0, || {
        with_obj_field("get_money", handle, key_ptr, || 0, |_, item| {
            if let Some(m) = soa_unpack::value_to_money(item) {
                rt::clear_error();
                m
            } else {
                rt::set_error(400, "json get_money: expected money number or decimal string");
                0
            }
        })
    })
}

#[no_mangle]
pub extern "C" fn json_get_str(handle: i64, key_ptr: i64) -> i64 {
    rt::guard("json_get_str", 0, || {
        with_obj_field("get_str", handle, key_ptr, rt::empty_string, |_, item| {
            if let Some(s) = item.as_str() {
                rt::clear_error();
                rt::new_string(s)
            } else {
                rt::set_error(400, "json get_str: expected string");
                rt::empty_string()
            }
        })
    })
}

#[no_mangle]
pub extern "C" fn json_get_obj(handle: i64, key_ptr: i64) -> i64 {
    rt::guard("json_get_obj", 0, || {
        with_obj_field("get_obj", handle, key_ptr, || 0, |root, item| {
            if item.is_object() {
                let h = json_child(root, item);
                if h == 0 {
                    rt::set_error(500, "json get_obj: allocation failed");
                } else {
                    rt::clear_error();
                }
                h
            } else {
                rt::set_error(400, "json get_obj: expected object");
                0
            }
        })
    })
}

#[no_mangle]
pub extern "C" fn json_get_arr(handle: i64, key_ptr: i64) -> i64 {
    rt::guard("json_get_arr", 0, || {
        with_obj_field("get_arr", handle, key_ptr, || 0, |root, item| {
            if item.is_array() {
                let h = json_child(root, item);
                if h == 0 {
                    rt::set_error(500, "json get_arr: allocation failed");
                } else {
                    rt::clear_error();
                }
                h
            } else {
                rt::set_error(400, "json get_arr: expected array");
                0
            }
        })
    })
}

#[no_mangle]
pub extern "C" fn json_has(handle: i64, key_ptr: i64) -> i64 {
    rt::guard("json_has", 0, || {
        match with_json(handle, |_, node| {
            let Some(obj) = node.as_object() else {
                rt::set_error(400, "json has: value is not an object");
                return 0;
            };
            match rt::with_arg_cstr_str(key_ptr, |key| {
                rt::clear_error();
                i64::from(obj.contains_key(key))
            }) {
                Some(v) => v,
                None => {
                    rt::set_error(400, "json has: invalid key");
                    0
                }
            }
        }) {
            Some(v) => v,
            None => {
                rt::set_error(400, "json has: invalid handle");
                0
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn json_is_null(handle: i64) -> i64 {
    rt::guard("json_is_null", 0, || {
        match with_json(handle, |_, node| {
            rt::clear_error();
            i64::from(node.is_null())
        }) {
            Some(v) => v,
            None => {
                rt::set_error(400, "json is_null: invalid handle");
                0
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn json_type_of(handle: i64) -> i64 {
    rt::guard("json_type_of", 0, || {
        match with_json(handle, |_, node| {
            rt::clear_error();
            let ty = match node {
                Value::Null => "null",
                Value::Bool(_) => "bool",
                Value::Number(_) => "number",
                Value::String(_) => "string",
                Value::Array(_) => "array",
                Value::Object(_) => "object",
            };
            rt::new_string(ty)
        }) {
            Some(s) => s,
            None => {
                rt::set_error(400, "json type_of: invalid handle");
                rt::empty_string()
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn json_as_int(handle: i64) -> i64 {
    rt::guard("json_as_int", 0, || {
        match with_json(handle, |_, node| {
            if let Some(v) = value_as_int(node) {
                rt::clear_error();
                v
            } else {
                rt::set_error(400, "json as_int: expected number");
                0
            }
        }) {
            Some(v) => v,
            None => {
                rt::set_error(400, "json as_int: invalid handle");
                0
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn json_as_float(handle: i64) -> f64 {
    rt::guard_f64("json_as_float", 0.0, || {
        match with_json(handle, |_, node| {
            if let Some(v) = node.as_f64() {
                rt::clear_error();
                v
            } else {
                rt::set_error(400, "json as_float: expected number");
                0.0
            }
        }) {
            Some(v) => v,
            None => {
                rt::set_error(400, "json as_float: invalid handle");
                0.0
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn json_as_bool(handle: i64) -> i64 {
    rt::guard("json_as_bool", 0, || {
        match with_json(handle, |_, node| {
            if let Some(b) = node.as_bool() {
                rt::clear_error();
                i64::from(b)
            } else {
                rt::set_error(400, "json as_bool: expected bool");
                0
            }
        }) {
            Some(v) => v,
            None => {
                rt::set_error(400, "json as_bool: invalid handle");
                0
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn json_as_money(handle: i64) -> i64 {
    rt::guard("json_as_money", 0, || {
        match with_json(handle, |_, node| {
            if let Some(m) = soa_unpack::value_to_money(node) {
                rt::clear_error();
                m
            } else {
                rt::set_error(400, "json as_money: expected money number or decimal string");
                0
            }
        }) {
            Some(v) => v,
            None => {
                rt::set_error(400, "json as_money: invalid handle");
                0
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn json_as_str(handle: i64) -> i64 {
    rt::guard("json_as_str", 0, || {
        match with_json(handle, |_, node| {
            if let Some(s) = node.as_str() {
                rt::clear_error();
                rt::new_string(s)
            } else {
                rt::set_error(400, "json as_str: expected string");
                rt::empty_string()
            }
        }) {
            Some(s) => s,
            None => {
                rt::set_error(400, "json as_str: invalid handle");
                rt::empty_string()
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn json_obj_len(handle: i64) -> i64 {
    rt::guard("json_obj_len", 0, || {
        match with_json(handle, |_, node| {
            if let Some(obj) = node.as_object() {
                rt::clear_error();
                obj.len() as i64
            } else {
                rt::set_error(400, "json obj_len: value is not an object");
                0
            }
        }) {
            Some(v) => v,
            None => {
                rt::set_error(400, "json obj_len: invalid handle");
                0
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn json_obj_key(handle: i64, index: i64) -> i64 {
    rt::guard("json_obj_key", 0, || {
        if index < 0 {
            rt::set_error(400, "json obj_key: negative index");
            return rt::empty_string();
        }
        match with_json(handle, |_, node| {
            let Some(obj) = node.as_object() else {
                rt::set_error(400, "json obj_key: value is not an object");
                return rt::empty_string();
            };
            match obj.keys().nth(index as usize) {
                Some(k) => {
                    rt::clear_error();
                    rt::new_string(k)
                }
                None => {
                    rt::set_error(400, "json obj_key: index out of bounds");
                    rt::empty_string()
                }
            }
        }) {
            Some(s) => s,
            None => {
                rt::set_error(400, "json obj_key: invalid handle");
                rt::empty_string()
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn json_arr_len(handle: i64) -> i64 {
    rt::guard("json_arr_len", 0, || {
        match with_json(handle, |_, node| {
            if let Some(arr) = node.as_array() {
                rt::clear_error();
                arr.len() as i64
            } else {
                rt::set_error(400, "json arr_len: value is not an array");
                0
            }
        }) {
            Some(v) => v,
            None => {
                rt::set_error(400, "json arr_len: invalid handle");
                0
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn json_arr_get(handle: i64, index: i64) -> i64 {
    rt::guard("json_arr_get", 0, || {
        if index < 0 {
            rt::set_error(400, "json arr_get: negative index");
            return 0;
        }
        match with_json(handle, |root, node| {
            let Some(arr) = node.as_array() else {
                rt::set_error(400, "json arr_get: value is not an array");
                return 0;
            };
            match arr.get(index as usize) {
                Some(item) => {
                    let h = json_child(root, item);
                    if h == 0 {
                        rt::set_error(500, "json arr_get: allocation failed");
                    } else {
                        rt::clear_error();
                    }
                    h
                }
                None => {
                    rt::set_error(400, "json arr_get: index out of bounds");
                    0
                }
            }
        }) {
            Some(v) => v,
            None => {
                rt::set_error(400, "json arr_get: invalid handle");
                0
            }
        }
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
    fn problem_details_strips_query_and_escapes() {
        let s = problem_details(403, "Forbidden", "bad \"quote\"", "/invoices/1?token=secret");
        assert_eq!(
            s,
            "{\"type\":\"about:blank\",\"title\":\"Forbidden\",\"status\":403,\"detail\":\"bad \\\"quote\\\"\",\"instance\":\"/invoices/1\"}"
        );
    }

    #[test]
    fn json_handle_tree_and_child_refcounting() {
        let root_str = rt::new_string("{\"items\":[{\"id\":7}]}");
        let root = json_parse(root_str);
        assert_ne!(root, 0);
        let arr = json_get_arr(root, rt::new_string("items"));
        assert_eq!(json_arr_len(arr), 1);
        let elem = json_arr_get(arr, 0);
        let key_id = rt::new_string("id");
        assert_eq!(json_get_int(elem, key_id), 7);
        assert_eq!(json_arr_get(arr, 5), 0);
        assert_eq!(json_arr_get(arr, -1), 0);
        rt::drop_value(key_id);
        rt::drop_value(elem);
        rt::drop_value(arr);
        rt::drop_value(root);
        rt::drop_value(root_str);
    }

    #[test]
    fn json_parse_sets_error_on_invalid_and_clears_on_valid() {
        let bad = rt::new_string("{not json");
        assert_eq!(json_parse(bad), 0);
        assert_eq!(rt::error_code(), 400);
        assert!(rt::error_msg().contains("json parse"), "{}", rt::error_msg());

        let good = rt::new_string("{\"ok\":true}");
        let h = json_parse(good);
        assert_ne!(h, 0);
        assert_eq!(rt::error_code(), 0);
        rt::drop_value(h);
        rt::drop_value(good);
        rt::drop_value(bad);
    }

    #[test]
    fn json_getters_complete_positive_and_negative() {
        let doc_str = rt::new_string(
            r#"{"active":true,"disabled":false,"price":19.99,"fee":"0.50","sci":1e2,"bad_money":"1.23456","nothing":null,"count":42,"ratio":2.5,"name":"Ada","nums":[10,20],"flags":[true,false],"tags":["x","y"],"amounts":[1.25,"3.50"],"meta":{"b":2,"a":1}}"#,
        );
        let root = json_parse(doc_str);
        assert_ne!(root, 0);

        let k = |s: &str| rt::new_string(s);
        let read_str = |ptr: i64| -> String {
            let out = rt::with_arg_cstr_str(ptr, |s| s.to_string()).unwrap_or_default();
            rt::drop_value(ptr);
            out
        };

        // Group 1: get_bool, get_money, get, has, is_null
        let ka = k("active");
        let kd = k("disabled");
        let kp = k("price");
        let kf = k("fee");
        let ks = k("sci");
        let kbm = k("bad_money");
        let kn = k("nothing");
        let km = k("missing");
        let kc = k("count");

        assert_eq!(json_get_bool(root, ka), 1);
        assert_eq!(rt::error_code(), 0);
        assert_eq!(json_get_bool(root, kd), 0);
        assert_eq!(rt::error_code(), 0);

        assert_eq!(json_get_money(root, kp), 199_900);
        assert_eq!(rt::error_code(), 0);
        assert_eq!(json_get_money(root, kf), 5_000);
        assert_eq!(rt::error_code(), 0);
        assert_eq!(json_get_money(root, ks), 1_000_000);
        assert_eq!(rt::error_code(), 0);

        assert_eq!(json_has(root, ka), 1);
        assert_eq!(json_has(root, kn), 1);
        assert_eq!(json_has(root, km), 0);
        assert_eq!(rt::error_code(), 0);

        let null_node = json_get(root, kn);
        assert_ne!(null_node, 0);
        assert_eq!(json_is_null(null_node), 1);
        assert_eq!(read_str(json_type_of(null_node)), "null");
        rt::drop_value(null_node);

        let active_node = json_get(root, ka);
        assert_eq!(json_is_null(active_node), 0);
        assert_eq!(read_str(json_type_of(active_node)), "bool");
        assert_eq!(json_as_bool(active_node), 1);
        rt::drop_value(active_node);

        // Group 2: primitive array extraction & top-level scalar extraction
        let k_tags = k("tags");
        let tags = json_get_arr(root, k_tags);
        let t0 = json_arr_get(tags, 0);
        assert_eq!(read_str(json_type_of(t0)), "string");
        assert_eq!(read_str(json_as_str(t0)), "x");
        rt::drop_value(t0);
        rt::drop_value(tags);
        rt::drop_value(k_tags);

        let k_nums = k("nums");
        let nums = json_get_arr(root, k_nums);
        let n1 = json_arr_get(nums, 1);
        assert_eq!(read_str(json_type_of(n1)), "number");
        assert_eq!(json_as_int(n1), 20);
        assert!((json_as_float(n1) - 20.0).abs() < 1e-9);
        rt::drop_value(n1);
        rt::drop_value(nums);
        rt::drop_value(k_nums);

        let k_flags = k("flags");
        let flags = json_get_arr(root, k_flags);
        let f0 = json_arr_get(flags, 0);
        let f1 = json_arr_get(flags, 1);
        assert_eq!(json_as_bool(f0), 1);
        assert_eq!(json_as_bool(f1), 0);
        rt::drop_value(f0);
        rt::drop_value(f1);
        rt::drop_value(flags);
        rt::drop_value(k_flags);

        let k_amounts = k("amounts");
        let amounts = json_get_arr(root, k_amounts);
        let a0 = json_arr_get(amounts, 0);
        let a1 = json_arr_get(amounts, 1);
        assert_eq!(json_as_money(a0), 12_500);
        assert_eq!(json_as_money(a1), 35_000);
        rt::drop_value(a0);
        rt::drop_value(a1);
        rt::drop_value(amounts);
        rt::drop_value(k_amounts);

        // Group 3: object key enumeration (deterministic BTreeMap order: "a", "b")
        let k_meta = k("meta");
        let meta = json_get_obj(root, k_meta);
        assert_eq!(read_str(json_type_of(meta)), "object");
        assert_eq!(json_obj_len(meta), 2);
        assert_eq!(read_str(json_obj_key(meta, 0)), "a");
        assert_eq!(read_str(json_obj_key(meta, 1)), "b");
        assert_eq!(rt::error_code(), 0);

        // Negative cases: missing key (404), wrong type (400), OOB (400), invalid handle (400)
        assert_eq!(json_get_bool(root, km), 0);
        assert_eq!(rt::error_code(), 404);
        assert_eq!(json_get_bool(root, kc), 0);
        assert_eq!(rt::error_code(), 400);
        assert_eq!(json_get_money(root, kbm), 0);
        assert_eq!(rt::error_code(), 400);
        assert_eq!(json_get_money(root, ka), 0);
        assert_eq!(rt::error_code(), 400);
        assert_eq!(json_get(root, km), 0);
        assert_eq!(rt::error_code(), 404);

        assert_eq!(json_as_bool(meta), 0);
        assert_eq!(rt::error_code(), 400);
        assert_eq!(json_as_int(meta), 0);
        assert_eq!(rt::error_code(), 400);
        assert_eq!(json_as_float(meta), 0.0);
        assert_eq!(rt::error_code(), 400);
        assert_eq!(read_str(json_as_str(meta)), "");
        assert_eq!(rt::error_code(), 400);
        assert_eq!(json_as_money(meta), 0);
        assert_eq!(rt::error_code(), 400);

        assert_eq!(read_str(json_obj_key(meta, -1)), "");
        assert_eq!(rt::error_code(), 400);
        assert_eq!(read_str(json_obj_key(meta, 2)), "");
        assert_eq!(rt::error_code(), 400);
        assert_eq!(json_arr_len(meta), 0);
        assert_eq!(rt::error_code(), 400);
        assert_eq!(json_arr_get(meta, 0), 0);
        assert_eq!(rt::error_code(), 400);

        // Invalid / null handle checks
        assert_eq!(json_has(0, ka), 0);
        assert_eq!(rt::error_code(), 400);
        assert_eq!(json_is_null(0), 0);
        assert_eq!(rt::error_code(), 400);
        assert_eq!(read_str(json_type_of(0)), "");
        assert_eq!(rt::error_code(), 400);
        assert_eq!(json_obj_len(0), 0);
        assert_eq!(rt::error_code(), 400);

        rt::drop_value(meta);
        rt::drop_value(k_meta);
        for key in [ka, kd, kp, kf, ks, kbm, kn, km, kc] {
            rt::drop_value(key);
        }
        rt::drop_value(root);
        rt::drop_value(doc_str);
    }

    #[test]
    fn fuzz_json_parse_and_unpack_never_panic() {
        let mut state: u64 = 0x4A53_4F4E_F022_0002;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let frags = [
            "{", "}", "[", "]", ":", ",", "\"", "\\", "\\u0000", "null", "true", "false",
            "123", "-99.95", "1e999", "\"abc\"", "\"SGVsbG8=\"", "!", "\n", "\t", "k",
        ];
        let types = [
            money::FieldType::Int,
            money::FieldType::Money,
            money::FieldType::F64,
            money::FieldType::Bool,
            money::FieldType::Str,
            money::FieldType::Bytes,
            money::FieldType::Json,
        ];
        for i in 0..1100usize {
            let n_toks = 1 + (next() as usize % 20);
            let mut s = String::new();
            for _ in 0..n_toks {
                s.push_str(frags[next() as usize % frags.len()]);
            }
            let _ = problem_details((i % 600) as i32, &s, &s, &s);
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&s) {
                for &ty in &types {
                    if let Ok((cell, owned)) = soa_unpack::unpack_cell(ty, "f", Some(&val)) {
                        if owned && cell != 0 {
                            rt::drop_value(cell as i64);
                        }
                    }
                }
            } else {
                let raw = rt::new_string(&s);
                let parsed = json_parse(raw);
                if parsed != 0 {
                    rt::drop_value(parsed);
                }
                rt::drop_value(raw);
            }
        }
    }
}
