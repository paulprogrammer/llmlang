use crate::includes::parse_include_paths_arg;
use crate::tools::MCPServerState;
use crate::transport::RpcError;
use llmlang::compiler::analysis::verify::verify_module_with_spans;
use llmlang::compiler::ast::display::PrettyExpr;
use llmlang::compiler::ast::{Expr, ParamType};
use llmlang::compiler::lexer::Lexer;
use llmlang::compiler::parser::{Parser, TopLevelSpan};
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;

pub struct ParsedModule {
    pub expressions: Vec<Expr>,
    pub spans: Vec<TopLevelSpan>,
    pub imported_params: HashMap<String, Vec<ParamType>>,
    pub imported_returns: HashMap<String, ParamType>,
    pub expr_lines: HashMap<usize, usize>,
    pub fn_lines: HashMap<String, usize>,
}

pub fn parse_module_with_includes(
    source: &str,
    path: &str,
    include_paths: &[String],
) -> Result<ParsedModule, String> {
    let mut parser = Parser::new(Lexer::new(source), path.to_string()).map_err(|e| e.to_string())?;
    parser.import_paths = include_paths.to_vec();
    let expressions = parser.parse_module().map_err(|e| e.to_string())?;
    let fn_lines = parser.fn_lines();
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
        expr_lines: parser.expr_lines,
        fn_lines,
    })
}

pub fn verify_parsed_module(parsed: &ParsedModule, path: &str) -> Result<(), String> {
    verify_module_with_spans(
        &parsed.expressions,
        path,
        &parsed.imported_params,
        &parsed.imported_returns,
        &parsed.expr_lines,
        &parsed.fn_lines,
    )
    .map_err(|e| e.to_string())
}

