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
        with_json(handle, |_, node| {
            let s = serde_json::to_string(node).unwrap_or_default();
            rt::new_string(&s)
        })
        .unwrap_or_else(rt::empty_string)
    })
}

#[no_mangle]
pub extern "C" fn json_get_int(handle: i64, key_ptr: i64) -> i64 {
    rt::guard("json_get_int", 0, || {
        with_json(handle, |_, node| {
            rt::with_arg_cstr_str(key_ptr, |key| match node.get(key) {
                Some(Value::Number(n)) => n
                    .as_i64()
                    .or_else(|| n.as_f64().map(|d| d as i64))
                    .unwrap_or(0),
                _ => 0,
            })
            .unwrap_or(0)
        })
        .unwrap_or(0)
    })
}

#[no_mangle]
pub extern "C" fn json_get_float(handle: i64, key_ptr: i64) -> f64 {
    rt::guard_f64("json_get_float", 0.0, || {
        with_json(handle, |_, node| {
            rt::with_arg_cstr_str(key_ptr, |key| match node.get(key) {
                Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
                _ => 0.0,
            })
            .unwrap_or(0.0)
        })
        .unwrap_or(0.0)
    })
}

#[no_mangle]
pub extern "C" fn json_get_str(handle: i64, key_ptr: i64) -> i64 {
    rt::guard("json_get_str", 0, || {
        with_json(handle, |_, node| {
            rt::with_arg_cstr_str(key_ptr, |key| match node.get(key) {
                Some(Value::String(s)) => rt::new_string(s),
                _ => rt::empty_string(),
            })
            .unwrap_or_else(rt::empty_string)
        })
        .unwrap_or_else(rt::empty_string)
    })
}

#[no_mangle]
pub extern "C" fn json_get_obj(handle: i64, key_ptr: i64) -> i64 {
    rt::guard("json_get_obj", 0, || {
        with_json(handle, |root, node| {
            rt::with_arg_cstr_str(key_ptr, |key| match node.get(key) {
                Some(item) if item.is_object() => json_child(root, item),
                _ => 0,
            })
            .unwrap_or(0)
        })
        .unwrap_or(0)
    })
}

#[no_mangle]
pub extern "C" fn json_get_arr(handle: i64, key_ptr: i64) -> i64 {
    rt::guard("json_get_arr", 0, || {
        with_json(handle, |root, node| {
            rt::with_arg_cstr_str(key_ptr, |key| match node.get(key) {
                Some(item) if item.is_array() => json_child(root, item),
                _ => 0,
            })
            .unwrap_or(0)
        })
        .unwrap_or(0)
    })
}

#[no_mangle]
pub extern "C" fn json_arr_len(handle: i64) -> i64 {
    rt::guard("json_arr_len", 0, || {
        with_json(handle, |_, node| node.as_array().map(|a| a.len() as i64).unwrap_or(0))
            .unwrap_or(0)
    })
}

#[no_mangle]
pub extern "C" fn json_arr_get(handle: i64, index: i64) -> i64 {
    rt::guard("json_arr_get", 0, || {
        if index < 0 {
            return 0;
        }
        with_json(handle, |root, node| {
            match node.as_array().and_then(|a| a.get(index as usize)) {
                Some(item) => json_child(root, item),
                None => 0,
            }
        })
        .unwrap_or(0)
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
