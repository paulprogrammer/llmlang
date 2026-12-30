# LLMLang - a programming language optimized for LLMs

We're vibecoding anyway, why not optimize for an LLM?

This entire repository has been largely vibecoded with
humans acting as the product owners, and the LLM acting
as the developer.

## Overview

`llmlang` is a Turing-complete, statically-typed, and compiled programming language designed from the ground up for LLM-driven generation and maintenance. Rather than forcing LLMs to output verbose syntax and navigate ambiguous language semantics, `llmlang` uses an extremely token-efficient prefix-arity AST and strict structural rules that AI agents can predict with near-perfect accuracy. 

It compiles directly to highly-optimized LLVM IR via its native Rust backend, achieving C-like performance while strictly enforcing deterministic execution and safety.

## Key Features

- **Memory Safety via Affine Ownership & Panic Unwinding:** Deterministic resource management using move/consume semantics, compile-time auto-drop via a typed ownership HIR pass with read-only parameter refcount elision, mandatory static types (`int`, `money`, `f64`, `bool`, `str`, `bytes`, `json`, `handle`, or `<Shape>`) on shape fields, function parameters, and return types, reference-counted growable SoA instances (`RT_TYPE_SOA`, `A <inst>`, row-0 `x.f` / `S x.f v`), optional `@N` call arity, grouped imports (`I mod s1 s2 ...`), early return (`R`), 2-operand guard (`?!`), optional `[...]` expression grouping, multi-way `match` control flow, exact-word keyword lexing, recursion depth bounds (`E030`), and actionable diagnostics (`E000`–`E033`). Panics unwind cleanly (`_Unwind_ForcedUnwind`), releasing all locals and temporaries across skipped frames with zero garbage collection overhead.
- **Rust-First Runtime & Opt-In Components:** Core runtime services (`tasks`, `http`, `memory`, `json` over `serde_json`, `db`, `bytes`/`str`, `join`, OTel) and opt-in components (`tls`, `crypto`, `pg`, `redis`, `mongodb`, `fetch`, `sqlite`, `duckdb`, `jose`, `oauth`, `multipart`, `spool`, `store`, `store_gcs`, `compute`) compile into a single Rust staticlib (`lib/llm-components`), paired with minimal C/assembly platform shims (`src/runtime/ctx_*.S`, `io.c`, etc.). Manifest-driven auto-implication (`component.toml` `implies_drivers`, `implies_prefixes`, `implies_imports`) links bundled and `-I` external drivers automatically while ensuring unused components add zero overhead (`pg`, `redis`, `mongodb`, `tls`, `crypto`, `oauth`, and `fetch` are pure Rust over OpenSSL 3 — no `libpq`, `libcurl`, or `mbedtls`).
- **SIMD-Ready Data Layout & Portable CPU Baselines:** Struct-of-Arrays (SoA) 64-byte-aligned columnar memory layout built for LLVM auto-vectorization:
  - **Portable Defaults:** `x86_64` builds default to `x86-64-v3` (AVX2/FMA/BMI2, avoiding AVX-512 SIGILL on servers without AVX-512) and `aarch64`/`riscv64` default to `generic`, with `--cpu native` and `--target <triple>` available on demand.
  - **Modular LLVM Backends:** `target-x86` and `target-aarch64` are enabled by default (~55 MB stripped binary), with `target-riscv` opt-in via Cargo features.
- **Nonblocking Web & Networking Stack:**
  - **Coroutine Task Runtime:** Each accepted HTTP/HTTPS connection runs on its own stackful coroutine task over a per-carrier `epoll`/`kqueue` reactor with keep-alive, header/body/idle deadlines, connection caps, panic containment (500 without crashing), bounded worker/service drain (`LLM_SHUTDOWN_TIMEOUT_MS`), and AArch64 BTI/PAC property support.
  - **Strict HTTP/1.1 & TLS:** RFC 9112 HTTP parser in Rust, OpenSSL 3 server TLS (`https_serve`), `ureq` + OpenSSL 3 outbound HTTP with per-carrier keep-alive connection pooling (`fetch`), dynamic `getline` stream reading, and FIPS-capable ES256/RS256 JWT/JWKS verification (`jose`).
  - **Declarative Routing & Guards:** `rt` routers support dynamic `:param` segments and opt-in request tracing (`--debug-router`); `M "guard"` / `M "deny"` middleware enforces auth/policy checks with RFC 9457 `application/problem+json` denials and typed request/connection `ctx_*` (`conn.*`).
