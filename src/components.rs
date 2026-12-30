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
    /// Driver names matched at `connect "<driver>"` (when `db` is imported)
    /// that automatically imply this component.
    pub implies_drivers: Vec<String>,
    /// String literal prefixes (such as URI schemes like `"gs://"`) that
    /// automatically imply this component when present in source literals.
    pub implies_prefixes: Vec<String>,
    /// Module/symbol imports (`"module:symbol"` or `"module:*"`) that
    /// automatically imply this component.
    pub implies_imports: Vec<String>,
    /// Optional dynamically loaded DB driver shared library (`lib*.so` / `*.dylib`)
    /// relative to the component directory; preloaded at startup via `dlopen`.
    pub plugin: Option<String>,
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
    let check_clean = |k: &str, s: &str| -> Result<(), String> {
        if s.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0)) {
            return Err(format!("'{}' must not contain newline or NUL characters", k));
        }
        Ok(())
    };
    let get_str = |k: &str| -> Result<Option<String>, String> {
        match kv.get(k) {
            None => Ok(None),
            Some(Value::Str(s)) => {
                check_clean(k, s)?;
                Ok(Some(s.clone()))
            }
            Some(_) => Err(format!("'{}' must be a string", k)),
        }
    };
    let get_list = |k: &str| -> Result<Vec<String>, String> {
        match kv.get(k) {
            None => Ok(Vec::new()),
            Some(Value::List(l)) => {
                for s in l {
                    check_clean(k, s)?;
                }
                Ok(l.clone())
            }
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
        if sym.is_empty()
            || !sym.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            || !sym.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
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
    let plugin = get_str("plugin")?;
    if let Some(p) = &plugin {
        if p.is_empty() || p.contains("..") || Path::new(p).is_absolute() {
            return Err(format!("plugin '{}' must be relative to the component directory", p));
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
        implies_drivers: get_list("implies_drivers")?,
        implies_prefixes: get_list("implies_prefixes")?,
        implies_imports: get_list("implies_imports")?,
        plugin,
    })
}

fn tokenize_source_with_lines(source: &str) -> Vec<(crate::compiler::lexer::Token, usize)> {
    use crate::compiler::lexer::{Lexer, Token};
    let mut lex = Lexer::new(source);
    let mut toks = Vec::new();
    while let Ok(tok) = lex.next_token() {
        if matches!(tok, Token::EOF) {
            break;
        }
        toks.push((tok, lex.line));
    }
    toks
}

fn tokenize_source(source: &str) -> Vec<crate::compiler::lexer::Token> {
    tokenize_source_with_lines(source).into_iter().map(|(t, _)| t).collect()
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
                Some(Token::Str) => Some("str"),
                Some(Token::Env) => Some("env"),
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

/// Loads all component manifests discoverable across `import_paths`. Earlier
/// paths win on conflicting component names.
pub fn scan_manifests(import_paths: &[String]) -> Vec<Manifest> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for root in import_paths {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        let mut subdirs: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|x| x.path()))
            .filter(|p| p.is_dir() && p.join("component.toml").is_file())
            .collect();
        subdirs.sort();
        for dir in subdirs {
            let Ok(text) = std::fs::read_to_string(dir.join("component.toml")) else {
                continue;
            };
            let Ok(m) = parse_manifest(&text, &dir) else {
                continue;
            };
            if seen.insert(m.name.clone()) {
                out.push(m);
            }
        }
    }
    out
}

#[derive(Default)]
struct SourceTriggers {
    drivers: Vec<String>,
    literals: Vec<String>,
    imports: Vec<(String, String)>,
}

fn collect_source_triggers(source: &str) -> SourceTriggers {
    use crate::compiler::lexer::Token;
    let toks = tokenize_source_with_lines(source);
    let mut trig = SourceTriggers::default();
    let push_uniq = |vec: &mut Vec<String>, val: String| {
        if !vec.contains(&val) {
            vec.push(val);
        }
    };
    let push_imp = |vec: &mut Vec<(String, String)>, m: &str, s: &str| {
        let pair = (m.to_string(), s.to_string());
        if !vec.contains(&pair) {
            vec.push(pair);
        }
    };

    for (i, (t, line)) in toks.iter().enumerate() {
        match t {
            Token::String(s) => {
                push_uniq(&mut trig.literals, s.clone());
            }
            Token::Identifier(id) if id == "connect" || id == "connect_binding" => {
                if let Some((Token::String(drv), _)) = toks.get(i + 1) {
                    push_uniq(&mut trig.drivers, drv.clone());
                }
            }
            Token::OtelEmit(_) => push_imp(&mut trig.imports, "otel", "*"),
            // `http method url body` vs `I http ...`
            Token::HttpClient if i == 0 || !matches!(toks[i - 1].0, Token::Import) => {
                push_imp(&mut trig.imports, "http", "fetch");
            }
            Token::Import => {
                let module = match toks.get(i + 1) {
                    Some((Token::Identifier(m), _)) => m.as_str(),
                    Some((Token::HttpClient, _)) => "http",
                    Some((Token::Str, _)) => "str",
                    Some((Token::Env, _)) => "env",
                    _ => "",
                };
                if !module.is_empty() {
                    let mut j = i + 2;
                    let mut any_sym = false;
                    while let Some((Token::Identifier(s), sym_line)) = toks.get(j) {
                        if j > i + 2 && *sym_line != *line {
                            break;
                        }
                        push_imp(&mut trig.imports, module, s.as_str());
                        any_sym = true;
                        j += 1;
                    }
                    if !any_sym {
                        push_imp(&mut trig.imports, module, "");
                    }
                }
            }
            _ => {}
        }
    }
    trig
}

