//! Unified test harness core engine.
//!
//! Discovers functions tagged `M "test"` in a module's AST, isolates them into
//! a test execution tree, compiles them together with a synthesized dispatcher
//! `main`, and executes each test in a fresh sandboxed process. Results are
//! returned as an in-memory structured report consumed by both the CLI `test`
//! subcommand and the `run_symbol_tests` MCP tool.

use crate::compiler::ast::Expr;
use crate::compiler::lexer::Lexer;
use crate::compiler::parser::{FsSignatureResolver, Parser, SignatureResolver};
use crate::Config;
use inkwell::context::Context;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::UNIX_EPOCH;

/// Marker prefix for the result protocol line emitted by the generated harness main.
const RESULT_MARKER: &str = "__LLMTEST__:";
const RESULT_END_MARKER: &str = "__LLMTEST_END__";
/// Reserved symbol prefix for runner locals and synthesized test entrypoints.
const RESERVED_TEST_PREFIX: &str = "__llmtest_";

pub const DEFAULT_TEST_DATA_DIR: &str = "./tests/data";

#[derive(Debug, Clone, Serialize)]
pub struct TestResult {
    pub name: String,
    pub passed: bool,
    /// Wall-clock execution time measured inside the sandbox via TAI64 `tns`.
    pub duration_ns: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub panic_message: Option<String>,
    /// SHA-256 of the test function body's structural fingerprint.
    pub fingerprint: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TestReport {
    pub file: String,
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub results: Vec<TestResult>,
}

impl TestReport {
    pub fn success(&self) -> bool {
        self.failed == 0
    }
}

/// A test function discovered in the AST via `M "test"` metadata.
#[derive(Debug)]
pub struct DiscoveredTest {
    pub name: String,
    pub fingerprint: String,
    pub define: Expr,
}

fn fingerprint_of(body: &Expr) -> String {
    let mut hasher = Sha256::new();
    hasher.update(body.structural_fingerprint());
    hex::encode(hasher.finalize())
}

/// Splits a parsed module into (test tree, production expressions).
///
/// Test-tagged definitions are isolated into the returned test list and
/// stripped from the production expression list. The parser already rejects
/// `M "test"` metadata whose target is not a function definition (E019).
pub fn discover_tests(expressions: Vec<Expr>) -> Result<(Vec<DiscoveredTest>, Vec<Expr>), String> {
    let mut tests = Vec::new();
    let mut production = Vec::new();

    for expr in expressions {
        let mut is_test = false;
        if let Expr::Metadata(tag, _, target) = &expr {
            if matches!(&**tag, Expr::String(s) if s == "test") {
                let mut inner = &**target;
                while let Expr::Metadata(_, _, t) = inner {
                    inner = t;
                }
                if let Expr::Define(b) = inner {
                    let (name, params, body) = (&b.0, &b.1, &b.2);
                    if name.starts_with(RESERVED_TEST_PREFIX) {
                        return Err(format!(
                            "E019: test function '{}' uses reserved '{}' prefix",
                            name, RESERVED_TEST_PREFIX
                        ));
                    }
                    if !params.is_empty() {
                        return Err(format!(
                            "E019: test function '{}' must take no parameters",
                            name
                        ));
                    }
                    tests.push(DiscoveredTest {
                        name: name.clone(),
                        fingerprint: fingerprint_of(body),
                        define: inner.clone(),
                    });
                    is_test = true;
                } else {
                    return Err("E019: M \"test\" metadata must target a function definition (:)".to_string());
                }
            }
        }
        if !is_test {
            production.push(expr);
        }
    }
    Ok((tests, production))
}

/// Generates the llmlang source of the dispatcher `main`.
///
/// The binary selects a single test via `env "LLM_TEST_NAME"`, wraps its
/// execution in a trap (`^`) so panics are recorded rather than crashing the
/// runner, measures execution with `tns`, and prints a machine-readable
/// protocol block to stdout:
///
/// `__LLMTEST__:<1|0>:<duration_ns>:<panic_msg>__LLMTEST_END__`
fn synth_test_symbol(idx: usize) -> String {
    format!("{}fn_{}", RESERVED_TEST_PREFIX, idx)
}

fn generate_harness_main(test_names: &[String]) -> String {
    let mut src = String::from(
        "I io stdout\nI io stderr\n: main:int\nL __llmtest_name env \"LLM_TEST_NAME\"\n",
    );
    for (idx, name) in test_names.iter().enumerate() {
        let sym = synth_test_symbol(idx);
        src.push_str(&format!("? = $ __llmtest_name \"{}\"\n", name));
        src.push_str(&format!(
            "L __llmtest_t0 tns\n\
             L __llmtest_ok ^ . @0 {} 1 0\n\
             L __llmtest_t1 tns\n\
             . ) @0 stdout sc \"\\n{}\" sc str $ __llmtest_ok sc \":\" sc str - $ __llmtest_t1 $ __llmtest_t0 sc \":\" sc env \"LLM_PANIC_MSG\" \"{}\\n\"\n\
             ? = $ __llmtest_ok 1 0 1\n",
            sym, RESULT_MARKER, RESULT_END_MARKER
        ));
    }
    src.push_str(". ) @0 stderr \"unknown test name\\n\" 1\n");
    src
}

/// Locates the `llm-clang` linker wrapper. Search order: `LLM_CLANG` env var,
/// ancestors of the compiler binary, ancestors of the source file, cwd.
fn find_llm_clang(source_path: &Path) -> Result<PathBuf, String> {
    if let Ok(p) = std::env::var("LLM_CLANG") {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Ok(pb);
        }
    }
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        roots.extend(exe.ancestors().skip(1).map(Path::to_path_buf));
    }
    if let Ok(abs) = std::fs::canonicalize(source_path) {
        roots.extend(abs.ancestors().skip(1).map(Path::to_path_buf));
    }
    if let Ok(cwd) = std::env::current_dir() {
        roots.extend(cwd.ancestors().map(Path::to_path_buf));
    }
    for root in roots {
        let cand = root.join("llm-clang");
        if cand.is_file() {
            return Ok(cand);
        }
    }
    Err("could not locate llm-clang (set LLM_CLANG to its path)".to_string())
}