- **Pluggable Database Stack & Kubernetes Service Bindings:**
  - **Opt-In & 3rd-Party Drivers:** Pure-Rust async PostgreSQL (`pg` with verify-full TLS, connection pooling, and pinned transactions), SQLite (`sqlite`), and DuckDB analytics (`duckdb`) — all auto-linked from literal `connect` / `connect_binding` driver names — Kubernetes Service Bindings (`connect_binding`), plus dynamic 3rd-party `LlmDriverV1` C ABI plugins (`include/llmlang_driver.h`) via `I db load_driver`, `LLM_DB_DRIVER_PATH`, or `-I` `component.toml` `plugin`.
  - **Ergonomic Data Operations:** Named SQL parameters (`:name`), raw multiline SQL literals (`"""..."""`), row helpers (`db insert`, `db get`), row JSON (`jpo`/`jpa`, `:json` fields), and in-memory inner hash joins (`jn`), with raw SQL always available as the escape hatch.
- **Business-First & Systems Primitives:** Exact 4-decimal fixed-point `money` arithmetic (`💰+`, `💰-`, `💰*`, `💰/`) kept strictly separate from IEEE 754 `f64` (with true `f64` FFI and explicit `I num to_money` / `to_float` conversions) plus pure-llmlang arbitrary-precision `BigInt`/`BigDecimal` (`lib/bignum.llm`), ordered comparisons (`=`, `ne`, `<`, `lt`, `gt`, `ge`, `le`), value equality (`=`/`ne`) on `str`/`bytes` plus `I str` Unicode case/diacritic folding (`eq_ci`, `eq_flat`, `eq_opts`, `fold`), `cmp`, `starts_with`, `ends_with`, `contains`, `trim*`, `repeat`, `pad_*`, and `rfind`, `I bytes` `cmp` and inline `at`, O(1) insertion-ordered keyed maps (`I dict`), `I env` environment variable access, `I http` web helpers (`encode`, `cookie`, `query_param`, `form_param`, `bearer_token`, `problem`), native CLI argument parsing (`I args`: direct `argv` and re-entrant `getopt`/`getopt_long`), directory listings and filesystem entry management (`I io`: streaming `dir_*`/`entry_*`, `mkdir_all`, `rename`, `remove`, `cwd`), complete `I json` getters/extractors/`keys`/`arr_contains_str`, functional pipelines (`map`, `flt`, `jn`), and TAI64 temporal logic.
- **Native OpenTelemetry Auto-Instrumentation:** Tag any function with `M "otel" "span_name"` for automatic span entry/exit (including panic-unwind exit), timing, trace context propagation, and lock-free async MPSC emission to stdout or `OTEL_EXPORTER_OTLP_ENDPOINT`.
- **AI-Agentic Ecosystem & Built-In Test Harness:** Ships a lightweight ~1 MB `llm-mcp` Model Context Protocol server (`--no-default-features`, no LLVM dependency) with embedded plain-text spec fragments (`llm://spec`, `llm://spec/{http,databases,concurrency}`, `llm://runtime-internals`), `///` doc comments (`llmlang docs`/`strip-docs` and `.llmi` emission), structural AST search, deterministic semantic patching, and colocated `M "test"` unit tests via `llmlang test` (with bounded mtime cache eviction).

## Code Examples

`llmlang` uses a highly compressed prefix-arity syntax that eliminates trailing semicolons, deep nesting, and operator precedence ambiguity.

### HTTP Router with Dynamic Parameters
Launch a nonblocking, concurrent HTTP server in a few tokens:

```llm
I http reply

: h_hello:int req:handle
    @4 reply > req 200 "Content-Type: text/plain" "Hello from llmlang!"

: h_user:int req:handle id:str
    @4 reply > req 200 "Content-Type: text/plain" sc "User: " > id

: h_404:int req:handle
    @4 reply > req 404 "Content-Type: text/plain" "Not Found"

: main:int
    rt "8080" 2
        "GET" "/hello" h_hello
        "GET" "/users/:id" h_user
        h_404
```

### Auto-Instrumented Telemetry
Tag a function with `M` (Metadata) to get automatic OpenTelemetry spans with zero boilerplate:

