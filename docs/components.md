# llmlang Component Libraries Reference

Services built in llmlang need object storage, IAP and OIDC token verification, OAuth 2.0 client/M2M flows, multipart uploads, TLS, and pluggable database drivers. They ship as component libraries under `lib/`, and a program pays for one only when it imports it. This guide covers component linking and non-database components (`fetch`, `tls`, `crypto`, `jose`, `oauth`, `spool`, `multipart`, `store`, `store_gcs`); database connectors live in [databases.md](./databases.md), 3rd-party C ABI driver plugins in [driver-sdk.md](./driver-sdk.md), and architecture rationale in [architecture.md](./design/architecture.md).

A complete service that uses every component is in `tests/integration/e2e/payables.llm`.

---

## 1. How Components Are Linked

A component is a directory `lib/<id>/` with a `component.toml` manifest and a `<id>.llmi` interface. Importing any symbol from it (`I pg begin`) makes `llm-clang` resolve its dependencies and link it. In a release install, `llm-clang` links against the prebuilt static archives shipped in `runtime/` (`libllm_rt.a`, `libllm_components.a`, `native-libs`, `manifest.txt`) with no `cargo` or C compilation required; in a source checkout without `runtime/`, `llm-clang` compiles and caches component libraries on demand. Either way, programs that import no component link nothing extra.

| Manifest key | Meaning |
|---|---|
| `name` | Component id; must match the directory. |
| `sources` | C sources, compiled with the runtime headers on the include path. |
| `depends` | Other components; linked in dependency order. |
| `pkg_config` | System libraries resolved with `pkg-config` (for example `openssl`, `sqlite3`, `duckdb`). |
| `rust = true` | The component is a Rust crate. All selected Rust components build into one staticlib (`lib/llm-components`, one copy of `std`). Requires cargo. |
| `init = "symbol"` | Registration function called from a generated constructor at startup. Used by plugins (`pg`, `sqlite`, `duckdb`, `store_gcs`) that nothing calls directly. |
| `implies_drivers` | Driver string literals passed immediately after `connect` or `connect_binding` (e.g. `["postgresql", "postgres"]`) that auto-link this component. |
| `plugin` | Path (relative to the component directory, or absolute) to a 3rd-party shared database driver plugin (`.so`/`.dylib`) implementing `LlmDriverV1` (`include/llmlang_driver.h`), auto-loaded at startup before `main()`. |
| `implies_prefixes` | String literal prefixes (such as URI schemes like `["gs://"]`) that auto-link this component. |
| `implies_imports` | Module/symbol patterns (`"module:symbol"` or `"module:*"`, e.g. `["http:get", "http:post", "http:fetch", "otel:*"]`, `["http:https_serve"]`, `["cms:*"]`) that auto-link this component. The `http method url body` expression maps internally to `http:fetch`, and `oe` maps to `otel:*`. |

#### External Driver Registration (`-I`) & 3rd-Party Dynamic Plugins (`LlmDriverV1`)
To add a custom component or database driver without recompiling `llmlang`, place `<id>/component.toml` + `<id>.llmi` in any directory passed via `-I`. Two mechanisms are supported:

1. **Dynamic C ABI Shared Library (`plugin`):** Implement `LlmDriverV1` against [include/llmlang_driver.h](../include/llmlang_driver.h) and declare `plugin` in `component.toml`:
   ```toml
   name = "custom"
   plugin = "libllm_driver_custom.so"
   implies_drivers = ["custom"]
   ```
   Plugins can also be loaded via `LLM_DB_DRIVER_PATH` (env var) or `I db load_driver` at runtime; see [driver-sdk.md](./driver-sdk.md) for the complete ABI, security checks, and build instructions.
2. **Source/Static Component (`rust = true` or `sources`):**
   ```toml
   name = "valkey"
   rust = true
   init = "valkey_component_register"
   implies_drivers = ["valkey", "redis"]
   ```

When compiling, `llmlang components` scans manifests across `-I` paths in order (earlier `-I` wins when two directories define the same `name` or driver trigger) and links or auto-loads matching components whenever `connect "<driver>" ...` or `connect_binding "<driver>" ...` appears. Core runtime symbols are preserved against linker dead-code stripping via whole-archive flags in [llm-clang](../llm-clang) (`-Wl,--whole-archive` on Linux, `-Wl,-force_load` on macOS), while opt-in static plugin components register through generated constructors from `component.toml`'s `init` key; when selecting a static driver dynamically from `env`, import its `enabled` symbol explicitly (`I pg enabled`, `I sqlite enabled`, `I duckdb enabled`, `I store_gcs enabled`), or use `I db load_driver` / `LLM_DB_DRIVER_PATH` for dynamic 3P plugins.

