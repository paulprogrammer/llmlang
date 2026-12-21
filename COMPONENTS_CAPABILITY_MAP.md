# Capability Map: Component Libraries

**Status**: Implemented (v0.6.0; subsequently migrated to Rust-first runtime) · **Date**: 2026-12-15 (updated 2026-12-18) · **Baseline**: v0.5.0 → v0.6.0

> **v0.6.0–v0.8.0 Evolution Note:** Every module in this map shipped in v0.6.0, and the core runtime plus components (`bytes`, `join`, `json`, `db`, `memory`, `http`, `tasks`, `spool`, `store`, `sqlite`, `fetch`, `pg`, `duckdb`, and in v0.8.0 `tls` and `crypto`) are now implemented in Rust inside `lib/llm-components`. Notably, **`libcurl`, `libpq`, and `mbedtls` were completely removed**: `fetch` uses pure-Rust `ureq` + OpenSSL 3 over `TaskTcpStream` with per-carrier keep-alive connection pooling, `pg` uses pure-Rust `postgres-protocol` + OpenSSL 3 on the task reactor, and `tls`/`crypto` use OpenSSL 3 directly. Implied component discovery is manifest-driven (`component.toml` `implies_drivers`, `implies_prefixes`, `implies_imports`), `jose` calls OpenSSL 3 EVP directly, `json` uses `serde_json` (including `jpo`/`jpa` and `:json`), `http` uses a strict RFC 9112 Rust parser, exact-word keyword lexing lets multi-character identifiers begin with `N G S M X L I R`, and panics unwind cleanly via `_Unwind_ForcedUnwind` (see [SPEC-panic-unwinding.md](./SPEC-panic-unwinding.md)). The sections below preserve the original design record alongside current status.

## Problem

Production services built on llmlang need four capabilities that do not exist today: a PostgreSQL driver with FIPS-capable TLS, JWT verification for Google IAP (ES256) and generic OIDC issuers (RS256) via JWKS, streaming multipart uploads, and object storage with a Google Cloud Storage backend.

These ship as component libraries under `lib/`, linked only into programs that import them. They are not language features. The blocker is that llmlang has no component mechanism: FFI ownership is a hardcoded name list in the compiler (`codegen/mod.rs:105`, `analysis/mod.rs:38`), `llm_drop` is a closed switch over a fixed type enum (`memory.c:40`), and `llm-clang` force-links one runtime archive with a fixed `-l` list into every binary.

The HTTP server has a second, more basic problem. `rt` expands to an accept-then-handle loop (`RT_SPEC.md` §2.1), and `llm_http_server_accept` reads the entire request before returning. One connection is served at a time: a slow client, a slow database query, or a JWKS fetch stalls every other request. Connections must be handled by lightweight, nonblocking tasks.

Core enablers come first; everything else is a component. SMTP/IMAP and OpenAPI 3.1 are out of scope for this initiative.

## Decisions Recorded

| Topic | Decision |
|---|---|
| FIPS | FIPS-capable only. Components that do crypto use OpenSSL 3 (EVP APIs) and must run correctly with the FIPS provider enabled. No validated-module packaging. Core mbedtls (HTTPS server, `crypto.c`) stays for now. |
| JWT algorithms | ES256 and RS256. Others rejected. |
| Storage | One abstract object storage interface with pluggable backends. Two backends: local filesystem and GCS. |
| Upload size | 10 MB default request body limit, configurable. Uploads spool to a local directory before the application sees them. |
| Location | In-repo, one directory per component under `lib/`. |
| Concurrency | Each connection runs in its own lightweight task (stackful coroutine) on a nonblocking reactor. The initial target has low upload traffic, but serial request handling is not acceptable at any traffic level. |
| Implementation language | `jose`, `multipart` and `store-gcs` are written in Rust behind the same `@ffi` / `.llmi` component interface. Core (tasks, bytes, HTTP server, type registry), `pg` glue, `spool` and `store` stay in C. See "Rust Components" below. |

## Concurrency Model

### Options considered

