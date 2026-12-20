use crate::transport::RpcError;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Locates the llmlang compiler: `LLMLANG` env var, next to this server's
/// binary, then `target/release` or `target/debug` above it or the current
/// directory, then PATH.
pub fn find_llmlang() -> PathBuf {
    if let Ok(p) = std::env::var("LLMLANG") {
        return p.into();
    }
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        roots.extend(exe.ancestors().skip(1).map(|p| p.to_path_buf()));
    }
    if let Ok(cwd) = std::env::current_dir() {
        roots.extend(cwd.ancestors().map(|p| p.to_path_buf()));
    }
    for root in &roots {
        for rel in ["llmlang", "target/release/llmlang", "target/debug/llmlang"] {
            let cand = root.join(rel);
            if cand.is_file() {
                return cand;
            }
        }
    }
    "llmlang".into()
}

fn push_unique_dir(dirs: &mut Vec<String>, seen: &mut HashSet<PathBuf>, dir: PathBuf) {
    if !dir.is_dir() {
        return;
    }
    let key = dir.canonicalize().unwrap_or_else(|_| dir.clone());
    if seen.insert(key) {
        dirs.push(dir.display().to_string());
    }
}

/// Resolves component include paths (`-I`): explicit paths first, then
/// `LLMLANG_LIB`, then any `lib/` directory above `target`, cwd, or the server
/// executable.
pub fn resolve_include_paths(target: Option<&str>, explicit: &[String]) -> Vec<String> {
    let mut dirs = Vec::new();
    let mut seen = HashSet::new();

    for p in explicit {
        let trimmed = p.trim();
        if trimmed.is_empty() {
            continue;
        }
        let pb = PathBuf::from(trimmed);
        let key = pb.canonicalize().unwrap_or_else(|_| pb.clone());
        if seen.insert(key) {
            dirs.push(trimmed.to_string());
        }
    }

    if let Ok(env_lib) = std::env::var("LLMLANG_LIB") {
        for p in std::env::split_paths(&env_lib) {
            push_unique_dir(&mut dirs, &mut seen, p);
        }
    }

    if let Some(t) = target {
        let tp = Path::new(t);
        for anc in tp.ancestors() {
            push_unique_dir(&mut dirs, &mut seen, anc.join("lib"));
        }
        if let Ok(canon) = tp.canonicalize() {
            for anc in canon.ancestors() {
                push_unique_dir(&mut dirs, &mut seen, anc.join("lib"));
            }
        }
    }

    if let Ok(cwd) = std::env::current_dir() {
        for anc in cwd.ancestors() {
            push_unique_dir(&mut dirs, &mut seen, anc.join("lib"));
        }
    }

    if let Ok(exe) = std::env::current_exe() {
        for anc in exe.ancestors().skip(1) {
            push_unique_dir(&mut dirs, &mut seen, anc.join("lib"));
            push_unique_dir(&mut dirs, &mut seen, anc.join("share/llmlang/lib"));
        }
    }

    dirs
}

pub fn parse_include_paths_arg(args: &Value) -> Result<Vec<String>, RpcError> {
    match args.get("include_paths") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item.as_str().ok_or_else(|| {
                    RpcError::invalid_params("include_paths must be an array of strings")
                })?;
                out.push(s.to_string());
            }
            Ok(out)
        }
        Some(_) => Err(RpcError::invalid_params(
            "include_paths must be an array of strings",
        )),
    }
}

/// Runs one file's tests through the compiler and returns its report
/// (file, total, passed, failed, results[] with name, passed, duration_ns,
/// panic_message, fingerprint).
pub fn run_tests_with_compiler(
    path: &str,
    test_data_dir: Option<&str>,
    include_paths: &[String],
) -> Result<Value, String> {
    let compiler = find_llmlang();
    let mut cmd = std::process::Command::new(&compiler);
    cmd.arg("test").arg(path).arg("--format").arg("json");
    if let Some(dir) = test_data_dir {
        cmd.arg("--test-data-dir").arg(dir);
    }
    for inc in include_paths {
        cmd.arg("-I").arg(inc);
    }
    let out = cmd.output().map_err(|e| {
        format!(
            "could not run {} (set LLMLANG to the compiler path): {}",
            compiler.display(),
            e
        )
    })?;
    // Exit status 1 only means some test failed; the JSON is still complete.
    let parsed: Value = serde_json::from_slice(&out.stdout).map_err(|_| {
        format!(
            "{} test failed: {}",
            compiler.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        )
    })?;
    let file = parsed
        .get("files")
        .and_then(Value::as_array)
        .and_then(|f| f.first())
        .cloned()
        .unwrap_or_else(
            || json!({"file": path, "total": 0, "passed": 0, "failed": 0, "results": []}),
        );
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::temp_test_dir;

    #[test]
    fn resolves_ancestor_lib_and_deduplicates_explicit_paths() {
        let dir = temp_test_dir("inc_resolve");
        let lib_dir = dir.join("lib");
        let nested = dir.join("app/sub");
        std::fs::create_dir_all(&lib_dir).unwrap();
        std::fs::create_dir_all(&nested).unwrap();
        let target = nested.join("main.llm");
        std::fs::write(&target, ": main:int 0\n").unwrap();

        let explicit = vec![lib_dir.display().to_string(), "".to_string()];
        let resolved = resolve_include_paths(Some(&target.display().to_string()), &explicit);
        let canon_lib = lib_dir.canonicalize().unwrap();
        let matches = resolved
            .iter()
            .filter(|p| Path::new(p).canonicalize().ok().as_ref() == Some(&canon_lib))
            .count();
        assert_eq!(matches, 1, "expected deduplicated lib dir: {:?}", resolved);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_non_string_include_paths() {
        assert_eq!(parse_include_paths_arg(&json!({})).unwrap(), Vec::<String>::new());
        assert_eq!(
            parse_include_paths_arg(&json!({"include_paths": ["a", "b"]})).unwrap(),
            vec!["a".to_string(), "b".to_string()]
        );
        assert!(parse_include_paths_arg(&json!({"include_paths": "lib"})).is_err());
        assert!(parse_include_paths_arg(&json!({"include_paths": [123]})).is_err());
    }
}
