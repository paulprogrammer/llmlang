use llmlang::compiler::analysis::verify::verify_module_with;
use llmlang::compiler::ast::display::PrettyExpr;
use llmlang::compiler::ast::{Expr, ParamType};
use llmlang::compiler::lexer::Lexer;
use llmlang::compiler::parser::{Parser, TopLevelSpan};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

const LLM_SPEC: &str = include_str!("../../LLM_SPEC.md");
const MCP_GUIDE: &str = include_str!("../../MCP_GUIDE.md");

const ERR_PARSE: i64 = -32700;
const ERR_INVALID_REQUEST: i64 = -32600;
const ERR_METHOD_NOT_FOUND: i64 = -32601;
const ERR_INVALID_PARAMS: i64 = -32602;
const ERR_INTERNAL: i64 = -32603;

#[derive(Debug)]
struct RpcError {
    code: i64,
    message: String,
}

impl RpcError {
    fn invalid_params(msg: impl Into<String>) -> Self {
        Self {
            code: ERR_INVALID_PARAMS,
            message: msg.into(),
        }
    }

    fn method_not_found(msg: impl Into<String>) -> Self {
        Self {
            code: ERR_METHOD_NOT_FOUND,
            message: msg.into(),
        }
    }

    fn internal(msg: impl Into<String>) -> Self {
        Self {
            code: ERR_INTERNAL,
            message: msg.into(),
        }
    }
}

