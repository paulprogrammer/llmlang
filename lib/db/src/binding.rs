use llm_rt_sys as rt;
use llm_rt_sys::util::userinfo_encode;
use std::fs;
use std::path::Path;

use crate::ffi::connect_str;

// ------------------------------------------------------------ service bindings

fn is_safe_binding_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name != "."
        && name != ".."
        && !name.contains("..")
        && !name
            .bytes()
            .any(|b| b < 0x20 || b == 0x7f || b == b'/' || b == b'\\')
}

fn is_safe_conn_component(val: &str, allow_slash: bool) -> bool {
    !val.is_empty()
        && !val.bytes().any(|b| {
            b <= 0x20
                || b == 0x7f
                || (!allow_slash && (b == b'/' || b == b'\\'))
                || matches!(b, b'?' | b'#' | b'@')
        })
}

fn read_binding_file(dir: &Path, key: &str) -> Option<String> {
    let text = fs::read_to_string(dir.join(key)).ok()?;
    let first = text.lines().next().unwrap_or("");
    let trimmed = first.trim_end_matches(|c| matches!(c, '\n' | '\r' | ' ' | '\t'));
    if trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    Some(trimmed.to_string())
}

pub(crate) fn build_binding_conn_str(root: &str, driver_name: &str, binding_name: &str) -> String {
    if !is_safe_binding_name(binding_name) {
        return String::new();
    }
    let dir = Path::new(root).join(binding_name);
    if let Some(url) = read_binding_file(&dir, "url")
        .or_else(|| read_binding_file(&dir, "connection-string"))
    {
        return url;
    }
    if driver_name == "sqlite" {
        if let Some(p) = read_binding_file(&dir, "database")
            .or_else(|| read_binding_file(&dir, "path"))
        {
            return format!("sqlite://{}", p);
        }
        return String::new();
    }
    let Some(host) = read_binding_file(&dir, "host") else {
        return String::new();
    };
    if !is_safe_conn_component(&host, false) {
        return String::new();
    }
    let port = read_binding_file(&dir, "port");
    if let Some(ref p) = port {
        if p.parse::<u16>().map_or(true, |n| n == 0) {
            return String::new();
        }
    }
    let username = read_binding_file(&dir, "username")
        .or_else(|| read_binding_file(&dir, "user"))
        .map(|u| userinfo_encode(&u));
    let password = read_binding_file(&dir, "password").map(|p| userinfo_encode(&p));
    let database = read_binding_file(&dir, "database").map(|d| userinfo_encode(&d));

    let mut url = format!("{}://", driver_name);
    match (username, password) {
        (Some(u), p) => {
            url.push_str(&u);
            if let Some(p) = p {
                url.push(':');
                url.push_str(&p);
            }
            url.push('@');
        }
        (None, Some(p)) if !p.is_empty() => {
            url.push(':');
            url.push_str(&p);
            url.push('@');
        }
        (None, _) => {}
    }
    url.push_str(&host);
    if let Some(port) = port {
        url.push(':');
        url.push_str(&port);
    }
    if let Some(db) = database {
        url.push('/');
        url.push_str(&db);
    }
    url
}

#[no_mangle]
pub extern "C" fn llm_db_connect_binding(driver_name_ptr: i64, binding_name_ptr: i64) -> i64 {
    rt::guard("llm_db_connect_binding", 0, || {
        let Some(driver_name) = rt::arg_cstr_string(driver_name_ptr) else {
            return 0;
        };
        let Some(binding_name) = rt::arg_cstr_string(binding_name_ptr) else {
            return 0;
        };
        if !is_safe_binding_name(&binding_name) {
            rt::set_error(400, "db connect_binding: invalid binding name");
            return 0;
        }
        let root = std::env::var("SERVICE_BINDING_ROOT")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "/bindings".to_string());
        let conn_str = build_binding_conn_str(&root, &driver_name, &binding_name);
        connect_str(&driver_name, &conn_str)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn userinfo_percent_encoding() {
        assert_eq!(userinfo_encode("alice_1-2.3~"), "alice_1-2.3~");
        assert_eq!(
            userinfo_encode("s3cret/with@odd:chars"),
            "s3cret%2Fwith%40odd%3Achars"
        );
    }

    #[test]
    fn binding_url_construction_and_missing_files() {
        let base = std::env::temp_dir().join(format!("llm-db-bind-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("pg1")).unwrap();
        fs::write(base.join("pg1/host"), "db.internal\n").unwrap();
        fs::write(base.join("pg1/port"), "5432\n").unwrap();
        fs::write(base.join("pg1/username"), "app").unwrap();
        fs::write(base.join("pg1/password"), "p@ss:word/1").unwrap();
        fs::write(base.join("pg1/database"), "ledger\n").unwrap();

        fs::create_dir_all(base.join("sq1")).unwrap();
        fs::write(base.join("sq1/path"), "/tmp/a.db\n").unwrap();

        fs::create_dir_all(base.join("direct")).unwrap();
        fs::write(base.join("direct/url"), "postgresql://direct/db  \n").unwrap();

        fs::create_dir_all(base.join("incomplete")).unwrap();

        let root = base.to_str().unwrap();
        assert_eq!(
            build_binding_conn_str(root, "postgresql", "pg1"),
            "postgresql://app:p%40ss%3Aword%2F1@db.internal:5432/ledger"
        );
        assert_eq!(
            build_binding_conn_str(root, "sqlite", "sq1"),
            "sqlite:///tmp/a.db"
        );
        assert_eq!(
            build_binding_conn_str(root, "postgresql", "direct"),
            "postgresql://direct/db"
        );
        assert_eq!(build_binding_conn_str(root, "postgresql", "incomplete"), "");
        assert_eq!(build_binding_conn_str(root, "sqlite", "incomplete"), "");

        // Rejects path traversal and unsafe host/port, and percent-encodes database
        assert_eq!(build_binding_conn_str(root, "postgresql", "../pg1"), "");
        assert_eq!(build_binding_conn_str(root, "postgresql", "a/b"), "");
        fs::create_dir_all(base.join("badhost")).unwrap();
        fs::write(base.join("badhost/host"), "db.internal?sslmode=disable").unwrap();
        assert_eq!(build_binding_conn_str(root, "postgresql", "badhost"), "");
        fs::create_dir_all(base.join("badport")).unwrap();
        fs::write(base.join("badport/host"), "db.internal").unwrap();
        fs::write(base.join("badport/port"), "5432/evil").unwrap();
        assert_eq!(build_binding_conn_str(root, "postgresql", "badport"), "");
        fs::create_dir_all(base.join("qdb")).unwrap();
        fs::write(base.join("qdb/host"), "db.internal").unwrap();
        fs::write(base.join("qdb/database"), "db?sslmode=disable").unwrap();
        assert_eq!(
            build_binding_conn_str(root, "postgresql", "qdb"),
            "postgresql://db.internal/db%3Fsslmode%3Ddisable"
        );

        fs::create_dir_all(base.join("redis_pw")).unwrap();
        fs::write(base.join("redis_pw/host"), "cache.internal").unwrap();
        fs::write(base.join("redis_pw/port"), "6379").unwrap();
        fs::write(base.join("redis_pw/password"), "s@cret!").unwrap();
        assert_eq!(
            build_binding_conn_str(root, "redis", "redis_pw"),
            "redis://:s%40cret%21@cache.internal:6379"
        );

        let _ = fs::remove_dir_all(&base);
    }
}
