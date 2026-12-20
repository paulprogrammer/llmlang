//! Component library manifests (core-component-abi).
//!
//! A component lives in `<import path>/<name>/` and carries a
//! `component.toml` manifest next to its `<name>.llmi` interface and C
//! sources. `llmlang components <files...> -I <path>` finds the components a
//! program imports (transitively, through `depends`) and prints a build plan
//! that `llm-clang` turns into compile and link steps. Programs that import
//! no component link nothing extra.
//!
//! The manifest uses a small TOML subset: `key = "string"`,
//! `key = ["a", "b"]` and `key = true|false`, one per line, `#` comments.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq)]
pub struct Manifest {
    pub name: String,
    pub dir: PathBuf,
    pub sources: Vec<String>,
    pub depends: Vec<String>,
    pub pkg_config: Vec<String>,
    pub cflags: Vec<String>,
    pub ldflags: Vec<String>,
    /// Components that register themselves from a constructor (database
    /// drivers, storage backends) must be linked whole-archive, or the
    /// linker drops them as unreferenced.
    pub self_register: bool,
    /// The component's code is a Rust crate: a Cargo feature of the same
    /// name on the `llm-components` umbrella crate. All selected Rust
    /// components build into one staticlib (one copy of std).
    pub rust: bool,
    /// Registration function called from a generated constructor at
    /// startup (store backends). Avoids whole-archive linking.
    pub init: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
enum Value {
    Str(String),
    List(Vec<String>),
    Bool(bool),
}

fn parse_string(s: &str) -> Result<(String, &str), String> {
    let s = s.trim_start();
    let rest = s.strip_prefix('"').ok_or_else(|| format!("expected string at '{}'", s))?;
    let mut out = String::new();
    let mut chars = rest.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '"' => return Ok((out, &rest[i + 1..])),
            '\\' => match chars.next() {
                Some((_, 'n')) => out.push('\n'),
                Some((_, 't')) => out.push('\t'),
                Some((_, '"')) => out.push('"'),
                Some((_, '\\')) => out.push('\\'),
                other => return Err(format!("bad escape {:?}", other)),
            },
            c => out.push(c),
        }
    }
    Err("unterminated string".to_string())
}

fn parse_value(s: &str) -> Result<Value, String> {
    let t = s.trim();
    if t == "true" {
        return Ok(Value::Bool(true));
    }
    if t == "false" {
        return Ok(Value::Bool(false));
    }
    if let Some(mut rest) = t.strip_prefix('[') {
        let mut items = Vec::new();
        loop {
            rest = rest.trim_start();
            if let Some(after) = rest.strip_prefix(']') {
                if !after.trim().is_empty() {
                    return Err(format!("trailing text after list: '{}'", after));
                }
                return Ok(Value::List(items));
            }
            let (item, after) = parse_string(rest)?;
            items.push(item);
            rest = after.trim_start();
            if let Some(after) = rest.strip_prefix(',') {
                rest = after;
            } else if !rest.starts_with(']') {
                return Err(format!("expected ',' or ']' at '{}'", rest));
            }
        }
    }
    let (v, after) = parse_string(t)?;
    if !after.trim().is_empty() {
        return Err(format!("trailing text after string: '{}'", after));
    }
    Ok(Value::Str(v))
}

fn strip_comment(line: &str) -> &str {
    let mut in_str = false;
    for (i, c) in line.char_indices() {
        match c {
            '"' => in_str = !in_str,
            '#' if !in_str => return &line[..i],
            _ => {}
        }
    }
    line
}

