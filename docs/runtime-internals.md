# Runtime Internals, ABI Layout, and Limits

Operational reference for `llmlang` runtime internals, memory headers, caching, unwinding, and `LLM_*` environment tuning. Language syntax and author-facing rules live in [LLM_SPEC.md](../LLM_SPEC.md) (plain-text model copy: [LLM_SPEC.txt](../LLM_SPEC.txt)).

## 1. Memory Headers and SoA Layout

Every heap-allocated runtime object carries a 12-byte `LlmRtHeader` (`magic = 0x4C4C4D52`, `ty`, atomic `ref_cnt`) immediately preceding its payload. Reference counting is direct and lock-free via header loads and atomics, with no side tables or global registries.

- **Immortal objects:** Compiler-emitted static strings, `I io` stdio handles (`stdin`/`stdout`/`stderr`), and `db null` carry `LLM_RT_IMMORTAL` (`0xFFFFFFFF`) in `ref_cnt`, so `llm_dup` and `llm_drop` are no-ops.
- **SoA descriptor (`RT_TYPE_SOA`):**
  - Preceded by `LlmSoaPrefix` (32 bytes): `ptr_mask: u64`, `capacity: u64`, `field_count: u32`, followed by `LlmRtHeader` (12 bytes) immediately before payload.
  - Payload slot `0` = row count in use (`sl`); payload slots `1..=n` = 64-byte-aligned column pointers (`i64`/`f64` elements); followed by `n` trailing column-type tag bytes (`SOA_COL_INT`, `SOA_COL_F64`, `SOA_COL_STR`, `SOA_COL_BYTES`) driving deterministic schema-based drops, `jp`/`jpo`/`jpa`, `jn`, and `db` parameter binding.
  - `A <inst>` (`llm_soa_append`) increments slot `0` in O(1) when `count < capacity`, and otherwise doubles `capacity` (`(cap * 2).max(4)`) atomically across all columns before swapping pointers and freeing old buffers.
- **Codegen fast paths:** Private, non-exported, non-address-taken functions whose refcounted parameters are never moved (`>`) receive those parameters as `Ownership::Borrowed`, eliding `llm_dup`/`llm_drop`. `I bytes at` on statically typed `bytes` operands lowers directly to inline bounds-checked byte load IR without an FFI call.

## 2. Regex Cache (`sr`)

`sr s regex` compiles POSIX extended regular expressions with `REG_EXTENDED | REG_NOSUB` and caches compiled patterns per OS thread.

- **Defaults:** 64 entries, `lru` eviction, `LLM_REGEX_MAX_PATTERN` = 4096 bytes.
- **Environment variables:** `LLM_REGEX_CACHE_SIZE` (0..4096), `LLM_REGEX_CACHE_POLICY` (`"lru"`, `"fifo"`, `"off"`), `LLM_REGEX_MAX_PATTERN`.
- **Runtime control:** `I str regex_cache_config`, `regex_cache_clear`, `regex_cache_stats`.
- Prefer exact equality `=` over `sr` whenever matching literal strings.

## 3. HTTP Router (`rt`) Lowering

At parse time, `rt port N [method path handler]... fallback` expands to:
- `L s srv 0 port @2 serve_rt > s _rt_dispatch_N`
- Defines `: _rt_dispatch_N:int req:handle` extracting `raw_path` (`srv 2 $ req`), `path` (`sp $ raw_path "?" 0`), and `method` (`srv 1 $ req`).
- Methods and static paths without `:param` segments lower directly to exact equality `=` (`llm_str_eq`).
- Dynamic paths containing `:param` lower to `sr` with literal segments regex-escaped and `:param` compiled to `[^/]+`, extracting each captured segment with `sp $ path "/" idx` (0-based `/`-segment index).
- Pass `--debug-router` at compile time or set `LLM_DEBUG_ROUTER=1` at runtime to log `raw_path:`, `path:`, and `method:` to stdout.

## 4. Outbound HTTP SSRF Protection and Component Auto-Linking

- **SSRF blocking:** Outbound HTTP (`http`, `I http fetch`) blocks private, loopback, link-local, and cloud-metadata IPs by default (returning error `403`). Opt out via `LLM_FETCH_ALLOW_HOSTS` (comma-separated allowlist) or `LLM_FETCH_ALLOW_PRIVATE_NET=1`.
- **Duplicate headers:** `hdr` rejects duplicate request headers (returns `""` with error `400`).
- **Component manifests (`component.toml`):** Declare `implies_drivers`, `implies_prefixes`, and `implies_imports` (`"module:symbol"` or `"module:*"`). Passing literal `"sqlite"`, `"postgresql"`/`"postgres"`, or `"duckdb"` to `db connect`/`connect_binding`, or `"gs://..."` to `store`, automatically links `sqlite`, `pg`, `duckdb`, or `store_gcs`. Dynamic driver names or URLs require an explicit `I <driver> enabled` (or `I db load_driver` / `LLM_DB_DRIVER_PATH` / `plugin` for 3rd-party drivers).