```llm
// The compiler auto-wraps with span entry/exit and timing
M "otel" "handle_request" : handle_request:int req:int
    + $ req 1

// Nested spans automatically propagate trace context
M "otel" "process_order" : process_order:int x:int
    L result @1 handle_request $ x
    + > result 10

: main:int
    @1 process_order 5
```

### Business Logic & Functional Pipelines
Precision math types (`money`) and automatic Struct-of-Arrays (SoA) layout mapping:

```llm
// Define a strictly typed SoA record
# Product id:int score:int price:money

// Multiply price by 2
: double_price:money p:money
    💰* $ p 💰2.00

: main:int
    // Allocate an SoA buffer for 3 products
    L p N Product 3
    . S $ p id 0 1
    . S $ p price 0 💰10.00

    // Apply functional map and consume the original memory linearly
    L doubled map > p "price" double_price
    0
```

### Early Return (`R`), Multi-Way `match`, and String Equality
Flatten guard checks with `R`, dispatch values cleanly with `match`, and compare strings by content (or Unicode folded):

```llm
I str eq_flat

: classify_region:str city:str
    . ? = $ city 0
        R "missing"
        0
    . ? @2 eq_flat $ city "sao paulo"
        R "br-se"
        0
    match $ city 2
        "nyc" "us-east"
        "lon" "eu-west"
        "global"
```

## Documentation
- **[LLM Specification](./LLM_SPEC.md) ([plain-text model copy](./LLM_SPEC.txt)):** Core language rules, syntax, ownership, shapes, and everyday modules, with optional parts for [HTTP/guards/crypto](./docs/spec/http.md), [databases/joins](./docs/spec/databases.md), and [concurrency/channels](./docs/spec/concurrency.md) (plus `.txt` model copies generated by `scripts/gen-plain-spec.py`).
- **[Runtime Internals & Limits](./docs/runtime-internals.md):** ABI headers, SoA memory layout, regex cache, `rt` lowering, SSRF env vars, unwinding, and `LLM_*` limits.
- **[Stability Contract](./STABILITY.md):** `2.x` SemVer guarantees across grammar, `.llmi`/`component.toml`, `E000`–`E033`, `LlmDriverV1`, and `llm-mcp`.
- **[User Guide](./docs/user-guide.md):** CLI workflow, CPU/sanitizer flags, regex cache + companion wins, `money` ↔ `f64`, and testing.
- **[Setup Guide](./docs/setup.md):** Installing release tarballs or building from source on Linux, macOS, and Alpine.
- **[Component Libraries](./docs/components.md):** Opt-in components (`fetch`, `tls`, `crypto`, `jose`, `multipart`, `spool`, `store`, `store_gcs`) and `-I` discovery.
- **[Database Connectors](./docs/databases.md):** SQLite, PostgreSQL, DuckDB, named parameters, row helpers (`insert`, `get`, `jn`), and Service Bindings.
- **[3P Driver SDK Guide](./docs/driver-sdk.md):** Building and loading dynamic `LlmDriverV1` C ABI database plugins (`include/llmlang_driver.h`).
- **[MCP Server Guide](./docs/mcp-guide.md):** Using the `llm-mcp` binary for structural codebase traversal and semantic patching.
- **[Diagnostics Reference](./docs/diagnostics.md):** Complete compiler diagnostic codes (`E000`–`E033`).
- **Design & Operations (`docs/design/`):** [architecture.md](./docs/design/architecture.md), [SPEC-guards.md](./docs/design/SPEC-guards.md), [SPEC-db-helpers.md](./docs/design/SPEC-db-helpers.md), [SPEC-panic-unwinding.md](./docs/design/SPEC-panic-unwinding.md), and [release-and-soak.md](./docs/design/release-and-soak.md).
- **[Changelog](./CHANGELOG.md):** Release notes and history (see [TODO.md](./TODO.md) for tracked enhancements).
- **[License](./LICENSE):** GPLv3 with the `llmlang` Runtime Exception (Free to use, unrestricted output).

## Versioning
`llmlang` uses SemVer. Current version: **v2.2.0**

## Getting Started
From a release tarball (no Rust toolchain required) or a source checkout, compile and link a program in one command:
```bash
./llm-clang examples/hello.llm -o hello_bin
./hello_bin
```
Release archives bundle prebuilt `runtime/` static libraries and `lib/` interfaces alongside `llmlang`, `llm-mcp`, and `llm-clang`; only a host C linker (`clang`/`cc`/`gcc`) and any optional component system libraries you import are needed.