| Option | Pros | Cons |
|---|---|---|
| Prefork worker processes (`SO_REUSEPORT`) | Crash isolation; current thread-locals stay correct; cheapest to build | Per-process DB pools and JWKS caches; each process is still serial inside |
| Bounded pool of OS threads, blocking I/O | Every FFI call works unchanged; medium effort | ~8 MB stack reservation and a kernel thread per in-flight connection; a slow client pins a whole thread |
| Stackful coroutines on per-carrier reactors (chosen) | Thousands of cheap tasks; handlers stay plain synchronous llmlang; slow clients cost a parked task | Blocking FFI must be offloaded; thread-local runtime state must move per task; context switching per architecture |
| Stackless (compiler-generated state machines) | Smallest per-task footprint | Needs async coloring in the language; rewrites codegen. Rejected. |

### Chosen design

- **Carriers.** N carrier threads (default: CPU count, configurable), each with its own reactor (epoll on Linux, kqueue on macOS) and run queue. Tasks are pinned to the carrier that created them; there is no work stealing in v1. Pinning keeps `__thread` addresses valid across yields, so compiler-cached TLS pointers cannot go stale.
- **Accept.** One listening socket and one acceptor task on carrier 0, which spawns each connection task round-robin across carriers. `SO_REUSEPORT` per carrier was dropped during implementation: it lets a second process (a stale deploy, a misconfigured sidecar) silently bind the same port and take a share of traffic, and the accept path is nowhere near being the bottleneck at the target load.
- **Stacks.** `mmap`ed with a guard page, lazily committed. The default reservation matches the pool thread stack, because llmlang code recurses heavily (`_rt_loop_X` and user loops are recursive). Under `vm.overcommit_memory=2` large reservations fail, so the reservation is configurable and failure to spawn a task refuses the connection.
- **Context switch.** A few dozen lines of in-tree assembly for x86_64 (saving MXCSR and the x87 control word) and aarch64. minicoro was the candidate, but its general API (resumable from any thread, built-in stack allocation) was more than the pinned-task model needs. `ucontext` is rejected: deprecated on macOS and it makes a signal-mask syscall on every switch.
- **Per-task state.** The trap stack (`llm_trap_stack`), the OTel span context (`current_trace_id`, `current_span_id`, `context_stack`) and the JSON root table are thread-local today. Trap and OTel state are saved and restored on every switch. The JSON root side table is removed outright in favor of a header discriminator, which also fixes maturity #5.
- **Nonblocking I/O, not offload, for the network.** Network clients integrate with the carrier reactor directly:
  - **Postgres:** libpq's async API (`PQconnectStartParams`/`PQconnectPoll`, `PQsendQueryParams`, `PQconsumeInput`/`PQisBusy`/`PQgetResult`). The task waits on `PQsocket` readiness. The `pg` pool size is the database concurrency limit; tasks beyond it park at checkout.
  - **HTTP clients (libcurl):** the multi-socket interface (`curl_multi_socket_action` with socket and timer callbacks) in `llm_fetch`. Each request drives its own multi handle from the calling task; a carrier-local `CURLSH` share handle holds the connection, DNS and TLS-session caches, so tasks on one carrier reuse connections without locking. (One persistent multi handle per carrier was the original plan; it needs a dispatcher task to route completions back to waiting tasks, which buys nothing over the shared cache.) libcurl must report `AsynchDNS`; the runtime warns at first use otherwise.
  - **DNS:** curl resolves asynchronously on its own. libpq can block on hostname resolution, so `pg` resolves the host once per new connection through `llm_rt_blocking` and passes the result as `hostaddr` alongside `host` (TLS verification still uses `host`). No c-ares dependency in v1.
- **Blocking offload.** `llm_rt_blocking(fn, arg)` remains for work that cannot be made nonblocking: disk I/O (`fsync`, large spool writes; epoll does not support regular files) and the `pg` hostname lookup. Inside a task, the task parks and the call runs on a small separate blocking pool; outside a task, it is a direct call.
- **Isolation from `llm_fork`.** Connection tasks never go on the `llm_fork` pool. `llm_join` helps the pool while it waits (`threads.c:128`), so a joiner could run a long-lived connection inline and stall unrelated work. Inside a task, `llm_join` parks the task until the forked work completes, instead of blocking the carrier.
- **Failure scope.** An unhandled panic in a handler ends that task: the connection gets a 500 if headers are not yet sent, then closes. The process keeps serving. Linear resources skipped by the `longjmp` are a known leak, logged with the panic.
- **Compiler coupling (withdrawn).** An earlier draft said `max_parallel_depth` was baked into binaries from the compiler host's stack size. On inspection, `has_sufficient_stack` guards the compiler's own recursion only; generated code has no such dependency. No change needed.

