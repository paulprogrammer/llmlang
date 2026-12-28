# llmlang: LLM-Only Specification (v2.0)
[TOKEN_OPTIMIZED: HIGH_DENSITY]

## 1. Syntax & Grammar
* **Form:** Prefix-arity AST.
* **Tokens:** Single-char ASCII and short keywords.
* **Comments:** `//` (Line comment only; no `/* */`).
* **Operators:** 
  * `+`, `-`, `*`, `/` : Binary Math.
  * `%` : Modulo. `% a b` (`% 10 3` is `1`, `% + $ a $ b 3` is `(a + b) % 3`). Truncates like `/`, so the sign follows `a` (`% -7 3` is `-1`). Operands are `int` or `money`; `f64` is E024. Traps on a zero divisor and on `INT64_MIN % -1`. `%` is never money; money is `💰` (below). Python `%`/`//` floor instead of truncating; when signs may differ, translate `a % b` as `L m % $ a $ b ? = $ m 0 0 ? lt xor $ m $ b 0 + $ m $ b $ m`, and `a // b` as `L m % $ a $ b L q / $ a $ b ? = $ m 0 $ q ? lt xor $ m $ b 0 - $ q 1 $ q`. Always write the space: `%5`, `%+`, `%-`, `%*`, `%/`, and `%str` are the removed money syntax (E033).
  * `@` / `@N` : Apply (Function call). `@0 fn`, `@ fn a` or `@1 fn a` (`@` defaults to arity 1), `@N fn a1 ... aN`. Call imported symbols by bare symbol name (`I db connect` → `@2 connect ...`, never `@2 db connect`).
  * `>` : Move (Consume). `> x` or `> ^idx`
  * `$` : Borrow (Read). `$ x` or `$ ^idx`
  * `~` : MutBorrow (currently lowers as borrow). `~ x` or `~ ^idx`
  * `=` , `<`, `gt`, `lt` : Binary Comparison returning `bool` (`1`/`0`; `<` or `lt` for less-than, `gt` for greater-than). `=` performs value equality on `int`/`money`/`f64`/`bool`, **`str`/`json`** (`llm_str_eq`, UTF-8 byte equality), and **`bytes`** (`llm_bytes_eq`), while `= $ ref 0` remains a null-pointer check (`str`/`bytes` vs non-zero `int` is `E024`). For case-insensitive or diacritic-insensitive string equality, use `I str {eq_ci, eq_flat, eq_opts, fold}`. No `!=`/`<=`/`>=` operators (invert via `= ... 0`); no `true`/`false` literals (use `1`/`0`; `?` branches on non-zero).
  * `&`, `|`, `xor` : Bitwise operations.
  * `:` : Define. `: name:ret_type args body`. Every function definition must declare its return type and every parameter type: `: late_fee:money b:Bill days:int memo:str` (see §3e).
  * `#` : Shape (SoA). `# Name f1:type1 f2:type2 ...`; every shape field must declare its type (`# Bill vendor:str cents:money`, §3a).
  * `?` : Branch. `? cond t f` (branches on non-zero). When a branch diverges via `R`, outer moves in the diverging branch do not trigger `E009`.
  * `R` : Return. `R expr` early-returns from the current function, dropping any remaining live owned bindings in LIFO order and closing active OTEL spans. Disallowed inside `^` trap bodies/fallbacks or concurrent task/reducer bodies (`E029`; allowed in `par` join bodies).
  * `match` : Multi-way value match. `match scrutinee N [pat body]... default`, where `N` is a non-negative integer literal, evaluating `scrutinee` once (supports `int`/`money`/`bool`/`f64`/`str`/`json`/`bytes`/`handle`/`<Shape>`, plus `0` null sentinel for pointer-like scrutinees; patterns cannot move/consume variables (`E009`), pattern/arm types are checked (`E024`), and arm ownership moves are reconciled (`E009`, excluding diverging arms ending in `R`)).
  * `` ` `` : Expand (Template). `` ` name ``
  * `N` : New (SoA). `N Shape count` (allocates `count` zero-initialized rows; `count` may be `0`)
  * `G` : Get (SoA). `G inst field idx`
  * `S` : Set (SoA). `S inst field idx val`
  * `A` : Append (SoA). `A inst` -> `int` (appends one zero-initialized row, growing column storage geometrically in place, and returns the new row index; `sl inst` tracks rows in use separately from allocated capacity. Borrowed `G` cells remain valid across `A`; appending through a second reference updates the shared shape in place; disallowed on captured shapes inside `par`/`fan` with `E032`.)
  * `X` : Export. `X ...`
  * `L` : Let (Local). `L name val body` (infers its type from `val`; MUST NOT carry `:type` — `L x:int 5` is E022).
  * `I` : Import. `I mod sym1 [sym2 ...]` (One or more space-separated symbols from `mod` on the same line; resolves arity/shape/types via built-in modules §3f or `<mod>.llmi`).
  * `^` : De Bruijn or Trap. `^0`, `^1` refer to De Bruijn variables, while a standalone `^` acts as a Trap: `^ try fallback`.
  * `sl` : Len. `sl str` (byte length), `sl inst` (row count on `<Shape>`), or `sl ch` (buffered item count on `chan:<T>`; for `bytes`, use `I bytes len`).
  * `sc` : Cat (String concatenation). `sc s1 s2`
  * `ss` : Sub (Substring). `ss s start len`
  * `sf` : Loc (String location/find). `sf s pat`
  * `sr` : Reg (Regex match). `sr s regex`. Uses `REG_EXTENDED | REG_NOSUB` automatically cached per OS thread (default `64` entries, LRU eviction; see §7 Runtime Limits & `I str regex_cache_*`). Prefer `=` over `sr` whenever performing exact string matching (`=` is faster and keeps regex cache slots free).
  * `fo` : File Open. `fo path mode` -> `handle` (same as `I file open`).
  * `(` : Read. `( handle` (takes a `handle`: `I io stdin`, `fo`, `I file open`, or HTTP server; reads an arbitrarily long line dynamically via `getline` with no 4 KiB truncation; raw fds `0`/`1`/`2` are rejected with E024).
  * `)` : Write. `) handle string` (takes a `handle`: `I io stdout`, `I io stderr`, `fo`, `I file open`, or HTTP request, plus a `str`).
  * `str` : Stringify. `str int|f64` -> string.
  * `sp` : Split. `sp str delim idx` returns field `idx` (from 0) of `str` split on `delim`, matched as a literal string. Empty fields are preserved (`sp "/orders/7" "/" 0` is `""`, `2` is `"7"`; `sp "a,,b" "," 1` is `""`, `2` is `"b"`); an index past the last field gives `""`.
  * `jp` : Pack (Columnar SoA JSON). `jp inst` -> JSON string (`{"col":[...]}`).
  * `jpo` : Pack Object (Row-oriented single row). `jpo inst idx` -> JSON object string (`{"col":val,...}`, or `"null"` if empty/out-of-bounds).
  * `jpa` : Pack Array (Row-oriented all rows). `jpa inst` -> JSON array of objects (`[{...},...]` or `"[]"` if empty).
  * `ju` : Unpack (Deserialize). `ju json "Shape"` -> inst. Validated against each field's declared type (§3b).
  * `par` : Bounded Fixed Fan-Out/Fan-In. `par limit N [name expr]... join_body` evaluates `N` (`1..=64`) heterogeneous branch expressions concurrently bounded to `limit` workers (`1..=1024`), captures outer bindings into a heap refcounted frame (forbidding moves `E016`, `R` `E029`, and captured-Shape `S` mutations `E032`), binds each branch result in order as `name_0..name_{N-1}` for `join_body`, and drops any unconsumed owned results at scope exit. On sibling panic, cancels enclosing channel waits (`499`), drains all siblings, drops completed sibling results, and re-raises on the joiner.
  * `fan` : Bounded Dynamic Fan-Out / Ordered Reduction. `fan limit count idx task_body acc val init reduce_body` runs `0..count` (`count >= 0`) concurrent task instances bounded to `limit` (`1..=1024`), collecting results and sequentially reducing `0..count` in deterministic order (`reduce_body` owns `acc` and `val` with `idx` bound as `^2`, and may mutate an `acc` Shape returned to the next step).
  * `pmap` : Bounded Parallel SoA Map. `pmap limit inst "field" func` transforms column `"field"` in parallel across up to `limit` (`1..=1024`) workers using a 1-arg function `func` matching the column's declared `FieldType` (`E024`), copying untouched columns into a new owned SoA instance.
  * `chan` / `csend` / `csend_to` / `crecv` / `crecv_to` / `cclose` : Typed Bounded Channels (`chan:<T>`). `chan Type cap` creates a refcounted bounded FIFO channel (`1 <= cap <= 1048576`, element type `int`/`money`/`f64`/`bool`/`str`/`bytes`/`json`/`handle`/`<Shape>`, never nested `chan:chan:...`). `csend ch val` and `csend_to ch val ms` transfer ownership of refcounted values into the buffer (`1` on success, `0` with `err code`: `408` timeout, `410` closed, `499` scope cancelled). `crecv ch` and `crecv_to ch ms` dequeue and return an owned element (draining buffered items after `cclose` until empty -> `410`). `cclose ch` closes the channel and wakes all waiters (`1` first close, `0` if already closed). Blocking channel ops park coroutine carriers without pinning OS threads.
  * `map` : Map (Iterator). `map inst "field" func` -> new inst (`func` takes 1 arg of that column's type and returns the same type; untouched columns are copied/duped).
  * `flt` : Filter (Iterator). `flt inst func` -> new inst (`func` takes ALL fields of the shape in declared order and returns non-zero to keep the row).
  * `jn` : Join (In-memory inner hash join). `jn left right "key" "Out"` (or `"lkey=rkey"`) -> new `Out` inst (§3d).
  * **Loop-Fork Guard Metadata:** `M "max_fork_depth" N : fn ...` (`1 <= N <= 16`) explicitly opts a recursive function into bounded divide-and-conquer forking; unannotated call-graph cycles crossing `par`/`fan`/`pmap` fail at compile time with `E031`. Once `fork_depth >= max_depth` (runtime default `LLM_MAX_FORK_DEPTH=8`), nested scopes execute sequentially on the caller thread.
  * `💰` : Money. Literals `💰12.50`, `💰5` (scaled by 10000, 4 fixed decimals) and ops `💰+`, `💰-`, `💰*`, `💰/` (`%` is modulo, NOT money; rejects `f64`, convert explicitly via `I num to_money` / `to_float`).
  * `💰str` : Money to String. `💰str money` -> `"X.XXXX"` (or `"-X.XXXX"`).
  * `!` : Panic (NOT logical NOT). `! message` (Unwinds to nearest trap or aborts task/process).
  * `tn` / `tn+` / `tn-` : Time Now & arithmetic. `tn` returns TAI64 label (`i64`); `tn+ t secs` and `tn- t1 t2` add/subtract seconds (space after `+`/`-`).
  * `tns` : Time Nano. Returns TAI64 nanoseconds (`i64`).
  * `tz` : TimeZone. Returns local timezone name (string).
  * `tg` : Time Get. `tg T index` (0=Y, 1=M, 2=D, 3=H, 4=m, 5=S).
  * `ts` : Time Set. `ts Y M D H m S` -> TAI64 label.
  * `env` : Environment. `env key` (Returns string).
  * `http` : HTTP client. `http method url body` (Returns response payload).
  * `srv` : HTTP server. `srv op arg` (`0`=listen on `str` port -> `handle`, `1`=req method -> `str`, `2`=req path -> `str`, `3`=req body -> `str`, `4`=close server -> `int`).
  * `hdr` : HTTP header lookup. `hdr req name` (Returns header value string).
  * `rt` : HTTP router. `rt port N [method path handler]... fallback` (Expands to coroutine dispatcher `_rt_dispatch_N`; pass `--debug-router` or `LLM_DEBUG_ROUTER=1` to enable request trace prints).
  * `M` : Metadata. `M tag value target` (Attaches key-value metadata to a definition). Tags: `"test"`, `"otel"`, `"guard"`, `"deny"` (§3c); others are kept as annotations.
  * `oe` : OtelEmit. `oe type arg1 arg2 arg3` (Push telemetry payload to async MPSC queue).
  * `.` : Sequence. `. expr1 expr2` (Returns expr2).
  * `"` : String Literal. `"text"` (escapes: `\n`, `\t`, `\r`, `\\`, `\"`).
  * `"""` : Raw Multiline String Literal. `"""..."""` passes quotes (`"Ticket"`), newlines, and backslashes verbatim with no escape processing (strips a single leading newline immediately after opening `"""`, and allows up to two trailing `"` before closing `"""`, e.g. `"""SELECT "id""""`). Emits a compile-time constant string (`E000` if unterminated).
  * `-1` : Negative literal (no space after `-`; also `-2.5`). `- 5 3` (with a space) is subtraction.
* **Critical Lexical & Grammar Rules:**
  * **Reserved exact-word uppercase keywords:** `N`, `G`, `S`, `M`, `X`, `L`, `I`, `R` are exact-word keywords — standalone identifiers with these names are reserved (`E002`), whereas multi-character identifiers beginning with those letters (`InvoiceRow`, `Node`, `StoredFile`, `Ledger`, `Row`, `Remit`) are valid.
  * **Reserved lowercase keywords:** `match par fan pmap chan csend csend_to crecv crecv_to cclose map flt http srv rt hdr env fo jp jpo jpa ju jn oe sl sc ss sf sr sp tn tns tz tg ts str gt lt xor` cannot be used as identifiers.
  * **Function body start:** A function body CANNOT begin with a bare variable identifier (`: id:int x:int x` fails with E022 because the parameter parser reads `x` as an untyped parameter). Always prefix variable references with `$` (borrow) or `>` (move), or use `^0`.
  * **Bare names in expressions:** Inside an expression, a bare local/param borrows (same as `$`); a bare function name evaluates to a typed `fn` callback reference (`(handle) -> int`) for `set_guard_deny` (`0` resets) and `serve_rt`.
  * **Module top-level declarations:** Only `:`, `#`, `I`, `X`, and `M` are allowed at module top level; stray expressions or extra trailing tokens after a function body fail at compile time with `E001`.

## 2. Memory & Ownership (AFFINE_TYPING)
1. **Rule:** Bindings can be consumed at most ONCE. Unconsumed bindings are auto-dropped at end of scope.
2. **Move (`>`):** Transfer ownership.
3. **Borrow (`$`):** Read-only access.
4. **MutBorrow (`~`):** Mutable access.
5. **Calling user functions:** ownership of parameters is determined strictly by declared types (§3e): `str`, `bytes`, `json`, and `handle` parameters are owned by the callee and dropped on return; `int`, `money`, `f64`, and `bool` are plain values; shapes are borrowed (the caller keeps and frees them). `$ x` keeps `x` with the caller (the callee gets its own reference); `> x` transfers ownership; a `G` cell stays owned by its instance (unless returned past its owner's scope, which auto-dups it).
6. **Returning an instance parameter:** shapes are reference-counted (`RT_TYPE_SOA`). A function that modifies an instance it was given and returns it (`: fill:Row rows:Row i:int n:int` ending in `$ rows`) duplicates the handle (`llm_dup`) and returns a new independent owned reference to the caller.
7. **Storing in a shape (`S`):** the instance owns the strings and buffers (`str`, `json`, and `bytes` fields) stored in it and releases them when dropped. A fresh or moved value (`sc ...`, `> x`) is handed over; a borrowed one (`$ x`, a `G` cell) gets a reference of its own. Overwriting a `str`/`json`/`bytes` cell via `S` stores the new value and **immediately drops the replaced cell** (`llm_drop`) — do not keep a borrowed `G` reference across an overwriting `S` on the same slot. Returning a `G` cell past its owner's scope (from a function or `L` block) automatically emits `llm_dup`. Numeric fields (`int`, `money`, `f64`, `bool`) store plain values.

## 3. Data Layout (SoA)
* **Principle:** Struct of Arrays for SIMD-readiness, backed by unified `RT_TYPE_SOA` reference-counted headers (`LlmSoaPrefix` = 32 bytes ending in the 12-byte `LlmRtHeader` immediately before payload; direct lock-free atomic refcounting with no side tables or global registries; compiler static strings, stdio handles, and `db null` carry `LLM_RT_IMMORTAL` headers).
* **Layout:** Payload index 0 = Count; payload index `1..n` = Column Pointers (64-byte aligned); followed by `n` trailing column-type tag bytes (`SOA_COL_INT`/`F64`/`STR`/`BYTES`) driving deterministic schema-based drops, `jp`, `jn`, and `db` parameter binding.
* **Zero-Initialization (`N Shape count`):** Every newly allocated row is zero-initialized: `int`/`money`/`bool` start at `0`, `f64` starts at `0.0`, and `str`/`bytes`/`json` start as null (`0`). Note that null (`0`) is distinct from `""`: `= G $ r s 0 ""` is false on a fresh row (`= G $ r s 0 0` is true), so text fields that must be empty still need `S $ r s idx ""`.

## 3a. Typed Shape Fields
* **Syntax:** `field:type` (mandatory on every field, no spaces). Types: `int`, `money` (fixed-point, 4 decimals), `f64`, `bool`, `str`, `bytes`, `json` (raw JSON text stored as a string column and spliced verbatim in `jp`/`jpo`/`jpa`, or `null` when `0`/unset/invalid JSON).
* **Layout:** unchanged. Every column is still 64 bits; the type is checked at compile time.
* **Checked (E024):** `S` of a value whose kind is known and incompatible; arithmetic on `str`/`bytes`/`json`; `sc`, `ss`, `sp`, `sf`, `sr` on numbers; `str`/`💰str` on text/`json`; `)`/`(`/ `!` on incompatible operands. Kinds come from literals, operators (`sc`→str, `+`→int, `💰+`→money, `=`→bool), typed fields read with `G`, parameters, declared function returns, and `L` bindings of those.
* **Compatible kinds:** `int` with `money` and `bool`. `str` with `json` (so `jpo`/`jpa`/strings store into `:json` and `G` of `:json` can be passed to `sc`/`reply`/etc.). `f64` only with `f64`; `bytes` and `handle` are distinct (literal `0` is accepted as null sentinel for pointer parameters and refcounted `str`/`bytes`/`json` fields).
* **Errors:** missing or unknown type or annotation outside a shape E022; duplicate field E023.
* **Interfaces:** `.llmi` shape lines take the same mandatory syntax: `# Row id:int label:str`.
* Example: `# Bill number:str cents:money qty:int` then `S $ b cents 0 "12.50"` fails with E024.

## 3b. Typed JSON and Named Parameters
* **`jp` (columnar), `jpo` (single row object), `jpa` (array of row objects) on shape fields:** `str` → JSON string (0 → null), `json` → raw JSON text spliced verbatim (`0`/unset/invalid JSON → `null`), `money` → exact decimal number (`612345` → `61.2345`, at least 2 places), `int` → exact integer, `bool` → true/false, `f64` → number, `bytes` → base64 string. `jp` outputs `{"field":[v0,v1,...]}`; `jpo inst idx` outputs `{"field":v_idx,...}` (`"null"` if empty/out-of-bounds); `jpa inst` outputs `[{...},...]` (`"[]"` if empty).
* **`ju` on shape fields** accepts columnar SoA (`jp`: `{"col":[...]}`), a single JSON object (`jpo` / ordinary object: `{"Path":"a"}`), or a JSON array of row objects (`jpa`: `[{...},...]`), and validates every field: a value of the wrong JSON type, an empty/unmatched object, or an empty array returns `0` with error `400` (`ju: field 'cents' must be money, got a string`). `money` accepts a number or a decimal string (`"1250.00"`, at most 4 places); `bytes` accepts base64 or base64url; `json` accepts any JSON value and preserves it as serialized JSON text; null reads as 0 for every type.
* **f64 fields** store IEEE bits: `G` yields a float, `S` of an integer converts it.
* **Named parameters:** in a literal SQL string (`"..."` or raw `"""..."""`) passed to `db query`/`db exec`, `:name` binds the params field `name` (repeatable, any order). Checked at compile time (E025). Details: [docs/databases.md](./docs/databases.md#b2-named-parameters-name).
* **Batch:** `db exec` binds row 0 of its params instance; one statement per row.

## 3c. Route Guards and Request Context
* **Guard:** `M "guard" "name" : h:int req:handle ...` runs `name req` before `h`; `M "guard" "name:arg"` runs `name req "arg"`. Stack several (`M "guard" "a" M "guard" "b" : h ...`); they run in order and the first denial wins. A guarded function is guarded for every caller, not only the router.
* **Guard function:** borrows `req`, never replies, returns nonzero to allow and 0 to deny. To deny with a status, set the error first: `@2 fail 403 "requires approver"` (`I err fail`, returns 0) or let a component set it (`jose verify_iap` → 401). No error → `403 forbidden`. Each guard starts with a clear error.
* **Denial response:** default `guard_deny` replies with RFC 9457 `application/problem+json` (`type`, `title`, `status`, `detail`, `instance`), using a generic status-derived `"detail"` (`"unauthorized"` on `401`, `"forbidden"` on `403`, or status phrase) while logging internal error text to `stderr`. Override per handler with `M "deny" "fn"` (`fn` takes `req` and replies), or process-wide with `@1 set_guard_deny fn` (`I http set_guard_deny`; `0` resets).
* **Context:** typed accessors `@3 set_ctx_{int,str,bytes,handle} $ req "key" value` (`I http set_ctx_*`, returns 1; the request keeps its own reference for owned types) and `@2 ctx_{int,str,bytes,handle} $ req "key"` (`I http ctx_*`, returns owned value or 0 when unset). Typical guard tail: `@3 set_ctx_str $ req "email" $ email` (allows and records). Read-only connection details are exposed lazily under the reserved `conn.` prefix (`"conn.peer_ip"`, `"conn.peer_port"`, `"conn.local_port"`, `"conn.protocol"`, `"conn.scheme"`, `"conn.tls"`); `set_ctx_*` rejects `"conn."` keys.
* Read `ctx_*` before replying: `L who @2 ctx_str $ req "email"` then `@4 reply > req ...` (or `@4 reply_bytes > req ...` for `bytes` response bodies).
* **Errors:** E026 (see [docs/diagnostics.md](./docs/diagnostics.md)). Full design: [docs/design/SPEC-guards.md](./docs/design/SPEC-guards.md).

## 3d. Row Helpers and Joins
* **Insert:** `@3 insert $ db "table" $ rows` (`I db insert`) inserts every row; columns are the shape's field names. Returns rows inserted, or -1 with the error set ("row N: ..."). Not atomic: wrap in `pg begin`/`commit` (or `exec "BEGIN"`/`"COMMIT"`).
* **Get:** `@4 get $ db "table" "Out" $ key` (`I db get`) selects `Out`'s fields where every field of the key's shape equals its value (ANDed). Same result as `db query`.
* **Join:** `jn $ left $ right "key" "Out"` (or `"lkey=rkey"`): in-memory inner equi-join, one `Out` row per matching pair; fields filled by name, left first. Text keys compare by content; 0/NULL never matches. Left order, then right order.
* The row, key and join inputs need a known shape: from `N`, `ju`, `db query`/`get`, `jn`, a function result, or a shape-typed parameter (`: archive:int db:handle b:Bill`). A non-shape parameter's shape is unknown (E027). Table names are literal identifiers.
* **Escape hatch:** ordering, ranges, `OR`/`IN`, aggregates, outer joins, upserts, `RETURNING`: use `db query`/`db exec` with `:name` parameters.
* **Errors:** E027, E028 (see [docs/diagnostics.md](./docs/diagnostics.md)). Full design: [docs/design/SPEC-db-helpers.md](./docs/design/SPEC-db-helpers.md).

## 3e. Typed Parameters, Return Types, and `handle`
* **Syntax:** `name:type` is mandatory on every function definition's return type and every parameter, no spaces: `: late_fee:money b:Bill days:int memo:str` or `: archive:int db:handle b:Bill` or `: pipe:int q:chan:Bill`. Types are the field types (`int`, `money`, `f64`, `bool`, `str`, `bytes`, `json`), `handle` (managed component/runtime handles including `I io stdin`/`stdout`/`stderr`), `<Shape>`, or `chan:<Elem>` (where `<Elem>` is any value type, `handle`, or `<Shape>`). A backtick follows the type: `n:int\``.
* **Ownership:** decided by the type, never by inference (section 2, rule 5). `str`, `bytes`, `json`, `handle`, and `chan:<T>` are owned/dropped by the callee; `int`/`money`/`f64`/`bool` are plain values; shapes are borrowed. Missing types fail with E022.
* **Return types:** `: fn:type` is checked against the body (E024 on mismatch, E006 on unknown shape; literal `0` is allowed as null sentinel for pointer return types).
* **f64 FFI:** functions taking or returning `f64` (including `I json get_float`, `I num float`, `I num to_money`, `I num to_float`) use true IEEE 754 `double` ABI rather than `i64`.
* **Shape parameters** are borrowed and carry their shape inside the body: `G`/`S` fields are checked (E007), and `jn`, `insert` and `get` accept them.
* **Checked (E024):** inside the body, the parameter has its declared kind (arithmetic on a `str` parameter fails; `f64` in `💰+`/`💰str` fails). At a call, an argument whose kind, handle, or shape is known and does not match fails: text to `money`, `f64` to `money`, a `Vendor` to `b:Bill`, non-zero `int`/`str`/`f64`/`Shape` to `handle`, raw fds `0`/`1`/`2` in `(`/`)`, an instance to a scalar, a scalar to a shape.
* **Errors:** missing or unknown type E022 (`rate:float`); unknown shape E006 (`r:Reciept`).
* **Interfaces:** `.llmi` function lines require `-> ret_type` and `name:type` per parameter: `: late_fee 2 -> money b:Bill i:int`, `: get_float 2 -> f64 h:handle key:str`, `: wire_ref 1 -> str ref:str`. Importers check calls, result types/shapes, and match LLVM `f64`/`i64` ABI directly from them.
* Example: `: post:money ref:str cents:money` then `@2 post "PAY-1001" 12.50` fails with E024 (use `@1 to_money 12.50`).

## 3f. Built-in Modules (`I mod sym`)
Import symbols by module and name (`I mod sym`), then call them by bare symbol name (`@N sym ...`). Optional components under `lib/<name>/` are listed in [docs/components.md](./docs/components.md).

| Module | Signatures (`: sym arity -> ret params...`) |
| :--- | :--- |
| `io` | `stdin 0 -> handle`, `stdout 0 -> handle`, `stderr 0 -> handle`, `dir_open 1 -> handle path:str`, `dir_next 1 -> bool dir:handle`, `dir_close 1 -> int dir:handle`, `entry_name 1 -> str dir:handle`, `entry_path 1 -> str dir:handle`, `entry_type 1 -> str dir:handle` (`"file"`, `"dir"`, `"symlink"`, `"other"`), `entry_is_dir 1 -> bool dir:handle`, `entry_is_file 1 -> bool dir:handle`, `entry_is_symlink 1 -> bool dir:handle`, `entry_size 1 -> int dir:handle`, `entry_mtime 1 -> int dir:handle` (TAI64), `mkdir 1 -> bool path:str`, `mkdir_all 1 -> bool path:str`, `rmdir 1 -> bool path:str`, `remove 1 -> bool path:str`, `rename 2 -> bool old_path:str new_path:str`, `exists 1 -> bool path:str`, `is_dir 1 -> bool path:str`, `is_file 1 -> bool path:str`, `is_symlink 1 -> bool path:str`, `file_size 1 -> int path:str`, `file_mtime 1 -> int path:str` (TAI64), `cwd 0 -> str`, `chdir 1 -> bool path:str` |
| `args` | `count 0 -> int`, `get 1 -> str idx:int`, `program 0 -> str`, `parser 1 -> handle spec:str`, `parser_from 2 -> handle spec:str args_nl:str`, `add_arg 2 -> int p:handle arg:str`, `add_opt 4 -> int p:handle short_opt:str long_opt:str has_arg:int` (`0`=flag, `1`=required, `2`=optional), `next 1 -> str p:handle` (`""`=done, `"?"`=unknown/unexpected, `":"`=missing arg), `value 1 -> str p:handle`, `opt 1 -> str p:handle`, `parse 1 -> bool p:handle`, `has 2 -> bool p:handle name:str`, `opt_count 2 -> int p:handle name:str`, `get_opt 2 -> str p:handle name:str`, `get_opt_or 3 -> str p:handle name:str fallback:str`, `pos_count 1 -> int p:handle`, `pos 2 -> str p:handle idx:int` |
| `err` | `code 0 -> int`, `msg 0 -> str`, `clear 0 -> int`, `fail 2 -> int code:int msg:str` |
| `num` | `int 1 -> int s:str`, `float 1 -> f64 s:str`, `money 1 -> money s:str`, `to_money 1 -> money x:f64`, `to_float 1 -> f64 m:money` |
| `file` | `open 2 -> handle path:str mode:str`, `close 1 -> int h:handle` |
| `http` | `get 1 -> str url:str`, `post 2 -> str url:str body:str`, `serve 1 -> handle port:str`, `https_serve 4 -> handle port:str cert:str key:str legacy:int`, `accept 1 -> handle srv:handle`, `respond 2 -> int req:handle data:str`, `decode 1 -> str s:str`, `get_header 2 -> str req:handle name:str`, `serve_rt 2 -> int srv:handle dispatch:fn`, `set_limit 3 -> int srv:handle name:str value:int`, `reply 4 -> int req:handle status:int headers:str body:str`, `reply_bytes 4 -> int req:handle status:int headers:str body:bytes`, `body 1 -> bytes req:handle`, `read_body 2 -> bytes req:handle max:int`, `body_error 1 -> int req:handle`, `fetch 4 -> str method:str url:str headers:str body:str`, `ctx_int 2 -> int req:handle key:str`, `ctx_str 2 -> str req:handle key:str`, `ctx_bytes 2 -> bytes req:handle key:str`, `ctx_handle 2 -> handle req:handle key:str`, `set_ctx_int 3 -> int req:handle key:str value:int`, `set_ctx_str 3 -> int req:handle key:str value:str`, `set_ctx_bytes 3 -> int req:handle key:str value:bytes`, `set_ctx_handle 3 -> int req:handle key:str value:handle`, `guard_reset 0 -> int`, `guard_deny 1 -> int req:handle`, `set_guard_deny 1 -> int fn_ptr:fn` |
| `db` | `connect 2 -> handle driver:str conn:str`, `connect_binding 2 -> handle driver:str binding:str`, `query 4 -> any_shape db:handle sql:str shape:str params:any_shape`, `exec 3 -> int db:handle sql:str params:any_shape`, `insert 3 -> int db:handle table:str rows:any_shape`, `get 4 -> any_shape db:handle table:str shape:str key:any_shape`, `error 1 -> str db:handle`, `load_driver 1 -> int path:str`, `null 0 -> str`, `is_null 1 -> bool v:str` |
| `json` | `parse 1 -> handle s:str`, `stringify 1 -> str h:handle`, `get 2 -> handle h:handle key:str`, `get_int 2 -> int h:handle key:str`, `get_float 2 -> f64 h:handle key:str`, `get_bool 2 -> bool h:handle key:str`, `get_money 2 -> money h:handle key:str`, `get_str 2 -> str h:handle key:str`, `get_obj 2 -> handle h:handle key:str`, `get_arr 2 -> handle h:handle key:str`, `has 2 -> bool h:handle key:str`, `is_null 1 -> bool h:handle`, `type_of 1 -> str h:handle` (`"null"`, `"bool"`, `"number"`, `"string"`, `"array"`, `"object"`), `as_int 1 -> int h:handle`, `as_float 1 -> f64 h:handle`, `as_bool 1 -> bool h:handle`, `as_money 1 -> money h:handle`, `as_str 1 -> str h:handle`, `obj_len 1 -> int h:handle`, `obj_key 2 -> str h:handle idx:int`, `keys 1 -> handle h:handle`, `arr_len 1 -> int h:handle`, `arr_get 2 -> handle h:handle idx:int` |
| `dict` | `new 0 -> handle`, `len 1 -> int d:handle`, `has 2 -> bool d:handle key:str`, `remove 2 -> bool d:handle key:str`, `clear 1 -> int d:handle`, `key_at 2 -> str d:handle idx:int` (insertion order), `set_int 3 -> int d:handle key:str val:int`, `get_int 2 -> int d:handle key:str`, `get_int_or 3 -> int d:handle key:str fb:int`, `set_money 3 -> int d:handle key:str val:money`, `get_money 2 -> money d:handle key:str`, `get_money_or 3 -> money d:handle key:str fb:money`, `set_float 3 -> int d:handle key:str val:f64`, `get_float 2 -> f64 d:handle key:str`, `get_float_or 3 -> f64 d:handle key:str fb:f64`, `set_str 3 -> int d:handle key:str val:str`, `get_str 2 -> str d:handle key:str`, `get_str_or 3 -> str d:handle key:str fb:str`, `set_bytes 3 -> int d:handle key:str val:bytes`, `get_bytes 2 -> bytes d:handle key:str` |
| `bytes` | `from_str 1 -> bytes s:str`, `to_str 1 -> str b:bytes`, `len 1 -> int b:bytes`, `at 2 -> int b:bytes idx:int`, `slice 3 -> bytes b:bytes off:int len:int`, `concat 2 -> bytes a:bytes b:bytes`, `eq 2 -> bool a:bytes b:bytes`, `cmp 2 -> int a:bytes b:bytes` (3-way unsigned byte order: `-1`/`0`/`1`), `find 2 -> int hay:bytes needle:bytes`, `rfind 2 -> int hay:bytes needle:bytes`, `b64url 1 -> str b:bytes`, `b64 1 -> str b:bytes`, `from_b64url 1 -> bytes s:str`, `from_b64 1 -> bytes s:str`, `hex 1 -> str b:bytes`, `from_hex 1 -> bytes s:str`, `read_file 2 -> bytes path:str max_len:int`, `write_file 2 -> int path:str b:bytes` |
| `crypto` | `sign 2 -> str key:str data:str`, `verify 3 -> int key:str sig:str data:str`, `encrypt 2 -> str key:str data:str`, `decrypt 2 -> str key:str data:str` |
| `cms` | `unwrap 2 -> str data:str key:str` |
| `str` | `eq 2 -> bool a:str b:str`, `eq_ci 2 -> bool a:str b:str`, `eq_flat 2 -> bool a:str b:str`, `eq_opts 3 -> bool a:str b:str flags:int` (`0`=exact, `1`=Unicode case-fold, `2`=diacritic-flatten, `3`=both), `fold 2 -> str s:str flags:int`, `cmp 2 -> int a:str b:str` (3-way unsigned byte order: `-1`/`0`/`1`), `trim 1 -> str s:str`, `trim_left 1 -> str s:str`, `trim_right 1 -> str s:str`, `repeat 2 -> str s:str n:int`, `pad_left 2 -> str s:str width:int` (Unicode scalar/char width), `pad_right 2 -> str s:str width:int` (Unicode scalar/char width), `rfind 2 -> int hay:str needle:str`, `regex_cache_config 2 -> int cap:int policy:str` (`"lru"`, `"fifo"`, `"off"`, `cap` `0..4096`), `regex_cache_clear 0 -> int`, `regex_cache_stats 0 -> str` (`"hits=... misses=... evictions=... entries=... cap=... policy=..."`) |

* **`http fetch` wire format, SSRF protection, & duplicate headers:** `@4 fetch method url headers body` returns `"<status>\n<body>"` (or `""` on transport error), accepting up to 32 `\n`-separated `"Name: value"` request headers. Outbound HTTP (`http`, `http fetch`) blocks private, loopback, link-local, and cloud-metadata IPs by default (`403`, opt out via `LLM_FETCH_ALLOW_HOSTS` or `LLM_FETCH_ALLOW_PRIVATE_NET=1`), and `hdr` rejects duplicate request headers (`""` + error `400`). Extract the status with `sp $ res "\n" 0`; for bodies that may contain newlines, slice past the first newline (`L nl sf $ res "\n" ss $ res + $ nl 1 - sl $ res + $ nl 1`, since `sp $ res "\n" 1` stops at the first body newline). Component manifests (`component.toml`) declare `implies_drivers`, `implies_prefixes`, and `implies_imports` (`"module:symbol"` or `"module:*"`) so passing literal `"sqlite"`, `"postgresql"`/`"postgres"`, or `"duckdb"` to `connect`/`connect_binding` or `"gs://..."` automatically links `sqlite`, `pg`, `duckdb`, or `store_gcs`; dynamic driver/URL values require `I <driver> enabled` (or `I db load_driver` / `LLM_DB_DRIVER_PATH` / `plugin` for 3rd-party drivers).

## 3g. HTTP Router (`rt`)
* **Form & Arity:** `rt port num_routes [method path handler]... fallback` (`3 + 3 * N` args, where `num_routes` is a non-negative integer literal).
* **Arguments:**
  * `port`: Expression evaluating to `str` (e.g. `"8080"` or `env "PORT"` — not an integer).
  * `method` / `path`: Compile-time string literals. Segments starting with `:` match `[^/]+` and are passed as trailing `str` arguments to `handler`.
  * `handler`: Function of arity `1 + P` (`P` = `:param` count in `path`), consuming `req:handle` first.
  * `fallback`: Arity-1 function consuming `req:handle` when no route matches.
* **AST Expansion (`_rt_dispatch_N` & `serve_rt`):**
  * At parse time `rt` expands to `L s srv 0 port @2 serve_rt > s _rt_dispatch_N`, defining `: _rt_dispatch_N:int req:handle` with `L raw_path srv 2 $ req`, `L path sp $ raw_path "?" 0`, `L method srv 1 $ req`.
  * Nested `?` / `&` checks lower HTTP methods and static paths without `:param` directly to exact equality `=` (`llm_str_eq`), while dynamic `:param` paths lower to `sr` (`REG_NOSUB` + 64-entry per-OS-thread LRU cache) with literal segments regex-escaped and `:param` compiled to `[^/]+`, passing `sp $ path "/" idx` (`idx` = 0-based `/`-segment index) for each captured parameter.
  * Optional `--debug-router` / `LLM_DEBUG_ROUTER=1` logs `raw_path:`, `path:`, `method:` to stdout. Composable with `M "guard"` / `M "deny"` (§3c); `raw_path`, `path`, `method`, and `:param` values auto-drop on return or panic unwind.

## 4. Examples (Dense)
- Add: `+ 10 20`
- Let: `L x 10 + $ x 5`
- If: `? = $ x 10 "yes" "no"`
- Factorial (Recursion): `: fact:int n:int ? $ n * $ n @ fact - > n 1 > n`
- JSON Roundtrip: `: trip:User L u N User 1 . S $ u id 0 1 L j jp $ u ju > j "User"`
- Env Access: `: config:str env "API_KEY"`
- Value Equality & Folding: `= $ s "ok"`, `= $ s 0` (null check), `I str eq_ci` → `@2 eq_ci "Straße" "STRASSE"`, `I str eq_flat` → `@2 eq_flat "CAFÉ" "cafe"`
- Early Return: `: check:int n:int . ? = $ n 0 R -1 0 + $ n 1`
- Multi-way Match: `: code_msg:str code:int match $ code 2 200 "ok" 404 "missing" "err"`
- Sequence:
  ```llm
  I io stdout
  : seq:int . ) @0 stdout "Part 1\n" ) @0 stdout "Part 2\n"
  ```

## 5. Memory Safety (Affine Logic)
1.  **Consume-Once:** A variable is either **Moved** (`>`) once or **Dropped** (Auto-Drop).
2.  **Borrowing:** Use `$` for multiple reads.
3.  **Invalid Access:** Accessing a moved variable triggers `E004/E005`.
4.  **Capture & Concurrency Safety:** You cannot move (`>`) a variable inside a concurrent scope task, reducer, or trap (`^`) if it was captured from a parent scope (`E016`). Inside `par` branches and `fan` tasks, captured outer Shape instances are strictly read-only — mutating one with `S` or `A` directly, via an alias, or via a mutating helper fails at compile time with `E032`. Unbounded recursive call cycles across `par`/`fan`/`pmap` fail with `E031` unless bounded with `M "max_fork_depth" N`.

## 6. Performance Strategy (SoA)
Always prefer columnar access. Instead of an array of objects, use a single instance of a large Shape:
*   `# Point x:int y:int`
*   `L p N Point 1000` -> Allocates 2 contiguous arrays of 1000 `i64`s.
*   `map $ p "x" func` -> Maps `func` over all `x` values with cache-friendly stride.

## 7. Error Handling
*   **Fatal:** Use `! "msg"` for unrecoverable errors.
*   **Recoverable:** Wrap risky code in trap (`^`).
*   **Panics unwind:** a panic runs back to the nearest trap (or the task's root, which ends the task), and every frame on the way releases what it owns: bound values, values passed in, and temporaries of the expression being evaluated (an earlier argument, the left side of `sc`, a `map` or `flt` result under construction). In an HTTP handler the server answers 500 and nothing the request touched leaks. A panic with no trap on the main thread prints its message and exits 1 without unwinding. C shims release through cleanup handlers compiled with `-fexceptions`; core Rust callback frames in `lib/http` and `lib/tasks` are declared `extern "C-unwind"` with no held locks or `Drop` locals across generated-code calls (verified by `tests/runtime/check_unwind_locks.sh`), and opt-in Rust components never call back into llmlang code.
*   **Result Pattern:** Return `0` (null) for soft failures (common in `ju` JSON unpack).
*   **Last Error:** Runtime and component calls (`file open`, `io` stdio/dir/fs, `args`, `sr` regex compilation, `json` parse/getters/extractors/`ju`, `db`, `num`, `crypto`, `cms`, `tls`, `fetch`) that fail set a per-task error (`I err code` with HTTP-style codes 400, 401, 403, 404, 409, 413, 501, 503..., `I err msg`, `I err clear`) and clear it on success.
*   **Graceful Bounded Shutdown:** Before `main` returns, `llm_runtime_shutdown` drains queued structured-concurrency compute (`lib/tasks/src/scope.rs`) and blocking worker tasks up to `LLM_SHUTDOWN_TIMEOUT_MS` (default `5000` ms), flushes pending OTel emissions, and cancels/terminates coroutine service carriers.
*   **Numeric Parsing & Money/Float Conversions:** `I num ...`: see §3f. Bad input returns `0`/`0.0` with error 400; success clears the error (`? @0 code` right after). `I json get_float` returns a true `f64`; convert to `money` explicitly with `I num to_money`.
*   **Bytes:** `I bytes ...`: see §3f. `find`/`rfind hay needle` return an offset or -1 and work on binary data; `sf` stops at the first NUL.
*   **Runtime Limits & Caching:** Compiler expression nesting limit `128` (`E030`). Per-OS-thread `sr` regex cache (default `64` entries / `lru`, compiled with `REG_EXTENDED | REG_NOSUB` and `LLM_REGEX_MAX_PATTERN` default `4096`; configured via `LLM_REGEX_CACHE_SIZE`, `LLM_REGEX_CACHE_POLICY`, or `I str regex_cache_config`, and `rt` lowers methods/static routes to `=` instead of `sr`; callers should likewise use `=` for exact matches). `LLM_IO_MAX_LINE` (default 16 MiB), `LLM_FAN_MAX_COUNT` (default 1,000,000), `LLM_JOIN_MAX_ROWS` (default 1,000,000), `LLM_HTTP_MAX_BODY` (default 10 MiB), `LLM_HTTP_MAX_HEADER` (default 64 KiB), `MAX_HEADERS` (100 headers/request), `LLM_HTTP_MAX_CONNECTIONS` (default 1024), outbound `DEFAULT_MAX_RESPONSE` (64 MiB), `http fetch` max request headers (32), `LLM_OTEL_STACK_DEPTH` (256 frames), coroutine `STACK_CACHE_CAP` (32 per carrier), `LLM_SHUTDOWN_TIMEOUT_MS` (default 5000 ms), outbound keep-alive pool (`32` total idle / `8` per host / `60s` max idle age).

## 8. Canonical Patterns
**Recursive Loop:**
```llm
: loop:int i:int count:int
    ? < $ i $ count
        . ... // Work
          @2 loop + $ i 1 $ count
        0
```

**Financial Calculation:**
```llm
: calc_interest:money bal:money rate:money
    💰* $ bal $ rate
```

**Auto-Instrumented Function:**
```llm
M "otel" "process_order" : process_order:int req:int
    // Compiler auto-wraps with span entry/exit and timing
    + $ req 1
```

**Early-Return Guard Flattening (`R`) & Multi-Way `match`:**
```llm
I http reply

: route_status:int req:handle kind:str
    . ? = $ kind 0
        R @4 reply > req 400 "Content-Type: text/plain" "missing kind"
        0
    L msg match $ kind 2
        "paid" "200 paid"
        "pending" "202 pending"
        "404 unknown"
    @4 reply > req 200 "Content-Type: text/plain" > msg
```
