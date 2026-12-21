# LLM-Optimized Language Design Guide

## 1. Core Philosophy
* **Target Audience:** Large Language Models (LLMs).
* **Non-Goal:** Human readability.
* **Primary Goals:** 
  * Extreme token efficiency (minimizing context window usage).
  * High execution speed (close to metal, easy compilation to IR/WASM).
  * Predictability and safety during LLM generation.

## 2. Structural Mechanics
* **AST-Based Form:** The language is represented as a highly compressed Abstract Syntax Tree (AST), similar to S-expressions but optimized to remove unnecessary closing brackets (e.g., using prefix arity).
* **Implicit Parallelism:** Because the AST structure is explicit, pure nodes (no side effects) can be identified easily. The compiler automatically evaluates heavy pure branches in parallel using a managed thread pool.
* **De Bruijn Indices:** Variables are referenced by their relative distance or index in the scope rather than by named identifiers. This saves tokens and eliminates the cognitive load of naming collisions for the LLM.

## 3. Memory & Ownership
* **No Garbage Collection:** The language operates without a garbage collector to ensure deterministic latency and maximum execution speed.
* **Affine Typing (Auto-Drop):** Every variable can be consumed at most once. If a variable is unconsumed when its scope ends — or when a panic unwinds through its frame — the compiler automatically injects a drop call. This guarantees memory safety without manual `free` or `drop` calls.
* **Rust-style Borrowing:**
  * Explicit markers for read-only borrowing (`$`) and mutable borrowing (`~`).
  * No global mutable language state; all state transitions are explicit in the AST.
* **Typed Ownership HIR:** An explicit lowering pass (`AST -> Typed Ownership HIR -> LLVM IR`) resolves every value's type and ownership (`Scalar`, `Owned`, `Borrowed`), inserting exact `Dup`/`Drop` and unwind cleanup ops. Shape fields, function parameters, and return types carry mandatory static types (`int`, `money`, `f64`, `bool`, `str`, `bytes`, `json`, `handle`, or `<Shape>`). `str`, `bytes`, `json`, and `handle` parameters are owned by the callee; scalars are plain values; shapes are borrowed (`RT_TYPE_SOA` reference-counted; returning a shape parameter yields an owned reference).
* **Direct-Header Reference Counting:** Every heap-allocated string, `Bytes`, SoA shape (`RT_TYPE_SOA` with a 32-byte `LlmSoaPrefix` and trailing column-type tags for schema-driven drops), JSON handle, and component object carries an `LlmRtHeader` 12 bytes before its payload for lock-free atomic reference counting (`lib/memory`). Compiler string constants, `I io stdin`/`stdout`/`stderr`, and `I db null` carry `LLM_RT_IMMORTAL` headers directly — zero side tables, zero startup string registration, and zero pointer-floor guessing.

## 4. Module & Scope Structure
* **LLM Interface Files (`.llmi`):** The compiler generates high-density interface files containing only signatures (shapes with mandatory field types, function arities, `@ffi` markers, mandatory parameter types `name:type`, and return types `-> type`). Both the compiler and consuming LLMs use `.llmi` files for cross-module type checking and ABI matching without reading implementation bodies.

## 5. Data Layout (Data-Oriented)
* **Struct of Arrays (SoA):** The language natively enforces a columnar memory layout with 64-byte alignment.
* **Cache & SIMD Efficiency:** Contiguous typed columns yield high CPU cache utilization and enable 256-bit AVX2 vectorization out of the box on `x86-64-v3` (and NEON on `aarch64`).

