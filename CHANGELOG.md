# Changelog

All notable changes to llmlang. Versions follow [SemVer](https://semver.org/) (see `RELEASE_GUIDE.md`); entries are grouped by kind, newest release first. Commit hashes point at the change itself.

## Unreleased (since v0.5.0)

This cycle turned llmlang from a single-binary language with a C runtime bolted to every program into a core plus opt-in component libraries, and spent most of its remaining effort on memory ownership: who frees what, and what happens when a panic skips frames. Programs written for v0.5.0 keep compiling; the behavior changes are listed under Changed.

### Added

**Runtime and component model**
- **Component ABI.** `lib/<name>/component.toml` manifests resolved by `llmlang components` and linked only when used; a runtime type registry behind `llm_drop`; `.llmi` `owned`/`@ffi` annotations, later extended to record each parameter's and result's ownership (`&` borrowed, `owned`). (`9731fa4`, `1a0c1cf`)
- **Rust components.** All Rust components build into one combined staticlib (`lib/llm-components`) to avoid duplicate std symbols, with `llm-rt-sys` bindings back into the C runtime. New runtime code is Rust unless a C dependency forces otherwise. (`ce9823d`)
- **Tasks.** Coroutine task runtime with a per-carrier reactor; every accepted HTTP connection runs on its own lightweight task, and outbound HTTP uses libcurl's multi-socket API on the reactor, so a slow upstream parks a task instead of a thread. (`9731fa4`, `0b64993`)
- **Bytes.** A length-prefixed, binary-safe `Bytes` type with `find`/`rfind`. (`9731fa4`, `b8e7af7`)
- **HTTP server.** Keep-alive, lazy and chunked request bodies, configurable body and header limits (10 MB default body), timeouts, connection-cap backpressure, panic containment (a panicking handler answers 500 and the server keeps running) and SIGTERM drain. (`0b64993`)
- **Context switch in assembly.** `src/runtime/ctx_x86_64.S`, `ctx_aarch64.S` and a new `ctx_riscv64.S`, with CFI; each task starts in `llm_task_entry`, which gives unwinders and debuggers a clean stack bottom. A `ucontext` fallback covers other architectures on glibc and macOS. (`d568bc0`)

**Components**
- **pg.** PostgreSQL over libpq's async API on the task reactor: per-URL pool (`PG_POOL_SIZE` is the database concurrency limit), acquire timeout with 503, idle-connection liveness checks, server statement timeout, pinned transactions (`I pg begin/commit/rollback`, rollback on drop), `?` placeholders rewritten to `$n`, verify-full TLS. (`136eff7`)
- **jose.** ES256 IAP and RS256/ES256 OIDC token verification with a single-flight JWKS cache, plus RS256 signing, on OpenSSL directly (josekit removed), FIPS-capable. `lib/jwt` is now a deprecated wrapper over it. (`ce9823d`, `e3f2807`, `e8cd814`, `9988d00`)
- **spool and multipart.** Streaming RFC 7578 parser pulling from the request body; file parts go to private 0600 files under a verified 0700 `LLM_SPOOL_DIR`, deleted on drop unless moved out. (`7a43dd8`)
- **store and store_gcs.** Object storage by URL (`file://`, `gs://`, or a service binding) with CRC32C; atomic, root-confined file backend; GCS JSON API with ADC credentials, retries, resumable uploads and V4 signed URLs. Read side: generations with 412 on change, suffix ranges (`get_tail`), and a streaming reader that pins a generation. (`e07d8eb`, `b3499be`)
- **duckdb.** In-process analytics driver. (`99ad568`)
- **Database driver v2.** Exact text for REAL and NUMERIC, Bytes for BLOBs, an immortal SQL NULL sentinel, and HTTP-style error codes (409 constraint, 503 busy, 400 bad SQL) in a per-task last error. (`61589de`)
- **fetch, tls, crypto, sqlite.** The HTTP client, TLS, crypto/CMS and SQLite moved out of the core into opt-in components. A pg-only server's shared-library closure dropped from 40 libraries (24.1 MB) to 21 (14.8 MB). (`046e45e`)

**Language**
- **Typed shape fields** (`# Pay ref:str cents:money`), **typed function parameters** (`: late_fee b:Bill days:int`, including `handle` for managed component/runtime handles), and **declared & inferred return types** (`: late_fee:money b:Bill days:int`, `.llmi` `-> type`). The declared type decides ownership; mixing types across call sites or returning the wrong type is a compile error (E024); untyped parameters emit `W002` warnings. (`b5d95c1`, `f3c5adb`)
- **True `f64` FFI and `money` ↔ `f64` conversions.** Codegen and `.llmi` interfaces now support IEEE 754 `double` parameters and return values across FFI and user functions (`I json get_float` returns a real `f64`, `str` formats `f64` via `llm_ftoa`, `?`/`map`/`^` preserve `f64`). `I num` adds `float`, `money`, `to_money` (`f64 -> money`, half away from zero, rejecting NaN/Inf/overflow with 400), and `to_float` (`money -> f64`), while `%+`/`%-`/`%*`/`%/`/`% str` reject raw `f64` (E024). Documented in `USER_GUIDE.md` and `LLM_SPEC.md`.
- **Named query parameters** (`:name` in SQL bound by field name) and typed `jp`/`ju` (exact decimals, booleans, base64 bytes, 400 naming the bad field). (`45a6471`)
- **Route guards and request context.** `M "guard" "name"` runs checks before a handler, stacking in order; `http set_ctx` / `http ctx` carry what guards learn. Design and assumptions: `SPEC-guards.md`. (`70c67ed`)
- **Row helpers and joins.** `db insert`, `db get`, and `jn` (in-memory inner hash join). Raw SQL stays the escape hatch. Design and assumptions: `SPEC-db-helpers.md`. (`6748e8f`)

**Compiler and tooling**
- **LLVM backends as Cargo features.** x86 and aarch64 by default (compiler binary 121.3 MB down to 54.7 MB), riscv on request; `--target <triple>` emits objects for any built-in 64-bit backend (E021 otherwise). (`6218e5b`)
- **`--cpu`** (or `LLM_CPU`) selects the CPU baseline. Defaults to `x86-64-v3` on x86_64 (datacenter AVX2/FMA/BMI2 baseline, avoiding AVX-512 SIGILL on servers without AVX-512) and `generic` on aarch64/riscv64; pass `--cpu native` to tune for the build machine, or `--cpu x86-64-v2` for pre-Haswell hardware. (`cbd7c81`)
- **llm-mcp without the code generator.** Builds with no LLVM at all; 55 MB down to 935 KB. (`38363e9`)
- **Test suite.** Sanitizer builds (ASan, LeakSanitizer, UBSan) of every test program; per-item time limits set at 2 to 3 times the measured duration, with per-stage elapsed time (`LLM_TEST_TIME_SCALE`, CI uses 3); the six HTTP server scripts now run; a scripted FIPS-capable check; end-to-end accounts-payable intake; `tests/runtime/run_cross_arch.sh` for aarch64 and riscv64 under qemu. (`aa40c92`, `8b76cb4`, `96fa3c8`, `9988d00`, `d141c51`, `d568bc0`)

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

**Hardening (maturity review findings)**
- HTTP writes loop until complete; transient TLS EAGAIN no longer drops a request; allocations are checked and requests capped at 16 MiB. (`c1e78cd`, `af6c7db`)
- The panic message is per thread (no process-global `setenv`); OpenCL initialization race, join poll cadence and OTEL span-ID collisions fixed. (`c1e78cd`, `46ae7b5`, `22345f7`)
- Shared curl request routine, shared SoA codegen helpers, collision-safe string interning, dead code removed. (`b3953a1`, `1f2905a`, `70ba6ee`, `a4c2f1a`, `5a60cd0`, `0fcfab8`)

### Documentation
- `COMPONENTS_CAPABILITY_MAP.md`, `COMPONENTS_GUIDE.md`: the component model, decisions and measured sizes. (`a4924e5`, `517369d`, `6fcedaa`)
- `SPEC-guards.md`, `SPEC-db-helpers.md`, `SPEC-panic-unwinding.md`, `SPEC-gpu-compute.md`. (`70c67ed`, `6748e8f`, `d2b6495`, `60747dd`)