### Builtin and implied components

The core runtime links only libc (and libdl, libpthread where separate), plus the core Rust staticlib (`bytes`, `join`, `json`, `db`, `memory`, `http`, `tasks`). Opt-in components declare their auto-implication triggers in `component.toml` and `llm-clang` adds them automatically when a program's code uses them:

| Component | Backing Library | Auto-linked via `component.toml` when source has |
|---|---|---|
| `fetch` | Rust (`ureq` + OpenSSL 3) | `I http get`, `I http post`, `I http fetch`, the `http method url body` expression, `oe`, `I otel`; and as a dependency of `jose`, `oauth`, and `store_gcs` |
| `oauth` | Rust (`fetch` + `crypto` + `jose` + OpenSSL 3) | `I oauth ...` (`discover`, PKCE/Auth Code, `verify_id_token`, cached M2M grants) |
| `tls` | Rust (OpenSSL 3) | `I http https_serve` |
| `crypto` | Rust (OpenSSL 3) | `I crypto ...`, `I cms ...` |
| `sqlite` | Rust (`rusqlite` + `libsqlite3`) | literal `"sqlite"` passed to `connect`/`connect_binding`, or `I sqlite enabled` |
| `pg` | Rust (`postgres-protocol` + OpenSSL 3) | literal `"postgresql"` or `"postgres"` passed to `connect`/`connect_binding`, or `I pg enabled` |
| `duckdb` | Rust (DuckDB C API) | literal `"duckdb"` passed to `connect`/`connect_binding`, or `I duckdb enabled` |
| `redis` | Rust (RESP + OpenSSL 3) | literal `"redis"` or `"valkey"` passed to `connect`/`connect_binding`, or `I redis ...` / `enabled` |
| `mongodb` | Rust (`OP_MSG` + BSON + OpenSSL 3) | literal `"mongodb"` or `"mongo"` passed to `connect`/`connect_binding`, or `I mongodb ...` / `enabled` |
| `compute` | Rust (dynamic CUDA PTX / Vulkan SPIR-V) | `I compute ...` (`enabled`, `backend`, `device`, `status`, `set_threshold`, `stats`) |
| `store_gcs` | Rust (`fetch` + OpenSSL 3) | literal `"gs://..."` URL prefix, or `I store_gcs enabled` |

The core reaches them through hooks the components set at startup. A program that selects a driver or storage URL from a runtime value (`connect env "DB_DRIVER" ...`) must import `I <driver> enabled`; otherwise `connect` fails with 501 and a message naming that import. `@4 fetch method url headers body` returns `"<status>\n<body>"` (or `""` on transport error, up to 32 `\n`-separated `"Name: value"` request headers). Otel spans with no `fetch` linked are printed to stdout with a one-time warning. `llm-clang` always searches this checkout's `lib/` for components, and the build plan fails with E019 if one cannot be found.

Effect on a server that uses only PostgreSQL (`tests/integration/pg/ap_ledger.llm`): because `pg` is pure Rust over OpenSSL 3 (no `libpq` or `libcurl`), its shared-library closure on Linux is just OpenSSL + libc (**7 libraries, ~10.6 MiB** — down from 40 libraries / 24.1 MB in v0.5.0). `tests/link/run_link_tests.sh`, run by `llm-test`, runs 11 closure and auto-implication checks across components (including `pg_auto` without `I pg enabled`).

Build requirements: OpenSSL 3 development files (`libssl-dev` on Debian/Ubuntu, `openssl-devel` on Fedora/RHEL, `openssl-dev` on Alpine, `brew install openssl@3` on macOS) for `tls`, `crypto`, `fetch`, `pg`, `redis`, `mongodb`, `jose`, `oauth`, and `store_gcs`; `libsqlite3` for `sqlite`; and `lib/duckdb/fetch_libduckdb.sh` for `duckdb`. Neither `libcurl`, `libpq`, nor `mbedtls` is required.

## 2. Errors

Components return a failure value (`0` for handles and strings, `-1` or `0` for counts) and set a per-task last error with an HTTP-style code:

```llm
I err code
I err msg

: deny:int req:handle
    L c @0 code
    L m @0 msg
    @4 reply > req $ c "Content-Type: text/plain" $ m
```

