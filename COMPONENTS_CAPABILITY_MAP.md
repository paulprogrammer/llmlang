# Capability Map: Component Libraries

**Status**: draft for review · **Date**: 2026-12-15 · **Baseline**: v0.5.0 (`main` @ `18faebe`)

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
- **Accept.** Each carrier runs an acceptor task on its own `SO_REUSEPORT` listening socket, so the kernel spreads connections and no cross-thread handoff is needed. macOS falls back to one shared listener with handoff.
- **Stacks.** `mmap`ed with a guard page, lazily committed. The default reservation matches the pool thread stack, because llmlang code recurses heavily (`_rt_loop_X` and user loops are recursive). Under `vm.overcommit_memory=2` large reservations fail, so the reservation is configurable and failure to spawn a task refuses the connection.
- **Context switch.** Vendor a small C coroutine library with x86_64 and aarch64 assembly (minicoro is the candidate, MIT-0), the same way `cJSON` and `picohttpparser` are vendored. `ucontext` is rejected: deprecated on macOS and it makes a signal-mask syscall on every switch.
- **Per-task state.** The trap stack (`llm_trap_stack`), the OTel span context (`current_trace_id`, `current_span_id`, `context_stack`) and the JSON root table are thread-local today. Trap and OTel state are saved and restored on every switch. The JSON root side table is removed outright in favor of a header discriminator, which also fixes maturity #5.
- **Nonblocking I/O, not offload, for the network.** Network clients integrate with the carrier reactor directly:
  - **Postgres:** libpq's async API (`PQconnectStartParams`/`PQconnectPoll`, `PQsendQueryParams`, `PQconsumeInput`/`PQisBusy`/`PQgetResult`). The task waits on `PQsocket` readiness. The `pg` pool size is the database concurrency limit; tasks beyond it park at checkout.
  - **HTTP clients (libcurl):** the multi-socket interface (`curl_multi_socket_action` with socket and timer callbacks), one multi handle per carrier, so connection reuse and TLS session caching are shared by the tasks on that carrier. libcurl must report `AsynchDNS` (threaded resolver or c-ares); the build fails otherwise.
  - **DNS:** curl resolves asynchronously on its own. libpq can block on hostname resolution, so `pg` resolves the host once per new connection through `llm_rt_blocking` and passes the result as `hostaddr` alongside `host` (TLS verification still uses `host`). No c-ares dependency in v1.
- **Blocking offload.** `llm_rt_blocking(fn, arg)` remains for work that cannot be made nonblocking: disk I/O (`fsync`, large spool writes; epoll does not support regular files) and the `pg` hostname lookup. Inside a task, the task parks and the call runs on a small separate blocking pool; outside a task, it is a direct call.
- **Isolation from `llm_fork`.** Connection tasks never go on the `llm_fork` pool. `llm_join` helps the pool while it waits (`threads.c:128`), so a joiner could run a long-lived connection inline and stall unrelated work. Inside a task, `llm_join` parks the task until the forked work completes, instead of blocking the carrier.
- **Failure scope.** An unhandled panic in a handler ends that task: the connection gets a 500 if headers are not yet sent, then closes. The process keeps serving. Linear resources skipped by the `longjmp` are a known leak, logged with the panic.
- **Compiler coupling.** `max_parallel_depth` is computed from the compiler host's stack size at compile time (`codegen/mod.rs:119`) and baked into the binary. It moves to a runtime value derived from the stack the code is actually running on.

## Modules