pub fn parse_manifest(text: &str, dir: &Path) -> Result<Manifest, String> {
    let mut kv: HashMap<String, Value> = HashMap::new();
    for (lineno, raw) in text.lines().enumerate() {
        let line = strip_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        let (k, v) = line
            .split_once('=')
            .ok_or_else(|| format!("line {}: expected key = value", lineno + 1))?;
        let key = k.trim().to_string();
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Err(format!("line {}: bad key '{}'", lineno + 1, key));
        }
        let value = parse_value(v).map_err(|e| format!("line {}: {}", lineno + 1, e))?;
        kv.insert(key, value);
    }
    let get_str = |k: &str| -> Result<Option<String>, String> {
        match kv.get(k) {
            None => Ok(None),
            Some(Value::Str(s)) => Ok(Some(s.clone())),
            Some(_) => Err(format!("'{}' must be a string", k)),
        }
    };
    let get_list = |k: &str| -> Result<Vec<String>, String> {
        match kv.get(k) {
            None => Ok(Vec::new()),
            Some(Value::List(l)) => Ok(l.clone()),
            Some(_) => Err(format!("'{}' must be a list of strings", k)),
        }
    };
    let name = get_str("name")?.ok_or("missing 'name'")?;
    let self_register = match kv.get("self_register") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err("'self_register' must be true or false".to_string()),
    };
    let get_bool = |k: &str| -> Result<bool, String> {
        match kv.get(k) {
            None => Ok(false),
            Some(Value::Bool(b)) => Ok(*b),
            Some(_) => Err(format!("'{}' must be true or false", k)),
        }
    };
    let rust = get_bool("rust")?;
    let init = get_str("init")?;
    if let Some(sym) = &init {
        if sym.is_empty() || !sym.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Err(format!("'init' must be a C identifier, got '{}'", sym));
        }
    }
    if rust && !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(format!("Rust component name '{}' must be a valid Cargo feature", name));
    }
    let sources = get_list("sources")?;
    for s in &sources {
        if s.contains("..") || Path::new(s).is_absolute() {
            return Err(format!("source '{}' must be relative to the component directory", s));
        }
    }
    Ok(Manifest {
        name,
        dir: dir.to_path_buf(),
        sources,
        depends: get_list("depends")?,
        pkg_config: get_list("pkg_config")?,
        cflags: get_list("cflags")?,
        ldflags: get_list("ldflags")?,
        self_register,
        rust,
        init,
    })
}

fn tokenize_source(source: &str) -> Vec<crate::compiler::lexer::Token> {
    use crate::compiler::lexer::{Lexer, Token};
    let mut lex = Lexer::new(source);
    let mut toks = Vec::new();
    while let Ok(tok) = lex.next_token() {
        if matches!(tok, Token::EOF) {
            break;
        }
        toks.push(tok);
    }
    toks
}

/// Module names imported by an llmlang source (`I <module> <symbol>`).
pub fn imported_modules(source: &str) -> Vec<String> {
    use crate::compiler::lexer::Token;
    let toks = tokenize_source(source);
    let mut out = Vec::new();
    for i in 0..toks.len() {
        if matches!(toks[i], Token::Import) {
            let module = match toks.get(i + 1) {
                Some(Token::Identifier(m)) => Some(m.as_str()),
                Some(Token::HttpClient) => Some("http"),
                _ => None,
            };
            if let Some(m) = module {
                if !out.iter().any(|x| x == m) {
                    out.push(m.to_string());
                }
            }
        }
    }
    out
}

/// Components a source needs without importing them by name: the builtin
/// modules `http`, `cms` and `otel` are implemented by opt-in components,
/// and the SQLite driver is selected by a string at runtime.
///
/// - `I http get|post|fetch`, `I otel ...`, the `oe` token or the `http`
///   expression: `fetch`
/// - `I http https_serve`: `tls`
/// - `I cms ...`: `crypto` (`I crypto ...` resolves by name)
/// - the literal `"sqlite"` anywhere (`connect "sqlite" ...`): `sqlite`
///
/// A driver name computed at runtime (`connect env "DB_DRIVER" ...`) cannot be
/// seen here: such programs import `I sqlite enabled`, or `db connect` fails
/// with 501 naming the import.
pub fn implied_components(source: &str) -> Vec<String> {
    use crate::compiler::lexer::Token;
    let toks = tokenize_source(source);
    let mut out: Vec<String> = Vec::new();
    let add = |n: &str, out: &mut Vec<String>| {
        if !out.iter().any(|x| x == n) {
            out.push(n.to_string());
        }
    };
    for (i, t) in toks.iter().enumerate() {
        match t {
            Token::String(s) if s == "sqlite" => add("sqlite", &mut out),
            Token::OtelEmit(_) => add("fetch", &mut out),
            // `http method url body` vs `I http ...`
            Token::HttpClient if i == 0 || !matches!(toks[i - 1], Token::Import) => {
                add("fetch", &mut out);
            }
            Token::Import => {
                let module = match toks.get(i + 1) {
                    Some(Token::Identifier(m)) => m.as_str(),
                    Some(Token::HttpClient) => "http",
                    _ => "",
                };
                let symbol = match toks.get(i + 2) {
                    Some(Token::Identifier(s)) => s.as_str(),
                    _ => "",
                };
                match (module, symbol) {
                    ("http", "get" | "post" | "fetch") | ("otel", _) => add("fetch", &mut out),
                    ("http", "https_serve") => add("tls", &mut out),
                    ("cms", _) => add("crypto", &mut out),
                    _ => {}
                }
            }
            _ => {}
        }
    }
    out
}

fn find_component(name: &str, import_paths: &[String]) -> Option<PathBuf> {
    for p in import_paths {
        let dir = Path::new(p).join(name);
        if dir.join("component.toml").is_file() {
            return Some(dir);
        }
    }
    None
}