/// Locates the llmlang compiler: `LLMLANG` env var, next to this server's
/// binary, then `target/release` or `target/debug` above it or the current
/// directory, then PATH.
fn find_llmlang() -> PathBuf {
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
fn resolve_include_paths(target: Option<&str>, explicit: &[String]) -> Vec<String> {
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

fn parse_include_paths_arg(args: &Value) -> Result<Vec<String>, RpcError> {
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
fn run_tests_with_compiler(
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

#[derive(Debug, Clone)]
struct SymbolMetadata {
    path: String,
    start_line: usize,
    end_line: usize,
    signature: String,
    source: String,
    doc: Option<String>,
    calls: Vec<String>,
    fingerprint: String,
}

#[derive(Debug, Clone)]
struct ShapeMetadata {
    path: String,
    start_line: usize,
    end_line: usize,
    fields: Vec<String>,
    source: String,
    doc: Option<String>,
}

struct CodebaseIndex {
    // A name can be defined in several files, so each name maps to one
    // entry per defining file. Calls and fingerprints live on the entry
    // itself: re-indexing a file replaces its entries wholesale, so the
    // index cannot accumulate stale or duplicate data.
    functions: HashMap<String, Vec<SymbolMetadata>>,
    shapes: HashMap<String, Vec<ShapeMetadata>>,
    extra_includes: Vec<String>,
}

fn paths_match(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    match (
        Path::new(a).canonicalize(),
        Path::new(b).canonicalize(),
    ) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

/// Extracts contiguous `//` doc comments immediately above a top-level
/// definition at `start_byte`, never crossing before `min_byte` or past blank lines.
fn extract_leading_doc(source: &str, start_byte: usize, min_byte: usize) -> Option<String> {
    if start_byte <= min_byte || start_byte > source.len() {
        return None;
    }
    let slice = &source[min_byte..start_byte];
    // If min_byte sits at the end of a previous definition's last line, any
    // text before its newline is a trailing comment on that line, not ours.
    let region = if min_byte > 0 {
        match slice.find('\n') {
            Some(nl) => &slice[nl + 1..],
            None => return None,
        }
    } else {
        slice
    };

    let (before_def_line, indent_on_def_line) = match region.rfind('\n') {
        Some(nl) => (&region[..nl], &region[nl + 1..]),
        None => return None,
    };
    if !indent_on_def_line.trim().is_empty() {
        return None;
    }

    let mut doc_lines = Vec::new();
    for raw_line in before_def_line.split('\n').rev() {
        let trimmed = raw_line.trim_end_matches('\r').trim_start();
        if let Some(after_slashes) = trimmed.strip_prefix("//") {
            let text = after_slashes
                .strip_prefix(' ')
                .unwrap_or(after_slashes)
                .trim_end();
            doc_lines.push(text.to_string());
        } else {
            break;
        }
    }

    if doc_lines.is_empty() {
        None
    } else {
        doc_lines.reverse();
        let joined = doc_lines.join("\n").trim().to_string();
        if joined.is_empty() {
            None
        } else {
            Some(joined)
        }
    }
}

fn format_fn_signature(
    name: &str,
    params: &[llmlang::compiler::ast::Param],
    exported: bool,
    ret_ty: &ParamType,
) -> String {
    let mut parts = Vec::new();
    if exported {
        parts.push("X".to_string());
    }
    parts.push(":".to_string());
    parts.push(format!("{}:{}", name, ret_ty.name()));
    for p in params {
        let mut s = format!("{}:{}", p.name, p.ty.name());
        if p.expand {
            s.push('!');
        }
        parts.push(s);
    }
    parts.join(" ")
}

fn fingerprint_expr(body: &Expr) -> String {
    let fp = body.structural_fingerprint();
    let mut hasher = Sha256::new();
    hasher.update(&fp);
    hex::encode(hasher.finalize())
}

struct ParsedModule {
    expressions: Vec<Expr>,
    spans: Vec<TopLevelSpan>,
    imported_params: HashMap<String, Vec<ParamType>>,
    imported_returns: HashMap<String, ParamType>,
}

fn parse_module_with_includes(
    source: &str,
    path: &str,
    include_paths: &[String],
) -> Result<ParsedModule, String> {
    let mut parser = Parser::new(Lexer::new(source), path.to_string()).map_err(|e| e.to_string())?;
    parser.import_paths = include_paths.to_vec();
    let expressions = parser.parse_module().map_err(|e| e.to_string())?;
    let imported_params = parser
        .imported_params
        .iter()
        .map(|(sym, (_, types))| (sym.clone(), types.clone()))
        .collect();
    let imported_returns = parser
        .imported_returns
        .iter()
        .map(|(sym, (_, ty))| (sym.clone(), ty.clone()))
        .collect();
    Ok(ParsedModule {
        expressions,
        spans: parser.top_level_spans,
        imported_params,
        imported_returns,
    })
}

fn verify_parsed_module(parsed: &ParsedModule, path: &str) -> Result<(), String> {
    verify_module_with(
        &parsed.expressions,
        path,
        &parsed.imported_params,
        &parsed.imported_returns,
    )
    .map_err(|e| e.to_string())
}

enum ResolvedSymbol {
    Function(SymbolMetadata),
    Shape(ShapeMetadata),
}

impl ResolvedSymbol {
    fn path(&self) -> &str {
        match self {
            ResolvedSymbol::Function(m) => &m.path,
            ResolvedSymbol::Shape(m) => &m.path,
        }
    }

    fn is_shape(&self) -> bool {
        matches!(self, ResolvedSymbol::Shape(_))
    }
}

impl CodebaseIndex {
    fn new() -> Self {
        Self {
            functions: HashMap::new(),
            shapes: HashMap::new(),
            extra_includes: Vec::new(),
        }
    }

    /// Drop everything previously indexed from `path` so re-analysis
    /// replaces a file's entries instead of appending to them.
    fn purge_file(&mut self, path: &str) {
        for metas in self.functions.values_mut() {
            metas.retain(|m| !paths_match(&m.path, path));
        }
        self.functions.retain(|_, metas| !metas.is_empty());
        for metas in self.shapes.values_mut() {
            metas.retain(|m| !paths_match(&m.path, path));
        }
        self.shapes.retain(|_, metas| !metas.is_empty());
    }

    fn index_parsed(
        &mut self,
        path: &str,
        source: &str,
        expressions: &[Expr],
        spans: &[TopLevelSpan],
    ) -> (usize, usize) {
        self.purge_file(path);

        // Map top-level spans by (kind, name) so compiler-generated helpers
        // (`_rt_dispatch_*`, `<handler>__guarded`) and imported shapes are not
        // treated as user definitions in this file.
        let mut fn_spans: HashMap<&str, (&TopLevelSpan, usize)> = HashMap::new();
        let mut shape_spans: HashMap<&str, (&TopLevelSpan, usize)> = HashMap::new();
        let mut prev_ends = Vec::with_capacity(spans.len());
        let mut last_end = 0usize;
        for sp in spans {
            prev_ends.push(last_end);
            last_end = sp.end_byte;
        }
        for (idx, sp) in spans.iter().enumerate() {
            if let Some(name) = sp.name.as_deref() {
                match sp.kind {
                    "function" => {
                        fn_spans.entry(name).or_insert((sp, prev_ends[idx]));
                    }
                    "shape" => {
                        shape_spans.entry(name).or_insert((sp, prev_ends[idx]));
                    }
                    _ => {}
                }
            }
        }

        // For guarded functions, `<name>__guarded` holds the user's actual body
        // after `guards::desugar`; use it for `calls` and `fingerprint` so
        // guard boilerplate does not skew structural search or caller graphs.
        let mut guarded_bodies: HashMap<&str, &Expr> = HashMap::new();
        for expr in expressions {
            let (_, inner) = expr.metadata_chain();
            if let Expr::Define(name, _, body, _, _) = inner {
                if let Some(orig_name) = name.strip_suffix("__guarded") {
                    guarded_bodies.insert(orig_name, body);
                }
            }
        }

        let mut fn_count = 0;
        let mut shape_count = 0;
        for expr in expressions {
            let (_, inner) = expr.metadata_chain();
            match inner {
                Expr::Define(name, params, body, exported, ret_ty) => {
                    let Some(&(sp, min_byte)) = fn_spans.get(name.as_str()) else {
                        continue;
                    };
                    let effective_body = guarded_bodies.get(name.as_str()).copied().unwrap_or(body);
                    let calls = effective_body.get_calls();
                    let fingerprint = fingerprint_expr(effective_body);
                    let def_source = source
                        .get(sp.start_byte..sp.end_byte)
                        .unwrap_or("")
                        .to_string();
                    let doc = extract_leading_doc(source, sp.start_byte, min_byte);
                    let signature = format_fn_signature(name, params, *exported, ret_ty);

                    self.functions
                        .entry(name.clone())
                        .or_default()
                        .push(SymbolMetadata {
                            path: path.to_string(),
                            start_line: sp.start_line,
                            end_line: sp.end_line,
                            signature,
                            source: def_source,
                            doc,
                            calls,
                            fingerprint,
                        });
                    fn_count += 1;
                }
                Expr::Shape(name, fields, _, types) => {
                    let Some(&(sp, min_byte)) = shape_spans.get(name.as_str()) else {
                        continue;
                    };
                    let shown = fields
                        .iter()
                        .enumerate()
                        .map(|(i, f)| format!("{}:{}", f, types[i].name()))
                        .collect();
                    let def_source = source
                        .get(sp.start_byte..sp.end_byte)
                        .unwrap_or("")
                        .to_string();
                    let doc = extract_leading_doc(source, sp.start_byte, min_byte);

                    self.shapes
                        .entry(name.clone())
                        .or_default()
                        .push(ShapeMetadata {
                            path: path.to_string(),
                            start_line: sp.start_line,
                            end_line: sp.end_line,
                            fields: shown,
                            source: def_source,
                            doc,
                        });
                    shape_count += 1;
                }
                _ => {}
            }
        }
        (fn_count, shape_count)
    }

    fn total_shapes(&self) -> usize {
        self.shapes.values().map(|v| v.len()).sum()
    }

    /// Resolves a symbol (function or shape) to a single definition. `path`
    /// disambiguates when the same name is defined in more than one file.
    fn resolve_symbol(&self, name: &str, path: Option<&str>) -> Result<ResolvedSymbol, String> {
        let mut candidates: Vec<ResolvedSymbol> = Vec::new();
        if let Some(fns) = self.functions.get(name) {
            for m in fns {
                candidates.push(ResolvedSymbol::Function(m.clone()));
            }
        }
        if let Some(shs) = self.shapes.get(name) {
            for m in shs {
                candidates.push(ResolvedSymbol::Shape(m.clone()));
            }
        }
        if candidates.is_empty() {
            return Err(format!("Symbol not found: {}", name));
        }

        let known_paths: Vec<String> = candidates.iter().map(|c| c.path().to_string()).collect();
        match path {
            Some(p) => candidates
                .into_iter()
                .find(|c| paths_match(c.path(), p))
                .ok_or_else(|| {
                    format!(
                        "Symbol '{}' is not defined in '{}'; known locations: {:?}",
                        name, p, known_paths
                    )
                }),
            None if candidates.len() == 1 => Ok(candidates.into_iter().next().unwrap()),
            None => Err(format!(
                "Symbol '{}' is defined in multiple files: {:?}; pass 'path' to disambiguate",
                name, known_paths
            )),
        }
    }
}

struct MCPServerState {
    index: CodebaseIndex,
}

impl MCPServerState {
    fn new() -> Self {
        Self {
            index: CodebaseIndex::new(),
        }
    }

    fn merged_includes(&self, target: Option<&str>, explicit: &[String]) -> Vec<String> {
        let mut combined = explicit.to_vec();
        for inc in &self.index.extra_includes {
            if !combined.contains(inc) {
                combined.push(inc.clone());
            }
        }
        resolve_include_paths(target, &combined)
    }

    fn index_one_file(&mut self, file_path: &str, explicit_includes: &[String]) -> Result<usize, String> {
        let content = std::fs::read_to_string(file_path)
            .map_err(|e| format!("Failed to read {}: {}", file_path, e))?;
        let includes = self.merged_includes(Some(file_path), explicit_includes);
        let parsed = parse_module_with_includes(&content, file_path, &includes)?;
        let (fn_count, _) = self.index.index_parsed(
            file_path,
            &content,
            &parsed.expressions,
            &parsed.spans,
        );
        Ok(fn_count)
    }

    fn analyze_path(&mut self, path: &str, explicit_includes: &[String]) -> Result<String, RpcError> {
        if !explicit_includes.is_empty() {
            self.index.extra_includes = explicit_includes.to_vec();
        }
        if !Path::new(path).exists() {
            return Err(RpcError::invalid_params(format!("Path does not exist: {}", path)));
        }

        let mut fn_total = 0;
        let mut skipped = Vec::new();
        for entry in WalkDir::new(path).into_iter().filter_map(|e| e.ok()) {
            if entry.path().extension().and_then(|s| s.to_str()) == Some("llm") {
                let p = entry.path().display().to_string();
                match self.index_one_file(&p, explicit_includes) {
                    Ok(n) => fn_total += n,
                    Err(e) => {
                        eprintln!("Failed to index {}: {}", p, e);
                        skipped.push(format!("{}: {}", p, e));
                    }
                }
            }
        }

        let mut summary = format!(
            "Indexed {} functions and {} shapes",
            fn_total,
            self.index.total_shapes()
        );
        if !skipped.is_empty() {
            summary.push_str(&format!("\nSkipped {} file(s) with parse errors:\n{}", skipped.len(), skipped.join("\n")));
        }
        Ok(summary)
    }

    fn handle_method(&mut self, method: &str, params: Option<&Value>) -> Result<Value, RpcError> {
        match method {
            "initialize" => Ok(json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {
                    "tools": {},
                    "resources": {}
                },
                "serverInfo": {
                    "name": "llm-mcp",
                    "version": env!("CARGO_PKG_VERSION")
                }
            })),
            "ping" | "shutdown" => Ok(json!({})),
            "resources/list" => Ok(json!({
                "resources": [
                    {
                        "uri": "llm://spec",
                        "name": "llmlang Specification",
                        "mimeType": "text/markdown",
                        "description": "Token-by-token grammar, operator specification, memory safety rules, and canonical patterns"
                    },
                    {
                        "uri": "llm://agent-workflow",
                        "name": "MCP Agent Workflow Guide",
                        "mimeType": "text/markdown",
                        "description": "MCP server capabilities, tools, and strategic workflows for codebase analysis"
                    }
                ]
            })),
            "resources/read" => {
                let params = params.ok_or_else(|| RpcError::invalid_params("Missing params"))?;
                let uri = params
                    .get("uri")
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::invalid_params("Missing uri"))?;
                let content = match uri {
                    "llm://spec" | "llm://fundamentals" => LLM_SPEC,
                    "llm://agent-workflow" => MCP_GUIDE,
                    _ => {
                        return Err(RpcError::invalid_params(format!(
                            "Unknown resource: {}",
                            uri
                        )))
                    }
                };
                Ok(json!({
                    "contents": [{
                        "uri": uri,
                        "mimeType": "text/markdown",
                        "text": content
                    }]
                }))
            }
            "tools/list" => Ok(json!({ "tools": tool_definitions() })),
            "tools/call" => {
                let params = params.ok_or_else(|| RpcError::invalid_params("Missing params"))?;
                let name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::invalid_params("Missing tool name"))?;
                let empty = json!({});
                let args = params.get("arguments").unwrap_or(&empty);
                let text = self.call_tool(name, args)?;
                Ok(json!({
                    "content": [{
                        "type": "text",
                        "text": text
                    }]
                }))
            }
            _ => Err(RpcError::method_not_found(format!(
                "Method {} not found",
                method
            ))),
        }
    }

    fn call_tool(&mut self, name: &str, args: &Value) -> Result<String, RpcError> {
        match name {
            "analyze_codebase" => {
                let path = args
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::invalid_params("Missing path"))?;
                let includes = parse_include_paths_arg(args)?;
                self.analyze_path(path, &includes)
            }
            "search_symbols" => {
                let query = args
                    .get("query")
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::invalid_params("Missing query"))?;
                let mut results = Vec::new();

                let mut fn_names: Vec<&String> = self
                    .index
                    .functions
                    .keys()
                    .filter(|n| n.contains(query))
                    .collect();
                fn_names.sort();
                for name in fn_names {
                    for m in &self.index.functions[name] {
                        let doc_suffix = m
                            .doc
                            .as_deref()
                            .and_then(|d| d.lines().next())
                            .map(|l| format!(" — {}", l))
                            .unwrap_or_default();
                        results.push(format!(
                            "Function: {} ({}:{}-{}) | {}{}",
                            name, m.path, m.start_line, m.end_line, m.signature, doc_suffix
                        ));
                    }
                }

                let mut shape_names: Vec<&String> = self
                    .index
                    .shapes
                    .keys()
                    .filter(|n| n.contains(query))
                    .collect();
                shape_names.sort();
                for name in shape_names {
                    for m in &self.index.shapes[name] {
                        let doc_suffix = m
                            .doc
                            .as_deref()
                            .and_then(|d| d.lines().next())
                            .map(|l| format!(" — {}", l))
                            .unwrap_or_default();
                        results.push(format!(
                            "Shape: {} ({}:{}-{}) | # {} {}{}",
                            name,
                            m.path,
                            m.start_line,
                            m.end_line,
                            name,
                            m.fields.join(" "),
                            doc_suffix
                        ));
                    }
                }
                Ok(results.join("\n"))
            }
            "get_definition" => {
                let name = args
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::invalid_params("Missing name"))?;
                let path_filter = args.get("path").and_then(Value::as_str);
                let mut blocks = Vec::new();

                if let Some(metas) = self.index.functions.get(name) {
                    for meta in metas {
                        if let Some(p) = path_filter {
                            if !paths_match(&meta.path, p) {
                                continue;
                            }
                        }
                        let mut block = format!(
                            "Function: {}\nPath: {}\nLines: {}-{}\nSignature: {}\nFingerprint: {}\nCalls: {:?}",
                            name,
                            meta.path,
                            meta.start_line,
                            meta.end_line,
                            meta.signature,
                            meta.fingerprint,
                            meta.calls
                        );
                        if let Some(doc) = &meta.doc {
                            block.push_str(&format!("\nDoc: {}", doc));
                        }
                        block.push_str(&format!("\nSource:\n{}", meta.source));
                        blocks.push(block);
                    }
                }
                if let Some(metas) = self.index.shapes.get(name) {
                    for meta in metas {
                        if let Some(p) = path_filter {
                            if !paths_match(&meta.path, p) {
                                continue;
                            }
                        }
                        let mut block = format!(
                            "Shape: {}\nPath: {}\nLines: {}-{}\nFields: {:?}",
                            name, meta.path, meta.start_line, meta.end_line, meta.fields
                        );
                        if let Some(doc) = &meta.doc {
                            block.push_str(&format!("\nDoc: {}", doc));
                        }
                        block.push_str(&format!("\nSource:\n{}", meta.source));
                        blocks.push(block);
                    }
                }

                if blocks.is_empty() {
                    Err(RpcError::invalid_params(format!("Symbol not found: {}", name)))
                } else {
                    Ok(blocks.join("\n---\n"))
                }
            }
            "get_diagnostics" => {
                let path = args
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::invalid_params("Missing path"))?;
                let includes = parse_include_paths_arg(args)?;
                let content = std::fs::read_to_string(path)
                    .map_err(|e| RpcError::internal(e.to_string()))?;
                let resolved_includes = self.merged_includes(Some(path), &includes);
                let parsed = match parse_module_with_includes(&content, path, &resolved_includes) {
                    Ok(p) => p,
                    Err(e) => return Ok(format!("Error: {}", e)),
                };
                match verify_parsed_module(&parsed, path) {
                    Ok(()) => Ok("No errors found".to_string()),
                    Err(e) => Ok(format!("Error: {}", e)),
                }
            }
            "find_callers" => {
                let symbol = args
                    .get("symbol")
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::invalid_params("Missing symbol"))?;
                let mut callers = Vec::new();
                for (caller, metas) in &self.index.functions {
                    if metas.iter().any(|m| m.calls.iter().any(|c| c == symbol)) {
                        callers.push(caller.clone());
                    }
                }
                callers.sort();
                Ok(format!("Callers of {}: {:?}", symbol, callers))
            }
            "structural_search" => {
                let function_name = args
                    .get("function_name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::invalid_params("Missing function_name"))?;
                let metas = self
                    .index
                    .functions
                    .get(function_name)
                    .ok_or_else(|| RpcError::invalid_params("Function not found"))?;
                let target_fps: HashSet<&str> =
                    metas.iter().map(|m| m.fingerprint.as_str()).collect();
                let mut matches: Vec<String> = self
                    .index
                    .functions
                    .iter()
                    .filter(|(_, ms)| ms.iter().any(|m| target_fps.contains(m.fingerprint.as_str())))
                    .map(|(n, _)| n.clone())
                    .collect();
                matches.sort();
                Ok(format!(
                    "Functions with same structure as {}: {:?}",
                    function_name, matches
                ))
            }
            "run_symbol_tests" => {
                let path = args
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::invalid_params("Missing path"))?;
                let test_data_dir = args.get("test_data_dir").and_then(Value::as_str);
                let includes = parse_include_paths_arg(args)?;
                let resolved_includes = self.merged_includes(Some(path), &includes);

                let report = run_tests_with_compiler(path, test_data_dir, &resolved_includes)
                    .map_err(RpcError::internal)?;

                // Map each failure to the target symbol's AST fingerprint.
                let results = report.get("results").cloned().unwrap_or_else(|| json!([]));
                let mut failures = serde_json::Map::new();
                for r in results.as_array().into_iter().flatten() {
                    if r.get("passed").and_then(Value::as_bool) == Some(true) {
                        continue;
                    }
                    let fp = r
                        .get("fingerprint")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    failures.insert(
                        fp,
                        json!({
                            "symbol": r.get("name").cloned().unwrap_or(Value::Null),
                            "panic_message": r.get("panic_message").cloned().unwrap_or(Value::Null),
                        }),
                    );
                }
                let payload = json!({
                    "file": report.get("file").cloned().unwrap_or(Value::Null),
                    "total": report.get("total").cloned().unwrap_or(json!(0)),
                    "passed": report.get("passed").cloned().unwrap_or(json!(0)),
                    "failed": report.get("failed").cloned().unwrap_or(json!(0)),
                    "results": results,
                    "failures": failures,
                });
                Ok(serde_json::to_string(&payload).unwrap_or_default())
            }
            "patch_symbol" => self.patch_symbol(args),
            _ => Err(RpcError::method_not_found(format!(
                "Tool {} not found",
                name
            ))),
        }
    }

    fn patch_symbol(&mut self, args: &Value) -> Result<String, RpcError> {
        let symbol_name = args
            .get("symbol_name")
            .or_else(|| args.get("function_name"))
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::invalid_params("Missing symbol_name (or function_name)"))?;
        let path_arg = args.get("path").and_then(Value::as_str);
        let create = args.get("create").and_then(Value::as_bool).unwrap_or(false);
        let new_source = args.get("new_source").and_then(Value::as_str);
        let new_body_llm = args.get("new_body_llm").and_then(Value::as_str);
        let new_body_ast = args.get("new_body_ast").filter(|v| !v.is_null());
        let includes = parse_include_paths_arg(args)?;

        let mode_count = usize::from(new_source.is_some())
            + usize::from(new_body_llm.is_some())
            + usize::from(new_body_ast.is_some());
        if mode_count != 1 {
            return Err(RpcError::invalid_params(
                "Provide exactly one of new_source, new_body_llm, or new_body_ast",
            ));
        }

        if create {
            let src_snippet = new_source.ok_or_else(|| {
                RpcError::invalid_params("create: true requires new_source with a complete .llm definition")
            })?;
            let file_path = path_arg
                .filter(|p| !p.is_empty())
                .ok_or_else(|| RpcError::invalid_params("create: true requires path"))?
                .to_string();
            let resolved_includes = self.merged_includes(Some(&file_path), &includes);

            let existing = if Path::new(&file_path).exists() {
                std::fs::read_to_string(&file_path)
                    .map_err(|e| RpcError::internal(e.to_string()))?
            } else {
                String::new()
            };

            let orig_spans = if existing.is_empty() {
                Vec::new()
            } else {
                parse_module_with_includes(&existing, &file_path, &resolved_includes)
                    .map_err(|e| RpcError::internal(format!("Existing file parse error: {}", e)))?
                    .spans
            };

            if orig_spans.iter().any(|s| s.name.as_deref() == Some(symbol_name)) {
                return Err(RpcError::invalid_params(format!(
                    "Symbol '{}' already exists in '{}'; omit create or set create: false to replace it",
                    symbol_name, file_path
                )));
            }

            let trimmed = src_snippet.trim();
            if trimmed.is_empty() {
                return Err(RpcError::invalid_params("new_source cannot be empty"));
            }
            let candidate = if existing.trim_end().is_empty() {
                format!("{}\n", trimmed)
            } else {
                format!("{}\n\n{}\n", existing.trim_end(), trimmed)
            };

            let parsed = parse_module_with_includes(&candidate, &file_path, &resolved_includes)
                .map_err(|e| RpcError::invalid_params(format!("Validation parse error: {}", e)))?;
            if parsed.spans.len() != orig_spans.len() + 1 {
                return Err(RpcError::invalid_params(format!(
                    "create: true requires new_source to define exactly one top-level declaration (found {} new items)",
                    parsed.spans.len().saturating_sub(orig_spans.len())
                )));
            }
            let added = parsed.spans.last().unwrap();
            if added.name.as_deref() != Some(symbol_name) {
                return Err(RpcError::invalid_params(format!(
                    "new_source defines '{:?}', expected '{}'",
                    added.name, symbol_name
                )));
            }
            verify_parsed_module(&parsed, &file_path)
                .map_err(|e| RpcError::invalid_params(format!("Validation error: {}", e)))?;

            if let Some(parent) = Path::new(&file_path).parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| RpcError::internal(e.to_string()))?;
                }
            }
            std::fs::write(&file_path, &candidate)
                .map_err(|e| RpcError::internal(e.to_string()))?;
            let _ = self.index_one_file(&file_path, &includes);
            return Ok(format!(
                "Created symbol '{}' in {}",
                symbol_name, file_path
            ));
        }

        // Resolve target file path from index, or index `path` on demand if not yet indexed.
        let resolved = match self.index.resolve_symbol(symbol_name, path_arg) {
            Ok(sym) => sym,
            Err(err) => {
                if let Some(p) = path_arg {
                    if Path::new(p).is_file() {
                        let _ = self.index_one_file(p, &includes);
                        self.index
                            .resolve_symbol(symbol_name, Some(p))
                            .map_err(RpcError::invalid_params)?
                    } else {
                        return Err(RpcError::invalid_params(err));
                    }
                } else {
                    return Err(RpcError::invalid_params(err));
                }
            }
        };

        let file_path = resolved.path().to_string();
        if resolved.is_shape() && new_source.is_none() {
            return Err(RpcError::invalid_params(format!(
                "'{}' is a shape; pass new_source to replace it",
                symbol_name
            )));
        }

        let content = std::fs::read_to_string(&file_path)
            .map_err(|e| RpcError::internal(e.to_string()))?;
        let resolved_includes = self.merged_includes(Some(&file_path), &includes);
        let orig_parsed = parse_module_with_includes(&content, &file_path, &resolved_includes)
            .map_err(|e| RpcError::internal(format!("Parse error in {}: {}", file_path, e)))?;

        let target_idx = orig_parsed
            .spans
            .iter()
            .position(|sp| sp.name.as_deref() == Some(symbol_name))
            .ok_or_else(|| {
                RpcError::internal(format!(
                    "Symbol '{}' not found in parsed source file '{}'",
                    symbol_name, file_path
                ))
            })?;
        let target_span = &orig_parsed.spans[target_idx];

        let candidate = if let Some(src_snippet) = new_source {
            let trimmed = src_snippet.trim();
            if trimmed.is_empty() {
                return Err(RpcError::invalid_params("new_source cannot be empty"));
            }
            format!(
                "{}{}{}",
                &content[..target_span.start_byte],
                trimmed,
                &content[target_span.end_byte..]
            )
        } else {
            let (b_start, b_end, _, _) = target_span.body_span.ok_or_else(|| {
                RpcError::internal(format!(
                    "Target '{}' has no recorded body span",
                    symbol_name
                ))
            })?;
            let replacement_body = if let Some(body_src) = new_body_llm {
                let trimmed = body_src.trim();
                if trimmed.is_empty() {
                    return Err(RpcError::invalid_params("new_body_llm cannot be empty"));
                }
                trimmed.to_string()
            } else {
                let body_val = new_body_ast.unwrap();
                let ast_expr: Expr = serde_json::from_value(body_val.clone())
                    .map_err(|e| RpcError::invalid_params(format!("Invalid AST: {}", e)))?;
                format!("{}", PrettyExpr::new(&ast_expr, 1))
            };
            format!(
                "{}{}{}",
                &content[..b_start],
                replacement_body,
                &content[b_end..]
            )
        };

        // Pre-validate candidate source in memory before writing to disk.
        let candidate_parsed = parse_module_with_includes(&candidate, &file_path, &resolved_includes)
            .map_err(|e| RpcError::invalid_params(format!("Validation parse error: {}", e)))?;
        if candidate_parsed.spans.len() != orig_parsed.spans.len() {
            return Err(RpcError::invalid_params(format!(
                "Patch must preserve top-level declaration count (expected {}, found {})",
                orig_parsed.spans.len(),
                candidate_parsed.spans.len()
            )));
        }
        let patched_span = &candidate_parsed.spans[target_idx];
        if patched_span.name.as_deref() != Some(symbol_name) {
            return Err(RpcError::invalid_params(format!(
                "Patched declaration became '{:?}', expected '{}'",
                patched_span.name, symbol_name
            )));
        }
        verify_parsed_module(&candidate_parsed, &file_path)
            .map_err(|e| RpcError::invalid_params(format!("Validation error: {}", e)))?;

        std::fs::write(&file_path, &candidate)
            .map_err(|e| RpcError::internal(e.to_string()))?;
        let _ = self.index_one_file(&file_path, &includes);

        Ok(format!("Successfully patched symbol: {}", symbol_name))
    }

    fn process_json_line(&mut self, line: &str) -> Option<Value> {
        let req: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => {
                return Some(json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": {
                        "code": ERR_PARSE,
                        "message": format!("Parse error: {}", e)
                    }
                }));
            }
        };

        let Some(obj) = req.as_object() else {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": {
                    "code": ERR_INVALID_REQUEST,
                    "message": "Invalid Request: expected JSON object"
                }
            }));
        };

        // JSON-RPC notifications omit "id"; never respond to notifications.
        let id = match obj.get("id") {
            Some(id_val) => id_val.clone(),
            None => return None,
        };

        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": ERR_INVALID_REQUEST,
                    "message": "Invalid Request: missing string method"
                }
            }));
        };

        let params = obj.get("params");
        match self.handle_method(method, params) {
            Ok(result) => Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": result
            })),
            Err(err) => Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": err.code,
                    "message": err.message
                }
            })),
        }
    }
}

