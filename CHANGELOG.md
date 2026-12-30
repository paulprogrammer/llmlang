# Changelog

All notable changes to llmlang. Versions follow [SemVer](https://semver.org/) (see `docs/design/release-and-soak.md`); entries are grouped by kind, newest release first. Commit hashes point at the change itself.

## [2.2.0] - 2026-12-29

### Added
- **Backend-agnostic compute hoisting & `I compute` (`lib/compute`) (#27).** Hoists pure scalar `map` kernels (and pure `fan` reductions) into `noalias` LLVM SIMD loops with optional CUDA PTX 7.0 / Vulkan SPIR-V 1.3 dynamic offload (`libcuda.so.1` / system Vulkan loader via canonical sonames) and transparent CPU SIMD fallback. (`7db4853`)
- **Pure-Rust `redis` and `mongodb` database drivers (#28).** Added opt-in `lib/redis` (RESP2/RESP3, OpenSSL 3 TLS 1.2+ `verify-full`, pooling, binary-safe bulk framing) and `lib/mongodb` (`OP_MSG`, BSON, SCRAM-SHA-256, OpenSSL 3 TLS, structured parameter binding, cursor pagination with `MONGODB_MAX_ROWS`, typed SoA projection), auto-linked via `component.toml`. (`a9d244f`)
- **Arbitrary-precision `BigInt` and `BigDecimal` (`lib/bignum.llm`) (#36).** Added pure-llmlang base-10^9 arbitrary-precision integers and decimals with exact rounding (`round_trunc`, `round_half_away`, `round_half_even`), scientific notation, `money` conversions, `.llmi` interface, and colocated `M "test"` suites. (`9ddad23`)
- **OAuth 2.0 / OIDC client component (`lib/oauth`) (#96).** Added opt-in OIDC discovery, PKCE (`pkce_verifier`, `pkce_challenge`), authorization-code exchange, and TTL-cached M2M `client_credentials` tokens. (`ed65f1c`)
- **HTTP & Web App helpers (`I http`) (#91, #93).** Added URL percent-encoding/decoding, cookie parsing/building, query and form parameter extraction, `bearer_token`, and RFC 9457 `problem` JSON responses. (`37d956c`)
- **String predicates, JSON string-array membership, and `I env` module (#92, #94, #95).** Added `I str` `starts_with`/`ends_with`/`contains`, `I json` `arr_contains_str`, and `I env` (`get`, `get_or`, `require`, `has`). (`5adf419`)

### Changed
- **Boxed compiler `CompileError` and large AST/HIR enum variants (#33).** Reduced stack footprint across parser, lexer, and HIR passes by boxing `CompileError` and large `Token`/`Expr`/`HirRvalue` variants. (`b610f7b`)
- **Unified CI & Release pipeline (`.github/workflows/ci.yml`) (#83).** Consolidated CI and release packaging into a single workflow with `prepare` tag-deduplication and `workflow_dispatch` controls across Linux x86_64, Linux arm64, macOS arm64, and Alpine x86_64. (`1eafeb4`)

### Fixed
- **Component discovery in `llmlang test` and unused shared library pruning (#85, #86, #90).** Wired `--scan-components` into `llmlang test` so colocated tests discover component imports, enforced `-Wl,-dead_strip_dylibs` (macOS) and `-ffunction-sections`/`-Wl,--gc-sections`/`-Wl,--as-needed` (Linux) plus shared-library allowlists to drop unused `libz3`/`libm` dependencies. (`d2ead2c`)
- **v2.1.0 documentation sync (#84).** Corrected doc inaccuracies, added missing caveats, upgrade notes, and runtime environment variables. (`3c36cf1`)

## [2.1.1] - 2026-12-29

### Added
- **CSPRNG (`I crypto random_bytes`) (#87).** Added `crypto_random_bytes(n)` backed by OpenSSL 3 `RAND_bytes` with `1..=65536` byte bounds (`400` out of range), zeroizing the temporary buffer on success and failure.
- **SHA-256 & HMAC-SHA256 (`I crypto sha256`, `hmac_sha256`) (#88).** Added binary-safe 32-byte digest primitives returning `bytes` (composing directly with `I bytes hex` and `I bytes b64url`), rejecting empty HMAC keys (`400`) and zeroizing temporary key/MAC buffers.
- **Constant-time equality (`I crypto ct_eq`, `ct_eq_bytes`) (#89).** Added constant-time comparison over `str` and `bytes` backed by OpenSSL `CRYPTO_memcmp`, failing closed (`0` with `400`) on null/invalid arguments.

## [2.1.0] - 2026-12-28

### Added
- **Growable shapes (`A <inst>`) (#76).** Replaced unused `flags`/`_pad` fields in the 32-byte `LlmSoaPrefix` with `capacity: u64` and added `llm_soa_append` with O(1) fast path and geometric doubling with atomic OOM rollback. `sl` tracks rows in use separately from capacity; borrowed `G` cells stay valid across growth; captured-shape `A` inside `par`/`fan` fails with `E032`.
- **Inclusive & inequality comparisons (`ge`, `le`, `ne`) (#64).** Added `ge`, `le`, and `ne` across `int`, `money`, and `f64` (ordered IEEE 754 `oge`/`ole`, `une` for `NaN`), plus `str`/`json` and `bytes` for `ne`, keeping `eq` unreserved.
- **2-operand guard (`?! cond body`) (#71).** Added `?!` desugaring to `? cond body 0` for early-return guards without a dummy trailing `0`.
- **Optional expression grouping (`[ expr ]`) (#82).** Added `[` / `]` single-expression grouping (no codegen effect) reporting `E001` at the group boundary for empty `[]`, missing operands, or extra tokens.
- **Row-0 shape access (`x.f` / `S x.f val`) (#69).** Added shorthand for row-0 `G`/`S` access with identical `E007`/`E024`/`E032` checking.
- **Optional `@N` call arity (#68).** Added `pre_scan_local_fns`, `imported_fn_arities`, and callback-aware `parse_fn_ref_box` so known functions in scope can be called without `@N` (including forward references and 0-arg calls) while keeping callback refs, local shadowing, and explicit `@N` arity checks (`E024`).
- **`///` doc comments & CLI tooling (#66).** Added `src/compiler/docs.rs` (`extract_triple_slash_doc`, `extract_leading_doc`, `extract_file_doc`, `strip_doc_comments`, `extract_module_docs_json`), `.llmi` doc emission in `--emit-sig`, `///` precedence in `llm-mcp`, and `llmlang docs <file>` / `llmlang strip-docs <file>` subcommands.
- **Split plain-text specs & embedded `llm-mcp` resources (#78, #79, #80, #81).** Moved runtime internals and `LLM_*` limits to `docs/runtime-internals.md`, split `LLM_SPEC.md` into core + `docs/spec/{http,databases,concurrency}.md`, added `scripts/gen-plain-spec.py` (+ `--check` in CI and `stability_contract.rs`), added §7 Common Mistakes (wrong vs right), updated examples to prefer bare-name borrows (#67), and embedded all plain-text spec fragments and runtime internals as `llm-mcp` resources.

### Fixed
- **Test binary cache eviction (#65).** Added LRU/mtime eviction (`LLM_TEST_CACHE_MAX_BYTES=256 MiB`, `LLM_TEST_CACHE_MAX_ENTRIES=64`), stale `.staging-*` reaping, and cache-dir hints on link failure.
- **C runtime `io.c`/`file.c` bounds & handle validation (#61).** Fixed `llm_read` exact `LLM_IO_MAX_LINE` off-by-one and validated handles with `llm_rt_header`.
- **`lib/bytes` strict base64 & streaming `read_file` (#62).** Rejected >2 `=` pad bytes and unaligned padded lengths; streamed `bytes_read_file` with error propagation and support for 0-byte virtual files (`/proc/*`).
- **Codegen leaks & unwind gaps (#60).** Skipped `llm_dup` before `@ffi` `map`/`flt` callbacks, emitted `llm_otel_exit_span()` in unwind cleanup landing pads, and added `flt_dst_underflow` check for impure predicates.
- **Parser, lexer, `.llmi`, pretty-printer, & HIR validation (#57, #58, #59, #63).** Parsed `.llmi` `#Name` without space and rejected duplicate fields (`E023`); unmangled `mod_Shape`, escaped strings in `ju`/`jn`/`map`/`pmap`, and rejected lowercase shapes; rejected overflow floats (`E001`), reserved keywords with `:type` (`E002`), duplicate params (`E023`), and duplicate imported shapes (`E028`); rejected `f64` bitwise/`?` conditions (`E024`), propagated `Never` in `?`, and checked expanded template return types (`E024`).

## [2.0.8] - 2026-12-28

### Added
- **Read-only parameter refcount elision & inline `I bytes at` (#77).** Elided `llm_dup`/`llm_drop` on read-only refcounted parameters in private functions and inlined `bytes_at` on typed `bytes` operands as a bounds-checked byte load.
- **Keyed map (`I dict`) (#74).** Added O(1) insertion-ordered hash map (`str` -> `int`/`money`/`f64`/`str`/`bytes`) backed by safe `HandleType<Mutex<DictInner>>` handles with auto-drop and panic-unwind safety.
- **Grouped imports & stdlib string/bytes helpers (#70, #73, #75).** Allowed multiple symbols per `I mod sym1 sym2 ...` line; added `cmp` to `I str` and `I bytes`, plus `trim`, `trim_left`, `trim_right`, `repeat`, `pad_left`, `pad_right`, and `rfind` to `I str`, and `I json keys`.
- **Documented `N` zero-initialization (#72).**

## [2.0.7] - 2026-12-28

### Fixed
- **Self-hosted test suite cleanup uncovered by `E001`.** Fixed 11 existing test files (`float_ffi_money_test`, `typed_params_test`, `str_eq_test`, `structured_fan_pmap_test`, `structured_par_test`, `typed_channels_test`, `leak/structured_concurrency_leak`, and the 4 `http_*_test` suites) that contained missing `.` sequence operators, dangling extra literals, or pre-2.0 import arities previously masked by silent top-level expression dropping.

## [2.0.6] - 2026-12-28

### Fixed
- **Reject stray trailing tokens at module top level (`E001`).** `parse_module` and `lower_module` now reject non-declaration top-level expressions (such as trailing tokens after a function body like `+ $ n 1 7 8 $ n`) with `E001` at the exact source line instead of silently dropping them.
- **`ju` unpacks ordinary JSON objects and row arrays, and reports errors.** `llm_unpack` now accepts single JSON objects (`{"Path":"a"}`, `jpo` format) and arrays of row objects (`[{"Path":"a"}]`, `jpa` format) in addition to columnar SoA (`jp`), and sets `I err code = 400` on empty/unmatched/invalid inputs instead of silently returning `0`.

## [2.0.5] - 2026-12-28

### Added
- **Complete `I json` getters, scalar extractors, and object key iteration.** Added object getters/predicates (`get`, `get_bool`, `get_money`, `has`, `is_null`), node-level extractors for primitive arrays and root scalars (`type_of`, `as_int`, `as_float`, `as_bool`, `as_money`, `as_str`), and deterministic object key iteration (`obj_len`, `obj_key`), with consistent `I err` signaling (`404` missing key, `400` type/handle/index error, cleared on success).

## [2.0.4] - 2026-12-27

### Added
- **Native command-line arguments (`I args`).** Captured OS `argc`/`argv` in zero-parameter `main` via `llm_args_init` and added a native, refcounted, zero-global-state `args` module supporting direct `argv` access (`count`, `get`, `program`), iterative `getopt`/`getopt_long` parsing (`parser`, `parser_from`, `add_arg`, `add_opt`, `next`, `value`, `opt`), and declarative one-shot parsing (`parse`, `has`, `opt_count`, `get_opt`, `get_opt_or`, `pos_count`, `pos`).
- **Directory listings and filesystem entry management (`I io`).** Expanded `io` with streaming directory cursors (`dir_open`, `dir_next`, `dir_close`, `entry_name`, `entry_path`, `entry_type`, `entry_is_dir`, `entry_is_file`, `entry_is_symlink`, `entry_size`, `entry_mtime`) and path/entry routines (`mkdir`, `mkdir_all`, `rmdir`, `remove`, `rename`, `exists`, `is_dir`, `is_file`, `is_symlink`, `file_size`, `file_mtime`, `cwd`, `chdir`), with TAI64 timestamps and HTTP-style `I err` status mapping.

## [2.0.3] - 2026-12-23

### Fixed
- **Compile-time call arity checking (#35).** Rejected calls whose `@N` argument count does not match the callee's declared parameter count (for both local and imported functions) with `E024`, including both counts and the declared parameter signature (e.g., `'add' takes 2 arguments (a:int b:int); called with @1`). (`af19d6a`)

## [2.0.2] - 2026-12-23

### Fixed
- **Test harness namespace isolation (#34).** Prefixed generated `llmlang test` runner locals with `__llmtest_`, emitted test entrypoints under synthetic `__llmtest_fn_<idx>` symbols so test functions named `t0`, `tname`, `t1`, `ok`, `stdout`, `stderr`, or `main` compile and run without colliding with the runner, and rejected user test names starting with `__llmtest_` with `E019`. (`cd7d292`)
- **Actionable `E012` diagnostic for shadowed locals.** Tracked binding names in HIR lowering so calling a local value with `@` reports the shadowed identifier instead of a bare `E012`. (`cd7d292`)

## [2.0.1] - 2026-12-23

### Fixed
- **Exact decimal parsing for `💰` money literals.** Parsed decimal money literals directly from source digits into 4-decimal fixed-point `i64` values instead of multiplying an `f64` by `10000.0` and truncating (which compiled values like `💰19.99`, `💰0.57`, and `💰1.13` to `19.9899`, `0.5699`, and `1.1299`). Literals with more than 4 decimal places or exceeding `i64` bounds now fail at compile time with `E001`. (`f05cff2`)

## [2.0.0] - 2026-12-22

Major release adding a modulo operator on `%` and moving `money` syntax to `💰`. Everything else frozen in `1.x` carries over unchanged into the `2.x` contract (`STABILITY.md`).

### Breaking
- **Money is spelled `💰`; `%` is modulo.** Replace `%12.50`, `%+ a b`, `%- a b`, `%* a b`, `%/ a b`, and `%str m` with `💰12.50`, `💰+ a b`, `💰- a b`, `💰* a b`, `💰/ a b`, and `💰str m`. Whitespace after `💰` is optional. The old forms fail with `E033`, which names the replacement, so modulo needs a space before a digit or operator (`% 10 3`). One old form cannot be detected: a spaced `% + a b`, which the 1.x pretty-printer (`patch_symbol`) emitted, now reads as modulo. Search for `% +`, `% -`, `% *`, and `% /` when upgrading.

### Added
- **Modulo operator (`% a b`).** Truncated remainder on `int` and `money`, with the sign following the dividend to match `/`. Traps on a zero divisor and `INT64_MIN % -1`; `f64` operands fail with `E024`.

## [1.1.1] - 2026-12-22

Documentation sync release aligning `LLM_SPEC.md` (embedded in `llm-mcp`), guard specifications, and component/database/MCP guides with `1.1.0` security defaults (`fn` callback typing, generic `guard_deny` responses, duplicate `hdr` rejection, `fetch` SSRF blocking + opt-out variables, `pg` TLS warnings + TLS 1.2 min, `llm-mcp` `cwd` confinement, and new runtime caps). (`90fc883`)

## [1.1.0] - 2026-12-22

Security hardening minor release across the compiler, C/Rust runtimes, HTTP server, outbound HTTP client, Postgres connector, JOSE/JWT, GCS storage, and `llm-mcp`. (`a4a37f1`)

### Security
- **Compiler safety & callback typing.** Enforced compile-time bounds/type checks (`E024`) on SoA counts/indices, `map`/`flt`, and `?`/`^` branches; trapped division-by-zero, `INT64_MIN / -1`, and checked 128-bit `money` arithmetic (`%+`, `%-`, `%*`, `%/`) with unwind drop tracking; rejected lexer/parser numeric overflows (`E001`); introduced typed `fn` callback parameters for `http set_guard_deny` and `http serve_rt`; and hardened SQL named-parameter scanning for `E'...'` escapes and nested `/* */` comments. (`a4a37f1`)
- **HTTP server & guard hardening.** Rejected bare LF (`\n` without `\r`) in HTTP/1.1 heads and chunked framing, rejected duplicate `Host` headers and duplicate `hdr` / `BodyReader::header` lookups (`400`), removed raw `"HTTP/1."` response sniffing in `) req $ data`, redacted internal `rt::error_msg()` details from default `application/problem+json` guard denials (logging them to `stderr`), and enforced TLS 1.2 minimum, header injection validation, and strict chunk/trailer bounds. (`a4a37f1`)
- **Default SSRF protection & GCE metadata scoping.** Blocked loopback, RFC 1918, CGNAT, link-local/`169.254.169.254`, IPv4-mapped IPv6, NAT64, and 6to4 addresses by default in `lib/fetch` DNS resolution and TCP connect (opt-out via `LLM_FETCH_ALLOW_PRIVATE_NET=1` or `LLM_FETCH_ALLOW_HOSTS`, with internal `FetchRequest::allow_private` scoped to `store_gcs` GCE metadata auth), and validated GCS resumable upload session origins. (`a4a37f1`)
- **Runtime, DB, MCP & JOSE hardening.** Added bounds/lock/OOM/UAF fixes across `src/runtime/` and `lib/{memory,tasks,join,bytes,json,crypto}`; validated DB plugin paths, ownership, and panics across `HOST_API_V1`; added one-time TCP warnings in `lib/pg` when omitting `sslmode` (default `prefer`) or falling back to plaintext; gated `jose_legacy_*` behind opt-in Cargo feature `legacy-jwt` and removed deprecated `lib/jwt.llm`; and enabled workspace confinement (`cwd` default root) by default in `llm-mcp` (`--allow-unconfined` / `LLM_MCP_ALLOW_UNCONFINED=1` to opt out). (`a4a37f1`)

## [1.0.0] - 2026-12-22

First stable `1.0` release, finalizing the frozen `1.x` language/ABI contract (`STABILITY.md`), explicit structured concurrency & typed bounded FIFO channels (`1.0.0-rc.2`), dynamic 3rd-party DB driver plugins, transparent per-thread regex caching (`1.0.0-rc.1`), and CLI polish.

### Fixed
- **CLI `--help` accuracy.** Fixed `--emit-sig` help description from `.llms` to `.llmi` and removed the stale `--parallel` flag entry (`f95f65c`).

## [1.0.0-rc.2] - 2026-12-21

Pre-1.0 release candidate replacing fragile heuristic auto-parallelism with explicit, compiler-checked structured concurrency, typed bounded FIFO channels, and compile-time concurrency safety guards.

### Added
- **Explicit structured concurrency (`par`, `fan`, `pmap`).** Added bounded parallel join (`par <limit> <N> [name expr]... <join_body>`), parallel map-reduce (`fan <limit> <count> <idx> <task_body> <acc> <val> <init> <reduce_body>`), and columnar parallel `Shape` transform (`pmap <limit> <inst> "<field>" <fn>`), backed by a pull-based `ComputePool`, `CaptureEnv`, work reclamation, and scoped panic propagation/cancellation in `lib/tasks/src/scope.rs`. (`461af34`)
- **Typed bounded FIFO channels (`chan:<T>`).** Added affine channel values (`chan <Type> <cap>`), blocking/timed sends & receives (`csend`, `csend_to`, `crecv`, `crecv_to`), closing (`cclose`), and length inspection (`sl`) backed by atomic-refcounted `RT_TYPE_CHAN` with `408` timeout and `499` scope-cancellation reporting (`lib/tasks/src/chan.rs`). (`461af34`)
- **Compile-time fork-cycle and shared-`Shape` guards (`E031`, `E032`).** Added static call-graph fork-cycle detection (`E031`) unless bounded via opt-in `M "max_fork_depth" N` (`1..=16`), literal bound validation (`1..=1024`), and outer-captured `Shape` mutation rejection (`E032`) in `src/compiler/analysis/concurrency.rs`, plus per-task `LlmTaskTls` isolation (`IsolatedTaskTlsGuard`) and clean pool shutdown in `lib/tasks`. (`461af34`)

### Removed
- **Heuristic auto-parallelism (`--parallel`, `threads.c`).** Deleted implicit compiler auto-forking (`is_pure()`, `complexity()`, `--parallel` / `parallel_threshold`) and `src/runtime/threads.c`; retained runtime worker sizing (`--threads`/`--queue`, `LLM_THREADS`). (`461af34`)

## [1.0.0-rc.1] - 2026-12-21

Pre-1.0 release candidate freezing the `1.x` language/ABI contract (`STABILITY.md`), adding dynamic 3rd-party DB driver plugins, transparent per-thread regex caching, cross-architecture FP state parity, compiler fuzz/depth hardening, build caching, and consolidated documentation.

### Added
- **3rd-party dynamic database driver loading (`LlmDriverV1`).** Added the standalone public C SDK header `include/llmlang_driver.h` (packaged under `prebuilt/driver-sdk/`), `dlopen` loader with strict path/permission/ABI/collision validation (`400`/`403`/`404`/`409`), explicit runtime loading (`I db load_driver`), environment autoloading (`LLM_DB_DRIVER_PATH`), `-I` `component.toml` `plugin` auto-implication, shutdown cleanup hook, and positive/negative + sanitizer integration tests. (`f1cf7bd`, `85d1f9c`)
- **OS-thread-local LRU regex cache (`sr`).** Added a per-OS-thread 64-entry LRU cache inside `src/runtime/strings.c` (`llm_reg`) with `REG_EXTENDED | REG_NOSUB`, `FIFO`/`off` policies, thread-exit/teardown cleanup, `LLM_REGEX_CACHE_SIZE`/`LLM_REGEX_CACHE_POLICY` env overrides, and `I str regex_cache_{config,clear,stats}`. (`86a0ac2`)
- **Recursion depth guard (`E030`) & deterministic fuzz/property suites.** Added a 128-level expression nesting guard (`E030`) in parser and HIR lowering plus zero-dependency deterministic fuzz and property tests across frontend, `PrettyExpr`, `sql_params`, `lib/http`, `lib/json`, `lib/multipart`, and `lib/jose`. (`0042d85`)
- **Fingerprint build cache for `llmlang test` & multi-hour soak runbook.** Added SHA-256 content/toolchain/`.llmi` caching (`LLM_TEST_CACHE_DIR`, disable via `off`/`0`, `3d13774`), and upgraded `tests/soak/run_soak.sh` with `--profile quick|medium|overnight`, `--dry-run`, CSV/JSON telemetry, and `/proc/<pid>/fd` leak assertions (`6098a11`).
- **Formal 1.0 stability contract & SDK documentation.** Added `STABILITY.md` backed by automated freeze tests (`tests/compiler/stability_contract.rs`) and `docs/driver-sdk.md`. (`259859a`)

### Changed
- **Exact `=` lowering in HTTP router (`rt`).** Lowered HTTP methods and static `rt` paths without `:param` directly to exact equality (`=`, `llm_str_eq`) instead of `sr`, escaping regex metacharacters in dynamic `:param` literals. (`86a0ac2`)
- **Per-task FP control state on AArch64 and RISC-V.** Saved/restored `FPCR` in `src/runtime/ctx_aarch64.S` and `fcsr` in `src/runtime/ctx_riscv64.S`, matching x86-64 parity. (`6fa85db`)
- **Non-test `// SAFETY:` audit & doc consolidation.** Documented safety invariants across all remaining non-test `unsafe` sites in `src/` and `lib/` (`3d13774`), and consolidated 25 root `.md` files into 6 root files plus `docs/` and `docs/design/` (`bbbf931`).

## [0.8.0] - 2026-12-21

Minor release delivering language ergonomics (`R` early return, multi-way `match`, `str`/`bytes` value equality + `I str` Unicode case/diacritic folding, exact-word keyword lexing), actionable `CompileError` diagnostics, manifest-driven component discovery, OpenSSL 3 TLS/Crypto migration, bounded runtime shutdown, and platform hardening (aarch64 BTI/PAC, keep-alive connection pooling, unwind lock checking, and a sustained soak harness).

### Added
- **Early return (`R`), multi-way `match`, and exact-word keyword lexing (#29).** Added `R expr` early returns (with LIFO auto-drops, OTEL span exit closure, `E029` enforcement inside `^` traps/parallel tasks, and diverging `?` branch move relaxation), multi-way `match scrutinee N [pat body]... default` across integers/money/bool/str/json/bytes, and exact-word matching for uppercase keywords `N G S M X L I R` so identifiers like `InvoiceRow`, `StoredFile`, and `Ledger` remain valid. (`618db6c`)
- **Value equality (`=`) for `str`/`bytes` and Unicode folding (`I str`) (#32).** Changed `=` on `str`/`json` and `bytes` to compare UTF-8/byte contents (`llm_str_eq` / `llm_bytes_eq`) while keeping `= $ ref 0` as null-pointer check (`E024` against non-zero `int`), and added built-in `I str` functions (`eq`, `eq_ci`, `eq_flat`, `eq_opts`, `fold`) supporting Unicode case-folding and diacritic flattening. (`5470f22`)
- **Manifest-driven implied component discovery (#31).** Added `implies_drivers`, `implies_prefixes`, and `implies_imports` to `component.toml` and `discover_implied_components` across `-I` paths (so literal `"postgresql"`/`"postgres"`, `"duckdb"`, `"sqlite"`, and `"gs://..."` auto-link without compiler changes and external drivers can drop in). (`9389621`)
- **Actionable explanations on `CompileError` diagnostics (#30).** Attached `message: Option<String>` explanations across lexer, parser, HIR lowering, and codegen diagnostics (`E000`–`E029`) surfaced in both CLI stderr and MCP `get_diagnostics`. (`67106f6`)
- **Platform & verification hardening.** Added AArch64 BTI (`hint #34`) landing pads and `BTI, PAC` GNU property note in `src/runtime/ctx_aarch64.S`, unwind lock/ABI verification (`tests/runtime/check_unwind_locks.sh`, wired into `llm-test`), and a sustained keep-alive HTTP + SQLite + panic-unwind soak harness (`tests/soak/run_soak.sh`). (`ac52f14`)

### Changed
- **OpenSSL 3 migration for `lib/tls` and `lib/crypto` (#26).** Replaced the C `mbedtls` components with pure-Rust OpenSSL 3 crates in `lib/llm-components` (`75f97a4`), and updated build/packaging docs accordingly.
- **Span propagation & zero-panic codegen.** Propagated per-expression source spans through HIR and converted internal codegen `expect`/`panic!` paths to structured `CompileError` returns. (`a1f3600`)
- **Bounded shutdown & frozen `.llmi` 1.0 ABI.** Added `llm_runtime_shutdown` bounded worker-pool drain + service carrier cancellation (`LLM_SHUTDOWN_TIMEOUT_MS`, default `5000` ms, `15932fc`), standardized `http_reply` / `io` / `db` runtime error signaling and froze `.llmi` ABI checks (`01b0c31`), and eliminated cold `rust.lock` contention in `llm-clang` and `tests/runtime/build_runtime.sh` (`11e054a`).
- **I/O & outbound HTTP keep-alive hardening.** Switched `llm_read` (`src/runtime/io.c`) from fixed 4 KiB `fgets` to dynamic `getline` (tested on 16 KiB lines under Valgrind), configured explicit `ureq` idle pool bounds (`32` total / `8` per host / `60s` max age) and `HEAD` body drain in `lib/fetch`, and added an HTTP/1.1 connection-reuse test. (`ac52f14`)

### Fixed
- **Empty-preserving `sp` and route param indexing.** Fixed `llm_split` (`sp`) to preserve empty delimited fields (`sp "a,,b" "," 1 == ""`) and simplified generated `rt` `:param` extraction. (`891ed8d`)

### Removed
- **Broken OpenCL prototype and dead C database stubs.** Removed unmaintained OpenCL compute prototype (tracked for SIMD/GPU hoisting in #27) and dead Redis/MongoDB C stubs (tracked for component drivers in #28). (`8c15219`)

## [0.7.0] - 2026-12-20

Minor release modularizing large compiler, MCP server, runtime, and component Rust modules for readability and unit-testability, adding positive and negative unit tests across all new submodules.

### Changed
- **Compiler & test suite modularization (Phase A).** Split HIR lowering (`src/compiler/hir/opencl.rs` and `src/compiler/hir/lower/{mod,env,expr,parallel}.rs`, `57b3fe4`), parser signature/router lowering (`src/compiler/parser/{signature,router}.rs`, `15fd154`), and codegen/test suites (`src/compiler/codegen/{loops,object,signature}.rs` and `tests/compiler/{common,core,types_shapes,ownership,soa_json,modules_ffi,parallel_trap}.rs`, `d59fd3d`).
- **MCP server modularization (Phase B).** Split `src/bin/mcp_server.rs` into `src/bin/mcp_server/{main,transport,includes,index,patch,tools}.rs` while preserving `--no-default-features` zero-LLVM builds (`85e1a91`).
- **Runtime & component crates modularization (Phase C).** Consolidated shared env/hex/percent-encoding helpers in `lib/llm-rt-sys/src/util.rs` and modularized `llm-rt-sys`, `llm-memory`, `llm-jose` (`83f2d39`), `lib/http` (`51f17cd`), `lib/db`, `lib/pg`, `lib/duckdb` (`663c6ac`), `lib/tasks` (`a426618`), and `lib/json`, `lib/store`, `lib/store_gcs` (`9ebfcba`) without altering C ABI FFI exports.

### Fixed
- **Non-Linux `wake_pipe` close-on-exec flag.** Fixed `libc::fcntl(wake_pipe[..], libc::FD_CLOEXEC)` calls in `lib/tasks/src/sys.rs` to pass `libc::F_SETFD, libc::FD_CLOEXEC`. (`a426618`)

### Added
- **Submodule positive and negative unit tests.** Added targeted unit tests covering HIR ownership/OpenCL rejection (`57b3fe4`), parser `.llmi` signatures and router template validation (`15fd154`), codegen signature filtering (`d59fd3d`), MCP stdio EOF flushing, ancestor `lib/` discovery, symbol indexing, and span splicing (`85e1a91`), and runtime/component framing, SQL rewriting, database bindings, task wait queues, money bounds, object store validation, and GCS URL signing errors (`83f2d39`–`9ebfcba`).

## [0.6.6] - 2026-12-20

Patch release overhauling the `llm-mcp` stdio server for deterministic EOF flushing, automatic component `lib/` resolution, span-spliced `.llm` patching, compact definition snippets, and leading `//` doc comment attachment.

### Fixed
- **Synchronous `llm-mcp` stdio transport (#24).** Replaced `mcp-sdk-rs`, `tokio`, and `async-trait` with a direct synchronous JSON-RPC 2.0 `BufRead` / flushed `BufWriter` loop (`serve_stdio`) so responses flush cleanly before immediate stdin EOF without dropped messages, task panics, or notification responses, returning `-32700` on invalid JSON. (`7e0124f`)
- **Component `lib/` auto-resolution and full diagnostics (#21).** Added `resolve_include_paths` (walking target, CWD, and executable ancestors for `lib/` plus `LLMLANG_LIB` and optional `include_paths`) across `analyze_codebase`, `get_diagnostics`, `patch_symbol`, and `-I` forwarding in `run_symbol_tests`, and wired `verify_module_with` into `get_diagnostics`. (`7e0124f`)

### Changed
- **Byte-span tracking and pre-validated span splicing (#22, #23).** Tracked UTF-8 token/body byte offsets (`TopLevelSpan` + `body_span`) in `Lexer` and `Parser` without altering `Expr`; updated `patch_symbol` to splice only target declaration/body spans (preserving unrelated code and comments), pre-validate via `Parser` + `verify_module_with` before writing, accept compact `.llm` syntax (`new_source`, `new_body_llm`, legacy `new_body_ast`), and support `create: true`. (`7e0124f`)
- **Compact `get_definition` output and `//` doc comments (#23, #25).** `get_definition` now returns `.llm` source snippets alongside line range, signature, fingerprint, calls, and attached contiguous leading `//` doc comments (`extract_leading_doc`), also surfaced in `search_symbols` while keeping `structural_search` fingerprints comment-invariant. (`7e0124f`)

## [0.6.5] - 2026-12-20

Patch release adding row-oriented JSON serialization (`jpo` / `jpa`), the `:json` raw-JSON field type, and raw multiline string literals (`"""..."""`).

### Added
- **Row-oriented JSON (`jpo` / `jpa`) and `:json` raw-JSON fields (#19).** Added `jpo inst idx` (`llm_pack_row`, returning a single row JSON object or `"null"` when empty/out-of-bounds), `jpa inst` (`llm_pack_rows`, returning a JSON array of objects or `"[]"`), `:json` typed shape/parameter fields spliced verbatim when valid JSON (degrading to `null` when `0`/unset/invalid), `ju` roundtrip preservation for `:json` values, literal `0` null sentinel support in `S` for refcounted fields, and removal of the 32-field cap in `lib/json`. (`d99a820`)
- **Raw multiline string literals (`"""..."""`) (#20).** Added verbatim triple-double-quoted strings with no backslash escaping, single leading newline strip, up to two trailing `"` before closing `"""`, accurate line tracking, `E000` on unterminated literals, and full compile-time `:name` SQL rewriting (`E025`). (`d99a820`)

### Changed
- **Lexer-backed component scanner.** Updated `imported_modules` and `implied_components` in `src/components.rs` to tokenize via `Lexer` so raw multiline strings never trigger false imports or implied components. (`d99a820`)

## [0.6.4] - 2026-12-20

Patch release replacing runtime pointer-vs-integer heuristics with mandatory static types, typed ownership HIR lowering, unified refcounted SoA headers with schema-driven drops, lock-free direct-header refcounting, and aligned documentation.

### Changed
- **Mandatory static types, typed `ctx_*`, and real I/O handles.** Required explicit types across shape fields, function parameters, return types, and `.llmi` signatures (`E022`/`E024`, retiring `W002`); split HTTP `ctx` into `ctx_{int,str,bytes,handle}` / `set_ctx_*` and added `reply_bytes`; exposed immortal `I io stdin`/`stdout`/`stderr` handles and rejected raw file descriptors `0`/`1`/`2` with `E024`. (`1cfadd0`)
- **Typed ownership HIR lowering.** Added `src/compiler/hir/{mod,lower}.rs` to resolve types and ownership (`Scalar`, `Owned`, `Borrowed`) once and emit explicit `Dup`/`Drop` and unwind cleanup ops, removing AST-level ownership heuristics (`maybe_drop_val`, `is_owned_ptr`, etc.). (`1224df8`)
- **Unified SoA headers and direct-header refcounting.** Replaced `llm_alloc`/`llm_drop_soa`/`ADOPTED`/`db_param_kind` with unified refcounted `RT_TYPE_SOA` headers (`LlmSoaPrefix` + trailing `SOA_COL_*` column-type tags for schema-driven drops), and replaced `LiveRegistry`/`G_STATIC_STRS`/`__llm_register_strs` with lock-free direct-header atomic refcounting and `LLM_RT_IMMORTAL` compiler static string headers. (`1714ab5`)
- **Documentation & spec alignment.** Updated `LLM_SPEC.md`, `USER_GUIDE.md`, `README.md`, `DESIGN.md`, `DIAGNOSTICS.md`, `RT_SPEC.md`, `DB_CONNECTORS_GUIDE.md`, `COMPONENTS_GUIDE.md`, `SPEC-db-helpers.md`, `SPEC-guards.md`, `MCP_GUIDE.md`, and `COMPONENTS_CAPABILITY_MAP.md` to match current language, ownership, and runtime rules. (`a549b12`)

### Fixed
- **`store get_file` & `srv 3` HIR types.** Fixed `lib/store/store.llmi` `get_file` return type from `str` to `handle` (matching `store_get_file` returning a spool handle) and fixed `srv 3` lowering in `src/compiler/hir/lower.rs` from `Handle` to `Str` (matching `llm_http_server`). (`a549b12`)

## [0.6.3] - 2026-12-18

Patch release fixing use-after-free bugs when non-owned or borrowed values flow into owned parameters or containers, making `http ctx` return an owned reference, and stripping DWARF debug info from prebuilt runtime archives.

### Fixed
- **Missing `llm_dup` for non-owned values passed to owned sinks (#18).** Codegen now emits `llm_dup` whenever a non-owned value that may be a runtime pointer (borrows, shape cells `G` directly or via locals, moves of non-owned locals, and non-`owned` FFI returns) flows into a releasing user-function parameter (`:str`, `:bytes`, `:handle`, or releasing untyped parameter), a shape cell store `S`, or an owned `Let`/`Trap`/function return, while skipping provably scalar expressions (`is_known_non_ptr`); also aligned `Expr::Set` in `returns_ptr_with_stack`, added `maybe_drop_val` cleanup in `BinaryOp`, `If` conditions, and scalar-operand ops so owned temporaries in expressions like `? = @2 ctx $ req "k" 0` cannot leak. (`e9e5350`)

### Changed
- **Owned `http ctx` return semantics.** `http_ctx` now acquires a reference via `rt::dup_value` and is declared `: ctx 2 owned`, preventing use-after-free across `set_ctx` overwrites or after `reply > req`. (`e9e5350`)
- **Smaller prebuilt runtime archives.** `scripts/package-release.sh` strips DWARF debug sections (`strip -S` / `strip --strip-debug` + `ranlib`) from bundled `.a` archives while preserving `.symtab` and `.eh_frame`. (`255cdd9`)

## [0.6.2] - 2026-12-18

Release tarballs now ship prebuilt runtime and component archives so users can unpack and link immediately with a host C linker (`clang`/`cc`/`gcc`), without Rust/Cargo or compiling runtime C sources.

### Added
- **Prebuilt runtime & component release bundles.** `scripts/package-release.sh` packages `llmlang`, `llm-mcp`, and `llm-clang` alongside prebuilt `runtime/` archives (`libllm_rt.a`, all-16-features `libllm_components.a`, `components/lib{crypto,tls}.a`, core-only `native-libs`, `manifest.txt`) and `lib/` interfaces/manifests (`component.toml`, `*.llmi`, `jwt.llm`, `otel.llm`, `fetch_libduckdb.sh`), verified end-to-end on all 4 platforms via `tests/test_prebuilt_dist.sh` (read-only install, symlinked binaries, zero `cargo`/`rustc` on `PATH`) while preserving strict opt-in shared-library closures. (`430ceec`)
- **Opt-in self-hosted macOS ARM64 runner routing.** Added `vars.MACOS_RUNNER` and `workflow_dispatch` overrides (`macos_runner`, plus `tag` and `macos_only` in `.github/workflows/release.yml`), defaulting to `macos-latest` and gating `["self-hosted", "macOS", "ARM64"]` strictly on `github.actor == 'paulprogrammer'`. (`da13ce3`)

### Changed
- **Standalone `llm-clang` & DuckDB fetcher.** Added portable symlink resolution, sibling binary/runtime discovery (`LLM_BIN`, `LLM_RUNTIME_DIR`, `LLM_CC`), automatic `-I <install>/lib`, temp-dir `init.o` generation so binary installs stay read-only, headerless `pkg-config --libs` resolution, direct `libllm_rt.a` path linking (avoiding `-L runtime/` shadowing system OpenSSL `-lcrypto`), clean `--sanitize` source-checkout guard, and XDG fallback in `lib/duckdb/fetch_libduckdb.sh`. (`430ceec`)

## [0.6.1] - 2026-12-18

Patch release fixing cross-platform release builds (Linux `arm64`, Alpine `musl`, and `macOS`), hardening task-runtime memory retention under idle keep-alive load, and parallelizing the test suite.

### Fixed
- **Task runtime timer & frame memory.** Replaced the `BinaryHeap` + lazy-prune timer queue in `lib/tasks` with a `BTreeMap` keyed by `(deadline, id)` for immediate `O(log N)` timer removal on wake/exit (preventing parked tasks behind idle keep-alive sockets from retaining `LlmTask` structs under burst load), and changed `OtelStack` to lazy `Vec<OtelFrame>` allocation, shrinking `LlmTask` ~26x. (`1618868`)
- **Linux `arm64` target-selection test.** Selected a genuine cross target (`x86_64-unknown-linux-gnu`) in `test_cpu_selection` on `aarch64` hosts. (`1dc4015`)
- **Alpine `musl` runtime, DuckDB, timing & PostgreSQL.** Used `libc::getrandom` on Linux in `lib/llm-rt-sys` and `libc::time_t` in `lib/tasks` (`1dc4015`); added musl SHA-256 targets (`linux-amd64-musl`, `linux-arm64-musl`) and `.asset` cache tagging to `lib/duckdb/fetch_libduckdb.sh`, bypassed BusyBox `timeout` and added a `python3` fallback in `tests/lib/timing.sh`, and enabled local PostgreSQL fallback (with root-to-`postgres` privilege drop) in `tests/integration/test_pg.py` (`04f1468`).
- **`macOS` test & runner portability.** Handled loopback `BrokenPipeError`/`ConnectionResetError` on early 413 responses in `Server.raw` (`1dc4015`), guarded empty array expansions under bash 3.2 `set -u` in `tests/lib/timing.sh`, replaced `curl --retry-delay 0.2` with a portable `curl_retry()` loop (`d0e5791`), and supported `docker` alongside `podman` in `test_pg.py` (`1618868`).
- **Panic-unwind C test race.** Scoped the `OWNED request` block before `mark_done()` in `tests/runtime/panic_unwind_test.c`. (`16deab2`)

### Changed
- **Parallel test suite & CI coverage.** Added a portable bash 3.2+ worker pool in `tests/lib/timing.sh` and parallelized `./llm-test`, `run_integration.sh`, `run_link_tests.sh`, and `run_c_tests.sh` with concurrency-safe locking in `llm-clang` (`1dc4015`), and added `Linux (arm64)` and `Alpine musl (x86_64)` jobs to `.github/workflows/ci.yml` (`1618868`, `04f1468`).

## [0.6.0] - 2026-12-18

This release turns llmlang from a single-binary language with a monolithic C runtime into a Rust-first core plus opt-in component libraries, adds strict typing across shapes, parameters, return values, `f64` FFI, and `money`, and hardens memory safety (exact value tracking, panic unwinding, and an 863 → 200 `unsafe` reduction). Programs written for v0.5.0 keep compiling; behavior changes are listed under Changed.

### Added

**Runtime and component model**
- **Component ABI.** `lib/<name>/component.toml` manifests resolved by `llmlang components` and linked only when used; a runtime type registry behind `llm_drop`; `.llmi` `owned`/`@ffi` annotations extended to record each parameter's and result's type and ownership (`&` borrowed, `owned`, `-> type`). (`9731fa4`, `1a0c1cf`, `f24265d`)
- **Rust components.** All core runtime crates and Rust components build into one combined staticlib (`lib/llm-components`) to avoid duplicate `std` symbols, with `llm-rt-sys` bindings to minimal C/assembly platform shims. (`ce9823d`)
- **Tasks.** Stackful coroutine task runtime with a per-carrier `epoll`/`kqueue` reactor; every accepted HTTP connection runs on its own lightweight task, and outbound HTTP and PostgreSQL I/O run over nonblocking `TaskTcpStream` sockets on the reactor, so slow upstreams park a task instead of a thread. (`9731fa4`, `0b64993`, `1d51476`)
- **Bytes.** A length-prefixed, binary-safe `Bytes` type with `find`/`rfind`. (`9731fa4`, `b8e7af7`)
- **HTTP server.** Strict RFC 9112 HTTP/1.1 parser, keep-alive, lazy and chunked request bodies, configurable body and header limits (10 MiB default body), timeouts, connection-cap backpressure, panic containment (a panicking handler answers 500 and the server keeps running), and `SIGTERM` drain. (`0b64993`, `0e23396`)
- **Context switch in assembly.** `src/runtime/ctx_x86_64.S`, `ctx_aarch64.S`, and `ctx_riscv64.S` with CFI; each task starts in `llm_task_entry`, giving unwinders and debuggers a clean stack bottom. A `ucontext` fallback covers other architectures on glibc and macOS. (`d568bc0`, `dd26ddf`)

**Components**
- **pg.** Pure-Rust async PostgreSQL v3 driver (`postgres-protocol` + SCRAM-SHA-256 + OpenSSL 3 TLS on the task reactor — zero `libpq` dependency): per-URL pool (`PG_POOL_SIZE` is the database concurrency limit), acquire timeout with 503, idle-connection liveness checks, server statement timeout, pinned transactions (`I pg begin/commit/rollback`, rollback on drop), `?` placeholders rewritten to `$n`, verify-full TLS. (`136eff7`, `80fa86e`)
- **jose.** ES256 IAP and RS256/ES256 OIDC token verification with a single-flight JWKS cache, plus RS256 signing, directly over OpenSSL 3 EVP (`josekit` removed), FIPS-capable. `lib/jwt` is now a deprecated wrapper over it. (`ce9823d`, `e3f2807`, `e8cd814`, `9988d00`)
- **spool and multipart.** Streaming RFC 7578 parser pulling from the request body; file parts go to private `0600` files under a verified `0700` `LLM_SPOOL_DIR`, deleted on drop unless moved out. (`7a43dd8`, `da0840a`)
- **store and store_gcs.** Object storage by URL (`file://`, `gs://`, or a service binding) with CRC32C; atomic, root-confined file backend; GCS JSON API with ADC credentials, retries, resumable uploads, and V4 signed URLs. Read side: generations with 412 on change, suffix ranges (`get_tail`), and a streaming reader that pins a generation. (`e07d8eb`, `b3499be`, `da0840a`)
- **duckdb.** In-process analytics driver over the DuckDB C API, with pinned SHA-256 fetch script (`lib/duckdb/fetch_libduckdb.sh`). (`99ad568`, `e60188e`)
- **Database driver v2.** Exact text for REAL and NUMERIC, `Bytes` for BLOBs, an immortal SQL NULL sentinel, and HTTP-style error codes (409 constraint, 503 busy, 400 bad SQL) in a per-task last error. (`61589de`, `39f0758`)
- **fetch, tls, crypto, sqlite.** Outbound HTTP (`fetch`, pure Rust `ureq` + OpenSSL 3 — zero `libcurl`), TLS (`mbedtls`), crypto/CMS (`mbedtls`), and SQLite (`rusqlite`) moved out of the core into opt-in components. A `pg`-only server's shared-library closure dropped from 40 libraries (24.1 MB) to **7 libraries (10.6 MiB)**. (`046e45e`, `c830291`, `80fa86e`, `69b4a5f`)

**Language**
- **Typed shape fields, parameters (`handle`), and return types.** Typed shape fields (`# Pay ref:str cents:money`), typed function parameters (`: late_fee b:Bill days:int`, including `handle` for managed component/runtime handles), and declared & fixpoint-inferred return types (`: late_fee:money b:Bill days:int`, `.llmi` `-> type`). The declared type decides ownership; mismatches fail with E024; untyped parameters emit `W002` warnings. (`b5d95c1`, `f3c5adb`, `f24265d`)
- **True `f64` FFI and `money` ↔ `f64` conversions.** Codegen and `.llmi` interfaces support IEEE 754 `double` parameters and return values across FFI and user functions (`I json get_float` returns a real `f64`, `str` formats `f64` via `llm_ftoa`, `?`/`map`/`^` preserve `f64`). `I num` adds `float`, `money`, `to_money` (`f64 -> money`, half away from zero, rejecting NaN/Inf/overflow with 400), and `to_float` (`money -> f64`), while `%+`/`%-`/`%*`/`%/`/`% str` reject raw `f64` (E024). (`f24265d`)
- **Named query parameters** (`:name` in SQL bound by field name) and typed `jp`/`ju` (exact decimals, booleans, base64 bytes, 400 naming the bad field). (`45a6471`)
- **Route guards, RFC 9457 denials, and request/connection context.** `M "guard" "name"` / `"name:arg"` stacks composable checks before handlers; default `guard_deny` replies with RFC 9457 `application/problem+json`, overridable per handler via `M "deny" "fn"` or globally via `I http set_guard_deny`; `http set_ctx` / `http ctx` carry request-scoped values plus lazy read-only connection metadata (`conn.peer_ip`, `conn.peer_port`, `conn.local_port`, `conn.protocol`, `conn.scheme`, `conn.tls`). Design: `SPEC-guards.md`. (`70c67ed`, `3cdf7a9`)
- **Row helpers and joins.** `db insert`, `db get`, and `jn` (in-memory inner hash join). Raw SQL stays the escape hatch. Design: `SPEC-db-helpers.md`. (`6748e8f`)

**Compiler and tooling**
- **LLVM backends as Cargo features.** `target-x86` and `target-aarch64` by default (compiler binary 121.3 MB down to 54.7 MB; macOS builds `target-aarch64` only), `target-riscv` on request; `--target <triple>` emits objects for any built-in 64-bit backend (E021 otherwise). (`6218e5b`)
- **`--cpu`** (or `LLM_CPU`) selects the CPU baseline. Defaults to `x86-64-v3` on `x86_64` (datacenter AVX2/FMA/BMI2 baseline, avoiding AVX-512 SIGILL on servers without AVX-512) and `generic` on `aarch64`/`riscv64`; pass `--cpu native` to tune for the build machine, or `--cpu x86-64-v2` for pre-Haswell hardware. (`cbd7c81`, `f24265d`)
- **`--debug-router`** (or `LLM_DEBUG_ROUTER=1`) gates HTTP router dispatcher stdout tracing (`raw_path:`, `path:`, `method:`), removing unconditional stdout noise and per-request overhead from release routers.
- **llm-mcp without the code generator.** Builds with `--no-default-features` (no LLVM at all; 55 MB down to ~1 MB), now packaged directly in release tarballs. (`38363e9`)
- **Test suite & CI.** Sanitizer builds (ASan, LeakSanitizer, UBSan) of every test program; per-item time ceilings with per-stage reporting (`LLM_TEST_TIME_SCALE`, CI/release use 3); macOS local Homebrew Postgres testing; all six HTTP server scripts; scripted FIPS-capable check; end-to-end accounts-payable intake; `tests/runtime/run_cross_arch.sh` for aarch64 and riscv64 under qemu. (`aa40c92`, `8b76cb4`, `96fa3c8`, `9988d00`, `d141c51`, `d568bc0`, `dd26ddf`)

### Changed
- **Rust-first runtime and exact value tracking.** Ported components and core runtime modules into `lib/llm-components` (`bytes`, `join`, `spool`, `store`, `sqlite`, `fetch`, `pg`, `duckdb`, `json` over `serde_json` replacing `cJSON`, `db`, `memory`, `http` with a strict RFC 9112 parser replacing `picohttpparser`, and `tasks` + OTel), leaving only tiny C/assembly platform shims (`ctx.*`, `io.c`, `errors.c`, `threads.c`, `strings.c`, `time.c`, `num.c`, `file.c`) and mbedTLS/OpenCL/mock drivers in C. `llm-memory` tracks live managed allocations in a sharded registry and registers compiler string constants via `@llvm.global_ctors`, removing `process_vm_readv`/`mach_vm_read_overwrite` memory probes and pointer-floor guessing. (`da0840a`, `e60188e`, `4a2ac11`, `416a308`, `8d1cc14`, `0e23396`, `1d51476`)
- **Panics release memory.** A panic now unwinds to the nearest trap, and every skipped frame releases what it owned: locals, parameters, and temporaries of the expression being evaluated. Previously panics longjmp'd past those frames and leaked them (about 66 bytes per panicking HTTP request). Linked binaries grow 0 to 4.4 % (median 0.5 %) for unwind tables. Design: `SPEC-panic-unwinding.md`. (`2b6884c`, `1188b1e`)
- **`sp` splits on a literal delimiter.** `", "` is one two-character delimiter, no longer "either character". Empty fields are still skipped. (`c1e78cd`, `af6c7db`)
- **Shape storage starts zeroed.** Unset fields read as 0 instead of leftover heap contents. (`74a260c`)
- **Managed handles are told apart by address** (at or above 2^32, binaries link as PIE) instead of the "integer above 1000" guess; the pointer floor derives from `RLIMIT_NOFILE`. (`9731fa4`, `0b64993`)
- **Every function is verified**, including ones never called; their errors used to surface only once something called them. (`658c4ca`)
- **One name imported from two modules is an error** (E028); it used to override silently. (`6748e8f`)
- **The runtime rebuilds when its compile flags change**; `LLM_RT_CFLAGS` adds flags of your own. (`d568bc0`)

### Fixed

**Memory ownership**
- Values passed to user functions are freed exactly once (16,200 bytes leaked per 200 rounds in the regression test, plus 217 valgrind errors). (`386d2c6`)
- Shape instances own the strings `S` stores in them; values stored with `S` are no longer freed out from under the instance. (`1328d3a`, `c109fd9`)
- Returning an instance parameter no longer hands out a second owner (a possible double free). (`c32ce7f`)
- Query result sets own and free their cells. (`6a8dbe2`)
- JSON child values keep their tree alive. (`f09c120`)
- `sl` frees a fresh string operand. (`22264b9`)
- The HTTP server releases its listener and panicked requests. (`fc5718a`)
- The type registry copies type names. (`ecaa99f`)
- Runtime object payloads are 16-byte aligned (UBSan finding). (`f544bea`)
- Tasks stay alive while timer entries reference them. (`4a325bd`)

**Correctness**
- `-1` lexes as a negative literal; previously `? = $ n -1` compiled to an object with no functions and no error. Definitions inside a body are rejected. (`500c44d`)
- `ju` keeps strings and booleans in untyped fields (strings used to become 0). (`06bb531`)
- Shapes are inferred through function returns; ambiguous fields are rejected (E020). (`9abee1a`)
- Pointer parameters are inferred from call sites; parameters passed as db rows are shape instances. (`6378a34`, `bd34d9c`)
- Functions called only inside `sc` chains are kept. (`822eff8`)
- A parallel work item that panics while a joiner runs it completes its handle; other joiners used to hang forever. (`2b6884c`)
- Panic unwinding on RISC-V: traps anchor on the trap frame, so nested traps no longer crash. (`3ecd868`)
- On aarch64, a backtrace from inside a task no longer loops (the old entry frame pointed its return address at itself). (`d568bc0`)
- `Cargo.lock` had merge-conflict markers committed by a dependency merge; `main` did not build. (`8b33816`, `184db95`)
- `Trap` (`^`) and auto-parallel tasks now preserve moved-variable slots when constructing inner `task_stack`s, preventing De Bruijn index shifts across moved bindings. (`f24265d`)
- `llm_money_format` now emits a leading `-` for negative sub-dollar amounts (e.g. `-0.5000` instead of `0.5000`). (`f24265d`)

**Hardening (maturity review & `unsafe` soundness audit)**
- Reduced Rust `unsafe` blocks across the workspace from **863 → 200** with **0 `static mut`**, encapsulating FFI boundaries with RAII wrappers (`HandleType<T>`, `SoaView`, `SoaBuilder`, safe `DbDriver`/`StoreBackend` traits, safe arg decoders) and fixing `&mut` aliasing UB in `lib/http`, scoped refcount pinning in `lib/json`, OOM handling in `lib/db`, and sound boolean reads in `lib/duckdb`. (`0974e71`, `69a9c6c`, `57a9dea`, `d1adcaa`, `21bc1be`, `f82d1da`, `2b98e89`, `39f0758`, `c830291`, `80fa86e`, `ac12372`, `ed001f1`, `75222b0`)
- HTTP writes loop until complete; transient TLS EAGAIN no longer drops a request; allocations are checked and requests capped at 16 MiB. (`c1e78cd`, `af6c7db`)
- The panic message is per thread (no process-global `setenv`); OpenCL initialization race, join poll cadence and OTEL span-ID collisions fixed. (`c1e78cd`, `46ae7b5`, `22345f7`)
- Shared SoA codegen helpers, collision-safe string interning, and dead code removed. (`b3953a1`, `1f2905a`, `70ba6ee`, `a4c2f1a`, `5a60cd0`, `0fcfab8`)

### Documentation
- Full v0.6.0 documentation sweep across `README.md`, `SETUP.md`, `DESIGN.md`, `USER_GUIDE.md`, `LLM_SPEC.md`, `RT_SPEC.md`, `DIAGNOSTICS.md`, `COMPONENTS_GUIDE.md`, `DB_CONNECTORS_GUIDE.md`, `COMPONENTS_CAPABILITY_MAP.md`, `MCP_GUIDE.md`, `RELEASE_GUIDE.md`, `LLMLANG_OBSERVATIONS.md`, and specs.
- `SPEC-guards.md`, `SPEC-db-helpers.md`, `SPEC-panic-unwinding.md`, `SPEC-gpu-compute.md`. (`70c67ed`, `6748e8f`, `d2b6495`, `60747dd`)