/// Resolves the components needed by `modules`, including dependencies, in
/// link order: every component appears before the components it depends on.
pub fn resolve(modules: &[String], import_paths: &[String]) -> Result<Vec<Manifest>, String> {
    let mut loaded: HashMap<String, Manifest> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut visiting: HashSet<String> = HashSet::new();

    fn visit(
        name: &str,
        import_paths: &[String],
        required: bool,
        loaded: &mut HashMap<String, Manifest>,
        order: &mut Vec<String>,
        visiting: &mut HashSet<String>,
    ) -> Result<(), String> {
        if loaded.contains_key(name) {
            return Ok(());
        }
        let dir = match find_component(name, import_paths) {
            Some(d) => d,
            None if required => return Err(format!("component '{}' not found in import paths", name)),
            None => return Ok(()), // a plain module or a core builtin, not a component
        };
        if !visiting.insert(name.to_string()) {
            return Err(format!("dependency cycle through component '{}'", name));
        }
        let text = std::fs::read_to_string(dir.join("component.toml"))
            .map_err(|e| format!("{}: {}", dir.display(), e))?;
        let m = parse_manifest(&text, &dir).map_err(|e| format!("{}/component.toml: {}", dir.display(), e))?;
        if m.name != name {
            return Err(format!("{}/component.toml declares name '{}'", dir.display(), m.name));
        }
        for dep in m.depends.clone() {
            visit(&dep, import_paths, true, loaded, order, visiting)?;
        }
        visiting.remove(name);
        order.push(name.to_string());
        loaded.insert(name.to_string(), m);
        Ok(())
    }

    for m in modules {
        visit(m, import_paths, false, &mut loaded, &mut order, &mut visiting)?;
    }
    // `order` is dependencies-first; the linker wants dependents first.
    Ok(order.into_iter().rev().map(|n| loaded.remove(&n).unwrap()).collect())
}

