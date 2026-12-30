# llmlang Architecture & Design Guide

This document consolidates llmlang's core language architecture, Rust-first runtime design, coroutine concurrency model, FIPS-capable cryptography posture, and v1 component design rationale.

---

## 1. Core Philosophy & Structural Mechanics
* **Target Audience:** Large Language Models (LLMs), prioritizing token efficiency, deterministic execution, and structural predictability over human syntactic sugar.
* **Prefix-Arity AST:** Removes delimiter/precedence ambiguity cleanly (`+ 1 2`, `@2 fn a b`).
* **De Bruijn Indices:** Lexically bound parameters/locals resolve cleanly to relative stack/scope indices without variable-shadowing bugs.
* **Explicit Structured Concurrency & Typed Channels:** Heuristic auto-parallelism is disabled/removed; concurrency uses explicit, compiler-checked `par` (fixed fan-out/fan-in), `fan` (bounded dynamic fan-out + deterministic ordered reduction), `pmap` (bounded parallel SoA map), and `chan:<T>` bounded FIFO channels (`lib/tasks/src/{scope,chan}.rs`), with compile-time loop-fork guards (`E031`) and captured-Shape mutation prevention (`E032`).

## 2. Memory, Ownership, & SoA Data Layout
* **No Garbage Collector:** Deterministic latency with zero GC pauses.
* **Typed Ownership HIR (`AST -> Typed Ownership HIR -> LLVM IR`):** Every value carries static type (`int`, `money`, `f64`, `bool`, `str`, `bytes`, `json`, `handle`, or `<Shape>`) and ownership (`Scalar`, `Owned`, `Borrowed`). Lowering inserts exact `Dup`, LIFO `Drop`, and panic-unwind cleanup pads.
* **Direct-Header Atomic Reference Counting (`lib/memory`):** Every heap string, `Bytes`, SoA instance (`RT_TYPE_SOA` with a 32-byte `LlmSoaPrefix` and trailing `SOA_COL_*` type tags), JSON handle, and component object carries a 12-byte `LlmRtHeader` immediately before its payload (`magic`, `ty`, atomic `ref_cnt`). Compiler string constants, `I io stdin`/`stdout`/`stderr`, and `I db null` emit inline `LLM_RT_IMMORTAL` headers — zero side tables and zero pointer-floor heuristics.
* **Struct of Arrays (SoA):** Shapes store contiguous 64-byte-aligned columnar buffers (`[count, col_0, ..., col_n-1]` + trailing column type tags), enabling LLVM 256-bit AVX2 vectorization on `x86-64-v3` and NEON on `aarch64`.

## 3. Control Flow, Primitives, & Safety
* **Control Flow:** `?` branch, `R expr` early return (with LIFO drops and OTel span closure; disallowed in `^`/parallel via `E029`), `match` multi-way dispatch, and `!` forced-unwind panics caught by `^` traps or task roots (see [SPEC-panic-unwinding.md](./SPEC-panic-unwinding.md)).
* **Exact-Word Keywords & Diagnostics:** Uppercase keywords (`N`, `G`, `S`, `A`, `M`, `X`, `L`, `I`, `R`) match exact words only; stray top-level expressions fail with `E001`; diagnostics emit `CODE (file:line): <actionable explanation>` (`E000`–`E033` including `E030` expression depth limit `128`). See [diagnostics.md](../diagnostics.md) and [STABILITY.md](../../STABILITY.md).
* **String Operations & Regex Optimization:** `=` compares UTF-8/byte content on `str`/`json`/`bytes` alongside `I str` Unicode case-folding/diacritic-flattening helpers. `sr` (`llm_reg`) uses `REG_EXTENDED | REG_NOSUB` over an OS-thread-local 64-entry LRU cache (`src/runtime/strings.c`), while `rt` lowers HTTP methods and static paths directly to `=`.
* **HTTP Routing, Guards, & Observability:** `rt` expands to nonblocking `_rt_dispatch_N` + `serve_rt`; `M "guard"` / `M "deny"` enforce composable auth checks with RFC 9457 `application/problem+json` denials ([SPEC-guards.md](./SPEC-guards.md)); `M "otel" "span"` auto-instruments spans over an async MPSC telemetry queue (`oe`).
* **Databases & 3P Plugins:** Built-in `sqlite`, `pg`, `duckdb`, row helpers (`db insert`, `db get`, `jn`, [SPEC-db-helpers.md](./SPEC-db-helpers.md)), plus dynamically loaded `LlmDriverV1` C ABI plugins ([driver-sdk.md](../driver-sdk.md)).

## 4. Rust-First Runtime & Minimal C/Assembly Shims
* **Compiler & Backend:** Rust compiler targeting LLVM 22 (`inkwell`), defaulting to `target-x86` + `target-aarch64` (with `target-riscv` opt-in). Standalone `llm-mcp` builds with `--no-default-features` (~1 MB, zero LLVM dependency).
* **Core Rust Crates (`lib/Cargo.toml` -> `lib/llm-components`):**
  * `lib/memory`: lock-free direct-header refcounting, schema-driven SoA drops, and open dynamic type registry (`llm_drop`).
  * `lib/tasks`: stackful coroutine scheduler with per-carrier `epoll`/`kqueue` reactors, guarded stacks (`mmap` + `PROT_NONE` guard page), blocking offload pool, panic containment, and OTel MPSC exporter.
  * `lib/http`: strict RFC 9112 parser, nonblocking HTTP/1.1 keep-alive server, connection/body/idle caps, request context (`ctx_*`), and RFC 9457 `guard_deny`.
  * `lib/json`: `serde_json` parser/serializer with `jp`/`jpo`/`jpa`/`ju` (columnar, single-object, and row-array unpacking), `:json` verbatim splice fields, complete object getters/node-level extractors/object key enumeration (`getters.rs`), and true `f64`/`money` FFI extraction.
  * `lib/db`, `lib/bytes`, `lib/join`: DB driver v2 dispatcher + `plugin.rs` (`LlmDriverV1` `dlopen` loader), length-prefixed `Bytes`, Unicode `str` folding, and `O(n + m)` hash join.