/// Discovers components needed without explicit `I <component> ...` imports.
/// When `import_paths` is non-empty, triggers are loaded dynamically from
/// `component.toml` (`implies_drivers`, `implies_prefixes`, `implies_imports`),
/// allowing bundled and external drivers to opt into auto-implication.
/// When `import_paths` is empty, falls back to built-in triggers so missing
/// `-I <llmlang>/lib` produces an explicit error for core builtin components.
pub fn discover_implied_components(source: &str, import_paths: &[String]) -> Vec<String> {
    if import_paths.is_empty() {
        return implied_components(source);
    }
    let manifests = scan_manifests(import_paths);
    if manifests.is_empty() {
        return implied_components(source);
    }
    let trig = collect_source_triggers(source);
    let mut out = Vec::new();
    let mut add = |name: &str| {
        if !out.iter().any(|x| x == name) {
            out.push(name.to_string());
        }
    };

    for drv in &trig.drivers {
        for m in &manifests {
            if m.implies_drivers.iter().any(|d| d == drv) {
                add(&m.name);
                break;
            }
        }
    }
    for lit in &trig.literals {
        for m in &manifests {
            if m.implies_prefixes.iter().any(|p| !p.is_empty() && lit.starts_with(p)) {
                add(&m.name);
            }
        }
    }
    for (mod_name, sym_name) in &trig.imports {
        for m in &manifests {
            let matched = m.implies_imports.iter().any(|pat| match pat.split_once(':') {
                Some((pm, "*")) => pm == mod_name,
                Some((pm, ps)) => pm == mod_name && ps == sym_name,
                None => false,
            });
            if matched {
                add(&m.name);
            }
        }
    }
    out
}