## Modules

| Module id | Kind | Responsibility | Depends on |
|---|---|---|---|
| `core-fd-handles` | core | Fix maturity #4: stop treating integers above 1000 as heap pointers. File descriptors become managed handles. | none |
| `core-component-abi` | core | Component manifest (`lib/<id>/component.toml`) and selective linking in `llm-clang`; ownership annotations in `.llmi` replacing the hardcoded FFI lists; open runtime type registry (`llm_rt_register_type`) behind `llm_drop`; `llm_rt_blocking` entry point (direct call until `core-tasks` lands). | `core-fd-handles` |
| `core-bytes` | core | Length-prefixed `Bytes` runtime type: len, slice, concat, string conversion, base64url, hex. No new syntax. | `core-component-abi` |
| `core-tasks` | core | Coroutine runtime as described above: carriers, reactors, guarded stacks, per-task state, blocking pool, task-aware `llm_join`, panic containment. Fixes maturity #5. | `core-component-abi` |
| `core-http-server` | core | Nonblocking server on `core-tasks`: one acceptor, one task per connection; HTTP/1.1 keep-alive; separate header, body and idle deadlines; streaming body read; `Content-Length` cap (default 10 MB, `LLM_HTTP_MAX_BODY` and per-server override); connection cap with backpressure; mbedtls handshake that yields on `WANT_READ`/`WANT_WRITE` instead of the current `usleep` loop; graceful drain on SIGTERM. `rt` expansion spawns the handler per request instead of calling it inline. Fixes maturity #8. The low-level `srv`/`(` API stays serial and is documented as such. | `core-bytes`, `core-tasks` |
| `core-db-driver-v2` | core | Driver conventions: integers and booleans as `i64`; text, `REAL`, `NUMERIC` and timestamps as the database's exact text (no binary float rounding of money); binary as Bytes; NULL as an immortal sentinel (`I db null`, `I db is_null`). Parameters classified without dereferencing integers above the pointer floor. Failures set the per-task last error with HTTP-style codes. SQLite migrated; fixes maturity #9 for the DB path. Dedicated money and timestamp cell types were dropped: exact text covers the money case without a new runtime type. | `core-bytes` |
| `jose` | component (Rust) | JWS/JWK/JWKS directly on the `openssl` crate (josekit removed; see "Rust Components"): `verify`, `verify_iap`, `oidc_issuer`. Per-issuer algorithm pinning, `kid` required, exact `iss`/`aud`, bounded skew. JWKS cache shared across carriers; fetches go through `llm_fetch`. Also exposes RS256 signing for service-account assertions. `lib/jwt.llm` is now a deprecated wrapper over `jose` legacy entry points (same API, signature-only checks, one-time warning; ES256 output switches from DER to RFC 7518 raw `r||s`, and verify accepts both). | `core-bytes`, `rust-runtime` |
| `pg` | component (Rust) | Pure-Rust async PostgreSQL v3 driver (`postgres-protocol` + SCRAM-SHA-256 + OpenSSL 3 over `TaskTcpStream`; replaced initial `libpq` implementation) registered as `postgresql` / `postgres`; `?` placeholders rewritten to `$n` (or `$n` used directly), typed decode, Service Binding `type=postgresql`. Pool size is the database concurrency limit, and checkout parks the task when the pool is empty. Hostname resolution goes through `llm_rt_blocking`. Pinned transactions via `I pg begin/commit/rollback`; transaction control through the pool is refused. | `core-db-driver-v2` |
| `fetch`, `tls`, `crypto`, `sqlite` | component | Opt-in components linked when used (`http` client functions/expr, `https_serve`, `crypto`/`cms`, `"sqlite"` literal, or transitive deps of `jose`/`store_gcs`). `fetch` (pure Rust `ureq` + OpenSSL 3, replacing `libcurl`) and `sqlite` (`rusqlite`) live in `lib/llm-components`; `tls` and `crypto` wrap `mbedtls` in C. A pg-only server's shared-library closure is OpenSSL + libc (7 libraries, ~10.6 MiB — down from 40 libraries / 24.1 MB). | `core-component-abi` |
| `duckdb` | component | DuckDB driver registered as `duckdb`: in-process analytics on a file or `:memory:`, settings in the connection string. Each statement runs on the blocking pool with a watchdog that interrupts it at `DUCKDB_STATEMENT_TIMEOUT_MS` (504). One database object per connection string, one DuckDB connection per handle. Non-native column types converted to text by DuckDB (exact DECIMAL). libduckdb is fetched at a pinned version and checksum (`lib/duckdb/fetch_libduckdb.sh`), since distributions do not package it. | `core-db-driver-v2` |
| `rust-runtime` | core | Rust side of the component ABI: `llm-rt-sys` crate (FFI bindings to the C runtime: Bytes, strings, `llm_drop`, `llm_fetch`, body reads, spool, task sleep), the `llm-components` umbrella crate that builds every selected Rust component into one staticlib, manifest keys `rust` and `init`, and `llm-clang` support. | `core-component-abi`, `core-http-server` |
| `spool` | component | Managed spool files in `LLM_SPOOL_DIR`: random names, `0600` files in a `0700` dir, created with `O_EXCL`. Drop deletes the file unless a consumer took it. Startup sweep of stale files. Raw-body-to-spool helper. | `core-http-server` |
| `multipart` | component (Rust) | RFC 7578 synchronous streaming parser that pulls from `llm_http_req_body_read`; each file part lands in a `spool` file, small fields stay in memory. Limits on part count, header size, part size. | `core-http-server`, `spool`, `rust-runtime` |
| `store` | component | Abstract object storage: URL-addressed (`file:///srv/data`, `gs://bucket/prefix`), backend registry on the DB driver pattern, Service Binding resolution. Operations: `put_file` (consumes a spool handle or path), `put_bytes`, `get_file`, `get_bytes` (size-bounded), `stat`, `list` (prefix, paged), `delete`, `signed_url` (optional per backend). Ships the `file` backend: atomic temp+rename writes, key normalization that rejects `..` and absolute paths, metadata sidecar (content type, size, CRC32C). | `core-bytes`, `spool` |
| `store-gcs` | component (Rust) | GCS JSON API: request building, auth, retry and integrity logic in Rust; every HTTP request goes through the C runtime's `llm_fetch`, so transfers stay on the task reactor. Single-request upload under a configurable threshold (default 8 MiB), resumable above it with retry from the spool file. Range downloads, list, delete, V4 signed URLs. CRC32C integrity (MD5 is unavailable under the FIPS provider). Credentials in Application Default Credentials order: a per-store key file (`?credentials=`), then `GOOGLE_APPLICATION_CREDENTIALS`, then the metadata server. Tokens are cached process-wide per credential, since llmlang handlers open a store per request. Linked by importing anything from `store_gcs` (`I store_gcs enabled`); registers through the manifest `init` hook. | `store`, `jose`, `rust-runtime` |

