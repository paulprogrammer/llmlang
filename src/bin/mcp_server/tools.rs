use crate::includes::{
    parse_include_paths_arg, resolve_include_paths, run_tests_with_compiler,
};
use crate::index::{paths_match, CodebaseIndex};
use crate::patch::{parse_module_with_includes, verify_parsed_module};
use crate::transport::{
    tool_definitions, RpcError, ERR_INVALID_REQUEST, ERR_PARSE, LLM_SPEC, LLM_SPEC_CONCURRENCY,
    LLM_SPEC_DATABASES, LLM_SPEC_HTTP, MCP_GUIDE, RUNTIME_INTERNALS,
};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use walkdir::WalkDir;

pub struct MCPServerState {
    pub index: CodebaseIndex,
    pub root: Option<PathBuf>,
}

impl MCPServerState {
    #[allow(dead_code)]
    pub fn new() -> Self {
        Self::with_root(None)
    }

    pub fn with_root(root: Option<PathBuf>) -> Self {
        Self {
            index: CodebaseIndex::new(),
            root: root.map(|r| std::fs::canonicalize(&r).unwrap_or(r)),
        }
    }

    pub fn check_confined_path(
        &self,
        raw: &str,
        allow_missing_leaf: bool,
    ) -> Result<PathBuf, RpcError> {
        let p = PathBuf::from(raw);
        let Some(ref root) = self.root else {
            return Ok(p);
        };
        if raw.is_empty() {
            return Err(RpcError::invalid_params("Path cannot be empty"));
        }
        let abs = if p.is_absolute() {
            p
        } else {
            std::env::current_dir()
                .map_err(|e| RpcError::internal(e.to_string()))?
                .join(p)
        };
        if abs.exists() {
            let canon = std::fs::canonicalize(&abs).map_err(|e| {
                RpcError::invalid_params(format!("Cannot resolve path '{}': {}", raw, e))
            })?;
            if !canon.starts_with(root) {
                return Err(RpcError::invalid_params(format!(
                    "Path '{}' escapes configured MCP root",
                    raw
                )));
            }
            return Ok(canon);
        }
        if !allow_missing_leaf {
            // Still verify ancestor confinement so non-existent probes cannot escape root.
            let mut probe: &Path = &abs;
            while !probe.exists() {
                probe = probe.parent().ok_or_else(|| {
                    RpcError::invalid_params(format!("Path '{}' escapes configured MCP root", raw))
                })?;
            }
            let existing_canon = std::fs::canonicalize(probe).map_err(|e| {
                RpcError::invalid_params(format!("Cannot resolve path '{}': {}", raw, e))
            })?;
            if !existing_canon.starts_with(root) {
                return Err(RpcError::invalid_params(format!(
                    "Path '{}' escapes configured MCP root",
                    raw
                )));
            }
            return Err(RpcError::invalid_params(format!(
                "Path does not exist: {}",
                raw
            )));
        }
        // Walk ancestors until an existing dir is found, ensuring no '..' in missing tail.
        let mut tail_rev = Vec::new();
        let mut probe: &Path = &abs;
        let existing_canon = loop {
            if probe.exists() {
                break std::fs::canonicalize(probe).map_err(|e| {
                    RpcError::invalid_params(format!("Cannot resolve path '{}': {}", raw, e))
                })?;
            }
            let name = probe.file_name().ok_or_else(|| {
                RpcError::invalid_params(format!("Path '{}' escapes configured MCP root", raw))
            })?;
            if tail_rev.iter().any(|_| false) {
                unreachable!();
            }
            let _ = Component::Normal(name);
            tail_rev.push(name.to_os_string());
            probe = probe.parent().ok_or_else(|| {
                RpcError::invalid_params(format!("Path '{}' escapes configured MCP root", raw))
            })?;
        };
        if abs.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err(RpcError::invalid_params(format!(
                "'..' segments not permitted in new path '{}'",
                raw
            )));
        }
        if !existing_canon.starts_with(root) {
            return Err(RpcError::invalid_params(format!(
                "Path '{}' escapes configured MCP root",
                raw
            )));
        }
        let mut resolved = existing_canon;
        for seg in tail_rev.into_iter().rev() {
            resolved.push(seg);
        }
        Ok(resolved)
    }

    pub fn check_confined_includes(&self, includes: &[String]) -> Result<(), RpcError> {
        if self.root.is_some() {
            for inc in includes {
                if !inc.trim().is_empty() {
                    let _ = self.check_confined_path(inc, false)?;
                }
            }
        }
        Ok(())
    }

    pub fn merged_includes(&self, target: Option<&str>, explicit: &[String]) -> Vec<String> {
        let mut combined = explicit.to_vec();
        for inc in &self.index.extra_includes {
            if !combined.contains(inc) {
                combined.push(inc.clone());
            }
        }
        resolve_include_paths(target, &combined)
    }

    pub fn index_one_file(
        &mut self,
        file_path: &str,
        explicit_includes: &[String],
    ) -> Result<usize, String> {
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

    pub fn analyze_path(
        &mut self,
        path: &str,
        explicit_includes: &[String],
    ) -> Result<String, RpcError> {
        let _ = self.check_confined_path(path, false)?;
        self.check_confined_includes(explicit_includes)?;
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
            summary.push_str(&format!(
                "\nSkipped {} file(s) with parse errors:\n{}",
                skipped.len(),
                skipped.join("\n")
            ));
        }
        Ok(summary)
    }

    pub fn handle_method(&mut self, method: &str, params: Option<&Value>) -> Result<Value, RpcError> {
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
                        "name": "llmlang Core Specification (Plain Text)",
                        "mimeType": "text/plain",
                        "description": "Core grammar, ownership, shapes, types, JSON, everyday modules, common mistakes, and index of optional spec fragments"
                    },
                    {
                        "uri": "llm://spec/http",
                        "name": "llmlang Spec: HTTP, Routing, Guards, and Crypto",
                        "mimeType": "text/plain",
                        "description": "Load for HTTP/HTTPS servers, rt routers, route guards, ctx_* request context, outbound http/fetch, and crypto/cms"
                    },
                    {
                        "uri": "llm://spec/databases",
                        "name": "llmlang Spec: Databases, Row Helpers, and Joins",
                        "mimeType": "text/plain",
                        "description": "Load for SQL databases (I db), named :param queries, row helpers (insert, get), and in-memory joins (jn)"
                    },
                    {
                        "uri": "llm://spec/concurrency",
                        "name": "llmlang Spec: Structured Concurrency and Channels",
                        "mimeType": "text/plain",
                        "description": "Load for par, fan, pmap, typed bounded channels (chan/csend/crecv/cclose), and max_fork_depth"
                    },
                    {
                        "uri": "llm://runtime-internals",
                        "name": "llmlang Runtime Internals and Limits",
                        "mimeType": "text/markdown",
                        "description": "ABI headers, SoA memory layout, regex cache, rt lowering, SSRF env vars, unwinding, and LLM_* limits"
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
                let (mime_type, content) = match uri {
                    "llm://spec" | "llm://fundamentals" => ("text/plain", LLM_SPEC),
                    "llm://spec/http" => ("text/plain", LLM_SPEC_HTTP),
                    "llm://spec/databases" => ("text/plain", LLM_SPEC_DATABASES),
                    "llm://spec/concurrency" => ("text/plain", LLM_SPEC_CONCURRENCY),
                    "llm://runtime-internals" => ("text/markdown", RUNTIME_INTERNALS),
                    "llm://agent-workflow" => ("text/markdown", MCP_GUIDE),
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
                        "mimeType": mime_type,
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

    pub fn call_tool(&mut self, name: &str, args: &Value) -> Result<String, RpcError> {
        match name {
            "analyze_codebase" => {
                let path = args
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::invalid_params("Missing path"))?;
                let includes = parse_include_paths_arg(args)?;
                self.analyze_path(path, &includes)
            }
            "search_symbols" => self.search_symbols(args),
            "get_definition" => self.get_definition(args),
            "get_diagnostics" => self.get_diagnostics(args),
            "find_callers" => self.find_callers(args),
            "structural_search" => self.structural_search(args),
            "run_symbol_tests" => self.run_symbol_tests(args),
            "patch_symbol" => self.patch_symbol(args),
            _ => Err(RpcError::method_not_found(format!(
                "Tool {} not found",
                name
            ))),
        }
    }

    fn search_symbols(&self, args: &Value) -> Result<String, RpcError> {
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

    fn get_definition(&self, args: &Value) -> Result<String, RpcError> {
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

    fn get_diagnostics(&self, args: &Value) -> Result<String, RpcError> {
        let path = args
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::invalid_params("Missing path"))?;
        let includes = parse_include_paths_arg(args)?;
        let _ = self.check_confined_path(path, false)?;
        self.check_confined_includes(&includes)?;
        let content =
            std::fs::read_to_string(path).map_err(|e| RpcError::internal(e.to_string()))?;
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

    fn find_callers(&self, args: &Value) -> Result<String, RpcError> {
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

    fn structural_search(&self, args: &Value) -> Result<String, RpcError> {
        let function_name = args
            .get("function_name")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::invalid_params("Missing function_name"))?;
        let metas = self
            .index
            .functions
            .get(function_name)
            .ok_or_else(|| RpcError::invalid_params("Function not found"))?;
        let target_fps: HashSet<&str> = metas.iter().map(|m| m.fingerprint.as_str()).collect();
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

    fn run_symbol_tests(&self, args: &Value) -> Result<String, RpcError> {
        let path = args
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::invalid_params("Missing path"))?;
        let test_data_dir = args.get("test_data_dir").and_then(Value::as_str);
        let includes = parse_include_paths_arg(args)?;
        let _ = self.check_confined_path(path, false)?;
        if let Some(td) = test_data_dir {
            let _ = self.check_confined_path(td, true)?;
        }
        self.check_confined_includes(&includes)?;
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

    pub fn process_json_line(&mut self, line: &str) -> Option<Value> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::temp_test_dir;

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
        let diag_missing = state
            .call_tool("get_diagnostics", &json!({ "path": src_str }))
            .unwrap();
        assert!(diag_missing.contains("E017"), "{}", diag_missing);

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

        let bad_file = dir.join("bad_sem.llm");
        std::fs::write(&bad_file, ": ok:int\n    1\n: bad:int s:str\n    $ s\n").unwrap();
        let diag_sem = state
            .call_tool(
                "get_diagnostics",
                &json!({ "path": bad_file.display().to_string() }),
            )
            .unwrap();
        assert!(diag_sem.starts_with("Error:"), "{}", diag_sem);
        assert!(diag_sem.contains(":4)"), "expected line 4 diagnostic, got {}", diag_sem);
        assert!(diag_sem.contains("expected int") || diag_sem.contains("declares return type"), "expected actionable message in {}", diag_sem);

        let e002_file = dir.join("bad_kw.llm");
        std::fs::write(&e002_file, "# R id:int\n: main:int 0\n").unwrap();
        let diag_e002 = state
            .call_tool(
                "get_diagnostics",
                &json!({ "path": e002_file.display().to_string() }),
            )
            .unwrap();
        assert!(diag_e002.contains("E002") && diag_e002.contains("reserved keyword 'R'"), "{}", diag_e002);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_callers_structural_search_and_missing_symbol_errors() {
        let dir = temp_test_dir("tools_query");
        let f1 = dir.join("one.llm");
        let f2 = dir.join("two.llm");
        std::fs::write(&f1, ": leaf:int x:int\n    + $ x 1\n: caller:int\n    @1 leaf 5\n").unwrap();
        std::fs::write(&f2, ": clone:int y:int\n    + $ y 1\n").unwrap();

        let mut state = MCPServerState::new();
        state
            .call_tool("analyze_codebase", &json!({ "path": dir.display().to_string() }))
            .unwrap();

        let callers = state
            .call_tool("find_callers", &json!({ "symbol": "leaf" }))
            .unwrap();
        assert!(callers.contains("caller"), "{}", callers);

        let similar = state
            .call_tool("structural_search", &json!({ "function_name": "leaf" }))
            .unwrap();
        assert!(similar.contains("clone") && similar.contains("leaf"), "{}", similar);

        assert!(state.call_tool("get_definition", &json!({ "name": "missing" })).is_err());
        assert!(state.call_tool("analyze_codebase", &json!({ "path": dir.join("missing").display().to_string() })).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn with_root_confines_paths_and_rejects_escapes() {
        let dir = temp_test_dir("mcp_root");
        let root = dir.join("workspace");
        let outside = dir.join("secret.llm");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("ok.llm"), ": ok:int 0\n").unwrap();
        std::fs::write(&outside, ": secret:int 0\n").unwrap();

        let mut state = MCPServerState::with_root(Some(root.clone()));
        assert!(state
            .call_tool("get_diagnostics", &json!({ "path": root.join("ok.llm").display().to_string() }))
            .is_ok());
        let err = state
            .call_tool("get_diagnostics", &json!({ "path": outside.display().to_string() }))
            .unwrap_err();
        assert!(err.message.contains("escapes configured MCP root"), "{}", err.message);

        let traversal = root.join("../secret.llm").display().to_string();
        assert!(state
            .call_tool("analyze_codebase", &json!({ "path": traversal }))
            .is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn diagnostics_and_index_cover_new_language_features() {
        let dir = temp_test_dir("new_features");
        let good = dir.join("modern.llm");
        let good_src = "\
I dict new len set_int get_int_or
I str trim pad_left rfind
I bytes from_str cmp
I args parser add_opt has
I io dir_open dir_next entry_name
I json parse get_bool as_str keys

# Entry id:int label:str

// Appends a row and sets fields.
: add_entry:int rows:Entry v:int name:str
    L idx A $ rows
    . S $ rows id $ idx $ v
    . S $ rows label $ idx $ name
    sl $ rows

// Structurally identical to add_entry (different names).
: push_entry:int tbl:Entry n:int tag:str
    L r A $ tbl
    . S $ tbl id $ r $ n
    . S $ tbl label $ r $ tag
    sl $ tbl

: main:int
    L d @0 new
    . @3 set_int $ d \"k\" 7
    L v @3 get_int_or $ d \"k\" 0
    L s @2 pad_left @1 trim \" hi \" 4
    L bc @2 cmp @1 from_str \"a\" @1 from_str \"b\"
    L p @1 parser \"v\"
    . @4 add_opt $ p \"v\" \"verbose\" 0
    L dir @1 dir_open \".\"
    L j @1 parse \"{\\\"ok\\\":true}\"
    L ok @2 get_bool $ j \"ok\"
    L rows N Entry 0
    L n @3 add_entry $ rows $ v $ s
    + $ n + $ bc + $ ok + @2 has $ p \"v\" + @1 len $ d @1 dir_next $ dir
";
        std::fs::write(&good, good_src).unwrap();

        let mut state = MCPServerState::new();
        let diag = state
            .call_tool("get_diagnostics", &json!({ "path": good.display().to_string() }))
            .unwrap();
        assert_eq!(diag, "No errors found");

        let idx = state
            .call_tool("analyze_codebase", &json!({ "path": good.display().to_string() }))
            .unwrap();
        assert!(idx.contains("Indexed 3 functions") && idx.contains("1 shapes"), "{}", idx);

        let callers = state
            .call_tool("find_callers", &json!({ "symbol": "add_entry" }))
            .unwrap();
        assert!(callers.contains("main"), "{}", callers);

        let similar = state
            .call_tool("structural_search", &json!({ "function_name": "add_entry" }))
            .unwrap();
        assert!(
            similar.contains("add_entry") && similar.contains("push_entry"),
            "{}",
            similar
        );

        // Negative: reserved keyword 'A' -> E002
        let bad_kw = dir.join("bad_kw_a.llm");
        std::fs::write(&bad_kw, "# A id:int\n: main:int 0\n").unwrap();
        let d_kw = state
            .call_tool("get_diagnostics", &json!({ "path": bad_kw.display().to_string() }))
            .unwrap();
        assert!(d_kw.contains("E002") && d_kw.contains("reserved keyword 'A'"), "{}", d_kw);

        // Negative: extra trailing token after function body -> E001
        let bad_trail = dir.join("bad_trailing.llm");
        std::fs::write(&bad_trail, ": main:int\n    + 1 2\n    0\n").unwrap();
        let d_trail = state
            .call_tool("get_diagnostics", &json!({ "path": bad_trail.display().to_string() }))
            .unwrap();
        assert!(d_trail.contains("E001"), "{}", d_trail);

        // Negative: A on non-shape -> E024
        let bad_append = dir.join("bad_append.llm");
        std::fs::write(&bad_append, ": main:int\n    L x 1\n    A $ x\n").unwrap();
        let d_app = state
            .call_tool("get_diagnostics", &json!({ "path": bad_append.display().to_string() }))
            .unwrap();
        assert!(d_app.contains("E024"), "{}", d_app);

        // Negative: captured shape append inside par -> E032
        let bad_par = dir.join("bad_par_append.llm");
        std::fs::write(
            &bad_par,
            "# Row v:int\n: main:int\n    L r N Row 1\n    par 2 2\n        a A $ r\n        b 1\n        + > a > b\n",
        )
        .unwrap();
        let d_par = state
            .call_tool("get_diagnostics", &json!({ "path": bad_par.display().to_string() }))
            .unwrap();
        assert!(d_par.contains("E032"), "{}", d_par);

        // Negative: I dict set_int with str value -> E024
        let bad_dict = dir.join("bad_dict.llm");
        std::fs::write(
            &bad_dict,
            "I dict new set_int\n: main:int\n    L d @0 new\n    @3 set_int $ d \"k\" \"not-an-int\"\n",
        )
        .unwrap();
        let d_dict = state
            .call_tool("get_diagnostics", &json!({ "path": bad_dict.display().to_string() }))
            .unwrap();
        assert!(d_dict.contains("E024"), "{}", d_dict);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
