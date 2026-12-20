use llm_rt_sys as rt;
use std::fs;
use std::path::Path;

use crate::ffi::{open_url_str, str_arg};

fn binding_file(dir: &Path, name: &str) -> Option<String> {
    let bytes = fs::read(dir.join(name)).ok()?;
    let take = bytes.len().min(2047);
    let mut s = String::from_utf8_lossy(&bytes[..take]).into_owned();
    while s.ends_with('\n') || s.ends_with('\r') || s.ends_with(' ') {
        s.pop();
    }
    Some(s)
}

pub(crate) fn resolve_binding_url(root: &str, name: &str) -> Result<String, (i32, String)> {
    if name.is_empty() || name.contains('/') || name == ".." {
        return Err((400, "store: bad binding name".to_string()));
    }
    let dir = Path::new(root).join(name);
    if let Some(url) = binding_file(&dir, "url") {
        return Ok(url);
    }
    if let Some(ty) = binding_file(&dir, "type") {
        if ty == "gcs" || ty == "gs" {
            if let Some(bucket) = binding_file(&dir, "bucket") {
                let prefix = binding_file(&dir, "prefix").unwrap_or_default();
                let cred = dir.join("credentials.json");
                let has_cred = fs::File::open(&cred).is_ok();
                let mut url = format!("gs://{}", bucket);
                if !prefix.is_empty() {
                    url.push('/');
                    url.push_str(&prefix);
                }
                if has_cred {
                    url.push_str("?credentials=");
                    url.push_str(&cred.to_string_lossy());
                }
                return Ok(url);
            }
        } else if ty == "file" {
            if let Some(path) = binding_file(&dir, "path") {
                return Ok(format!("file://{}", path));
            }
        }
    }
    Err((
        404,
        format!(
            "store: binding '{}' has no url (or type with bucket/path) in {}",
            name,
            dir.to_string_lossy()
        ),
    ))
}

/// Service Binding (servicebinding.io): `<root>/<name>/url`, or `type=gcs`
/// with `bucket` `[prefix]` `[credentials.json]`, or `type=file` with `path`.
#[no_mangle]
pub extern "C" fn store_open_binding(name_ptr: i64) -> i64 {
    rt::guard("store_open_binding", 0, || {
        let Some(name) = str_arg(name_ptr) else {
            rt::set_error(400, "store: bad binding name");
            return 0;
        };
        let root = std::env::var("SERVICE_BINDING_ROOT")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "/bindings".to_string());
        match resolve_binding_url(&root, &name) {
            Ok(url) => open_url_str(&url),
            Err((code, msg)) => {
                rt::set_error(code, &msg);
                0
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binding_resolution_and_rejection() {
        let base = std::env::temp_dir().join(format!(
            "llm-store-binding-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("direct")).unwrap();
        fs::write(base.join("direct/url"), "file:///srv/direct\n").unwrap();

        fs::create_dir_all(base.join("gcsbind")).unwrap();
        fs::write(base.join("gcsbind/type"), "gcs\n").unwrap();
        fs::write(base.join("gcsbind/bucket"), "my-bucket\n").unwrap();
        fs::write(base.join("gcsbind/prefix"), "2026\n").unwrap();
        fs::write(base.join("gcsbind/credentials.json"), "{}").unwrap();

        fs::create_dir_all(base.join("filebind")).unwrap();
        fs::write(base.join("filebind/type"), "file\n").unwrap();
        fs::write(base.join("filebind/path"), "/var/data\n").unwrap();

        let root = base.to_str().unwrap();
        assert_eq!(resolve_binding_url(root, "direct").unwrap(), "file:///srv/direct");
        assert_eq!(resolve_binding_url(root, "filebind").unwrap(), "file:///var/data");
        let gcs = resolve_binding_url(root, "gcsbind").unwrap();
        assert!(gcs.starts_with("gs://my-bucket/2026?credentials="));
        assert!(gcs.ends_with("/gcsbind/credentials.json"));
        assert_eq!(resolve_binding_url(root, "").unwrap_err().0, 400);
        assert_eq!(resolve_binding_url(root, "../bad").unwrap_err().0, 400);
        assert_eq!(resolve_binding_url(root, "a/b").unwrap_err().0, 400);
        assert_eq!(resolve_binding_url(root, "missing").unwrap_err().0, 404);

        let _ = fs::remove_dir_all(&base);
    }
}