| Module id | Kind | Responsibility | Depends on |
|---|---|---|---|
| `core-fd-handles` | core | Fix maturity #4: stop treating integers above 1000 as heap pointers. File descriptors become managed handles. | none |
| `core-component-abi` | core | Component manifest (`lib/<id>/component.toml`) and selective linking in `llm-clang`; ownership annotations in `.llmi` replacing the hardcoded FFI lists; open runtime type registry (`llm_rt_register_type`) behind `llm_drop`; `llm_rt_blocking` entry point (direct call until `core-tasks` lands). | `core-fd-handles` |
| `core-bytes` | core | Length-prefixed `Bytes` runtime type: len, slice, concat, string conversion, base64url, hex. No new syntax. | `core-component-abi` |
| `core-tasks` | core | Coroutine runtime as described above: carriers, reactors, guarded stacks, per-task state, blocking pool, task-aware `llm_join`, panic containment, runtime `max_parallel_depth`. Fixes maturity #5. | `core-component-abi` |
| `core-http-server` | core | Nonblocking server on `core-tasks`: per-carrier acceptors; one task per connection; HTTP/1.1 keep-alive; separate header, body and idle deadlines; streaming body read; `Content-Length` cap (default 10 MB, `LLM_HTTP_MAX_BODY` and per-server override); connection cap with backpressure; mbedtls handshake that yields on `WANT_READ`/`WANT_WRITE` instead of the current `usleep` loop; graceful drain on SIGTERM. `rt` expansion spawns the handler per request instead of calling it inline. Fixes maturity #8. The low-level `srv`/`(` API stays serial and is documented as such. | `core-bytes`, `core-tasks` |
| `core-db-driver-v2` | core | Driver interface with typed cells (int, float, text, bytes, money, timestamp) and real NULL. SQLite migrated; fixes maturity #9 for the DB path. | `core-bytes` |
| `jose` | component | JWS/JWK/JWKS on OpenSSL: `verify`, `verify_iap`, `oidc_issuer`. Per-issuer algorithm pinning, `kid` required, exact `iss`/`aud`, bounded skew. JWKS cache is thread-safe; fetches use the curl multi-socket client. Also exposes RS256 signing for service-account assertions. Supersedes `lib/jwt.llm`. | `core-bytes` |
| `pg` | component | libpq-backed driver registered under `db_*`; `$n` parameters, typed decode, Service Binding `type=postgresql`. Uses libpq's async API on the carrier reactor; pool size is the database concurrency limit, and checkout parks the task when the pool is empty. Hostname resolution goes through `llm_rt_blocking` and is passed as `hostaddr`. | `core-db-driver-v2` |
| `spool` | component | Managed spool files in `LLM_SPOOL_DIR`: random names, `0600` files in a `0700` dir, created with `O_EXCL`. Drop deletes the file unless a consumer took it. Startup sweep of stale files. Raw-body-to-spool helper. | `core-http-server` |
| `multipart` | component | RFC 7578 streaming parser over the body stream; each file part lands in a `spool` file, small fields stay in memory. Limits on part count, header size, part size. | `core-http-server`, `spool` |
| `store` | component | Abstract object storage: URL-addressed (`file:///srv/data`, `gs://bucket/prefix`), backend registry on the DB driver pattern, Service Binding resolution. Operations: `put_file` (consumes a spool handle or path), `put_bytes`, `get_file`, `get_bytes` (size-bounded), `stat`, `list` (prefix, paged), `delete`, `signed_url` (optional per backend). Ships the `file` backend: atomic temp+rename writes, key normalization that rejects `..` and absolute paths, metadata sidecar (content type, size, CRC32C). | `core-bytes`, `spool` |
| `store-gcs` | component | GCS JSON API over the curl multi-socket client. Single-request upload under a configurable threshold (default 8 MiB), resumable above it with retry from the spool file. Range downloads, list, delete, V4 signed URLs. CRC32C integrity (MD5 is unavailable under the FIPS provider). Credentials: metadata server, then service-account key file. | `store`, `jose` |

Dependency arrows point one way; there are no cycles. `jose` and `pg` do not depend on `core-tasks` at the interface level: `llm_rt_blocking` and the wait-for-socket primitive exist from `core-component-abi` onward as plain blocking calls, and become task-aware when `core-tasks` lands.

## Build Order

```
core-fd-handles → core-component-abi → core-bytes
core-component-abi → core-tasks
core-bytes + core-tasks → core-http-server → spool → multipart
core-bytes → jose
core-bytes → core-db-driver-v2 → pg
spool → store → store-gcs (also needs jose)
```

`core-tasks` is the long pole (large). `jose` and `core-db-driver-v2`/`pg` can proceed in parallel with it, since they only need `core-bytes`. `store` with the `file` backend is usable end to end before `store-gcs` exists, which keeps local dev and CI free of GCP credentials.

## Reference Flow: Upload to Storage

```
carrier acceptor ─► connection task (keep-alive loop)
  ─► core-http-server headers (deadline) ─► handler spawned per request
  ─► jose verify_iap on x-goog-iap-jwt-assertion (JWKS fetch via curl multi on cache miss)
  ─► multipart (cap 10 MB, body deadline) ─► spool file (LLM_SPOOL_DIR)
  ─► store put_file (consumes spool) ─► file:// or gs:// backend (curl multi)
```

## FIPS-Capable: Definition and Check

- Crypto in components goes through OpenSSL 3 EVP. No MD5 or SHA-1 for any security purpose, no hand-rolled primitives. CRC32C is an integrity checksum, implemented locally, and is outside the FIPS boundary.
- `pg` inherits TLS from libpq. SCRAM-SHA-256 works under the FIPS provider; legacy `md5` password auth does not, and the docs will say so.
- Check: the `jose`, `pg` and `store-gcs` test suites pass with `OPENSSL_CONF` enabling the FIPS provider and `default_properties = fips=yes`, on a platform that ships the provider. This is a manual check until CI has such a runner.
- Known gap: core mbedtls remains in every binary. Behind IAP, TLS terminates at the Google load balancer, so it is not on the data path. Making mbedtls optional is a later core change.

## Assumptions (correct these before module specs are written)

1. Shared mutable state between concurrent handlers is limited to runtime-managed objects (atomic refcounts, fixed in maturity #3) and component caches that do their own locking. llmlang has no user-visible mutable globals that would need a language-level synchronization story.
2. Pinned tasks with no work stealing are acceptable in v1. A carrier stuck in long CPU-bound handler code delays only the tasks pinned to it.
3. The spool directory is local, writable, and not shared between replicas. The default is `$TMPDIR/llm-spool`, and capacity is the operator's problem.
4. `store` metadata in v1 is content type, size and CRC32C. Arbitrary user metadata is deferred.
5. `store-gcs` skips Workload Identity Federation (external account credentials) in v1.
6. Components are C plus a thin `.llm` wrapper and `.llmi` interface. Pure-llmlang components are allowed by the manifest but none are planned.
7. The macOS build keeps working through Homebrew `pkg-config` paths, but FIPS checks are Linux-only.

## Next Step

Review module boundaries, ids and build order. On approval, module specs follow in build order as `SPEC-<module-id>.md`, starting with `core-fd-handles`, `core-component-abi` and `core-tasks`.
