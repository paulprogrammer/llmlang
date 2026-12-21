# LLMLang Development & Writing Observations

This document serves as a living registry of observations, language behaviors, design discoveries, and syntax pitfalls compiled during work on the `llmlang` compiler and runtime. Refer to this when writing or modifying `llmlang` compiler/runtime code or when authoring self-hosted programs.

---

## 1. Syntax & Parser Pitfalls

### The `S` vs `G` Operator Nesting Trap
* **Discovery**: When reading values out of a Struct-of-Arrays (SoA) result struct (like database queries or HTTP routing structures), you must use the `G` (Get) operator.
* **Problem**: Using the `S` (Set) operator (e.g., `L value S $ results field 0`) causes the recursive descent parser to interpret the subsequent logic in the file as part of the fourth operand of the Set operation. This nests the remainder of the file, breaking router loops and subsequent function declarations.
* **Solution**: Always retrieve fields using `G`:
  ```llm
  // Correct
  L first_name G $ results name 0

  // Incorrect (breaks parser scope)
  L first_name S $ results name 0
  ```

### Exact-Word Keywords
* **Discovery**: Standalone keywords (`N`, `G`, `S`, `M`, `X`, `L`, `I`, `R`, and lowercase `match`, `map`, `flt`, etc.) are reserved exact words (`E002`), while multi-character identifiers beginning with uppercase letters (`InvoiceRow`, `StoredFile`, `Ledger`, `Node`) lex as normal identifiers.

### Early Return (`R`) & Non-Moving `match` Patterns
* **Discovery**: `R <expr>` drops all live owned locals cleanly in LIFO order and closes active `M "otel"` spans, and a `?` branch ending in `R` may move outer variables without causing `E009` against surviving branches. However, `R` is forbidden inside `^` traps and parallel tasks (`E029`).
* **Match patterns**: `match scrutinee N [pat body]... default` checks pattern expressions without letting them move/consume outer bindings (`E009`), and verifies pattern/arm types against the scrutinee (`E024`).

### `http fetch` Wire Format
* **Discovery**: `@4 fetch method url headers body` returns `"<status>\n<body>"` (or `""` on transport error). Do not use `sp $ res "\n" 1` for bodies that contain newlines — locate the first `\n` with `sf` and slice the remainder with `ss`.

---

## 2. Compiler & Codegen Rules

### FFI Function Naming
* **Discovery**: FFI functions declared with `I` (Import) should not use the `llm_` prefix in user code, even if the underlying C/Rust implementation defines them with the prefix.
* **Behavior**: The compiler automatically maps imported names (e.g. `db connect` or `http serve`) to their internal counterparts (`llm_db_connect` and `llm_http_serve`). Specifying the prefix manually in user code will cause compiler or symbol linkage failures.

### Pointer-returning and Typed FFI Registration
* **Discovery**: If an FFI or component function returns a heap-managed resource (connection handles, parsed JSON nodes, strings, `Bytes`, etc.) or uses IEEE 754 `f64`, the compiler must know its ABI and ownership contract so it inserts drops and uses the right calling convention.
* **Mechanism**:
  - Component `.llmi` files declare `@ffi` plus `-> ret_type` and `name:type` per parameter (e.g. `: from_str 1 -> bytes s:str`, `: get_float 2 -> f64 h:handle key:str`).
  - Built-in modules (`io`, `http`, `db`, `json`, `file`, `crypto`, `cms`, `num`, `err`, `str`, `bytes`) declare the same inline signatures in `FsSignatureResolver::resolve` (`src/compiler/parser/signature.rs`).
* **Impact**: `.llmi` parameter and return types are mandatory (`-> ret_type` and `name:type`), driving deterministic HIR ownership checks and `f64`/`i64` ABI matching.

---

## 3. Runtime & Memory Semantics

### Exact Value Tracking (`lib/memory`)
* **Discovery**: Managed objects (strings, `Bytes`, SoA shapes, JSON values, handles) carry an inline `LlmRtHeader` directly before their payload (`lib/memory`) with atomic reference counts and schema-driven SoA cleanup (`RT_TYPE_SOA`).
* **Static & Immortal Values**: Compiler-generated string literals, `I io stdin`/`stdout`/`stderr`, and `I db null` emit inline headers with `ref_cnt = LLM_RT_IMMORTAL` (`0xFFFF_FFFF`), so `llm_dup`/`llm_drop` inspect the header directly in constant time with no global table or startup constructor registration.
* **Parameter Classification**: Database drivers and runtime helpers classify incoming values directly through `llm-memory` (`rt_probe_and_dup` / `with_arg_*`) and mandatory compile-time SoA schema column types (`SOA_COL_*`), without pointer-floor heuristics.

### Zero-Parameter Dummy Structures
* **Discovery**: FFI parameter passing expects an active SoA pointer. You cannot pass raw integer `0` or null pointers to indicate "no parameters."
* **Solution**: Define a dummy shape and pass its reference:
  ```llm
  X # DummyParams val:int
  ...
  L dummy N DummyParams 1
  . S $ dummy val 0 0
  . @3 exec $ conn "DELETE FROM users" $ dummy
  ```

---

## 4. Linker & Build System Behaviors

### Constructor Stripping (Dead Code Elimination)
* **Discovery**: When building self-registering driver patterns (using `__attribute__((constructor))` in GCC/Clang), the linker will completely discard driver object files if they are not explicitly referenced by symbols in the main program.
* **Solution**: Preserve core runtime symbols via archive flags in [llm-clang](./llm-clang) (`-Wl,--whole-archive` on Linux, `-Wl,-force_load` on macOS) and register opt-in components via the generated constructor emitted by `llm-clang` from `component.toml`'s `init` key.
