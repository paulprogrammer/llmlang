# llmlang MCP Server Guide

The `llm-mcp` binary provides a Model Context Protocol (MCP) server that enables LLMs to efficiently traverse and analyze an `llmlang` codebase.

## Capabilities

### 1. Structural Analysis
The server uses the same parser as the compiler to build a high-fidelity AST of your project. It can:
- List all functions and shapes.
- Build a full call graph (who calls whom).
- Map shapes to the functions that consume them.

### 2. Structural Vector Search
Instead of generic text embeddings, `llm-mcp` generates **Structural Fingerprints** of AST subtrees. 
- It hashes the "shape" of the logic (operators and control flow) while ignoring variable names and literal values.
- This allows an LLM to search for "code that does the same thing" even if the naming is completely different.

## Resources Provided

| URI | MIME Type | Description |
| :--- | :--- | :--- |
| `llm://spec` | `text/plain` | Embedded plain-text core specification (`LLM_SPEC.txt`): grammar, ownership, shapes, types, JSON, everyday modules, common mistakes, and index of optional fragments. |
| `llm://fundamentals` | `text/plain` | Alias for `llm://spec` (backward compatibility). |
| `llm://spec/http` | `text/plain` | Optional plain-text spec fragment (`docs/spec/http.txt`) for HTTP/HTTPS servers, `rt` routers, guards, `ctx_*`, outbound `http`/`fetch`, and `crypto`/`cms`. |
| `llm://spec/databases` | `text/plain` | Optional plain-text spec fragment (`docs/spec/databases.txt`) for SQL (`I db`), named `:param` queries, row helpers (`insert`, `get`), and joins (`jn`). |
| `llm://spec/concurrency` | `text/plain` | Optional plain-text spec fragment (`docs/spec/concurrency.txt`) for `par`, `fan`, `pmap`, typed channels (`chan`/`csend`/`crecv`/`cclose`), and `max_fork_depth`. |
| `llm://runtime-internals` | `text/markdown` | ABI headers, SoA memory layout, regex cache, `rt` lowering, SSRF env vars, unwinding, and `LLM_*` limits (`docs/runtime-internals.md`). |
| `llm://agent-workflow` | `text/markdown` | MCP server capabilities, tools, and strategic workflows for codebase analysis. |

## Tools Provided

| Tool | Description |
| :--- | :--- |
| `analyze_codebase` | Indexes all `.llm` files in a path (auto-resolving ancestor `lib/` components; accepts optional `include_paths`). |
| `search_symbols` | Returns matching functions or shapes with locations, signatures, and leading doc comments (prefers `///`, falling back to `//`). |
| `get_definition` | Returns the compact `.llm` source snippet, line range, signature, fingerprint, and leading doc comment (prefers `///`, falling back to `//`) of a symbol. |
| `get_diagnostics` | Runs parsing and full semantic verification (`E000–E033`) returning actionable `CODE (file:line): explanation` messages with auto-resolved `lib/` and optional `include_paths`. |
| `find_callers` | Returns a list of functions that call a specific symbol. |
| `structural_search` | Finds all functions in the project whose AST body shares the same comment-invariant structural fingerprint. |
| `patch_symbol` | Span-splices a single function or shape using `new_source`, `new_body_llm`, or legacy `new_body_ast` (or appends with `create: true`), pre-validating before writing and preserving unrelated symbols and comments. |
| `run_symbol_tests` | Discovers `M "test"` functions in a `.llm` file, executes each in an isolated sandboxed process (through the `llmlang` compiler), and returns structured JSON mapping failures to the target symbol's **AST fingerprint**. Accepts optional `test_data_dir` and `include_paths`. |

## Running the Server

The server communicates over **stdio** and is designed to be used by an MCP client (like Claude Desktop or a custom IDE integration).

```bash
# Build the server alone, without the code generator (no inkwell or LLVM;
# about 1 MB, builds in a fraction of the compiler's time; this is how
# release tarballs package llm-mcp)
cargo build --bin llm-mcp --release --no-default-features --target-dir target/mcp-only

# Run the server (stdio; confined to current working directory by default)
./target/mcp-only/release/llm-mcp

# Confine to an explicit workspace root, or opt out of confinement:
./target/mcp-only/release/llm-mcp --root /path/to/workspace
./target/mcp-only/release/llm-mcp --allow-unconfined   # or LLM_MCP_ALLOW_UNCONFINED=1
```

By default, `llm-mcp` confines all tool file paths and `include_paths` to the canonicalized current working directory (override with `--root <dir>` or `LLM_MCP_ROOT=<dir>`; opt out with `--allow-unconfined` or `LLM_MCP_ALLOW_UNCONFINED=1`). The server links only the lexer, parser, AST, verifier and patching code. `run_symbol_tests` needs to compile and run code, so it calls the compiler: `llmlang test <file> --format json`. The compiler is found through the `LLMLANG` environment variable, then next to the `llm-mcp` binary, then in `target/release` or `target/debug` above it or the working directory, then `PATH`. Without a compiler, `run_symbol_tests` returns an error saying to set `LLMLANG`; every other tool works.

## Integration with the LLM
When an LLM uses this server, it can quickly orient itself in a large codebase by:
1.  Running `analyze_codebase` once.
2.  Using `structural_search` to find patterns of SoA data access or recursive logic.
3.  Mapping dependencies via `find_callers` without reading every source file.

## Agent Workflow

When using this MCP server, follow this workflow for maximum efficiency:

### 1. Prime the Index
Always begin by invoking `analyze_codebase`.
```json
{
  "name": "analyze_codebase",
  "arguments": { "path": "src" }
}
```
This forces the server to parse all `.llm` files, generate AST representations, and build the structural fingerprints.

### 2. Locate Your Target
Use `search_symbols` to find the exact name of the function or shape you need to modify.
```json
{
  "name": "search_symbols",
  "arguments": { "query": "calculate_tax" }
}
```

### 3. Extract the Definition
Once you have the exact symbol name, fetch its compact `.llm` source snippet and metadata using `get_definition`.
```json
{
  "name": "get_definition",
  "arguments": { "name": "calculate_tax" }
}
```
Leading `///` doc lines immediately above the symbol (stripping all three slashes, or falling back to plain `//` lines) are attached as `Doc`, and line ranges, signature, calls, and fingerprint are included alongside `Source`.

### 4. Execute a Semantic Patch
Edit or create symbols directly in compact `.llm` syntax (`new_body_llm` or `new_source`; legacy `new_body_ast` is still supported):
```json
{
  "name": "patch_symbol",
  "arguments": {
    "symbol_name": "calculate_tax",
    "path": "src/billing.llm",
    "new_body_llm": "* $ amount 1.2"
  }
}
```
The server validates both syntax and semantics before writing, splices only the target span (preserving unrelated functions and comments), and re-indexes the file. To add a new function or shape to a file, pass `"create": true` with `"new_source"` and `"path"`.

`path` is optional when updating a symbol whose name is unique across the indexed codebase. If the same name is defined in more than one file (common for `main`), the call is rejected with the list of candidate files and you must pass `path` to select one. For non-standard library layouts outside ancestor `lib/` directories, pass `"include_paths": ["..."]` to `analyze_codebase`, `get_diagnostics`, `patch_symbol`, or `run_symbol_tests`.

### Advanced Strategies
- **Refactoring:** Use `find_callers` to locate all dependencies of a symbol before modifying its signature.
- **Code Discovery:** Use `structural_search` to find similar functions based on their AST fingerprints, even if their names differ.