| Code | Meaning across components |
|---|---|
| 400 | Bad input: malformed token, invalid key, bad SQL, bad URL. |
| 401 | Token rejected: signature, expiry, issuer, audience. |
| 404 | Object or file not found. |
| 409 | Conflict: unique, foreign key or CHECK violation; finished transaction. |
| 412, 416 | Precondition failed; range not satisfiable. |
| 413 | Over a configured size limit. |
| 501 | Not supported by this backend (for example `signed_url` on `file://`). |
| 502 | Upstream returned corrupt data (CRC32C mismatch). |
| 503 | Dependency unavailable: database down, pool exhausted, GCS outage, JWKS unreachable. Retryable. |
| 504 | Upstream timeout (PostgreSQL statement timeout). |

The last error is per task, like `errno`. Core runtime and component operations (`file`, `io`, `sr`, `num`, `json`, `db`, `pg`, `crypto`, `tls`, `jose`, `store`, `multipart`) clear the per-task error on success (or reset it explicitly with `I err clear`), so `? @0 code` checks the outcome of the immediately preceding operation reliably.

`I num int` parses a decimal integer strictly (optional sign, digits only, no whitespace, range-checked); `I num float` parses a finite IEEE 754 `f64`; `I num money` parses an exact decimal string (up to 4 decimal places) directly to `money`; `I num to_money` / `to_float` convert explicitly between `f64` and `money`. Bad input returns `0` / `0.0` and sets error 400 (see [user-guide.md](./user-guide.md#money-and-floating-point-conversions)).

### 2a. `fetch`: Outbound HTTP/1.1 Client (Rust, `ureq` + OpenSSL 3)

Linked automatically by `I http get`, `I http post`, `I http fetch`, the `http method url body` expression, `oe`/`I otel`, or as a dependency of `jose`/`store_gcs`:

```llm
I http get             // url -> body string ("" on error)
I http post            // url body -> body string ("" on error)
I http fetch           // method url headers body -> "<status>\n<body>" ("" on transport error)
```

* **`http fetch` wire format:** Accepts up to 32 `\n`-separated `"Name: value"` headers and returns `"<status>\n<body>"` (e.g. `"200\n{\"ok\":true}"`), or `""` on transport error. Extract the HTTP status via `sp $ res "\n" 0` and multi-line response bodies via `sf` + `ss`:
  ```llm
  L res @4 fetch "POST" $ url "Content-Type: application/json\nX-Req: 1" $ payload
  L nl sf $ res "\n"
  L status ss $ res 0 $ nl
  L body ss $ res + $ nl 1 - sl $ res + $ nl 1
  ```
* **Nonblocking Keep-Alive Pooling:** Each carrier thread owns a thread-local `ureq::Agent` over `TaskTcpStream` + OpenSSL 3 with TLS 1.2 minimum, configured idle pool limits (`32` total idle connections, `8` per host, `60s` max idle age), and `HEAD` response draining so TCP/TLS connections are reused across sequential requests without cross-carrier lock contention. Default response body cap is `64 MiB` (`DEFAULT_MAX_RESPONSE`).
* **SSRF Protection:** DNS resolution and TCP connections block private, loopback, CGNAT, link-local/`169.254.169.254`, IPv4-mapped IPv6, NAT64, and 6to4 addresses by default (`403` error). Trusted internal hosts can be opted in via `LLM_FETCH_ALLOW_HOSTS` (comma-separated hostnames/IPs, preferred) or `LLM_FETCH_ALLOW_PRIVATE_NET=1`; `store_gcs` GCE metadata auth sets internal `allow_private` automatically.

### 2b. `tls` and `crypto`: Server TLS & EVP Cryptography (Rust, OpenSSL 3)

Both `lib/tls` (`I http https_serve`) and `lib/crypto` (`I crypto {sign, verify, encrypt, decrypt, random_bytes, sha256, hmac_sha256, ct_eq, ct_eq_bytes}`, `I cms unwrap`) are Rust crates built directly on system OpenSSL 3 EVP inside `lib/llm-components` (replacing legacy `mbedtls`): TLS 1.2/1.3 server handshakes yield on `WantRead`/`WantWrite` over the task reactor, and all symmetric/asymmetric/CMS primitives obey OpenSSL 3 FIPS provider rules.

## 3. `jose`: Token Verification and Signing (Rust)

```llm
I jose verify_iap      // token audience -> claims (0 on failure, 401)
I jose verify          // token issuer audience -> claims, keys via OIDC discovery
I jose verify_jwks     // token jwks_url issuer audience -> claims
I jose sign_rs256      // claims_json pem kid -> compact JWS
I jose claim           // claims name -> string claim value
```

Only ES256 and RS256 are accepted. `kid` is required; `iss` and `aud` must match exactly; `exp` is required and `nbf` and `iat` are honored with bounded clock skew. JWKS documents are cached process-wide, fetched single-flight, refreshed on `Cache-Control: max-age` (clamped to 60..86400 s), served stale while the endpoint is down, and refetched for an unknown `kid` at most once per `JOSE_JWKS_MIN_REFRESH_S`.

| Variable | Default | Purpose |
|---|---|---|
| `JOSE_IAP_JWKS_URL` | `https://www.gstatic.com/iap/verify/public_key-jwk` | IAP key set. |
| `JOSE_IAP_ISSUER` | `https://cloud.google.com/iap` | Expected IAP issuer. |
| `JOSE_CLOCK_SKEW_S` | 60 (max 300) | Allowed clock skew. |
| `JOSE_JWKS_MIN_REFRESH_S` | 30 | Minimum interval between unknown-`kid` refetches. |
| `JOSE_ALLOW_INSECURE_HTTP` | unset | `1` permits `http://` key URLs (tests only). |

Keys come from the JWK set and are checked before use: EC keys must be P-256 points on the curve, RSA keys 2048 to 8192 bits. ES256 signatures must use the RFC 7518 raw form; DER-encoded signatures are refused. All cryptography goes through OpenSSL 3 EVP, so the FIPS provider covers it (`tests/integration/run_fips_check.sh`).

Legacy `jose_legacy_*` entry points and the `lib/jwt.llm` wrapper are disabled/removed by default; rebuild `llm-jose` with the `legacy-jwt` Cargo feature only if migrating old callers.

## 3a. `oauth`: OIDC Discovery, PKCE, and Cached M2M Token Flows (Rust)

Opt-in component (`depends = ["fetch", "crypto", "jose"]`, zero extra native dependencies beyond OpenSSL 3) providing protocol-level OIDC/OAuth 2.0 building blocks without bundling session stores, cookies, CSRF tokens, or app RBAC policy:

```llm
I oauth discover            // issuer_url -> cached OIDC discovery JSON (0 on error)
I oauth pkce_verifier       // -> 43-char CSPRNG URL-safe verifier
I oauth pkce_challenge      // verifier -> S256 base64url challenge
I oauth authorize_url       // auth_ep client_id redirect_uri scope state nonce challenge -> URL
I oauth exchange_code       // token_ep client_id secret code redirect_uri verifier -> token JSON
I oauth verify_id_token     // id_token issuer audience expected_nonce -> claims JSON (ct nonce check)
I oauth client_credentials  // token_ep client_id secret scope -> cached access_token
I oauth jwt_bearer          // token_ep assertion -> cached access_token
I oauth jwt_bearer_rs256    // token_ep iss sub scope pem kid -> cached access_token
I oauth refresh_token       // token_ep client_id secret refresh_token -> cached access_token
I oauth cache_clear         // -> 1 (flushes discovery and token caches)
```

* **Discovery & M2M Caching:** Discovery metadata and M2M `access_token` responses are cached process-wide with single-flight refresh (`AtomicBool`, no mutex held across `rt::fetch`). M2M cache keys use SHA-256 over parameter tuples, and tokens inside `OAUTH_TOKEN_SKEW_S` (default `60`, max `300`) trigger proactive refresh; `refresh_token` preserves rotated upstream refresh tokens in its cache slot.
* **Security:** All endpoints require `https://` unless `OAUTH_ALLOW_INSECURE_HTTP=1` (tests only); discovery requires exact OIDC `issuer` match; `verify_id_token` enforces ES256/RS256 via `jose`, `azp` on multi-audience tokens, and constant-time `nonce` comparison (`OPENSSL` `CRYPTO_memcmp`); `jwt_bearer_rs256` zeroizes PEM buffers after signing.

## 4. `spool`: Managed Upload Files (Rust)

```llm
I spool from_body      // req -> spool handle holding the raw request body
I spool create         // -> empty spool handle
I spool write          // spool bytes -> bytes written
I spool size           // spool -> size
I spool path           // spool -> filesystem path
I spool contents       // spool max -> Bytes (0 and 413 when larger than max)
```

Spool files live in `LLM_SPOOL_DIR` (default `$TMPDIR/llm-spool-<uid>`), which must be a `0700` directory owned by the process user. Files are created `0600` with `O_EXCL` and random names. Dropping a handle deletes its file unless a consumer (`store put_file`) moved it. Files older than `LLM_SPOOL_MAX_AGE_S` (default 3600) are swept at startup.

## 5. `multipart`: Form Uploads (Rust)

```llm
I multipart parse          // req -> form (streams the body; file parts go to spool files)
I multipart field          // form name -> string value
I multipart file           // form name -> spool handle (0 when absent)
I multipart filename       // form name -> client file name, path components stripped
I multipart content_type   // form name -> part content type
I multipart part_size      // form name -> size in bytes
I multipart count          // form -> number of parts
```

| Variable | Default | Purpose |
|---|---|---|
| `LLM_MULTIPART_MAX_PARTS` | 32 | Maximum parts per form. |
| `LLM_MULTIPART_MAX_FIELD` | 65536 | Maximum size of a non-file field. |
| `LLM_MULTIPART_MAX_HEADER` | 8192 | Maximum part header size. |

The request body limit (`LLM_HTTP_MAX_BODY`, default 10 MiB) applies first: an oversized upload gets 413 before the handler runs.

## 6. `store`: Object Storage (Rust) and `store_gcs` (Rust)

```llm
I store open           // url -> store ("file:///srv/archive", "gs://bucket/prefix")
I store open_binding   // binding name -> store (Service Binding, type gcs or file)
I store put_file       // store key spool content_type -> 1 (moves the spooled file)
I store put_bytes      // store key data content_type -> 1
I store get_bytes      // store key max -> Bytes
I store get_range      // store key offset length -> Bytes
I store get_file       // store key -> spool handle
I store stat           // store key -> JSON {key, size, content_type, crc32c, generation}
I store list           // store prefix page_token -> JSON {items: [{key, size}], next_page_token}
I store delete         // store key -> 1
I store signed_url     // store key method expiry_s -> URL (GET, PUT or HEAD; 1..604800 s)
I store get_range_at   // store key offset len generation -> Bytes (offset -1: last len bytes)
I store get_tail       // store key n -> the last n bytes (all of it when shorter)
I store reader         // store key -> reader pinned to the current generation
I store next_chunk     // reader -> next chunk as Bytes; empty Bytes at the end
I store read_at        // reader offset len -> Bytes from the pinned version
I store read_tail      // reader n -> last n bytes of the pinned version
I store reader_size    // reader -> object size
I store reader_generation // reader -> the pinned generation
```

**Consistent reads.** A parser that reads a file in several ranges (a PDF trailer, then the objects it points to; a ZIP central directory, then entries) must not mix two versions when someone re-uploads in between. `stat` returns a `generation` that changes on every write; `get_range_at` with that generation fails with 412 once the object has changed (`""` reads any version). A `reader` captures the generation when it opens and applies it to every read, so all of its reads come from one version or fail with 412. On GCS this is `ifGenerationMatch`; on `file://` the generation is inode, mtime (ns) and size, and each read checks it on the same open descriptor it reads from.

**Streaming.** `next_chunk` reads `LLM_STORE_READ_CHUNK` bytes at a time (default 1 MiB, at least 4 KiB, at most `LLM_STORE_MAX_DOWNLOAD`), so objects larger than the download cap can be processed with one chunk in memory. The task parks while each chunk arrives (GCS) or reads it directly (file). Chunks are fetched one at a time on demand; there is no read-ahead.

Keys are relative paths of at most 1024 bytes: no leading or trailing `/`, no empty, `.` or `..` segments, no control characters or backslashes, and no segment starting with `.llm-` (reserved for backend metadata). Violations return 400. Every write carries a CRC32C.

**`file://` backend.** Writes go to a temp file, are fsynced on the blocking pool and renamed into place. Every path is resolved and confined to the root (symlink escapes return 403). Metadata lives in a `.llm-meta/` sidecar. `signed_url` returns 501.

**`gs://` backend** (`I store_gcs enabled`). Credentials follow Application Default Credentials order: `?credentials=<key file>` on the URL, then `GOOGLE_APPLICATION_CREDENTIALS`, then the metadata server. Access tokens are cached process-wide per credential and refreshed once on 401. Uploads at or below the resumable threshold are single requests; larger ones are resumable and resume from the committed offset after a failed chunk. A CRC32C mismatch deletes the object and returns 502. Signed URLs (V4) need a service-account key; metadata-server credentials return 501.

| Variable | Default | Purpose |
|---|---|---|
| `LLM_STORE_MAX_DOWNLOAD` | 64 MiB | Cap for `get_bytes` and `get_file`. |
| `LLM_STORE_LIST_PAGE` | 1000 | Page size for `list`. |
| `LLM_STORE_READ_CHUNK` | 1 MiB | Chunk size for `next_chunk`. |
| `STORE_GCS_RESUMABLE_THRESHOLD` | 8 MiB | Above this, uploads are resumable. |
| `STORE_GCS_CHUNK_BYTES` | 8 MiB | Resumable chunk size, rounded to 256 KiB. |
| `STORE_GCS_RETRIES` | 4 | Attempts for transport errors, 408, 429 and 5xx. |
| `STORE_GCS_RETRY_BASE_MS` | 100 | Exponential backoff base. |
| `STORE_GCS_ENDPOINT` | `https://storage.googleapis.com` | API endpoint (emulators, tests). |

## 7. Database Connectors (`sqlite`, `pg`, `duckdb`, `redis`, `mongodb`, 3P Plugins)

SQLite, PostgreSQL (`pg` — pure Rust over OpenSSL 3, connection pooling, `PG_*` settings, SQLSTATE mapping, pinned transactions), DuckDB analytics (`duckdb` — blocking pool offload, `DUCKDB_*` settings, `lib/duckdb/fetch_libduckdb.sh`), Redis / Valkey (`redis` — pure-Rust pooled RESP2/RESP3 + OpenSSL 3), MongoDB (`mongodb` — pure-Rust pooled `OP_MSG` + BSON + SCRAM-SHA-256 + OpenSSL 3), Kubernetes Service Bindings, named SQL parameters (`:name`), and row helpers (`db insert`, `db get`, `jn`) are documented in the canonical database guide: [databases.md](./databases.md). For 3rd-party `dlopen` plugins (`LlmDriverV1`), see [driver-sdk.md](./driver-sdk.md).

## 8. Language Pitfalls Found While Building Components

These apply to all llmlang code, and most often surface when using components.

- **Reserved exact-word keywords.** `N`, `G`, `S`, `M`, `X`, `L`, `I`, `R`, and `match` are exact-word keywords (`E002` when used as an identifier name); multi-character names starting with uppercase letters (like `InvoiceRow`, `StoredFile`, `Ledger`) are valid.
- **Parameters bind by shape field order for `?`, or by name for `:name`.** A params shape `# BlobIn sku:str image:bytes` binds `sku` to the first `?` placeholder. Prefer named parameters (`:sku`, `:image`) in literal SQL so field order cannot silently drift (checked at compile time with E025).
- **Query result cells live with their result set (`S` drops replaced cells immediately).** `G` borrows the cell without copying it; returning a `G` cell past its owner's scope automatically duplicates it (`llm_dup`), while overwriting a `str`/`bytes` cell with `S` immediately drops the old cell — do not hold a borrowed `G` reference across an overwriting `S` on the same slot.
- **Shapes and types are mandatory and checked.** Missing or unknown types fail with `E022`, type mismatches (including `G`/`S` on a non-shape value) fail with `E024`, and `map`/`flt` on a non-shape fail with `E006`. Values from `N`, `ju`, `db query`, `db get`, `jn`, shape-typed parameters (`b:Bill`), and typed function returns all preserve their shape.

## 9. Compute Offloading (`compute`: CUDA PTX & Vulkan SPIR-V)

Pure scalar `map` kernels over `int` and `f64` columns are automatically lowered into LLVM CPU SIMD loops (`noalias` + `!llvm.loop.vectorize.enable`) for every program, with zero external dependencies. Importing `I compute ...` (`enabled`, `backend`, `device`, `status`, `set_threshold`, `stats`) adds PTX 7.0 + SPIR-V 1.3 descriptors and dispatches eligible large maps (`>= LLM_COMPUTE_MIN_ELEMENTS`, default `65536`) to CUDA (`libcuda.so.1`) or Vulkan (`libvulkan.so.1` / system `libvulkan.1.dylib`) when present, transparently falling back to CPU SIMD when no GPU is present or on arithmetic traps (`LLM_COMPUTE=auto|simd|cuda|vulkan|off|require`).