fn tool_definitions() -> Value {
    let include_paths_prop = json!({
        "type": "array",
        "items": { "type": "string" },
        "description": "Additional library include paths (-I). Ancestor lib/ directories are discovered automatically."
    });
    json!([
        {
            "name": "analyze_codebase",
            "description": "Indexes all .llm files in the given path (auto-resolving lib/ components)",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Local path to a .llm file or directory" },
                    "include_paths": include_paths_prop
                },
                "required": ["path"]
            }
        },
        {
            "name": "search_symbols",
            "description": "Searches indexed functions and shapes by name, returning locations, signatures, and doc summaries",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string" }
                },
                "required": ["query"]
            }
        },
        {
            "name": "get_definition",
            "description": "Returns the compact .llm source snippet, location, signature, fingerprint, and doc comment of a function or shape",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "path": { "type": "string", "description": "Optional source file path to filter results" }
                },
                "required": ["name"]
            }
        },
        {
            "name": "get_diagnostics",
            "description": "Runs parser and semantic verification on a file and returns errors (auto-resolving lib/ components)",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "include_paths": include_paths_prop
                },
                "required": ["path"]
            }
        },
        {
            "name": "find_callers",
            "description": "Finds all functions that call the given symbol",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "symbol": { "type": "string" }
                },
                "required": ["symbol"]
            }
        },
        {
            "name": "structural_search",
            "description": "Finds functions with a similar AST structure (comment-invariant)",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "function_name": { "type": "string" }
                },
                "required": ["function_name"]
            }
        },
        {
            "name": "run_symbol_tests",
            "description": "Discovers functions tagged M \"test\" in a .llm file, executes each in an isolated sandboxed process, and returns structured JSON mapping test failures to the target symbol's AST fingerprint",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to the .llm source file containing the tests" },
                    "test_data_dir": { "type": "string", "description": "Base path for external mock data, injected as TEST_DATA_DIR (default ./tests/data)" },
                    "include_paths": include_paths_prop
                },
                "required": ["path"]
            }
        },
        {
            "name": "patch_symbol",
            "description": "Span-splices and pre-validates edits (or creation) for a function or shape using compact .llm syntax (new_source / new_body_llm) or legacy new_body_ast, preserving unrelated code and comments",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "symbol_name": { "type": "string", "description": "Name of the function or shape to patch or create" },
                    "function_name": { "type": "string", "description": "Alias for symbol_name (kept for backward compatibility)" },
                    "new_source": { "type": "string", "description": "Complete replacement (or new) .llm top-level declaration" },
                    "new_body_llm": { "type": "string", "description": "Replacement .llm expression for a function body" },
                    "new_body_ast": { "type": "object", "description": "Legacy Expr JSON object for a function body" },
                    "path": { "type": "string", "description": "Source file path; required when symbol_name is ambiguous across files or create is true" },
                    "create": { "type": "boolean", "description": "When true, append new_source as a new declaration in path after validation" },
                    "include_paths": include_paths_prop
                }
            }
        }
    ])
}

