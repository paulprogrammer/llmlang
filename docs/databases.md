# LLMLang Database Connectors Reference Guide

This guide details the syntax, architectural design, memory lifecycle, and usage rules for database connectivity in `llmlang`. It is structured to help an LLM write, parse, and debug `llmlang` database operations.

---

## 1. Import Signatures

Every source file using database operations imports the needed symbols from the built-in `db` module (arity and return types are resolved automatically from the compiler's built-in `db` signature):

```llm
I db connect
I db connect_binding
I db query
I db exec
I db insert
I db get
I db error
I db load_driver
I db null
I db is_null
```

* **`connect` (arity 2)**: Establishes a direct driver connection (returns `handle`).
* **`connect_binding` (arity 2)**: Resolves connection credentials via Kubernetes Service Bindings (returns `handle`).
* **`query` (arity 4)**: Performs parameterized `SELECT` queries and returns a Struct-of-Arrays (SoA) instance.
* **`exec` (arity 3)**: Runs mutating SQL statements (`INSERT`, `UPDATE`, `DELETE`, `CREATE`).
* **`insert` (arity 3)** / **`get` (arity 4)**: Shape-driven row helpers (see §5 B4).
* **`error` (arity 1)**: Retrieves the last error message from the connection handle.
* **`load_driver` (arity 1)**: Dynamically loads a 3rd-party `LlmDriverV1` shared-library driver at runtime from an absolute `.so`/`.dylib` path (`1` on success, `0` with `I err code` on failure).
* **`null` (arity 0)** / **`is_null` (arity 1)**: SQL `NULL` sentinel constructor and predicate.

---

## 2. Memory Lifecycle and Resource Ownership

1. **Linear Connection Resources**:
   - Connection handles returned by `connect` and `connect_binding` are tracked as managed `handle` values (`RT_TYPE_DB`).
   - The variable storing the connection (e.g., `L conn ...`) is an **affine resource**.
   - **No Explicit Close Needed**: The compiler generates an automatic drop (`llm_drop`) when the connection variable leaves scope or unwinds on panic, closing the underlying driver handle (and rolling back any uncommitted transaction).

2. **Result Sets Own Their Cells**:
   - The text, `Bytes`, and `NULL` cells a `query` or `get` returns belong to the result set and are freed with it when its binding leaves scope.
   - `G` reads a cell without copying it. Read it as often as needed and pass it to functions freely; returning a `G` cell past its result set's scope (from a function or `L` block) automatically duplicates it (`llm_dup`). Avoid keeping a borrowed `G` binding across an overwriting `S` on the same slot (which immediately drops the replaced cell).

3. **Exact Value Tracking & Schema-Driven SoA (No Garbage Collector)**:
   - Every heap string, `Bytes`, SoA result set (`RT_TYPE_SOA`), and connection handle carries an `LlmRtHeader` directly before its payload for lock-free atomic reference counting (`lib/memory`); compiler string literals, `I io` handles, and `I db null` carry `LLM_RT_IMMORTAL` headers.
   - SoA instances carry trailing column-type tags (`SOA_COL_INT`/`F64`/`STR`/`BYTES`), so drivers classify integer, numeric, text, `Bytes`, and `NULL` parameters directly from the schema without side tables or pointer-floor guessing.

---

## 3. Shape Declarations

Before performing database operations, declare target shapes representing records and query parameters. Shapes map positionally to query parameters and output columns.

```llm
// Output schema representing database rows
X # User id:int name:str age:int

// Query parameters shape for positional bindings
X # QueryParams min_age:int

// Dummy parameter shape (required if an operation takes no parameters)
X # DummyParams val:int
```

---

## 4. Connection Rules

### A. Direct Connection (`connect`)
* **Syntax**: `L conn @2 connect <driver: string> <connection_string: string>`
* **Supported Drivers**: `"sqlite"`, `"postgresql"` / `"postgres"`, `"duckdb"`, `"redis"` / `"valkey"`, `"mongodb"` / `"mongo"`, plus any dynamically loaded 3rd-party driver plugin (`LlmDriverV1`) via `I db load_driver`, `LLM_DB_DRIVER_PATH`, or `-I <dir>/<drv>/component.toml` `plugin` (see [driver-sdk.md](./driver-sdk.md)); unknown unlinked drivers return `0` with error code `501`.
* **Auto-linking database drivers:** passing the literal driver name (`"sqlite"`, `"postgresql"`, `"postgres"`, `"duckdb"`, `"redis"`, `"valkey"`, `"mongodb"`, `"mongo"`) to `connect` or `connect_binding` links that driver automatically via its `component.toml` manifest (`implies_drivers`). When the driver name comes from runtime configuration (`connect env "DB_DRIVER" ...`), add `I <driver> enabled` (`sqlite`, `pg`, `duckdb`, `redis`, or `mongodb`); without it, `connect` fails with 501.
* **Example**:
  ```llm
  L conn @2 connect "sqlite" "sqlite://prod.db"
  ```
  *(Note: The sqlite driver strips the `sqlite://` prefix to open the filepath directly).*

### B. Kubernetes Service Bindings (`connect_binding`)
* **Syntax**: `L conn @2 connect_binding <driver: string> <binding_name: string>`
* **Behavior**: Reads credentials projected in `/bindings/<binding_name>/` (configurable via `SERVICE_BINDING_ROOT` environment variable).
* **Example**:
  ```llm
  L conn @2 connect_binding "sqlite" "db-primary"
  ```
* **Credential Resolution Rules**:
  - The runtime checks for file keys `url` or `connection-string`. If found, it uses them directly.
  - If not found, it parses `database`, `path`, `host`, `port`, `username` (or `user`), and `password` files to construct the driver's connection string dynamically.

---

## 5. Parameterized Queries and Mutation

### A. Executing Queries (`query`)
* **Syntax**: `L results @4 query $ conn <sql: string> <shape_name: string> $ params_soa`
* **Rules**:
  1. The 3rd parameter must be the **exact string name of the target shape** (e.g., `"User"`). The compiler matches this shape name at compile time to inject its comma-separated fields.
  2. The 4th parameter must be a reference to an instance of the parameters shape (`$ params_soa`). Positional parameters (`?`) map in field order, or use `:name` named parameters (see §5 B2).
* **Return Value**: Returns a Struct-of-Arrays (SoA) layout. Use the index-based retrieval operator `G` to fetch fields.
* **Example**:
  ```llm
  L qp N QueryParams 1
  . S $ qp min_age 0 30
  L results @4 query $ conn "SELECT id, name, age FROM users WHERE age > :min_age" "User" $ qp
  ```

### B. Executing Mutations (`exec`)
* **Syntax**: `L affected @3 exec $ conn <sql: string> $ params_soa`
* **Rules**:
  1. Executes write/command operations (`INSERT`, `UPDATE`, `DELETE`, `CREATE`).
  2. Always requires a parameters shape instance. If no parameters are needed, instantiate a `DummyParams` shape with a length of `1` and pass it.
* **Return Value**: An integer representing rows affected, or `-1` on error.
* **Example**:
  ```llm
  L dummy N DummyParams 1
  . S $ dummy val 0 0
  L affected @3 exec $ conn "DELETE FROM users" $ dummy
  ```

### B2. Named Parameters (`:name`)
`?` binds params fields by position. In a literal SQL string, `:name` binds the params field of that name instead; a name may repeat and the order is free:
```llm
# BillFilter min_cents:money vendor:str
L rows @4 query $ db "SELECT number FROM bills WHERE vendor = :vendor AND cents >= :min_cents OR payee = :vendor" "BillRow" $ f
```
* The compiler rewrites `:name` to `?N` (N = the field's position) and checks every name against the params shape: a typo, or mixing `:name` with `?` in one statement, fails with **E025**.
* Fields the SQL never names are fine (sent as NULL where the driver needs a value).
* In a helper function, type the params parameter with its shape (`: find:BillRow db:handle f:BillFilter`) so `:name` resolves directly against that shape; when a value has `any_shape`, `:name` resolves only if every shape holding those fields puts them at the same positions (else E025).
* Not placeholders: `::` casts, `[1:2]` slices, anything in quotes, comments or dollar quotes. Non-literal SQL (built with `sc` or read from config) is not rewritten; use `?` there.
* Drivers: SQLite takes `?N` natively, pg sends `$N`, DuckDB renumbers densely before preparing.

### B3. Typed Rows, Row JSON (`jpo`/`jpa`), and Raw Multiline SQL (`"""..."""`)
Typed row shapes (`# BillRow number:str cents:money approved:bool meta:json`) drive:
* **`jp` / `jpo` / `jpa` / `ju`**: `jp` serializes columnar JSON (`{"number":[...],...}`), `jpo $ rows 0` serializes a single row object (`{"number":...}`), and `jpa $ rows` serializes a JSON array of objects (`[{...},...]`, `"[]"` if empty). `:json` fields splice valid JSON strings verbatim (or `null` when `0`/unset/invalid JSON), enabling nested DTOs from `jpo`/`jpa` without SQL `json_build_object(...)`. `ju` validates JSON inputs (400 naming the field). See [LLM_SPEC.md §3b](../LLM_SPEC.md#3b-typed-json-and-named-parameters). A typed numeric field receiving text from the driver (pg `numeric`, `CAST(... AS VARCHAR)`) is parsed according to its declared type.
* **Raw multiline SQL (`"""..."""`)**: Write multi-line SQL queries with unescaped quoted identifiers (`"Ticket"."id"`) verbatim inside triple double-quotes (`"""..."""`). Because it produces a compile-time constant string, `:name` named-parameter rewriting and `E025` checking work directly inside `"""..."""` blocks.

### B4. Row Helpers (`insert`, `get`) and `jn`
For the two most repetitive statements the compiler writes the SQL from the shape:
```llm
I db insert
I db get
# Remittance vendor_id:int number:str paid_cents:int ref:str
# RemitKey vendor_id:int ref:str
# RemitView number:str paid_cents:int
L n @3 insert $ tx "remittances" $ rows          // INSERT INTO remittances (vendor_id, number, paid_cents, ref) VALUES (?1..?4), once per row
L got @4 get $ db "remittances" "RemitView" $ k  // SELECT number, paid_cents FROM remittances WHERE vendor_id = ?1 AND ref = ?2
```
`insert` returns the rows inserted or -1 at the first failing row ("row N" in `I err msg`); pass a `pg begin` handle to make the batch atomic. `jn $ lines $ bills "number" "Remittance"` joins rows that do not share a database (a JSON payload against query results). Everything else (ordering, ranges, aggregates, joins inside one database, upserts) stays raw SQL through `query`/`exec`. Details and the assumptions behind them: [design/SPEC-db-helpers.md](./design/SPEC-db-helpers.md).

### C. Error Checking (`error`)
* **Syntax**: `L err_msg @1 error $ conn`
* **Behavior**: Obtains the last driver-specific error. Returns an owned string (returns `""` if no error occurred).
* **Example**:
  ```llm
  L err_msg @1 error $ conn
  ```

---

## 6. Critical Syntax Pitfalls for LLMs

* **Use `G` for Retrieving, Never `S`**:
  When reading query fields, use the `G` (Get) operator. Using `S` (Set) causes the parser to consume the remainder of the file as part of the Set node operand, resulting in nested syntax issues.
  - **Correct**: `L bob_name G $ results name 0`
  - **Incorrect**: `L bob_name S $ results name 0`
* **Dummy Parameters Mandatory**:
  You cannot pass `0` or null values for the parameter argument in `query`/`exec`. Always pass an initialized shape instance.
* **Positional (`?`) vs. Named (`:name`) Binding**:
  With `?`, placeholders bind positionally in shape field order. In literal SQL, prefer `:name` parameters (§5 B2) so the compiler verifies field names against the params shape (E025).
* **Call Imported Symbols Directly (No Module Prefix or `llm_` Prefix)**:
  After `I db connect`, call `@2 connect ...` — do not write `@2 db connect` or `llm_db_connect`.

---

## 7. Driver v2: Cell Types, NULL and Errors

Drivers follow one set of conventions (SQLite, PostgreSQL and DuckDB implement them):

| SQL value | llmlang cell |
|---|---|
| Integer, boolean | `i64` (booleans as `1` / `0`) |
| Text, `REAL`, `NUMERIC`, timestamps, UUID, JSON | String in the database's own text form. `NUMERIC(14,2)` `6123.45` stays `"6123.45"`; no binary float rounding. |
| `BLOB` / `bytea` | Bytes |
| `NULL` | The NULL sentinel: test with `@1 is_null $ v`; it also reads as `""` |

Parameters may be integers, strings, Bytes (bound as binary) or `@0 null`. Trailing SoA column-type tags distinguish integers from text/`Bytes` deterministically, so integers of any 64-bit value bind safely as integers.

```llm
I db null
I db is_null
I err code

. S $ p note 0 ? = sl $ note 0 @0 null $ note   // empty input -> SQL NULL
L n @3 exec $ db "INSERT ..." $ p
? lt $ n 0
    @0 code        // 409 constraint, 503 busy/unavailable, 400 bad SQL, 500 other
    ...
```

Failed `query` and `exec` calls also set the per-task last error (`I err code`, `I err msg`), which carries an HTTP-style code. `I db error` still returns the connection's last message.

## 8. PostgreSQL (`pg`: Pure Rust over OpenSSL 3)

Passing literal `"postgresql"` or `"postgres"` to `connect`/`connect_binding` auto-links `pg` (or import `I pg enabled` for dynamic URLs/drivers, plus transaction/stats helpers below), then connect with a URL:

```llm
I pg enabled
I pg begin             // db -> transaction handle (use with db query / db exec)
I pg commit            // tx -> 1, or 0 with 409 when the transaction had failed
I pg rollback          // tx -> 1
I pg stats             // db -> JSON {max, open, idle, in_use, waiting, created, timeouts}

L db @2 connect "postgresql" "postgresql://ap:secret@db.internal:5432/ledger?sslmode=verify-full&sslrootcert=/etc/ssl/db-ca.pem"
```

* **Nonblocking reactor I/O & OpenSSL 3 FIPS:** Implemented in pure Rust (`postgres-protocol` v3 wire protocol + SCRAM-SHA-256 + OpenSSL 3 TLS 1.2+ directly over `TaskTcpStream` — no `libpq` dependency). Socket waits park the calling task so the server keeps serving other requests; hostname lookup runs on the blocking pool and TLS verifies the certificate against the hostname. Under OpenSSL's FIPS provider, SCRAM-SHA-256 and TLS use FIPS-approved algorithms (legacy `md5` password auth is not FIPS-capable). Omitting `sslmode=` / `PGSSLMODE` on TCP connections keeps `prefer` by default and logs a one-time `stderr` warning (plus another if the server declines TLS and falls back to plaintext); set `sslmode=verify-full` explicitly in production.
* **Placeholders:** `?` works as in SQLite and is rewritten to `$1, $2, ...` outside string literals, quoted identifiers, comments and dollar quotes. SQL that already uses `$n` is passed through unchanged; use that form when a query needs a jsonb `?` operator.
* **Pooling:** `connect` is cheap and lazy. Pools are process-wide, one per URL, and `PG_POOL_SIZE` (default 10) is the database concurrency limit: request number `PG_POOL_SIZE + 1` parks waiting for a free connection and returns `503` after `PG_ACQUIRE_TIMEOUT_MS`. Dead/closed idle connections are detected before reuse and replaced automatically; configuration errors surface on first `query`/`exec`.
* **Transactions:** autocommit by default. For multi-statement atomicity, check out a transaction handle (`pg begin`) and use it instead of `db`; dropping `tx` without `commit` rolls back:

```llm
L tx @1 begin $ db
? = $ tx 0
    @1 deny > req
    L n1 @3 exec $ tx "UPDATE ..." $ a
    ? lt $ n1 0
        @1 deny > req                    // tx dropped here: rolled back
        ? @1 commit $ tx
            @4 reply > req 200 "" "ok"
            @1 deny > req
```

`BEGIN`, `COMMIT` and `ROLLBACK` sent through `exec` on a pooled connection are rejected with `400` and rolled back so connections never return to the pool mid-transaction. Service Bindings with `type: postgresql` resolve through `connect_binding "postgresql" name` with percent-encoded credentials.

| Variable | Default | Purpose |
|---|---|---|
| `PG_POOL_SIZE` | 10 | Connections per URL (the concurrency limit). |
| `PG_ACQUIRE_TIMEOUT_MS` | 5000 | Wait for a free connection before 503. |
| `PG_CONNECT_TIMEOUT_MS` | 5000 | TCP, TLS and authentication. |
| `PG_STATEMENT_TIMEOUT_MS` | 30000 | Server-side `statement_timeout` (0 disables); expiry returns 504. |
| `PG_IDLE_TIMEOUT_S` | 300 | Idle connections older than this are closed. |
| `PG_MAX_ROWS` | 100000 | Larger result sets return 413; paginate instead. |

Errors carry SQLSTATE in the message (`pg: 23505: duplicate key value ...`): Class `23` maps to `409`, serialization failures/deadlocks to `503` (retryable), statement timeout to `504`, and syntax/data errors to `400`.

## 8a. DuckDB (`duckdb`: Analytics over the DuckDB C API)

Passing literal `"duckdb"` to `connect`/`connect_binding` auto-links `duckdb` (or import `I duckdb enabled` for dynamic drivers), then connect with a file path (or `:memory:`) and optional DuckDB settings:

```llm
I duckdb enabled
L db @2 connect "duckdb" "/srv/analytics/ap.duckdb?threads=4&memory_limit=2GB"
```

* **Use it for analytics,** not as the system of record: DuckDB allows one writing process per file, and a second process opening the same file gets `503`. Read-only replicas open with `?access_mode=READ_ONLY`. One database object opens per connection string (shared process-wide), with one DuckDB connection per handle.
* **Blocking offload & timeout:** Each statement runs on the blocking pool so long aggregations park only their own task while the server keeps answering other requests; a watchdog interrupts long queries at `DUCKDB_STATEMENT_TIMEOUT_MS` (`504`).
* **Placeholders & Cells:** Placeholders are `?` (with `:name` rewritten via positional binding). Files are queried in place (`read_csv(?, ...)`, `read_parquet(?)`). Types other than integers, text, and BLOB are wrapped as `SELECT #1, CAST(#2 AS VARCHAR), ... FROM (<sql>)` so `DECIMAL`, `DOUBLE`, `DATE`, `TIMESTAMP`, `UUID`, and nested types stay exact (`sum(amount)` over `DECIMAL(14,2)` stays `"1250.29"`). Statements that cannot be wrapped (`INSERT ... RETURNING` a `DECIMAL` column) return `400` asking for an explicit `CAST(... AS VARCHAR)`.
* **Transactions:** `BEGIN TRANSACTION` / `COMMIT` through `exec` on the same handle; dropping a handle mid-transaction rolls back.

| Variable | Default | Purpose |
|---|---|---|
| `DUCKDB_STATEMENT_TIMEOUT_MS` | 30000 | Interrupts a running statement (0 disables); expiry returns 504. |
| `DUCKDB_MAX_ROWS` | 100000 | Larger result sets return 413; aggregate or paginate instead. |

## 8b. Redis / Valkey (`redis`: Key/Value Store over RESP2/RESP3 + OpenSSL 3)

Passing literal `"redis"` or `"valkey"` to `connect`/`connect_binding` auto-links `redis` (or import `I redis enabled` for runtime-selected drivers), then connect via `redis://`, `rediss://`, `valkey://`, `valkeys://`, or `unix://`:

```llm
I db connect exec query
I redis get set del ttl expire incr ping stats
L r @2 connect "redis" "rediss://app:secret@cache.internal:6379/0?sslmode=verify-full"
```

* **Injection-safe RESP framing & TLS:** Every command argument is transmitted as a length-prefixed RESP bulk string (`$<len>\r\n<bytes>\r\n`), preventing CRLF/protocol smuggling. `rediss://` and `valkeys://` enforce TLS 1.2+ with `sslmode=verify-full` by default and reject `sslmode=disable`. Supports ACL `AUTH user pass` with legacy fallback for `"default"`.
* **Typed `I redis` operations:** `get`, `get_bytes` (returns `404` when key is missing), `set` / `set_bytes` (pass `ttl_s > 0` for `EX`), `del`, `ttl`, `expire`, `incr` (uses `INCR` for 1, `INCRBY` otherwise), `ping`, and `stats` (`{"max","open","idle","in_use","waiting","created","timeouts"}`).
* **`I db exec` / `I db query`:** Tokenizes commands and binds unquoted `?`, `?N`, or `$N` directly from the parameter shape as binary-safe bulk arguments. `query` projects scalar, pair (`HGETALL`, `ZRANGE ... WITHSCORES`), or nested array replies directly into the target SoA shape.

| Variable | Default | Purpose |
|---|---|---|
| `REDIS_POOL_SIZE` | 10 | Max pooled connections per connection URL (503 on exhaust). |
| `REDIS_ACQUIRE_TIMEOUT_MS` | 5000 | Max wait for a pooled connection (503). |
| `REDIS_CONNECT_TIMEOUT_MS` | 5000 | TCP/Unix/TLS connect timeout. |
| `REDIS_COMMAND_TIMEOUT_MS` | 15000 | Command read/write timeout (504). |
| `REDIS_MAX_BULK_BYTES` | 67108864 | Max RESP bulk string response size (64 MiB; 413 if exceeded). |

## 8c. MongoDB (`mongodb`: Document Store over `OP_MSG` + BSON + OpenSSL 3)

Passing literal `"mongodb"` or `"mongo"` to `connect`/`connect_binding` auto-links `mongodb` (or import `I mongodb enabled`), then connect via `mongodb://[user:pass@]host[:port][/db][?query]`:

```llm
I db connect query exec
I mongodb command find_json insert_one update_many delete_many ping stats
L m @2 connect "mongodb" "mongodb://app:secret@doc.internal:27017/ledger?tls=true&authSource=admin"
```

* **Structured binding & SCRAM-SHA-256:** Command templates accept unquoted `?`, `?N`, or `:name` placeholders inside JSON commands (`I db query` / `I db exec`) and bind parameter values directly into typed BSON nodes (`Double`/`Int64`/`String`/`Binary`) without string re-parsing, preventing NoSQL operator injection. Authentication uses SCRAM-SHA-256 (`PBKDF2-HMAC-SHA-256` + constant-time server verifier check) over OpenSSL 3 TLS 1.2+ (`verify-full` default when `tls=true`).
* **Typed `I mongodb` & cursor pagination:** `command`, `find_json`, `insert_one`, `update_many`, `delete_many`, `ping`, and `stats`. `db query` and `find_json` automatically drain `cursor.firstBatch` + `getMore` batches up to `MONGODB_MAX_ROWS` (exceeding issues `killCursors` and returns `413`), projecting scalar, binary, ObjectId hex, and dotted nested fields into the target SoA shape. Note: in JSON command literals passed to `db query`/`db exec`, put a space after `:` (`"ok": 1`) so `:name` parameter scanning does not treat unspaced keys as named SQL/BSON params.

| Variable | Default | Purpose |
|---|---|---|
| `MONGODB_POOL_SIZE` | 10 | Max pooled connections per connection URL (503 on exhaust). |
| `MONGODB_ACQUIRE_TIMEOUT_MS` | 5000 | Max wait for a pooled connection (503). |
| `MONGODB_CONNECT_TIMEOUT_MS` | 5000 | TCP/TLS connect timeout. |
| `MONGODB_COMMAND_TIMEOUT_MS` | 30000 | Wire command timeout (504). |
| `MONGODB_MAX_ROWS` | 100000 | Max cursor rows per query (issues `killCursors` and returns 413). |

| DuckDB error | Code |
|---|---|
| Constraint (primary key, `CHECK`, `NOT NULL`) | 409 |
| Parser, binder, catalog, conversion, out of range, read-only database | 400 |
| `read_csv`/`read_parquet` path with no files | 404 |
| Write-write conflict, out of memory, I/O, database locked by another process | 503 |
| Interrupted by the statement timeout | 504 |

**Getting `libduckdb`:** Linux distributions do not package `libduckdb`. `lib/duckdb/fetch_libduckdb.sh` downloads the pinned release (`2.0.1`) for Linux x86_64, Linux aarch64, or macOS, verifies its SHA-256, and writes `duckdb.pc` with an rpath into `target/deps/libduckdb-2.0.1`. Deploy with `libduckdb.so` alongside your binary or on the library path. For non-DB components (`fetch`, `tls`, `crypto`, `jose`, `spool`, `multipart`, `store`), see [components.md](./components.md).

## 9. Complete Reference Example

The following code demonstrates establishing an SQLite connection, inserting records using a parameter shape, performing a query, and reading results.

```llm
// Import database interface
I db connect
I db query
I db exec
I db error

// Define Shapes
X # User id:int name:str age:int
X # QueryParams min_age:int
X # DummyParams val:int

: main:int
    // 1. Establish connection (auto-dropped on scope exit)
    L conn @2 connect "sqlite" "sqlite://app.db"

    // 2. Initialize dummy params for parameterless DDL executions
    L dummy N DummyParams 1
    . S $ dummy val 0 0
    . @3 exec $ conn "CREATE TABLE IF NOT EXISTS users (id INTEGER PRIMARY KEY, name TEXT, age INTEGER)" $ dummy
    . @3 exec $ conn "DELETE FROM users" $ dummy

    // 3. Prepare parameters and insert record
    L new_user N User 1
    . S $ new_user id 0 42
    . S $ new_user name 0 "Alice"
    . S $ new_user age 0 28
    . @3 exec $ conn "INSERT INTO users (id, name, age) VALUES (?, ?, ?)" $ new_user

    // 4. Query record using parameter binding
    L qp N QueryParams 1
    . S $ qp min_age 0 25
    L results @4 query $ conn "SELECT id, name, age FROM users WHERE age > ?" "User" $ qp

    // 5. Read fields from the result SoA
    L row_count sl $ results
    L first_name G $ results name 0
    L first_age G $ results age 0

    0
```
