use llm_rt_sys as rt;
use serde_json::Value;

use crate::{json_child, json_handle, money::value_to_money, with_json};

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
            if let Some(m) = value_to_money(item) {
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
            if let Some(m) = value_to_money(node) {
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
pub extern "C" fn json_keys(handle: i64) -> i64 {
    rt::guard("json_keys", 0, || {
        match with_json(handle, |_, node| {
            let Some(obj) = node.as_object() else {
                rt::set_error(400, "json keys: value is not an object");
                return 0;
            };
            let arr = Value::Array(obj.keys().map(|k| Value::String(k.clone())).collect());
            let boxed = Box::into_raw(Box::new(arr));
            let h = json_handle(boxed, 0);
            if h == 0 {
                // SAFETY: `json_handle` failed so `boxed` is still uniquely owned here.
                drop(unsafe { Box::from_raw(boxed) });
                rt::set_error(500, "json keys: allocation failed");
                return 0;
            }
            rt::clear_error();
            h
        }) {
            Some(v) => v,
            None => {
                rt::set_error(400, "json keys: invalid handle");
                0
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

#[no_mangle]
pub extern "C" fn json_arr_contains_str(handle: i64, target_ptr: i64) -> i64 {
    rt::guard("json_arr_contains_str", 0, || {
        let Some(res) = with_json(handle, |_, node| {
            let Some(arr) = node.as_array() else {
                rt::set_error(400, "json arr_contains_str: value is not an array");
                return 0;
            };
            let Some(found) = rt::with_arg_cstr_str(target_ptr, |target| {
                arr.iter().any(|v| v.as_str() == Some(target))
            }) else {
                rt::set_error(400, "json arr_contains_str: invalid target");
                return 0;
            };
            rt::clear_error();
            i64::from(found)
        }) else {
            rt::set_error(400, "json arr_contains_str: invalid handle");
            return 0;
        };
        res
    })
}
