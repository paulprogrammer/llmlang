//! Typed environment variable configuration helpers (`I env ...`).

use llm_rt_sys as rt;

fn read_nonempty_env(key_ptr: i64) -> Option<String> {
    rt::with_arg_cstr_str(key_ptr, |k| std::env::var(k).ok())
        .flatten()
        .filter(|v| !v.is_empty())
}

#[no_mangle]
pub extern "C" fn env_get(key: i64) -> i64 {
    rt::guard("env_get", 0, || {
        rt::clear_error();
        match rt::with_arg_cstr_str(key, |k| std::env::var(k).ok()).flatten() {
            Some(v) => rt::new_string(&v),
            None => rt::empty_string(),
        }
    })
}

#[no_mangle]
pub extern "C" fn env_get_or(key: i64, fallback: i64) -> i64 {
    rt::guard("env_get_or", 0, || {
        rt::clear_error();
        if let Some(v) = read_nonempty_env(key) {
            return rt::new_string(&v);
        }
        rt::with_arg_cstr_str(fallback, rt::new_string).unwrap_or_else(rt::empty_string)
    })
}

#[no_mangle]
pub extern "C" fn env_get_int_or(key: i64, fallback: i64, min_val: i64) -> i64 {
    rt::guard("env_get_int_or", fallback, || {
        rt::clear_error();
        let Some(v) = read_nonempty_env(key) else {
            return fallback;
        };
        match v.parse::<i64>() {
            Ok(n) if n >= min_val => n,
            _ => fallback,
        }
    })
}

#[no_mangle]
pub extern "C" fn env_get_bool_or(key: i64, fallback: i64) -> i64 {
    let fb = i64::from(fallback != 0);
    rt::guard("env_get_bool_or", fb, || {
        rt::clear_error();
        let Some(v) = read_nonempty_env(key) else {
            return fb;
        };
        match v.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => 1,
            "0" | "false" | "no" | "off" => 0,
            _ => fb,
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
    fn env_helpers_cover_unset_empty_bounds_and_bools() {
        let k_unset = rt::new_string("LLM_UNIT_ENV_94_UNSET");
        let k_empty = rt::new_string("LLM_UNIT_ENV_94_EMPTY");
        let k_str = rt::new_string("LLM_UNIT_ENV_94_STR");
        let k_int = rt::new_string("LLM_UNIT_ENV_94_INT");
        let k_neg = rt::new_string("LLM_UNIT_ENV_94_NEG");
        let k_bad_int = rt::new_string("LLM_UNIT_ENV_94_BAD_INT");
        let k_over = rt::new_string("LLM_UNIT_ENV_94_OVER");
        let k_bool_t = rt::new_string("LLM_UNIT_ENV_94_BOOL_T");
        let k_bool_f = rt::new_string("LLM_UNIT_ENV_94_BOOL_F");
        let k_bool_bad = rt::new_string("LLM_UNIT_ENV_94_BOOL_BAD");
        let fb = rt::new_string("default_val");

        std::env::remove_var("LLM_UNIT_ENV_94_UNSET");
        std::env::set_var("LLM_UNIT_ENV_94_EMPTY", "");
        std::env::set_var("LLM_UNIT_ENV_94_STR", "prod");
        std::env::set_var("LLM_UNIT_ENV_94_INT", "8080");
        std::env::set_var("LLM_UNIT_ENV_94_NEG", "-5");
        std::env::set_var("LLM_UNIT_ENV_94_BAD_INT", "12px");
        std::env::set_var("LLM_UNIT_ENV_94_OVER", "99999999999999999999999");
        std::env::set_var("LLM_UNIT_ENV_94_BOOL_T", " YeS ");
        std::env::set_var("LLM_UNIT_ENV_94_BOOL_F", "Off");
        std::env::set_var("LLM_UNIT_ENV_94_BOOL_BAD", "maybe");

        rt::set_error(500, "stale");
        assert_eq!(take_str(env_get(k_unset)), "");
        assert_eq!(rt::error_code(), 0);
        assert_eq!(take_str(env_get(k_str)), "prod");
        assert_eq!(take_str(env_get(0)), "");

        rt::set_error(500, "stale");
        assert_eq!(take_str(env_get_or(k_unset, fb)), "default_val");
        assert_eq!(rt::error_code(), 0);
        assert_eq!(take_str(env_get_or(k_empty, fb)), "default_val");
        assert_eq!(take_str(env_get_or(k_str, fb)), "prod");

        rt::set_error(500, "stale");
        assert_eq!(env_get_int_or(k_unset, 3000, 1), 3000);
        assert_eq!(rt::error_code(), 0);
        assert_eq!(env_get_int_or(k_empty, 3000, 1), 3000);
        assert_eq!(env_get_int_or(k_int, 3000, 1), 8080);
        assert_eq!(env_get_int_or(k_int, 3000, 8080), 8080);
        assert_eq!(env_get_int_or(k_int, 3000, 9000), 3000);
        assert_eq!(env_get_int_or(k_neg, 10, -10), -5);
        assert_eq!(env_get_int_or(k_neg, 10, 0), 10);
        assert_eq!(env_get_int_or(k_bad_int, 42, 0), 42);
        assert_eq!(env_get_int_or(k_over, 42, 0), 42);
        assert_eq!(rt::error_code(), 0);

        rt::set_error(500, "stale");
        assert_eq!(env_get_bool_or(k_unset, 1), 1);
        assert_eq!(env_get_bool_or(k_empty, 0), 0);
        assert_eq!(env_get_bool_or(k_bool_t, 0), 1);
        assert_eq!(env_get_bool_or(k_bool_f, 1), 0);
        assert_eq!(env_get_bool_or(k_bool_bad, 1), 1);
        assert_eq!(env_get_bool_or(k_bool_bad, 0), 0);
        assert_eq!(rt::error_code(), 0);

        for v in [
            k_unset, k_empty, k_str, k_int, k_neg, k_bad_int, k_over, k_bool_t, k_bool_f,
            k_bool_bad, fb,
        ] {
            rt::drop_value(v);
        }
    }
}