/// Fallback static component implication rules used when no `-I` search paths
/// are provided.
pub fn implied_components(source: &str) -> Vec<String> {
    let trig = collect_source_triggers(source);
    let mut out: Vec<String> = Vec::new();
    let mut add = |n: &str| {
        if !out.iter().any(|x| x == n) {
            out.push(n.to_string());
        }
    };
    for (module, symbol) in &trig.imports {
        match (module.as_str(), symbol.as_str()) {
            ("http", "get" | "post" | "fetch") | ("otel", _) => add("fetch"),
            ("http", "https_serve") => add("tls"),
            ("cms", _) => add("crypto"),
            _ => {}
        }
    }
    for drv in &trig.drivers {
        match drv.as_str() {
            "sqlite" => add("sqlite"),
            "postgresql" | "postgres" => add("pg"),
            "duckdb" => add("duckdb"),
            "redis" | "valkey" => add("redis"),
            "mongodb" | "mongo" => add("mongodb"),
            _ => {}
        }
    }
    for lit in &trig.literals {
        if lit.starts_with("gs://") {
            add("store_gcs");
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
        if let Some(p) = &c.plugin {
            let abs_dir = if c.dir.is_absolute() {
                c.dir.clone()
            } else {
                std::env::current_dir()
                    .map(|cwd| cwd.join(&c.dir))
                    .unwrap_or_else(|_| c.dir.clone())
            };
            let joined = abs_dir.join(p);
            let resolved = std::fs::canonicalize(&joined).unwrap_or(joined);
            out.push_str(&format!("PLUGIN {}\n", resolved.display()));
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
        let pg_explicit = "I http reply\nI http body\nI http decode\nI pg enabled\nI db connect\n: main:int\n    0\n";
        assert!(implied_components(pg_explicit).is_empty());
        assert_eq!(implied_components("I http fetch\nI http reply\n"), vec!["fetch"]);
        assert_eq!(implied_components("I http get\nI http post\n"), vec!["fetch"]);
        assert_eq!(implied_components("I http https_serve\n"), vec!["tls"]);
        assert_eq!(implied_components("I cms unwrap\n"), vec!["crypto"]);
        assert_eq!(implied_components("I otel span\n"), vec!["fetch"]);
        assert_eq!(implied_components(": f:int\n    oe 3 \"POST\" $ u $ b\n"), vec!["fetch"]);
        // The outbound request expression, as opposed to the module name.
        assert_eq!(implied_components("    L stock http \"GET\" $ url \"\"\n"), vec!["fetch"]);
        assert_eq!(implied_components("    L db @2 connect \"sqlite\" \":memory:\"\n"), vec!["sqlite"]);
        assert_eq!(implied_components("    L db @2 connect \"postgresql\" env \"PG\"\n"), vec!["pg"]);
        assert_eq!(implied_components("    L db @2 connect \"postgres\" env \"PG\"\n"), vec!["pg"]);
        assert_eq!(implied_components("    L db @2 connect \"duckdb\" \":memory:\"\n"), vec!["duckdb"]);
        assert_eq!(implied_components("    L db @2 connect \"redis\" \"redis://localhost\"\n"), vec!["redis"]);
        assert_eq!(implied_components("    L db @2 connect \"valkey\" \"valkey://localhost\"\n"), vec!["redis"]);
        assert_eq!(implied_components("    L db @2 connect \"mongodb\" \"mongodb://localhost\"\n"), vec!["mongodb"]);
        assert_eq!(implied_components("    L db @2 connect \"mongo\" \"mongodb://localhost\"\n"), vec!["mongodb"]);
        // Log/error strings containing driver names do not trigger false positives.
        assert!(implied_components("L msg \"failed to reach postgresql server\"\n").is_empty());
        // Mentions in comments are ignored.
        assert!(implied_components("// talks to sqlite via http, see I http get\n").is_empty());
        let both = implied_components("I http https_serve\nI http fetch\nL d @2 connect \"sqlite\" p\n");
        assert_eq!(both, vec!["tls", "fetch", "sqlite"]);
    }

    #[test]
    fn manifest_driven_discovery_supports_external_drivers_and_precedence() {
        let base = std::env::temp_dir().join(format!("llm_manifest_disc_{}", std::process::id()));
        let vendor = base.join("vendor");
        let bundled = base.join("lib");
        let _ = std::fs::remove_dir_all(&base);
        write_component(
            &bundled,
            "pg",
            "name = \"pg\"\nrust = true\nimplies_drivers = [\"postgresql\", \"postgres\"]\n",
        );
        write_component(
            &bundled,
            "store_gcs",
            "name = \"store_gcs\"\nrust = true\nimplies_prefixes = [\"gs://\"]\n",
        );
        write_component(
            &vendor,
            "custom_kv",
            "name = \"custom_kv\"\nimplies_drivers = [\"custom_kv\"]\nplugin = \"libcustom_kv.so\"\n",
        );
        // Earlier -I path overrides pg with a custom implementation.
        write_component(
            &vendor,
            "alt_pg",
            "name = \"alt_pg\"\nimplies_drivers = [\"postgresql\"]\n",
        );
        let paths = vec![vendor.display().to_string(), bundled.display().to_string()];

        let src = "I db connect\n: main:int\n    L c @2 connect \"custom_kv\" \"addr\"\n    0\n";
        let implied = discover_implied_components(src, &paths);
        assert_eq!(implied, vec!["custom_kv"]);
        let kv_plan = render_plan(&resolve(&implied, &paths).unwrap());
        assert!(kv_plan.contains("PLUGIN "), "expected PLUGIN line in plan: {}", kv_plan);
        assert!(kv_plan.contains("libcustom_kv.so"), "{}", kv_plan);

        let gcs_src = ": main:int\n    L b @1 open \"gs://bucket/prefix\"\n    0\n";
        assert_eq!(discover_implied_components(gcs_src, &paths), vec!["store_gcs"]);

        let override_src = ": main:int\n    L c @2 connect \"postgresql\" \"url\"\n    0\n";
        assert_eq!(discover_implied_components(override_src, &paths), vec!["alt_pg"]);

        // Without unrelated vendor override, bundled `pg` matches `"postgresql"`.
        let bundled_only = vec![bundled.display().to_string()];
        assert_eq!(discover_implied_components(override_src, &bundled_only), vec!["pg"]);

        let _ = std::fs::remove_dir_all(&base);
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
        assert!(parse_manifest("name = \"a\"\ncflags = [\"-O2\\n-D\" ]\n", Path::new("/x")).is_err(), "newline in cflags");
        assert!(parse_manifest("name = \"a\"\ninit = \"9bad\"\n", Path::new("/x")).is_err(), "digit-leading init");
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