struct ParsedImports {
    source_bytes: Vec<u8>,
    import_sigs: Vec<(String, String)>,
    ffi_modules: std::collections::HashSet<String>,
    imported_params: std::collections::HashMap<String, (String, Vec<crate::compiler::ast::ParamType>)>,
    imported_returns: std::collections::HashMap<String, (String, crate::compiler::ast::ParamType)>,
    expr_lines: std::collections::HashMap<usize, usize>,
    fn_lines: std::collections::HashMap<String, usize>,
}

fn collect_import_signatures(
    expressions: &[Expr],
    source_path: &str,
    import_paths: &[String],
) -> Vec<(String, String)> {
    let mut modules = BTreeSet::new();
    for expr in expressions {
        let mut inner = expr;
        while let Expr::Metadata(_, _, t) = inner {
            inner = t;
        }
        if let Expr::Import(b) = inner {
            let m = &b.0;
            modules.insert(m.clone());
        }
    }
    let resolver = FsSignatureResolver;
    let mut search_roots: Vec<PathBuf> = import_paths.iter().map(PathBuf::from).collect();
    if let Some(parent) = Path::new(source_path).parent() {
        search_roots.push(parent.to_path_buf());
    }
    modules
        .into_iter()
        .map(|module| {
            let mut sig = resolver
                .resolve(&module, import_paths, source_path)
                .unwrap_or_else(|e| format!("<unresolved:{}>", e));
            for root in &search_roots {
                let manifest = root.join(&module).join("component.toml");
                if let Ok(toml) = std::fs::read_to_string(&manifest) {
                    sig.push_str("\n--component.toml--\n");
                    sig.push_str(&toml);
                    break;
                }
            }
            (module, sig)
        })
        .collect()
}

fn parse_module_with_imports(source_path: &str, import_paths: &[String]) -> Result<(Vec<Expr>, ParsedImports), String> {
    let input = std::fs::read_to_string(source_path)
        .map_err(|e| format!("E999: Could not read file {}: {}", source_path, e))?;
    let source_bytes = input.as_bytes().to_vec();
    let lexer = Lexer::new(&input);
    let mut parser = Parser::new(lexer, source_path.to_string()).map_err(|e| e.to_string())?;
    parser.import_paths = import_paths.to_vec();
    if let Some(parent) = Path::new(source_path).parent() {
        parser.import_paths.push(parent.display().to_string());
    }
    let exprs = parser.parse_module().map_err(|e| e.to_string())?;
    let import_sigs = collect_import_signatures(&exprs, source_path, import_paths);
    let fn_lines = parser.fn_lines();
    let imports = ParsedImports {
        source_bytes,
        import_sigs,
        ffi_modules: parser.ffi_modules,
        imported_params: parser.imported_params,
        imported_returns: parser.imported_returns,
        expr_lines: parser.expr_lines,
        fn_lines,
    };
    Ok((exprs, imports))
}