## 6. Primitive Operations Syntax
* **ASCII Symbols for Core Logic:** Base operators use single-character ASCII tokens (e.g., `+`, `>`, `$`, `@`, `?`, `.`).
* **Sequence Operator (`.`):** Implements `. expr1 expr2`, evaluating expressions sequentially within a single-expression body.
* **Control Flow (`?`, `R`, `match`):** Conditional `?`, function-level early return `R expr` (inserting LIFO drops for live owned bindings and closing active OTel spans; diverging `?` arms avoid `E009`; rejected inside `^`/parallel with `E029`), and multi-way `match scrutinee N [pat body]... default` across scalars, strings, bytes, handles, and shapes. Uppercase keywords (`N G S M X L I R`) are exact-word matched so multi-character names like `InvoiceRow`, `StoredFile`, and `Ledger` remain valid identifiers.
* **String & Equality Operations:** Length (`sl`), concatenation (`sc`), substring (`ss`), find (`sf`), regex match (`sr` with transparent per-OS-thread 64-entry LRU cache, `REG_NOSUB`, and `I str regex_cache_*` controls), literal-delimiter split (`sp`), stringify (`str` for `int` and `f64`), UTF-8/byte value equality on `=` for `str`/`json`/`bytes` (preserving `= $ ref 0` null checks), `I str` Unicode case-folding & diacritic-flattening helpers (`eq`, `eq_ci`, `eq_flat`, `eq_opts`, `fold`), and raw multiline string literals (`"""..."""`). Compilers and consumers should prefer `=` over `sr` for exact string matching (e.g., `rt` lowers HTTP methods and static routes directly to `=`).
* **System I/O:** Explicit handle-based primitives for reading (`(`, dynamically sizing lines via `getline`) and writing (`)`), using `I io stdin`/`stdout`/`stderr` immortal `RT_TYPE_FILE` handles or opened file/HTTP handles (raw fds `0`/`1`/`2` are rejected with E024).
* **Business & Data Primitives:** Typed JSON serialize (`jp` columnar, `jpo` single row object, `jpa` row array, and `:json` raw-JSON fields) and validating deserialize (`ju`), columnar iterators (`map`, `flt`), in-memory inner hash join (`jn`), exact 4-decimal fixed-point `money` arithmetic (`%+`, `%-`, `%*`, `%/`, `% str`), and true IEEE 754 `f64` FFI with explicit `I num to_money`/`to_float` conversions.
* **Error Handling & Panic Unwinding:** Explicit panic (`!`) with forced Itanium unwinding (`_Unwind_ForcedUnwind`) into scoped traps (`^`) or task roots, releasing every owned local and temporary along the way, plus per-task HTTP-style error codes (`I err code`/`msg`/`clear`/`fail`).
* **HTTP Routing & Guards:** `rt` expands at parse time into a per-request coroutine dispatcher with dynamic `:param` extraction and opt-in `--debug-router` tracing. `M "guard"` / `M "deny"` attach composable auth/policy checks with RFC 9457 `application/problem+json` denials and typed request/connection `ctx_*` (`conn.*`).
* **Compiler Configuration:** Tunable auto-parallelism, target triples (`--target`), CPU baselines (`--cpu`, defaulting to `x86-64-v3` on `x86_64` and `generic` elsewhere), sanitizers (`--sanitize`), and JSON config files (`-c`).
* **Environment & Temporal Logic:** Environment access (`env`), plus TAI64 atomic time and calendar primitives (`tn`, `tns`, `tg`, `ts`, `tz`) based on `libtai`.