fn serve_stdio(
    state: &mut MCPServerState,
    reader: impl BufRead,
    mut writer: impl Write,
) -> std::io::Result<()> {
    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if let Some(resp) = state.process_json_line(&line) {
            let out = serde_json::to_string(&resp).unwrap_or_default();
            writer.write_all(out.as_bytes())?;
            writer.write_all(b"\n")?;
            writer.flush()?;
        }
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let reader = BufReader::new(stdin.lock());
    let writer = BufWriter::new(stdout.lock());
    let mut state = MCPServerState::new();
    serve_stdio(&mut state, reader, writer)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn index_source(index: &mut CodebaseIndex, path: &str, src: &str) -> usize {
        let mut parser = Parser::new(Lexer::new(src), path.to_string()).unwrap();
        let exprs = parser.parse_module().unwrap();
        index.index_parsed(path, src, &exprs, &parser.top_level_spans).0
    }

    fn temp_test_dir(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "llmlang_mcp_test_{}_{}_{}",
            name,
            std::process::id(),
            nanos
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn reindexing_a_file_does_not_duplicate_entries() {
        let mut index = CodebaseIndex::new();
        let src = "# Point x:int y:int\n: main:int x:int y:int\n    + $ x $ y";
        for _ in 0..3 {
            index_source(&mut index, "a.llm", src);
        }
        assert_eq!(index.functions.get("main").map(|m| m.len()), Some(1));
        assert_eq!(index.shapes.get("Point").map(|m| m.len()), Some(1));
    }

    #[test]
    fn reindexing_drops_renamed_and_deleted_symbols() {
        let mut index = CodebaseIndex::new();
        index_source(
            &mut index,
            "a.llm",
            ": old_name:int x:int\n    $ x\n: gone:int x:int\n    $ x",
        );
        index_source(&mut index, "a.llm", ": new_name:int x:int\n    $ x");
        assert!(index.functions.get("old_name").is_none());
        assert!(index.functions.get("gone").is_none());
        assert!(index.functions.get("new_name").is_some());
    }

    #[test]
    fn purge_only_affects_the_reindexed_file() {
        let mut index = CodebaseIndex::new();
        index_source(&mut index, "a.llm", ": main:int\n    1");
        index_source(&mut index, "b.llm", ": main:int\n    2");
        index_source(&mut index, "a.llm", ": main:int\n    3");
        let paths: Vec<&str> = index.functions["main"]
            .iter()
            .map(|m| m.path.as_str())
            .collect();
        assert_eq!(paths.len(), 2);
        assert!(paths.contains(&"a.llm") && paths.contains(&"b.llm"));
    }

    #[test]
    fn resolve_symbol_disambiguates_by_path() {
        let mut index = CodebaseIndex::new();
        index_source(
            &mut index,
            "a.llm",
            ": main:int\n    1\n: only_here:int\n    1",
        );
        index_source(&mut index, "b.llm", ": main:int\n    2");

        // Unique name resolves without a path.
        assert_eq!(index.resolve_symbol("only_here", None).unwrap().path(), "a.llm");
        // Ambiguous name without a path is an error naming the candidates.
        let err = match index.resolve_symbol("main", None) {
            Ok(_) => panic!("expected ambiguity error"),
            Err(e) => e,
        };
        assert!(
            err.contains("multiple files") && err.contains("a.llm") && err.contains("b.llm"),
            "{}",
            err
        );
        // A path picks the right definition; a wrong path is an error.
        assert_eq!(
            index.resolve_symbol("main", Some("b.llm")).unwrap().path(),
            "b.llm"
        );
        assert!(index.resolve_symbol("main", Some("c.llm")).is_err());
        assert!(index.resolve_symbol("missing", None).is_err());
    }

    #[test]
    fn stdio_loop_flushes_on_immediate_eof_and_handles_parse_error() {
        let input = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{},\"clientInfo\":{\"name\":\"t\",\"version\":\"1\"}}}\n\
                     {\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n\
                     {bad json\n\
                     {\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n";
        let mut out = Vec::new();
        let mut state = MCPServerState::new();
        serve_stdio(&mut state, Cursor::new(input), &mut out).unwrap();

        let text = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        // Notification produces no line -> 3 responses for 4 input lines.
        assert_eq!(lines.len(), 3, "unexpected output: {}", text);

        let r1: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(r1["id"], json!(1));
        assert_eq!(r1["result"]["serverInfo"]["name"], json!("llm-mcp"));

        let r2: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(r2["error"]["code"], json!(ERR_PARSE));

        let r3: Value = serde_json::from_str(lines[2]).unwrap();
        assert_eq!(r3["id"], json!(2));
        assert_eq!(r3["result"], json!({}));
    }

    #[test]
    fn doc_comments_and_comment_invariant_fingerprints() {
        let src1 = "// Top file header\n\n// Trailing should stay on prev\n: helper:int\n    1 // trailing on helper\n\n// Adds one to x.\n// Second doc line.\n: inc:int x:int\n    + $ x 1\n";
        let src2 = ": inc:int x:int\n    + $ x 1 // completely different comment\n";

        let mut i1 = CodebaseIndex::new();
        index_source(&mut i1, "a.llm", src1);
        let inc1 = &i1.functions["inc"][0];
        assert_eq!(
            inc1.doc.as_deref(),
            Some("Adds one to x.\nSecond doc line.")
        );
        // Helper only had a comment without blank line above it ("Trailing should stay on prev"),
        // whereas "Top file header" was separated by a blank line.
        assert_eq!(
            i1.functions["helper"][0].doc.as_deref(),
            Some("Trailing should stay on prev")
        );

        let mut i2 = CodebaseIndex::new();
        index_source(&mut i2, "b.llm", src2);
        assert_eq!(inc1.fingerprint, i2.functions["inc"][0].fingerprint);
        assert!(i2.functions["inc"][0].doc.is_none());

        let mut i3 = CodebaseIndex::new();
        index_source(&mut i3, "c.llm", "// File header only\n\n: lonely:int\n    1\n");
        assert!(i3.functions["lonely"][0].doc.is_none());
    }

    #[test]
    fn span_splicing_preserves_other_symbols_and_comments_and_validates() {
        let dir = temp_test_dir("splice");
        let file_path = dir.join("sample.llm");
        let original = "\
// Keep header comment

// Keeps untouched helper.
: helper:int a:int
    + $ a 10 // inline helper comment

// Target doc comment.
: target:int x:int y:int
    + $ x $ y

// Tail function.
: tail:int z:int
    * $ z 2
";
        std::fs::write(&file_path, original).unwrap();
        let file_str = file_path.display().to_string();

        let mut state = MCPServerState::new();
        let idx_res = state
            .call_tool("analyze_codebase", &json!({ "path": file_str }))
            .unwrap();
        assert!(idx_res.contains("Indexed 3 functions"));

        // get_definition returns compact .llm source and doc comment.
        let def = state
            .call_tool("get_definition", &json!({ "name": "target" }))
            .unwrap();
        assert!(def.contains("Doc: Target doc comment."));
        assert!(def.contains("+ $ x $ y"));
        assert!(!def.contains("BinaryOp"));

        // Invalid edit fails before touching disk.
        let bad = state.call_tool(
            "patch_symbol",
            &json!({
                "symbol_name": "target",
                "path": file_str,
                "new_body_llm": "+ $ x $ unknown_var"
            }),
        );
        assert!(bad.is_err());
        assert_eq!(std::fs::read_to_string(&file_path).unwrap(), original);

        // Valid body edit preserves helper, tail, doc comments, and inline comments.
        state
            .call_tool(
                "patch_symbol",
                &json!({
                    "symbol_name": "target",
                    "path": file_str,
                    "new_body_llm": "* $ x $ y"
                }),
            )
            .unwrap();
        let after_body = std::fs::read_to_string(&file_path).unwrap();
        assert!(after_body.contains("// Keep header comment"));
        assert!(after_body.contains("// inline helper comment"));
        assert!(after_body.contains("// Target doc comment."));
        assert!(after_body.contains("* $ x $ y"));
        assert!(after_body.contains("// Tail function."));

        // Full definition replacement with new_source + create: true.
        state
            .call_tool(
                "patch_symbol",
                &json!({
                    "symbol_name": "added",
                    "path": file_str,
                    "create": true,
                    "new_source": ": added:int v:int\n    + $ v 42"
                }),
            )
            .unwrap();
        let after_create = std::fs::read_to_string(&file_path).unwrap();
        assert!(after_create.contains(": added:int v:int"));
        assert_eq!(
            state
                .index
                .functions
                .get("added")
                .map(|m| m[0].source.as_str()),
            Some(": added:int v:int\n    + $ v 42")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn get_diagnostics_resolves_lib_and_custom_include_paths() {
        let dir = temp_test_dir("includes");
        let inc_dir = dir.join("custom_inc");
        std::fs::create_dir_all(&inc_dir).unwrap();
        std::fs::write(inc_dir.join("mylib.llmi"), ": ext_fn 1 -> int x:int\n").unwrap();

        let src_file = dir.join("prog.llm");
        std::fs::write(
            &src_file,
            "I mylib ext_fn\n: main:int\n    @1 ext_fn 5\n",
        )
        .unwrap();
        let src_str = src_file.display().to_string();

        let mut state = MCPServerState::new();
        // Without custom include, E017 is reported.
        let diag_missing = state
            .call_tool("get_diagnostics", &json!({ "path": src_str }))
            .unwrap();
        assert!(diag_missing.contains("E017"), "{}", diag_missing);

        // With explicit include_paths, parsing and verification succeed.
        let diag_ok = state
            .call_tool(
                "get_diagnostics",
                &json!({
                    "path": src_str,
                    "include_paths": [inc_dir.display().to_string()]
                }),
            )
            .unwrap();
        assert_eq!(diag_ok, "No errors found");

        // Also catches semantic verification errors (linear use-after-move / return type mismatch).
        let bad_file = dir.join("bad_sem.llm");
        std::fs::write(&bad_file, ": bad:int s:str\n    $ s\n").unwrap();
        let diag_sem = state
            .call_tool(
                "get_diagnostics",
                &json!({ "path": bad_file.display().to_string() }),
            )
            .unwrap();
        assert!(diag_sem.starts_with("Error:"), "{}", diag_sem);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