fn resolve_cache_dir_from(env_val: Option<&str>, user: Option<&str>) -> Option<PathBuf> {
    if let Some(val) = env_val {
        let trimmed = val.trim();
        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("0")
            || trimmed.eq_ignore_ascii_case("off")
            || trimmed.eq_ignore_ascii_case("false")
        {
            return None;
        }
        return Some(PathBuf::from(trimmed));
    }
    let raw_user = user.unwrap_or("default");
    let sanitized: String = raw_user
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let suffix = if sanitized.is_empty() { "default" } else { &sanitized };
    Some(std::env::temp_dir().join(format!("llmlang-test-cache-{}", suffix)))
}

fn resolve_cache_dir() -> Option<PathBuf> {
    let env_val = std::env::var("LLM_TEST_CACHE_DIR").ok();
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .ok();
    resolve_cache_dir_from(env_val.as_deref(), user.as_deref())
}

#[cfg(unix)]
pub(crate) fn ensure_secure_cache_dir(dir: &Path) -> Result<(), String> {
    use std::fs::DirBuilder;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(format!(
                    "test cache dir '{}' is a symlink or not a directory",
                    dir.display()
                ));
            }
            let euid = unsafe { libc::geteuid() };
            if meta.uid() != euid {
                return Err(format!(
                    "test cache dir '{}' is owned by uid {}, expected {}",
                    dir.display(),
                    meta.uid(),
                    euid
                ));
            }
            if (meta.permissions().mode() & 0o077) != 0 {
                return Err(format!(
                    "test cache dir '{}' has unsafe permissions {:o} (expected 0700)",
                    dir.display(),
                    meta.permissions().mode() & 0o777
                ));
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .map_err(|err| format!("cannot create cache dir '{}': {}", dir.display(), err))?;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                .map_err(|err| format!("cannot chmod cache dir '{}': {}", dir.display(), err))?;
            let meta = std::fs::symlink_metadata(dir)
                .map_err(|err| format!("cannot stat cache dir '{}': {}", dir.display(), err))?;
            let euid = unsafe { libc::geteuid() };
            if meta.file_type().is_symlink()
                || !meta.is_dir()
                || meta.uid() != euid
                || (meta.permissions().mode() & 0o077) != 0
            {
                return Err(format!(
                    "test cache dir '{}' failed ownership/mode verification",
                    dir.display()
                ));
            }
            Ok(())
        }
        Err(e) => Err(format!("cannot stat cache dir '{}': {}", dir.display(), e)),
    }
}

#[cfg(not(unix))]
pub(crate) fn ensure_secure_cache_dir(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir)
        .map_err(|err| format!("cannot create cache dir '{}': {}", dir.display(), err))
}

#[cfg(unix)]
fn is_secure_cached_bin(bin: &Path) -> bool {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let Ok(meta) = std::fs::symlink_metadata(bin) else {
        return false;
    };
    let euid = unsafe { libc::geteuid() };
    !meta.file_type().is_symlink()
        && meta.is_file()
        && meta.uid() == euid
        && (meta.permissions().mode() & 0o022) == 0
}

#[cfg(not(unix))]
fn is_secure_cached_bin(bin: &Path) -> bool {
    bin.is_file()
}

fn file_stamp(path: &Path) -> Option<(u64, u128)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Some((meta.len(), mtime))
}

fn hash_stamped_field(hasher: &mut Sha256, tag: &[u8], val: &[u8]) {
    hasher.update(tag);
    hasher.update((val.len() as u64).to_le_bytes());
    hasher.update(val);
}

