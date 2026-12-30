# llmlang 2.0 Stability Contract

This document defines the Semantic Versioning (SemVer) compatibility promises guaranteed across the `2.x` release line of `llmlang` (compiler, runtime, 3rd-party Driver SDK, and `llm-mcp` tooling). Minor (`2.y.0`) and patch (`2.y.z`) releases preserve backward compatibility for every surface listed as **Frozen** below.

**Changed from `1.x`:** `money` literals and operators moved from `%` to `💰`, and `%` became modulo. The old spellings fail with `E033`. All other `1.x` surfaces carry over unchanged. The `1.x` contract is preserved in this file at tag `v1.1.1`.

---

## 1. Frozen Surfaces (SemVer Guaranteed in `2.x`)

### 1.1 Language Grammar, Types, & Built-in Modules
- **Prefix-arity syntax** and exact-word uppercase keywords (`N`, `G`, `S`, `A`, `M`, `X`, `L`, `I`, `R`) plus reserved lowercase keywords (`match`, `par`, `fan`, `pmap`, `chan`, `csend`, `csend_to`, `crecv`, `crecv_to`, `cclose`, `map`, `flt`, `http`, `srv`, `rt`, `hdr`, `env`, `fo`, `jp`, `jpo`, `jpa`, `ju`, `jn`, `oe`, `sl`, `sc`, `ss`, `sf`, `sr`, `sp`, `tn`, `tns`, `tz`, `tg`, `ts`, `str`, `gt`, `lt`, `ge`, `le`, `ne`, `xor`).
- **Arithmetic, comparison, and money operators**: `+`, `-`, `*`, `/`, and `%` (truncated modulo, sign follows the dividend; traps on zero and `INT64_MIN % -1`; `f64` is `E024`), comparisons `=`, `ne`, `<`, `lt`, `gt`, `ge`, `le` (ordered IEEE 754 `f64` semantics), plus money `💰12.50`, `💰+`, `💰-`, `💰*`, `💰/`, and `💰str`.
- **Mandatory static types**: `int`, `f64`, `money` (4-decimal fixed point scaled by `10000`), `bool`, `str`, `bytes`, `json`, `handle`, declared Shapes (`# Name f1:t1 ...`), and typed bounded channels (`chan:<T>`).
- **Control flow, ownership, & structured concurrency**: affine consume-once (`>` move, bare name or `$` borrow), optional `@N` call arity, grouped imports (`I mod s1 s2 ...`), `///` doc comments, `R` early return, `?!` 2-operand guard, `[...]` optional grouping, `match`, `?`, `^` trap / `!` panic, growable shapes (`A <inst>`) and row-0 access (`x.f` / `S x.f v`), `par` / `fan` / `pmap` bounded fan-out/fan-in (`M "max_fork_depth"` loop-fork guard, no `S`/`A` mutation of captured Shapes), `chan:<T>` (`chan`, `csend`, `csend_to`, `crecv`, `crecv_to`, `cclose`, `sl`), `"""..."""` raw multiline strings, `=`/`ne` value equality on `str`/`json`/`bytes`, and `rt` HTTP router lowering.
- **Built-in modules (`I mod sym`)**: `io` (stdio, streaming directory cursors, filesystem entry management), `args` (direct `argv` and native `getopt`/`getopt_long` parser), `err`, `num`, `file`, `http` (including typed `ctx_*`/`set_ctx_*` and `reply_bytes`), `db` (including `load_driver`), `json` (object getters, node-level extractors, object key enumeration including `keys`, `arr_contains_str`), `dict` (O(1) insertion-ordered keyed map), `bytes` (including `cmp` and inline `at`), `env` (`get`, `get_or`, `get_int_or`, `get_bool_or`), `crypto`, `cms`, `str` (`eq`, `eq_ci`, `eq_flat`, `eq_opts`, `fold`, `cmp`, `trim`, `trim_left`, `trim_right`, `repeat`, `pad_left`, `pad_right`, `rfind`, `starts_with`, `ends_with`, `contains`, `regex_cache_config`, `regex_cache_clear`, `regex_cache_stats`).

### 1.2 Module & Component Interfaces
- **`.llmi` interface format**: `@ffi` directive, exported typed shapes (`X # Name field:type ...`), and exported typed function signatures (`: sym arity -> ret_type p1:type ...`).
- **`component.toml` manifest schema**: `name`, `sources`, `depends`, `pkg_config`, `rust`, `init`, `implies_drivers`, `implies_prefixes`, `implies_imports`, and `plugin` (with `llmlang components` JSON/line resolution across `-I` paths).

### 1.3 Compiler Diagnostics (`E000`–`E033`)
- Diagnostic format: `CODE (file:line): <actionable explanation>`.
- Assigned codes `E000` through `E033` keep their semantic meaning across `2.x` releases and are never repurposed or reassigned. Retired codes (such as `E020`) remain reserved. New minor releases may only add new codes (`E034+`).

### 1.4 3rd-Party Database Driver C ABI (`include/llmlang_driver.h`)
- Public header [include/llmlang_driver.h](./include/llmlang_driver.h) (shipped in release bundles at `prebuilt/driver-sdk/llmlang_driver.h`).
- Entry symbol `llm_db_driver_init_v1`, magic `LLM_DRIVER_ABI_MAGIC` (`0x4C445256`), `LLM_DRIVER_ABI_VERSION` (`1`), `LlmHostApiV1`, `LlmDriverV1`, `LlmParamsHandle`, `LlmRowsHandle`, and `LLM_SOA_COL_*` constants.
- Binary compatibility within `abi_version = 1` relies on `struct_size` checks and append-only evolution. Additive fields would bump `abi_version` only while preserving `llm_db_driver_init_v1` compatibility.

### 1.5 `llm-mcp` JSON-RPC 2.0 Surface
- Transport: newline-delimited JSON-RPC 2.0 over stdio.
- Resource URIs: `llm://spec`, `llm://fundamentals`, `llm://spec/http`, `llm://spec/databases`, `llm://spec/concurrency`, `llm://runtime-internals`, `llm://agent-workflow`.
- Frozen tool names and required parameter schemas (`8` tools):
  1. `analyze_codebase` (`path`, optional `include_paths`)
  2. `search_symbols` (`query`)
  3. `get_definition` (`name`, optional `path`)
  4. `get_diagnostics` (`path`, optional `include_paths`)
  5. `find_callers` (`symbol`)
  6. `structural_search` (`function_name`)
  7. `run_symbol_tests` (`path`, optional `test_data_dir`, `include_paths`)
  8. `patch_symbol` (`symbol_name` / `function_name`, optional `new_source`/`new_body_llm`/`new_body_ast`/`path`/`create`/`include_paths`)

---

## 2. Explicitly Unfrozen / Non-Contractual Internals

The following surfaces may change in any patch or minor release without breaking `2.x` compatibility:
- Internal compiler IR (`HIR`, generated LLVM IR instructions, internal helper names such as `_rt_dispatch_N`, or `--dump-ir` formatting).
- Unexported C/Rust runtime symbol names outside `include/llmlang_driver.h`.
- Debug symbol layout, release archive filenames/partitioning under `prebuilt/`, and internal build cache layout (`LLM_TEST_CACHE_DIR`).
- Exact wordings inside diagnostic explanations (as long as the `E0XX` code and structured prefix hold).
- Experimental or post-2.0 enhancements tracked in `TODO.md` (e.g., key-value/document drivers #28, automatic compute hoisting #27, enum/AST boxing #33).

Automated contract checks enforcing these invariants live in [tests/compiler/stability_contract.rs](./tests/compiler/stability_contract.rs).