Dependency arrows point one way; there are no cycles. `jose` and `pg` do not depend on `core-tasks` at the interface level: `llm_rt_blocking` and the wait-for-socket primitive exist from `core-component-abi` onward as plain blocking calls, and become task-aware when `core-tasks` lands.

## Build Order

```
core-fd-handles → core-component-abi → core-bytes
core-component-abi → core-tasks
core-bytes + core-tasks → core-http-server → spool → multipart
core-http-server → rust-runtime → jose, multipart, store-gcs
core-bytes → core-db-driver-v2 → pg
spool → store → store-gcs (also needs jose)
spool → multipart
```

`core-tasks` was the long pole and is done, along with `core-http-server`. `rust-runtime` gates the three Rust components; `core-db-driver-v2`/`pg` proceed independently. `store` with the `file` backend is usable end to end before `store-gcs` exists, which keeps local dev and CI free of GCP credentials.

## Reference Flow: Upload to Storage

```
carrier acceptor ─► connection task (keep-alive loop)
  ─► core-http-server headers (deadline) ─► handler spawned per request
  ─► jose verify_iap on x-goog-iap-jwt-assertion (JWKS fetch via curl multi on cache miss)
  ─► multipart (cap 10 MB, body deadline) ─► spool file (LLM_SPOOL_DIR)
  ─► store put_file (consumes spool) ─► file:// or gs:// backend (curl multi)
```

## Rust Components

### Decision