fn compute_harness_cache_key(
    source_path: &str,
    source_bytes: &[u8],
    tests: &[DiscoveredTest],
    import_sigs: &[(String, String)],
    llm_clang: &Path,
    import_paths: &[String],
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"llmlang-test-cache-v1\0");
    hash_stamped_field(&mut hasher, b"pkg", env!("CARGO_PKG_VERSION").as_bytes());
    hash_stamped_field(&mut hasher, b"arch", std::env::consts::ARCH.as_bytes());
    hash_stamped_field(&mut hasher, b"os", std::env::consts::OS.as_bytes());

    if let Ok(exe) = std::env::current_exe() {
        if let Some((len, ns)) = file_stamp(&exe) {
            hasher.update(b"exe");
            hasher.update(len.to_le_bytes());
            hasher.update(ns.to_le_bytes());
        }
    }
    hash_stamped_field(&mut hasher, b"clang_path", llm_clang.as_os_str().as_encoded_bytes());
    if let Some((len, ns)) = file_stamp(llm_clang) {
        hasher.update(b"clang_stamp");
        hasher.update(len.to_le_bytes());
        hasher.update(ns.to_le_bytes());
    }
    if let Some(root) = llm_clang.parent() {
        for rel in [
            "lib/target/release/libllm_rt_bundle.a",
            "target/release/libllmlang_rt.a",
            "prebuilt/lib/libllm_rt_bundle.a",
            "prebuilt/lib/libllmlang_rt.a",
        ] {
            let p = root.join(rel);
            if let Some((len, ns)) = file_stamp(&p) {
                hash_stamped_field(&mut hasher, b"rt_archive", rel.as_bytes());
                hasher.update(len.to_le_bytes());
                hasher.update(ns.to_le_bytes());
            }
        }
    }

    for var in ["LLM_CPU", "LLM_SANITIZE", "LLM_RT_CFLAGS", "LLM_CC", "LLM_CLANG"] {
        hash_stamped_field(&mut hasher, b"env_k", var.as_bytes());
        let v = std::env::var(var).unwrap_or_default();
        hash_stamped_field(&mut hasher, b"env_v", v.as_bytes());
    }

    let parent_dir = Path::new(source_path)
        .parent()
        .map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()))
        .unwrap_or_default();
    hash_stamped_field(
        &mut hasher,
        b"src_dir",
        parent_dir.as_os_str().as_encoded_bytes(),
    );

    for p in import_paths {
        let norm = std::fs::canonicalize(p).unwrap_or_else(|_| PathBuf::from(p));
        hash_stamped_field(&mut hasher, b"imp_path", norm.as_os_str().as_encoded_bytes());
    }

    hash_stamped_field(&mut hasher, b"src", source_bytes);

    for t in tests {
        hash_stamped_field(&mut hasher, b"tname", t.name.as_bytes());
        hash_stamped_field(&mut hasher, b"tfp", t.fingerprint.as_bytes());
    }

    for (module, sig) in import_sigs {
        hash_stamped_field(&mut hasher, b"sig_mod", module.as_bytes());
        hash_stamped_field(&mut hasher, b"sig_txt", sig.as_bytes());
    }

    hex::encode(hasher.finalize())
}

const DEFAULT_CACHE_MAX_BYTES: u64 = 256 * 1024 * 1024;
const DEFAULT_CACHE_MAX_ENTRIES: usize = 64;

fn cache_max_bytes() -> u64 {
    std::env::var("LLM_TEST_CACHE_MAX_BYTES")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(DEFAULT_CACHE_MAX_BYTES)
}

fn cache_max_entries() -> usize {
    std::env::var("LLM_TEST_CACHE_MAX_ENTRIES")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(DEFAULT_CACHE_MAX_ENTRIES)
}

fn dir_size_bytes(path: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in rd.flatten() {
        if let Ok(meta) = entry.metadata() {
            if meta.is_file() {
                total = total.saturating_add(meta.len());
            } else if meta.is_dir() {
                total = total.saturating_add(dir_size_bytes(&entry.path()));
            }
        }
    }
    total
}

fn evict_cache_entries(cache_dir: &Path, keep_key: &str, max_bytes: u64, max_entries: usize) {
    let Ok(rd) = std::fs::read_dir(cache_dir) else {
        return;
    };
    let now = std::time::SystemTime::now();
    let mut entries: Vec<(PathBuf, std::time::SystemTime, u64)> = Vec::new();
    let mut total_bytes: u64 = 0;
    let mut kept_count: usize = 0;

    for entry in rd.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let path = entry.path();
        if name_str.starts_with(".staging-") {
            // Reap abandoned staging directories older than 1 hour.
            if let Ok(meta) = entry.metadata() {
                if let Ok(mtime) = meta.modified() {
                    if now.duration_since(mtime).map(|d| d.as_secs() > 3600).unwrap_or(false) {
                        let _ = std::fs::remove_dir_all(&path);
                    }
                }
            }
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        let sz = dir_size_bytes(&path);
        total_bytes = total_bytes.saturating_add(sz);
        if name_str == keep_key {
            kept_count += 1;
            continue;
        }
        let mtime = path
            .join("llmtest_harness_bin")
            .metadata()
            .and_then(|m| m.modified())
            .or_else(|_| meta.modified())
            .unwrap_or(UNIX_EPOCH);
        entries.push((path, mtime, sz));
    }

    entries.sort_by_key(|(_, mtime, _)| *mtime);
    let mut count = entries.len() + kept_count;
    for (path, _, sz) in entries {
        if total_bytes <= max_bytes && count <= max_entries {
            break;
        }
        if std::fs::remove_dir_all(&path).is_ok() {
            total_bytes = total_bytes.saturating_sub(sz);
            count = count.saturating_sub(1);
        }
    }
}

