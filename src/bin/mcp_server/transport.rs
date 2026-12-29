use crate::tools::MCPServerState;
use serde_json::{json, Value};
use std::io::{BufRead, Write};

pub const LLM_SPEC: &str = include_str!("../../../LLM_SPEC.txt");
pub const LLM_SPEC_HTTP: &str = include_str!("../../../docs/spec/http.txt");
pub const LLM_SPEC_DATABASES: &str = include_str!("../../../docs/spec/databases.txt");
pub const LLM_SPEC_CONCURRENCY: &str = include_str!("../../../docs/spec/concurrency.txt");
pub const RUNTIME_INTERNALS: &str = include_str!("../../../docs/runtime-internals.md");
pub const MCP_GUIDE: &str = include_str!("../../../docs/mcp-guide.md");

pub const ERR_PARSE: i64 = -32700;
pub const ERR_INVALID_REQUEST: i64 = -32600;
pub const ERR_METHOD_NOT_FOUND: i64 = -32601;
pub const ERR_INVALID_PARAMS: i64 = -32602;
pub const ERR_INTERNAL: i64 = -32603;

#[derive(Debug)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

impl RpcError {
    pub fn invalid_params(msg: impl Into<String>) -> Self {
        Self {
            code: ERR_INVALID_PARAMS,
            message: msg.into(),
        }
    }

    pub fn method_not_found(msg: impl Into<String>) -> Self {
        Self {
            code: ERR_METHOD_NOT_FOUND,
            message: msg.into(),
        }
    }

    pub fn internal(msg: impl Into<String>) -> Self {
        Self {
            code: ERR_INTERNAL,
            message: msg.into(),
        }
    }
}

pub fn tool_definitions() -> Value {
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
            "description": "Discovers functions tagged M \"test\" in a .llm file, executes each in an isolated child process, and returns structured JSON mapping test failures to the target symbol's AST fingerprint",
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

pub fn serve_stdio(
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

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
    fn rejects_invalid_requests_unknown_methods_and_unknown_resources() {
        let input = "42\n\
                     {\"jsonrpc\":\"2.0\",\"id\":10}\n\
                     {\"jsonrpc\":\"2.0\",\"id\":11,\"method\":\"no_such_method\"}\n\
                     {\"jsonrpc\":\"2.0\",\"id\":12,\"method\":\"resources/read\",\"params\":{\"uri\":\"llm://missing\"}}\n\
                     {\"jsonrpc\":\"2.0\",\"id\":13,\"method\":\"tools/list\"}\n";
        let mut out = Vec::new();
        let mut state = MCPServerState::new();
        serve_stdio(&mut state, Cursor::new(input), &mut out).unwrap();

        let lines: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 5);
        assert_eq!(lines[0]["error"]["code"], json!(ERR_INVALID_REQUEST));
        assert_eq!(lines[1]["error"]["code"], json!(ERR_INVALID_REQUEST));
        assert_eq!(lines[2]["error"]["code"], json!(ERR_METHOD_NOT_FOUND));
        assert_eq!(lines[3]["error"]["code"], json!(ERR_INVALID_PARAMS));
        assert!(lines[4]["result"]["tools"].as_array().unwrap().len() >= 8);
    }

    #[test]
    fn lists_and_reads_embedded_plain_text_spec_fragments() {
        let input = "\
{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"resources/list\"}\n\
{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"resources/read\",\"params\":{\"uri\":\"llm://spec\"}}\n\
{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"resources/read\",\"params\":{\"uri\":\"llm://fundamentals\"}}\n\
{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"resources/read\",\"params\":{\"uri\":\"llm://spec/http\"}}\n\
{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"resources/read\",\"params\":{\"uri\":\"llm://spec/databases\"}}\n\
{\"jsonrpc\":\"2.0\",\"id\":6,\"method\":\"resources/read\",\"params\":{\"uri\":\"llm://spec/concurrency\"}}\n\
{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"resources/read\",\"params\":{\"uri\":\"llm://runtime-internals\"}}\n\
{\"jsonrpc\":\"2.0\",\"id\":8,\"method\":\"resources/read\",\"params\":{\"uri\":\"llm://agent-workflow\"}}\n";
        let mut out = Vec::new();
        let mut state = MCPServerState::new();
        serve_stdio(&mut state, Cursor::new(input), &mut out).unwrap();

        let lines: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 8);

        let resources = lines[0]["result"]["resources"].as_array().unwrap();
        let uris: Vec<&str> = resources
            .iter()
            .map(|r| r["uri"].as_str().unwrap())
            .collect();
        for expected in [
            "llm://spec",
            "llm://spec/http",
            "llm://spec/databases",
            "llm://spec/concurrency",
            "llm://runtime-internals",
            "llm://agent-workflow",
        ] {
            assert!(uris.contains(&expected), "missing resource {}", expected);
        }

        // Core & optional spec fragments are served as plain text
        for idx in 1..=5 {
            let item = &lines[idx]["result"]["contents"][0];
            assert_eq!(item["mimeType"], json!("text/plain"));
            assert!(item["text"].as_str().unwrap().len() > 200);
        }
        assert_eq!(
            lines[1]["result"]["contents"][0]["text"],
            lines[2]["result"]["contents"][0]["text"]
        );
        // Runtime internals and agent workflow are served as markdown
        for idx in 6..=7 {
            let item = &lines[idx]["result"]["contents"][0];
            assert_eq!(item["mimeType"], json!("text/markdown"));
            assert!(item["text"].as_str().unwrap().len() > 200);
        }
    }
}