impl MCPServerState {
    pub fn patch_symbol(&mut self, args: &Value) -> Result<String, RpcError> {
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
        if let Some(p) = path_arg {
            let _ = self.check_confined_path(p, create)?;
        }
        self.check_confined_includes(&includes)?;

        let mode_count = usize::from(new_source.is_some())
            + usize::from(new_body_llm.is_some())
            + usize::from(new_body_ast.is_some());
        if mode_count != 1 {
            return Err(RpcError::invalid_params(
                "Provide exactly one of new_source, new_body_llm, or new_body_ast",
            ));
        }

        if create {
            return self.create_symbol(symbol_name, path_arg, new_source, &includes);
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
        let _ = self.check_confined_path(&file_path, false)?;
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

    fn create_symbol(
        &mut self,
        symbol_name: &str,
        path_arg: Option<&str>,
        new_source: Option<&str>,
        includes: &[String],
    ) -> Result<String, RpcError> {
        let src_snippet = new_source.ok_or_else(|| {
            RpcError::invalid_params("create: true requires new_source with a complete .llm definition")
        })?;
        let file_path = path_arg
            .filter(|p| !p.is_empty())
            .ok_or_else(|| RpcError::invalid_params("create: true requires path"))?
            .to_string();
        let resolved_includes = self.merged_includes(Some(&file_path), includes);

        let existing = if Path::new(&file_path).exists() {
            std::fs::read_to_string(&file_path).map_err(|e| RpcError::internal(e.to_string()))?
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
                std::fs::create_dir_all(parent).map_err(|e| RpcError::internal(e.to_string()))?;
            }
        }
        std::fs::write(&file_path, &candidate).map_err(|e| RpcError::internal(e.to_string()))?;
        let _ = self.index_one_file(&file_path, includes);
        Ok(format!("Created symbol '{}' in {}", symbol_name, file_path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::temp_test_dir;
    use serde_json::json;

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
    fn supports_shape_patching_and_rejects_invalid_patch_requests() {
        let dir = temp_test_dir("patch_neg");
        let file_path = dir.join("shapes.llm");
        let file_str = file_path.display().to_string();

        let mut state = MCPServerState::new();
        // create: true creates a missing file and indexes the shape.
        state
            .patch_symbol(&json!({
                "symbol_name": "RowItem",
                "path": file_str,
                "create": true,
                "new_source": "# RowItem id:int"
            }))
            .unwrap();

        // Duplicate create must fail.
        assert!(state
            .patch_symbol(&json!({
                "symbol_name": "RowItem",
                "path": file_str,
                "create": true,
                "new_source": "# RowItem id:int"
            }))
            .is_err());

        // Shapes cannot take new_body_llm.
        assert!(state
            .patch_symbol(&json!({
                "symbol_name": "RowItem",
                "path": file_str,
                "new_body_llm": "0"
            }))
            .is_err());

        // Shapes CAN be replaced via new_source.
        state
            .patch_symbol(&json!({
                "symbol_name": "RowItem",
                "path": file_str,
                "new_source": "# RowItem id:int label:str"
            }))
            .unwrap();
        assert_eq!(
            state.index.shapes["RowItem"][0].fields,
            vec!["id:int", "label:str"]
        );

        // Conflicting modes, empty source, and declaration count mismatch are rejected.
        assert!(state
            .patch_symbol(&json!({
                "symbol_name": "RowItem",
                "path": file_str,
                "new_source": "# RowItem id:int",
                "new_body_llm": "0"
            }))
            .is_err());
        assert!(state
            .patch_symbol(&json!({
                "symbol_name": "RowItem",
                "path": file_str,
                "new_source": "   "
            }))
            .is_err());
        assert!(state
            .patch_symbol(&json!({
                "symbol_name": "RowItem",
                "path": file_str,
                "new_source": "# RowItem id:int\n: extra:int 0"
            }))
            .is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn patch_symbol_handles_grouped_imports_growable_shapes_and_rejects_bad_patches() {
        let dir = temp_test_dir("patch_modern");
        let file_path = dir.join("modern_patch.llm");
        let original = "\
I dict new set_int get_int_or
I str trim cmp

# Item id:int

// Appends one item.
: grow:int rows:Item v:int
    L i A $ rows
    . S $ rows id $ i $ v
    sl $ rows

: main:int
    L r N Item 0
    @2 grow $ r 1
";
        std::fs::write(&file_path, original).unwrap();
        let file_str = file_path.display().to_string();

        let mut state = MCPServerState::new();
        state
            .call_tool("analyze_codebase", &json!({ "path": file_str }))
            .unwrap();

        // Reject trailing extra token in new_body_llm without modifying disk.
        let bad_trailing = state.call_tool(
            "patch_symbol",
            &json!({
                "symbol_name": "grow",
                "path": file_str,
                "new_body_llm": "L i A $ rows\n    . S $ rows id $ i $ v\n    sl $ rows\n    0"
            }),
        );
        assert!(bad_trailing.is_err());
        assert_eq!(std::fs::read_to_string(&file_path).unwrap(), original);

        // Reject captured-shape A inside par (E032) without modifying disk.
        let bad_par = state.call_tool(
            "patch_symbol",
            &json!({
                "symbol_name": "grow",
                "path": file_str,
                "new_body_llm": "par 2 2\n        a A $ rows\n        b $ v\n        + > a > b"
            }),
        );
        assert!(bad_par.is_err());
        assert_eq!(std::fs::read_to_string(&file_path).unwrap(), original);

        // Valid body patch keeps grouped imports, shape, doc comments, and main intact.
        state
            .call_tool(
                "patch_symbol",
                &json!({
                    "symbol_name": "grow",
                    "path": file_str,
                    "new_body_llm": "L i A $ rows\n    . S $ rows id $ i + $ v 10\n    sl $ rows"
                }),
            )
            .unwrap();
        let updated = std::fs::read_to_string(&file_path).unwrap();
        assert!(updated.contains("I dict new set_int get_int_or"));
        assert!(updated.contains("I str trim cmp"));
        assert!(updated.contains("// Appends one item."));
        assert!(updated.contains("+ $ v 10"));
        assert!(updated.contains(": main:int"));

        let diag = state
            .call_tool("get_diagnostics", &json!({ "path": file_str }))
            .unwrap();
        assert_eq!(diag, "No errors found");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