fn get_or_compile_harness(
    source_path: &str,
    production: &[Expr],
    tests: &[DiscoveredTest],
    imports: &ParsedImports,
    import_paths: &[String],
) -> Result<(PathBuf, Option<PathBuf>), String> {
    let llm_clang = find_llm_clang(Path::new(source_path))?;
    let secure_cache = resolve_cache_dir().and_then(|dir| match ensure_secure_cache_dir(&dir) {
        Ok(()) => Some(dir),
        Err(msg) => {
            eprintln!("warning: {}, disabling test cache", msg);
            None
        }
    });
    if let Some(cache_dir) = secure_cache {
        let key = compute_harness_cache_key(
            source_path,
            &imports.source_bytes,
            tests,
            &imports.import_sigs,
            &llm_clang,
            import_paths,
        );
        let entry_dir = cache_dir.join(&key);
        let cached_bin = entry_dir.join("llmtest_harness_bin");
        if is_secure_cached_bin(&cached_bin) {
            if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&cached_bin) {
                let _ = f.set_modified(std::time::SystemTime::now());
            }
            return Ok((cached_bin, None));
        }

        evict_cache_entries(&cache_dir, &key, cache_max_bytes(), cache_max_entries().saturating_sub(1));

        let nonce = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let staging_dir = cache_dir.join(format!(".staging-{}-{}", std::process::id(), nonce));
        std::fs::create_dir_all(&staging_dir)
            .map_err(|e| format!("cannot create cache staging dir: {}", e))?;
        let build_res = compile_harness(
            source_path,
            production,
            tests,
            imports,
            import_paths,
            &staging_dir,
        );
        let res = match build_res {
            Ok(built_bin) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(
                        &built_bin,
                        std::fs::Permissions::from_mode(0o700),
                    );
                }
                if let Err(e) = std::fs::create_dir_all(&entry_dir) {
                    let _ = std::fs::remove_dir_all(&staging_dir);
                    return Err(format!("cannot create cache entry dir: {}", e));
                }
                match std::fs::rename(&built_bin, &cached_bin) {
                    Ok(()) if is_secure_cached_bin(&cached_bin) => {
                        evict_cache_entries(&cache_dir, &key, cache_max_bytes(), cache_max_entries());
                        Ok((cached_bin, None))
                    }
                    Ok(()) => Err("cached test binary failed ownership/mode verification".to_string()),
                    Err(rename_err) => {
                        if is_secure_cached_bin(&cached_bin) {
                            Ok((cached_bin, None))
                        } else {
                            Err(format!(
                                "cannot finalize cached test binary in {} (disable cache with LLM_TEST_CACHE_DIR=off): {}",
                                cache_dir.display(),
                                rename_err
                            ))
                        }
                    }
                }
            }
            Err(e) => Err(format!(
                "{} (test binary cache dir: {}; disable with LLM_TEST_CACHE_DIR=off)",
                e,
                cache_dir.display()
            )),
        };
        let _ = std::fs::remove_dir_all(&staging_dir);
        res
    } else {
        let work_dir = std::env::temp_dir().join(format!("llmtest_{}", std::process::id()));
        std::fs::create_dir_all(&work_dir).map_err(|e| format!("cannot create work dir: {}", e))?;
        match compile_harness(source_path, production, tests, imports, import_paths, &work_dir) {
            Ok(bin) => Ok((bin, Some(work_dir))),
            Err(e) => {
                let _ = std::fs::remove_dir_all(&work_dir);
                Err(e)
            }
        }
    }
}