## 5. Panic Unwinding and Graceful Shutdown

- **Unwinding internals:** Panics unwind via `_Unwind_ForcedUnwind` back to the nearest `^` trap or task root. C runtime shims release resources through cleanup handlers compiled with `-fexceptions`. Core Rust callback frames in `lib/http` and `lib/tasks` are declared `extern "C-unwind"` with no held locks or `Drop` locals across generated-code calls (verified by `tests/runtime/check_unwind_locks.sh`). Opt-in Rust components never call back into `llmlang` code. An uncaught panic on the main thread prints its message and exits `1` without unwinding. See [docs/design/SPEC-panic-unwinding.md](./design/SPEC-panic-unwinding.md).
- **Graceful bounded shutdown:** Before `main` returns, `llm_runtime_shutdown` drains queued structured-concurrency compute (`lib/tasks/src/scope.rs`) and blocking worker tasks up to `LLM_SHUTDOWN_TIMEOUT_MS` (default `5000` ms), flushes pending OTel emissions, and cancels/terminates coroutine service carriers.

## 6. Runtime Limits and Environment Variables

| Limit / Variable | Default | Scope |
| :--- | :--- | :--- |
| Compiler expression nesting (`E030`) | `128` | Compile time |
| `LLM_REGEX_CACHE_SIZE` | `64` (max `4096`) | Per-OS-thread `sr` cache |
| `LLM_REGEX_CACHE_POLICY` | `lru` (`lru`/`fifo`/`off`) | Per-OS-thread `sr` cache |
| `LLM_REGEX_MAX_PATTERN` | `4096` bytes | `sr` pattern length |
| `LLM_IO_MAX_LINE` | `16 MiB` | `(` line reads |
| `LLM_FAN_MAX_COUNT` | `1,000,000` | `fan` task count |
| `LLM_MAX_FORK_DEPTH` | `8` (max `16`) | Nested `par`/`fan`/`pmap` depth |
| `LLM_JOIN_MAX_ROWS` | `1,000,000` | `jn` output rows |
| `LLM_HTTP_MAX_BODY` | `10 MiB` | Inbound HTTP request body |
| `LLM_HTTP_MAX_HEADER` | `64 KiB` | Inbound HTTP header block |
| `MAX_HEADERS` | `100` | Headers per inbound HTTP request |
| `LLM_HTTP_HEADER_TIMEOUT_MS` | `10000` ms | Inbound HTTP request header read timeout |
| `LLM_HTTP_BODY_TIMEOUT_MS` | `30000` ms | Inbound HTTP request body read timeout |
| `LLM_HTTP_IDLE_TIMEOUT_MS` | `5000` ms | Inbound HTTP keep-alive idle timeout |
| `LLM_HTTP_WRITE_TIMEOUT_MS` | `30000` ms | Inbound HTTP response write timeout |
| `LLM_HTTP_MAX_CONNECTIONS` | `1024` | Concurrent HTTP connections |
| `LLM_HTTP_DRAIN_MS` | `10000` ms | Graceful `SIGTERM`/`SIGINT` in-flight HTTP drain timeout |
| Outbound `DEFAULT_MAX_RESPONSE` | `64 MiB` | Outbound HTTP response body |
| Outbound `http fetch` request headers | `32` | Max `\n`-separated headers |
| Outbound keep-alive pool | `32` idle / `8` per host / `60s` age | `http fetch` pooling |
| `LLM_CARRIERS` | `min(ncpu, 64)` (`1..256`) | Coroutine reactor carrier OS threads |
| `LLM_TASK_STACK_KB` | `8192` KiB (`64..1048576`) | Per-coroutine stack size (lower under `vm.overcommit_memory=2`) |
| `LLM_BLOCKING_THREADS` | `4` (`1..256`) | Blocking offload worker threads (`llm_rt_blocking`) |
| `LLM_OTEL_STACK_DEPTH` | `256` frames | Active OTel spans |
| `LLM_OTEL_QUEUE_MAX` | `16384` (`1..1048576`) | Async OTel MPSC emission queue capacity |
| Coroutine `STACK_CACHE_CAP` | `32` per carrier | HTTP coroutine stack cache |
| `LLM_SHUTDOWN_TIMEOUT_MS` | `5000` ms | Shutdown drain timeout |
| `LLM_TEST_CACHE_DIR` | `$TMPDIR/llmlang-test-cache-<user>` | `llmlang test` binary cache (`off`/`0` disables) |
| `LLM_TEST_CACHE_MAX_BYTES` | `256 MiB` | Max `llmlang test` cache size before mtime eviction |
| `LLM_TEST_CACHE_MAX_ENTRIES` | `64` | Max `llmlang test` cache entries before mtime eviction |