* **Opt-In Components (`lib/<name>/component.toml`):** Auto-linked via `implies_drivers`, `implies_prefixes`, `implies_imports`, or `plugin`: `tls` (OpenSSL 3), `crypto` (OpenSSL 3), `fetch` (`ureq` + OpenSSL 3), `pg` (`postgres-protocol` + OpenSSL 3), `sqlite` (`rusqlite`), `duckdb` (DuckDB C API), `redis` (RESP2/3 + OpenSSL 3), `mongodb` (`OP_MSG` + BSON + OpenSSL 3), `oauth`, `jose` (direct OpenSSL 3 EVP replacing `josekit`), `compute` (optional CUDA PTX 7.0 / Vulkan SPIR-V 1.3 offload for backend-agnostic hoisted pure `map` kernels alongside LLVM CPU SIMD vectorization), `multipart`, `spool`, `store`, `store_gcs`.
* **Minimal C/Assembly Shims (`src/runtime/`):** Architecture context switches saving/restoring callee-saved registers and per-task FP control state across all 3 architectures (`ctx_x86_64.S` with MXCSR/x87, `ctx_aarch64.S` with `FPCR` + BTI/PAC property notes, `ctx_riscv64.S` with `fcsr`, `ctx.c`), forced unwinding and dynamic `getline` I/O (`io.c`), per-task errors and `errno` mapping (`errors.c`), native CLI argument parsing (`args.c`), streaming directory cursors (`dir.c`), stateless filesystem operations (`fs.c`), regex LRU cache (`strings.c`), TAI64 time (`time.c`), strict numeric parsing (`num.c`), and file handles (`file.c`).

## 5. Coroutine & Structured Concurrency Model
* **Pinned Per-Carrier Coroutines (Chosen over Prefork, Blocking-Thread-Per-Connection, and Stackless Async):** N carrier OS threads (default: CPU count), each owning its own `epoll`/`kqueue` reactor and run queue without work stealing in v1. Handlers remain ordinary synchronous llmlang code while slow sockets/timers park only their coroutine stack (`mmap`ed lazily with a guard page).
* **Isolation from Compute Pool (`par`/`fan`/`pmap` & `chan:<T>`):** Connection tasks never execute inside compute worker threads; when an HTTP coroutine calls `par`/`fan`/`pmap` or blocks on `chan:<T>` (`TaskMutex` + `TaskWaitQueue`), the coroutine parks cleanly off its carrier until compute/channel operations complete. Inside a pull-based scope, non-coroutine callers participate in the pull loop and reclaim unstarted queued helper slots, preventing nested-scope deadlocks even when `LLM_THREADS=1`.
* **Blocking Offload:** Non-reactor work (disk `fsync`, DuckDB statements, DNS resolution) runs via `llm_rt_blocking`, parking the calling coroutine while executing on a bounded offload pool.
* **Failure Containment:** Unhandled panics inside request handlers unwind cleanly through C (`-fexceptions`) and Rust `extern "C-unwind"` frames (`tests/runtime/check_unwind_locks.sh`), return HTTP `500` if headers were not sent, drop every owned local/temp, and keep the server running.

### Constraints on Rust Runtime/Component Code
1. **No `tokio` or secondary async executors:** I/O parks through `llm-tasks` / `llm-rt-sys` so carrier reactors stay in control.
2. **Never hold a `std::sync::Mutex` across a task park:** Carriers multiplex many tasks on one thread; network fetches release locks and use atomic single-flight flags.
3. **Never store per-request state in `thread_local!`:** Carrier threads are shared across all tasks pinned to that carrier.
4. **Never unwind Rust panics across C FFI boundaries:** Every `extern "C"` export wraps execution in `rt::guard` (`catch_unwind`), mapping panics to HTTP `500` last-error state.
5. **Single unified Rust staticlib (`lib/llm-components`):** Selected Rust components compile into one archive (`one std`, `--gc-sections`, `opt-level = "s"`, `lto = "thin"`) rather than one `.a` per crate.

## 6. Cryptography & FIPS-Capable Posture
* **Single System Crypto Stack (OpenSSL 3 EVP):** All opt-in crypto components (`tls`, `crypto`, `fetch`, `pg`, `jose`, `store_gcs`) link system OpenSSL 3 dynamically with `libcurl`, `libpq`, and `mbedtls` completely removed. CRC32C in `store`/`store_gcs` is integrity-only (MD5 is not used on any security or integrity path).
* **Verification (`tests/integration/run_fips_check.sh`):** Runs `jose`, `store`, `pg` (`SCRAM-SHA-256`; legacy `md5` auth is unsupported under FIPS), and `e2e_payables` under an OpenSSL FIPS-only provider config (`default_properties = fips=yes`).

## 7. Key v1 Architectural Boundaries
* Pinned carrier tasks without work stealing in v1; CPU-heavy handlers share that carrier's queue.
* `spool` assumes a local `0700` writable filesystem directory (`LLM_SPOOL_DIR`).
* `store` v1 tracks content type, size, generation, and CRC32C (arbitrary user metadata deferred).
* `store_gcs` supports `?credentials=`, `GOOGLE_APPLICATION_CREDENTIALS`, and GCE metadata tokens (Workload Identity Federation external accounts deferred).
* Pure-llmlang `.llm` component wrappers are allowed by manifests, while system components use Rust/C + `.llmi`.