`jose`, `multipart` and `store-gcs` are Rust crates exporting `#[no_mangle] extern "C"` functions that match their `.llmi` signatures. Nothing changes for llmlang programs: `I jose verify_iap` resolves through the same interface file and `@ffi` ownership rules as a C component. Everything on the task reactor's critical path (tasks, Bytes, the HTTP server, the type registry) and the thin `pg` glue over libpq stay in C.

Why these three: they are parsers and protocol clients that consume untrusted input (JWTs and JWKS documents, multipart bodies, GCS JSON responses). Memory safety there is worth a second toolchain. The core runtime is small, heavily tested and must control its own stacks, which Rust's std does not expect.

### Constraints

- **Synchronous crates only, no tokio.** Rust code runs inside llmlang tasks on coroutine stacks. Blocking is done by the C runtime (`llm_fetch`, `llm_http_req_body_read`, `llm_task_sleep_ns`), which parks the task.
- **No locks held across a park.** Tasks on one carrier share a thread. A task that holds a `std::sync::Mutex` and then parks inside `llm_fetch` deadlocks the carrier as soon as a sibling task tries the same lock. Locks guard only in-memory swaps; network fetches happen outside them, with an atomic flag for single-flight refresh (JWKS, OAuth tokens).
- **No Rust thread-locals for per-request state.** `thread_local!` is per carrier, shared by every task on it.
- **Panics never cross the FFI boundary.** Every export wraps its body in `catch_unwind` and maps a panic to the function's error value. The staticlib is built with `panic = "unwind"` so this works; `abort` would take the whole server down on one malformed JWKS.
- **Crypto.** `jose` uses `josekit` with its `openssl` backend; `store-gcs` signs with the `openssl` crate. Both link the system OpenSSL 3 dynamically, the same libcrypto libpq uses, so one FIPS provider configuration covers every component. `jsonwebtoken` was rejected: its backends are aws-lc-rs (a second crypto stack, FIPS only via a separate CMake/Go build of aws-lc-fips) or RustCrypto (not FIPS-capable).

### Build integration