/// Line-oriented plan consumed by llm-clang.
pub fn render_plan(components: &[Manifest]) -> String {
    let mut out = String::new();
    for c in components {
        out.push_str(&format!("COMPONENT {} {} {}\n", c.name, c.dir.display(), if c.self_register { 1 } else { 0 }));
        for s in &c.sources {
            out.push_str(&format!("SOURCE {}\n", c.dir.join(s).display()));
        }
        for p in &c.pkg_config {
            out.push_str(&format!("PKG {}\n", p));
        }
        for f in &c.cflags {
            out.push_str(&format!("CFLAG {}\n", f));
        }
        for f in &c.ldflags {
            out.push_str(&format!("LDFLAG {}\n", f));
        }
        if c.rust {
            // The umbrella crate sits beside the component directories.
            let umbrella = c.dir.parent().unwrap_or(Path::new(".")).join("llm-components").join("Cargo.toml");
            out.push_str(&format!("RUST {} {}\n", c.name, umbrella.display()));
        }
        if let Some(sym) = &c.init {
            out.push_str(&format!("INIT {}\n", sym));
        }
        out.push_str("END\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn implied_components_follow_builtin_use() {
        // A pg-only API server: reply/body/decode are core, nothing implied.
        let pg_only = "I http reply\nI http body\nI http decode\nI pg enabled\nI db connect\n: main\n    @2 connect \"postgresql\" env \"PG_URL\"\n";
        assert!(implied_components(pg_only).is_empty());
        assert_eq!(implied_components("I http fetch\nI http reply\n"), vec!["fetch"]);
        assert_eq!(implied_components("I http get\nI http post\n"), vec!["fetch"]);
        assert_eq!(implied_components("I http https_serve\n"), vec!["tls"]);
        assert_eq!(implied_components("I cms unwrap\n"), vec!["crypto"]);
        assert_eq!(implied_components("I otel span\n"), vec!["fetch"]);
        assert_eq!(implied_components(": f\n    oe 3 \"POST\" $ u $ b\n"), vec!["fetch"]);
        // The outbound request expression, as opposed to the module name.
        assert_eq!(implied_components("    L stock http \"GET\" $ url \"\"\n"), vec!["fetch"]);
        assert_eq!(implied_components("    L db @2 connect \"sqlite\" \":memory:\"\n"), vec!["sqlite"]);
        // Mentions in comments: an unquoted name pulls nothing in; `I` and
        // `http` after // are ignored.
        assert!(implied_components("// talks to sqlite via http, see I http get\n").is_empty());
        let both = implied_components("I http https_serve\nI http fetch\nL d @2 connect \"sqlite\" p\n");
        assert_eq!(both, vec!["tls", "fetch", "sqlite"]);
    }

    fn write_component(root: &Path, name: &str, body: &str) {
        let d = root.join(name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("component.toml"), body).unwrap();
    }

    #[test]
    fn parses_full_manifest() {
        let m = parse_manifest(
            "# Object storage over GCS\nname = \"store_gcs\"\nsources = [\"gcs.c\", \"crc32c.c\"] # two\n\
             depends = [\"store\", \"jose\"]\npkg_config = [\"libcurl\"]\nself_register = true\n",
            Path::new("/x"),
        )
        .unwrap();
        assert_eq!(m.name, "store_gcs");
        assert_eq!(m.sources, vec!["gcs.c", "crc32c.c"]);
        assert_eq!(m.depends, vec!["store", "jose"]);
        assert!(m.self_register);
    }

    #[test]
    fn parses_rust_component_with_init() {
        let m = parse_manifest(
            "name = \"store_gcs\"\nrust = true\ninit = \"store_gcs_register\"\ndepends = [\"store\", \"jose\"]\n",
            Path::new("/repo/lib/store_gcs"),
        )
        .unwrap();
        assert!(m.rust);
        assert_eq!(m.init.as_deref(), Some("store_gcs_register"));
        let plan = render_plan(&[m]);
        assert!(plan.contains("RUST store_gcs /repo/lib/llm-components/Cargo.toml\n"), "{}", plan);
        assert!(plan.contains("INIT store_gcs_register\n"));
        assert!(parse_manifest("name = \"a\"\ninit = \"x(); evil\"\n", Path::new("/x")).is_err(), "init must be an identifier");
        assert!(parse_manifest("name = \"a\"\nrust = \"yes\"\n", Path::new("/x")).is_err(), "rust must be a bool");
        assert!(parse_manifest("name = \"a-b\"\nrust = true\n", Path::new("/x")).is_err(), "feature name");
    }

    #[test]
    fn rejects_bad_manifests() {
        assert!(parse_manifest("sources = [\"a.c\"]\n", Path::new("/x")).is_err(), "missing name");
        assert!(parse_manifest("name = jose\n", Path::new("/x")).is_err(), "unquoted string");
        assert!(parse_manifest("name = \"a\"\nsources = [\"../evil.c\"]\n", Path::new("/x")).is_err(), "path escape");
        assert!(parse_manifest("name = \"a\"\nself_register = \"yes\"\n", Path::new("/x")).is_err(), "bad bool");
        assert!(parse_manifest("name = \"a\"\nsources = [\"a.c\" \"b.c\"]\n", Path::new("/x")).is_err(), "missing comma");
    }

    #[test]
    fn finds_imports_ignoring_comments() {
        let src = "// I fake mod\nI jose verify_iap\nI store put_file\n: main\n    L x @1 verify_iap \"t\" // I nope x\n";
        assert_eq!(imported_modules(src), vec!["jose", "store"]);
        let raw_str = "L q \"\"\"\n  I fake mod\n  http\n  oe\n\"\"\"\n";
        assert!(imported_modules(raw_str).is_empty());
        assert!(implied_components(raw_str).is_empty());
        assert_eq!(implied_components("L d @2 connect \"\"\"sqlite\"\"\" \":memory:\"\n"), vec!["sqlite"]);
    }

    #[test]
    fn resolves_transitive_dependencies_in_link_order() {
        let root = std::env::temp_dir().join(format!("llm_comp_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        write_component(&root, "jose", "name = \"jose\"\npkg_config = [\"libcrypto\"]\n");
        write_component(&root, "spool", "name = \"spool\"\n");
        write_component(&root, "store", "name = \"store\"\ndepends = [\"spool\"]\n");
        write_component(&root, "store_gcs", "name = \"store_gcs\"\ndepends = [\"store\", \"jose\"]\nself_register = true\n");
        let paths = vec![root.display().to_string()];
        let plan = resolve(&["store_gcs".into(), "bytes".into()], &paths).unwrap();
        let names: Vec<&str> = plan.iter().map(|m| m.name.as_str()).collect();
        let pos = |n: &str| names.iter().position(|x| *x == n).unwrap();
        assert!(pos("store_gcs") < pos("store"));
        assert!(pos("store") < pos("spool"));
        assert!(pos("store_gcs") < pos("jose"));
        assert_eq!(names.len(), 4, "core builtin 'bytes' is not a component");

        write_component(&root, "a", "name = \"a\"\ndepends = [\"b\"]\n");
        write_component(&root, "b", "name = \"b\"\ndepends = [\"a\"]\n");
        assert!(resolve(&["a".into()], &paths).unwrap_err().contains("cycle"));
        write_component(&root, "c", "name = \"c\"\ndepends = [\"missing\"]\n");
        assert!(resolve(&["c".into()], &paths).unwrap_err().contains("not found"));
        write_component(&root, "d", "name = \"other\"\n");
        assert!(resolve(&["d".into()], &paths).unwrap_err().contains("declares name"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