## 7. Implementation Details
* **Implementation Language:** Rust (compiler, MCP server, core runtime, and components).
* **Compiler Backend:** LLVM 22 via the `inkwell` crate, with modular target features (`target-x86`, `target-aarch64` by default; `target-riscv` opt-in).
* **Rust-First Runtime (`lib/llm-components`) + Minimal C/Assembly Shims (`src/runtime/`):**
  * **Core Rust Crates** (linked into every binary via one unified staticlib):
    * `lib/memory`: lock-free direct-header atomic refcounting (`LlmRtHeader`, `LlmSoaPrefix` schema-driven SoA drops, `LLM_RT_IMMORTAL` static/stdio/NULL headers) and open component type registry (`llm_drop`).
    * `lib/tasks`: stackful coroutine scheduler with per-carrier `epoll`/`kqueue` reactors, guarded stacks, blocking offload pool, panic containment, and OTel MPSC telemetry queue + per-task trace context.
    * `lib/http`: nonblocking HTTP/1.1 server with strict RFC 9112 parsing, keep-alive, timeouts, backpressure, request context, and RFC 9457 `guard_deny`.
    * `lib/json`: `serde_json`-backed parser/serializer with typed `jp`/`jpo`/`jpa`/`ju`, `:json` verbatim splice fields, and true `f64` extraction.
    * `lib/db`, `lib/bytes`, `lib/join`: database driver v2 dispatcher (plus dynamic 3rd-party `dlopen` plugin loading via `LlmDriverV1` in `include/llmlang_driver.h`), length-prefixed binary-safe `Bytes`, Unicode `str` case/diacritic folding (`I str`), and O(n+m) hash join.
  * **Opt-In Components** (`lib/<name>/component.toml`, auto-linked when imported or matched via manifest `implies_drivers`, `implies_prefixes`, `implies_imports`, or loaded dynamically via `plugin`):
    * Rust: `tls` (OpenSSL 3), `crypto` (OpenSSL 3), `fetch` (`ureq` + OpenSSL 3), `pg` (`postgres-protocol` + OpenSSL 3), `sqlite` (`rusqlite`), `duckdb` (DuckDB C API), `jose` (OpenSSL 3 EVP), `multipart`, `spool`, `store`, `store_gcs`.
  * **Minimal C/Assembly Platform Shims (`src/runtime/`):** Architecture context switches (`ctx_x86_64.S` with MXCSR/x87 control words, `ctx_aarch64.S` with `FPCR` + BTI/PAC property notes, `ctx_riscv64.S` with `fcsr`, `ctx.c`), forced unwinding and dynamic `getline` I/O (`io.c`), per-task errors (`errors.c`), bounded worker-pool drain and shutdown (`threads.c`), regex/string helpers (`strings.c`, including per-thread `REG_NOSUB` LRU cache), TAI64 clock (`time.c`), strict numeric parsing (`num.c`), and file handles (`file.c`).
* **Safety & Verification:** Parser and HIR lowering enforce a `128`-level expression nesting limit (`E030`), backed by deterministic compiler/runtime fuzzing and property tests; see [STABILITY.md](./STABILITY.md), [DRIVER_SDK_GUIDE.md](./DRIVER_SDK_GUIDE.md), and [SOAK_RUNBOOK.md](./SOAK_RUNBOOK.md).
* **Computational Power:** Turing Complete.

## 8. Observability & Telemetry
* **Metadata Nodes (`M`):** The `M tag value target` syntax attaches key-value metadata to any expression. The compiler strips metadata during LLVM IR generation (zero runtime cost) unless the tag triggers a compiler pass (e.g., `M "otel" "span_name" : func:int ...`).
* **Auto-Instrumentation:** When a function definition is tagged with `M "otel" "name"`, the compiler automatically wraps the body (including every `R` early return path via a shared exit block) with:
  1. `llm_otel_enter_span()` — pushes trace context onto a thread-local stack.
  2. `llm_get_time_ns()` — records start/end timestamps.
  3. `llm_otel_emit_span()` — serializes a JSON span and routes to the MPSC queue.
  4. `llm_otel_exit_span()` — pops trace context.
* **MPSC Queue (`oe` operator):** The `oe type arg1 arg2 arg3` operator pushes payloads to a persistent flusher thread. Task types: `1` = discarded HTTP, `2` = stdout, `3` = HTTP POST, `4` = file append. This guarantees zero interleaving across producers.
* **Discarded Value Detection:** When the compiler detects that an `http` call's return value is discarded (e.g., left branch of a `.` sequence), it auto-reroutes the call to the MPSC queue as a fire-and-forget task.
* **Runtime Configuration:** Set `OTEL_EXPORTER_OTLP_ENDPOINT` to route spans to an HTTP collector. Unset means stdout JSON lines.
* **Standard Library:** `lib/otel.llm` exports `OtelLog` shape and `emit_span` function for manual telemetry emission.