- Rust crates live in a Cargo workspace at `lib/Cargo.toml` with a committed `lib/Cargo.lock`: `lib/llm-rt-sys` (bindings), `lib/llm-components` (umbrella `staticlib`, one Cargo feature per Rust component), and each component crate in its own `lib/<id>/` next to its `component.toml` and `.llmi`.
- `component.toml` gains `rust = true` (the component's code comes from the umbrella feature of the same name) and `init = "symbol"` (a registration function to call at startup).
- `llm-clang` collects the selected Rust components and runs one `cargo build --release` of `llm-components` with exactly those features, then links the single resulting archive plus the native libraries rustc reports (`--print native-static-libs`). One staticlib means one copy of std, `compiler_builtins` and the allocator shims; linking a separate staticlib per component would produce duplicate-symbol errors.
- Startup registration (store backends) uses a generated C file that calls every selected component's `init` symbol from a constructor. That avoids whole-archive linking of the Rust staticlib, which would drag all of std in and can collide with libgcc builtins.

### Trade-offs

| Cost | Size or impact | Mitigation |
|---|---|---|
| Binary size | Measured on the jose test server (180 KB without Rust components). With `josekit`: 4.10 MB unstripped, 2.13 MB stripped. With direct `openssl` calls: 2.10 MB unstripped, 597 KB stripped. The payables service (jose, multipart, store_gcs) went from 2.29 MB to 770 KB stripped. Dependency tree: 50 crates to 22. Programs importing no Rust component are unchanged, but `lib/jwt` pulls in `jose`. | `opt-level = "s"`, `lto = "thin"`, `codegen-units = 1`, `debug = false` (line tables alone added 5.5 MB), `--gc-sections` in the final link, and no general-purpose JOSE library. |
| Cargo in the build | `llm-clang` now runs cargo when a Rust component is imported. First build of the umbrella takes tens of seconds; later builds reuse `target/components/rust`. Offline builds need the crates cached or vendored (`cargo vendor` into `lib/vendor`). | The compiler is already a Rust project, so CI and developer machines have the toolchain. A lock file serializes concurrent `llm-clang` runs. |
| Two languages in the runtime | Contributors touching these components need Rust; bindings in `llm-rt-sys` must track `common.h` by hand. | `llm-rt-sys` is small and covered by the components' tests; layout assertions (`size_of` checks) catch struct drift. |
| Debugging across FFI | Backtraces cross C and Rust frames; valgrind is noisier on Rust std. | Panics are caught and logged with the export name at the boundary. |

### josekit replaced by direct OpenSSL calls

`josekit` brought JWE, generic JWT handling and its own PEM/DER layers for a component that needs three things: public keys from a JWK set, one signature check each for ES256 and RS256, and RS256 signing. `lib/jose/src/keys.rs` does those in about 200 lines on the `openssl` crate. Measured effect: the stripped jose server shrank from 2.13 MB to 597 KB (72%), against a prediction of one third.

The cost is owning JWK parsing, which is security-relevant. The parser rejects EC points that are not on P-256 or whose coordinates are not 32 bytes, RSA moduli outside 2048..8192 bits, and even or trivial exponents; ES256 signatures must be the 64-byte raw form (DER refused). Unusable or unsupported entries (`oct`, `OKP`, malformed base64) stay in the set as unusable keys, so one bad entry does not take the provider's other keys down. Unit tests in `keys.rs` cover each rule; the 28 jose and 37 store integration tests ran unchanged.

### Alternatives considered

- **All C (original plan).** Smallest binaries and one toolchain, but three hand-written parsers of hostile input in C.
- **One staticlib per Rust component.** Duplicate std symbols at link time. Rejected.
- **Rust `cdylib` components.** Avoids the duplicate-symbol problem, but brings runtime library paths, deployment of `.so` files beside the binary, and a second copy of std per library. Rejected.
- **tokio-based crates (`reqwest`, `google-cloud-storage`).** Their own reactor would fight the task scheduler for threads and sockets, and transfers would leave the carrier reactor. Rejected by constraint.

## FIPS-Capable: Definition and Check

- Crypto in components goes through OpenSSL 3 EVP. No MD5 or SHA-1 for any security purpose, no hand-rolled primitives. CRC32C is an integrity checksum, implemented locally, and is outside the FIPS boundary.
- `pg` inherits TLS from libpq. SCRAM-SHA-256 works under the FIPS provider; legacy `md5` password auth does not, and the docs will say so.
- Check: `tests/integration/run_fips_check.sh` runs the jose, store (with store_gcs), pg and e2e_payables suites with the FIPS provider as the only algorithm source (`default_properties = fips=yes`). It first proves the configuration bites (MD5 refused, SHA-256 available) and prints [SKIP] where no provider ships. Fixtures playing external parties (identity provider, GCS, the test CA) keep the default provider so they can mint deliberately weak keys. Passing on Fedora 44 (OpenSSL 3.5.9 with the Red Hat FIPS provider): 28, 37, 29 and 12 tests, with `fips.so` confirmed mapped in the server process. Not in CI yet: Ubuntu runners ship no FIPS provider.
- Fixture note: `openssl req -x509` takes CA extensions from the active `openssl.cnf`. Under a FIPS-only config with no `[req]` section the test CA came out without `CA:TRUE` and libpq rightly refused it; the pg fixture now sets the extensions explicitly.
- Known gap: core mbedtls remains in every binary. Behind IAP, TLS terminates at the Google load balancer, so it is not on the data path. Making mbedtls optional is a later core change.

## Assumptions (correct these before module specs are written)

1. Shared mutable state between concurrent handlers is limited to runtime-managed objects (atomic refcounts, fixed in maturity #3) and component caches that do their own locking. llmlang has no user-visible mutable globals that would need a language-level synchronization story.
2. Pinned tasks with no work stealing are acceptable in v1. A carrier stuck in long CPU-bound handler code delays only the tasks pinned to it.
3. The spool directory is local, writable, and not shared between replicas. The default is `$TMPDIR/llm-spool`, and capacity is the operator's problem.
4. `store` metadata in v1 is content type, size and CRC32C. Arbitrary user metadata is deferred.
5. `store-gcs` skips Workload Identity Federation (external account credentials) in v1.
6. Components are C or Rust plus a `.llmi` interface (and an optional thin `.llm` wrapper). Pure-llmlang components are allowed by the manifest but none are planned.
7. The macOS build keeps working through Homebrew `pkg-config` paths, but FIPS checks are Linux-only.

## Progress

| Module | State |
|---|---|
| `core-fd-handles`, `core-component-abi`, `core-bytes`, `core-tasks` | Done; C tests in `tests/runtime/` |
| `core-http-server` | Done; 27 integration tests in `tests/integration/test_http_server.py` |
| `rust-runtime` | Done; `lib/llm-rt-sys`, `lib/llm-components`, cargo build in `llm-clang` |
| `jose` | Done; 28 integration tests (`test_jose.py`), Rust unit tests |
| `spool`, `multipart` | Done; 20 integration tests (`test_multipart.py`) |
| `store`, `store-gcs` | Done; 56 integration tests (`test_store.py`) against `file://` and a mock GCS, including the read side: generation-pinned ranges (412 on change), suffix ranges and a streaming reader |
| `core-db-driver-v2`, `pg` | Done; SQLite v2 test, 29 integration tests (`test_pg.py`) against PostgreSQL 17 with verify-full TLS |
| `fetch`, `tls`, `crypto`, `sqlite` | Done; `tests/link/run_link_tests.sh` (10 checks: per-component closures, runtime-selected driver without its component, missing component in the plan) |
| `duckdb` | Done; 31 integration tests (`test_duckdb.py`): exact DECIMAL totals, CSV bulk import, BLOB receipts, transactions, row cap, statement timeout, locked and read-only databases, and a long query that does not block other requests |
| End to end | Done; 12 tests (`test_e2e_payables.py`): IAP, multipart upload, GCS and a Postgres transaction in one service, also run under valgrind |
| Rust-first runtime & `unsafe` hardening | Done; core runtime + components ported into `lib/llm-components`, `libcurl`/`libpq`/`cJSON`/`picohttpparser` removed, `unsafe` reduced 863 → 200 with 0 `static mut` |

### Defects found and fixed along the way

Building realistic services on the components surfaced defects in the core that predate this work. Each has a regression test.

| Defect | Effect | Fix |
|---|---|---|
| `. S $ p f 0 $ x` dropped `x` | Every DB call with a borrowed string or Bytes parameter read freed memory | `S` results are never owned temporaries |
| Shapes named only in `db query`'s string argument were pruned | `G` on the result failed with E007 | Count the string as a use |
| `G` on untyped values searched all shapes for the field | Wrong column, or reads past the row set (segfault), when shapes share a field name | Shapes inferred through `db query` and function returns; remaining ambiguity is E020 |
| Timer heap kept entries for finished tasks | Use-after-free in the carrier loop under load | Tasks count their heap entries |
| Type registry kept callers' name pointers | Reads of freed memory at startup | Names are copied |
| Callee pointer parameters inferred only from the callee's body | A Bytes or handle borrowed into a user function whose parameter only reached FFI calls was duplicated by the caller and never dropped: about 70 bytes per HTTP request, and a whole store context (4 KB) per streaming read | Parameters are also inferred from call sites; the caller duplicates exactly when the callee drops. `tests/lang/leak` runs under valgrind in `llm-test` |
| Shape instances never freed their cells | Every text and Bytes cell of every query result leaked (pg, SQLite; about 10 KB per hundred rows of vendor names, the whole BLOB per receipt read). `db_rows_abort` dropped integer cells as pointers | Drivers mark the cells they allocate; the result set adopts them and `llm_drop_soa` drops them (`llm_soa_adopt_cells`). Integer cells are never dereferenced. `tests/lang/leak/result_set_cells.llm` *(later superseded by unified refcounted `RT_TYPE_SOA` headers with schema-driven drops via `llm_soa_alloc` + `llm_drop`)* |
| An owned `if` dropped its borrowed branch | `L shown ? @1 is_null $ note "<null>" $ note` freed the `note` cell at scope end (hidden while cells leaked; a double free once they did not) | Every branch of an owned `if` hands over its own reference |
| A `G` cell passed to a function that drops its parameter | The callee freed a cell the result set still owned | `G` arguments are duplicated like `$` borrows when the callee drops them |
| GCS range reads capped the response at the range size | A missing object read with a small range reported 413 instead of 404 | Error bodies get their own allowance |
| Identifiers starting with `M` stopped parsing (commit `832240b`) | `tests/lang/http_db_test.llm` failed when `N G S M X L I` were lexed greedily by prefix | Resolved in v0.8.0 (`618db6c`): `N G S M X L I R` now match exact words only, so `InvoiceRow`, `StoredFile`, `Ledger`, and `M*` names are valid identifiers |