/// Compiles the isolated test tree plus its module context into a runnable
/// harness binary. Returns the binary path.
fn compile_harness(
    source_path: &str,
    production: &[Expr],
    tests: &[DiscoveredTest],
    imports: &ParsedImports,
    import_paths: &[String],
    work_dir: &Path,
) -> Result<PathBuf, String> {
    // Assemble the harness module: production code (minus any existing main),
    // the isolated test functions, and the synthesized dispatcher main.
    let mut exprs: Vec<Expr> = Vec::new();
    for expr in production {
        let inner = {
            let mut e = expr;
            while let Expr::Metadata(_, _, t) = e {
                e = t;
            }
            e
        };
        if matches!(inner, Expr::Define(b) if b.0 == "main") {
            continue;
        }
        exprs.push(expr.clone());
    }
    let mut synth_fn_lines: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for (idx, t) in tests.iter().enumerate() {
        let sym = synth_test_symbol(idx);
        if let Some(&line) = imports.fn_lines.get(&t.name) {
            synth_fn_lines.insert(sym.clone(), line);
        }
        let renamed = match &t.define {
            Expr::Define(b) => {
                Expr::Define(Box::new((sym, b.1.clone(), b.2.clone(), b.3, b.4.clone())))
            }
            other => other.clone(),
        };
        exprs.push(renamed);
    }

    let names: Vec<String> = tests.iter().map(|t| t.name.clone()).collect();
    let main_src = generate_harness_main(&names);
    let mut main_parser = Parser::new(Lexer::new(&main_src), "<llmtest-harness>".to_string())
        .map_err(|e| format!("harness generation error: {}", e))?;
    let main_exprs = main_parser
        .parse_module()
        .map_err(|e| format!("harness generation error: {}", e))?;
    let main_fn_lines = main_parser.fn_lines();
    exprs.extend(main_exprs);

    let mut ffi_modules = imports.ffi_modules.clone();
    ffi_modules.extend(main_parser.ffi_modules);
    let mut all_imported_params = imports.imported_params.clone();
    all_imported_params.extend(main_parser.imported_params);
    let mut all_imported_returns = imports.imported_returns.clone();
    all_imported_returns.extend(main_parser.imported_returns);

    // Affine/ownership verification and HIR lowering run over the full module
    // including the test tree; the sandbox does not bypass consume-once constraints.
    let imported_params: std::collections::HashMap<_, _> =
        all_imported_params.iter().map(|(sym, (_, types))| (sym.clone(), types.clone())).collect();
    let imported_returns: std::collections::HashMap<_, _> =
        all_imported_returns.iter().map(|(sym, (_, ty))| (sym.clone(), ty.clone())).collect();

    let context = Context::create();
    let codegen = crate::compiler::codegen::CodeGen::new(&context, source_path, Config::default());
    codegen.register_component_imports(&ffi_modules);
    codegen.register_imported_params(&all_imported_params);
    codegen.register_imported_returns(&all_imported_returns);
    let mut lower_opts = codegen.lower_options(false, imported_params, imported_returns);
    lower_opts.expr_lines = imports.expr_lines.clone();
    lower_opts.fn_lines = imports.fn_lines.clone();
    lower_opts.fn_lines.extend(synth_fn_lines);
    lower_opts.fn_lines.extend(main_fn_lines);
    lower_opts.expr_lines.extend(main_parser.expr_lines);
    let hir = crate::compiler::hir::lower::lower_module(&exprs, &lower_opts)
        .map_err(|e| e.to_string())?;
    codegen.emit_hir_module(&hir).map_err(|e| e.to_string())?;

    let obj_path = work_dir.join("llmtest_harness.o");
    let bin_path = work_dir.join("llmtest_harness_bin");
    codegen
        .emit_to_file(&obj_path.display().to_string())
        .map_err(|e| format!("object emission failed: {}", e))?;

    let llm_clang = find_llm_clang(Path::new(source_path))?;
    let mut cmd = Command::new(&llm_clang);
    cmd.arg(&obj_path);
    cmd.arg("--scan-components").arg(source_path);
    for p in import_paths {
        cmd.arg("-I").arg(p);
    }
    cmd.arg("-o").arg(&bin_path);
    let out = cmd
        .output()
        .map_err(|e| format!("failed to invoke {}: {}", llm_clang.display(), e))?;
    if !out.status.success() {
        return Err(format!(
            "link failed:\n{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(bin_path)
}

/// Runs one test in a fresh process. Memory context and environment are
/// re-initialized per test: each execution is a new OS process with a
/// controlled environment, so no state leaks between tests.
fn run_single_test(bin: &Path, test: &DiscoveredTest, test_data_dir: &str) -> TestResult {
    let output = Command::new(bin)
        .env("LLM_TEST_NAME", &test.name)
        .env("TEST_DATA_DIR", test_data_dir)
        .env_remove("LLM_PANIC_MSG")
        .output();

    let output = match output {
        Ok(o) => o,
        Err(e) => {
            return TestResult {
                name: test.name.clone(),
                passed: false,
                duration_ns: 0,
                panic_message: Some(format!("failed to spawn test process: {}", e)),
                fingerprint: test.fingerprint.clone(),
            };
        }
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    // The protocol block is the last marker occurrence; test code may write
    // freely to stdout before it.
    let parsed = stdout.rfind(RESULT_MARKER).and_then(|start| {
        let payload = &stdout[start + RESULT_MARKER.len()..];
        let payload = &payload[..payload.find(RESULT_END_MARKER)?];
        let mut parts = payload.splitn(3, ':');
        let ok = parts.next()?.trim() == "1";
        let duration_ns: i64 = parts.next()?.trim().parse().ok()?;
        let msg = parts.next().unwrap_or("").to_string();
        Some((ok, duration_ns, msg))
    });

    match parsed {
        Some((passed, duration_ns, msg)) => TestResult {
            name: test.name.clone(),
            passed,
            duration_ns,
            panic_message: if passed || msg.is_empty() { None } else { Some(msg) },
            fingerprint: test.fingerprint.clone(),
        },
        None => TestResult {
            name: test.name.clone(),
            passed: false,
            duration_ns: 0,
            panic_message: Some(format!(
                "test process terminated without result (exit: {:?}): {}",
                output.status.code(),
                String::from_utf8_lossy(&output.stderr).trim()
            )),
            fingerprint: test.fingerprint.clone(),
        },
    }
}

/// Core engine entry point: discovers, compiles, and executes all tests in a
/// single `.llm` file, returning the structured in-memory report.
pub fn run_tests(
    source_path: &str,
    test_data_dir: Option<&str>,
    import_paths: &[String],
) -> Result<TestReport, String> {
    let (expressions, imports) = parse_module_with_imports(source_path, import_paths)?;
    let (tests, production) = discover_tests(expressions)?;

    let mut report = TestReport {
        file: source_path.to_string(),
        total: tests.len(),
        passed: 0,
        failed: 0,
        results: Vec::new(),
    };
    if tests.is_empty() {
        return Ok(report);
    }

    let data_dir = test_data_dir.unwrap_or(DEFAULT_TEST_DATA_DIR);
    // Resolve to an absolute path so tests are immune to cwd differences.
    let data_dir = std::fs::canonicalize(data_dir)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| data_dir.to_string());

    let (bin, cleanup_dir) =
        get_or_compile_harness(source_path, &production, &tests, &imports, import_paths)?;
    for test in &tests {
        let res = run_single_test(&bin, test, &data_dir);
        if res.passed {
            report.passed += 1;
        } else {
            report.failed += 1;
        }
        report.results.push(res);
    }
    if let Some(dir) = cleanup_dir {
        let _ = std::fs::remove_dir_all(&dir);
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(src: &str) -> Vec<Expr> {
        let mut parser = Parser::new(Lexer::new(src), "<test>".to_string()).unwrap();
        parser.parse_module().unwrap()
    }

    #[test]
    fn discovers_tagged_tests_and_strips_them_from_production() {
        let exprs = parse(
            ": helper:int x:int + $ x 1\n\
             M \"test\" \"arith\" : test_add:int ? = + 2 3 5 0 ! \"broken\"\n\
             : main:int 0\n",
        );
        let (tests, production) = discover_tests(exprs).unwrap();
        assert_eq!(tests.len(), 1);
        assert_eq!(tests[0].name, "test_add");
        assert!(!tests[0].fingerprint.is_empty());
        // Production tree keeps helper + main, loses the test.
        assert_eq!(production.len(), 2);
    }

    #[test]
    fn empty_suite_discovers_zero_tests() {
        let exprs = parse(": main:int 0\n");
        let (tests, production) = discover_tests(exprs).unwrap();
        assert!(tests.is_empty());
        assert_eq!(production.len(), 1);
    }

    #[test]
    fn malformed_test_metadata_is_a_parse_error() {
        let mut parser = Parser::new(
            Lexer::new("M \"test\" \"bad\" 42\n"),
            "<test>".to_string(),
        )
        .unwrap();
        let err = parser.parse_module().unwrap_err();
        assert_eq!(err.code, "E019");
    }

    #[test]
    fn test_with_parameters_is_rejected() {
        let exprs = parse("M \"test\" \"bad\" : test_param:int x:int $ x\n");
        let err = discover_tests(exprs).unwrap_err();
        assert!(err.contains("must take no parameters"));
    }

    #[test]
    fn rejects_reserved_llmtest_prefix() {
        let exprs = parse("M \"test\" \"bad\" : __llmtest_x:int 0\n");
        let err = discover_tests(exprs).unwrap_err();
        assert!(err.contains("E019") && err.contains("__llmtest_"), "{}", err);
    }

    #[test]
    fn harness_main_parses_and_dispatches_all_tests() {
        let names = vec!["test_a".to_string(), "test_b".to_string()];
        let src = generate_harness_main(&names);
        assert!(src.contains("__llmtest_name"));
        assert!(src.contains("__llmtest_fn_0"));
        assert!(src.contains("__llmtest_fn_1"));
        let mut parser = Parser::new(Lexer::new(&src), "<harness>".to_string()).unwrap();
        let exprs = parser.parse_module().unwrap();
        assert_eq!(exprs.len(), 3);
        match &exprs[2] {
            Expr::Define(b) => {
                let (name, params) = (&b.0, &b.1);
                assert_eq!(name, "main");
                assert!(params.is_empty());
            }
            other => panic!("expected main define, got {:?}", other),
        }
    }

    #[test]
    fn cache_key_is_deterministic_and_sensitive_to_inputs() {
        let tests = vec![DiscoveredTest {
            name: "test_a".to_string(),
            fingerprint: "fp1".to_string(),
            define: Expr::Integer(0),
        }];
        let sigs = vec![("str".to_string(), "@ffi\n: eq 2 -> bool a:str b:str\n".to_string())];
        let paths = vec!["lib".to_string()];
        let lc = Path::new("./llm-clang");

        let k1 = compute_harness_cache_key("tests/a.llm", b"src1", &tests, &sigs, lc, &paths);
        let k2 = compute_harness_cache_key("tests/a.llm", b"src1", &tests, &sigs, lc, &paths);
        assert_eq!(k1, k2);
        assert_eq!(k1.len(), 64);

        let k_src = compute_harness_cache_key("tests/a.llm", b"src2", &tests, &sigs, lc, &paths);
        assert_ne!(k1, k_src);

        let tests2 = vec![DiscoveredTest {
            name: "test_a".to_string(),
            fingerprint: "fp2".to_string(),
            define: Expr::Integer(0),
        }];
        let k_fp = compute_harness_cache_key("tests/a.llm", b"src1", &tests2, &sigs, lc, &paths);
        assert_ne!(k1, k_fp);

        let sigs2 = vec![("str".to_string(), "@ffi\n: eq 2 -> bool a:str b:str // v2\n".to_string())];
        let k_sig = compute_harness_cache_key("tests/a.llm", b"src1", &tests, &sigs2, lc, &paths);
        assert_ne!(k1, k_sig);
    }

    #[test]
    fn resolve_cache_dir_respects_disable_values() {
        for off in ["off", "0", "false", "OFF", ""] {
            assert!(
                resolve_cache_dir_from(Some(off), Some("alice")).is_none(),
                "expected None for '{}'",
                off
            );
        }
        assert_eq!(
            resolve_cache_dir_from(Some("/tmp/custom-cache-dir"), Some("alice")),
            Some(PathBuf::from("/tmp/custom-cache-dir"))
        );
        let dflt = resolve_cache_dir_from(None, Some("alice.dev")).unwrap();
        assert!(dflt.ends_with("llmlang-test-cache-alice_dev"), "{}", dflt.display());
    }

    #[cfg(unix)]
    #[test]
    fn ensure_secure_cache_dir_rejects_symlink_and_world_writable() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("llm-cache-sec-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let good = base.join("good_cache");
        assert!(ensure_secure_cache_dir(&good).is_ok());

        let ww = base.join("ww_cache");
        std::fs::create_dir_all(&ww).unwrap();
        std::fs::set_permissions(&ww, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(ensure_secure_cache_dir(&ww).is_err());

        let link = base.join("link_cache");
        std::os::unix::fs::symlink(&good, &link).unwrap();
        assert!(ensure_secure_cache_dir(&link).is_err());

        let _ = std::fs::set_permissions(&ww, std::fs::Permissions::from_mode(0o700));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn evicts_oldest_cache_entries_when_over_budget() {
        let base = std::env::temp_dir().join(format!("llm-cache-evict-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let now = std::time::SystemTime::now();
        for (idx, name) in ["old1", "old2", "mid3", "new4", "keep5"].iter().enumerate() {
            let entry = base.join(name);
            std::fs::create_dir_all(&entry).unwrap();
            let bin = entry.join("llmtest_harness_bin");
            std::fs::write(&bin, vec![b'x'; 100]).unwrap();
            let ts = now - std::time::Duration::from_secs((10 - idx as u64) * 60);
            let f = std::fs::OpenOptions::new().write(true).open(&bin).unwrap();
            let _ = f.set_modified(ts);
        }

        // Budget allows at most 3 entries and 300 bytes; keep5 must never be evicted.
        evict_cache_entries(&base, "keep5", 300, 3);
        assert!(!base.join("old1").exists(), "oldest entry should be evicted");
        assert!(!base.join("old2").exists(), "second oldest entry should be evicted");
        assert!(base.join("mid3").exists(), "third newest entry should remain");
        assert!(base.join("new4").exists(), "second newest entry should remain");
        assert!(base.join("keep5").exists(), "kept entry must remain");

        let _ = std::fs::remove_dir_all(&base);
    }
}
