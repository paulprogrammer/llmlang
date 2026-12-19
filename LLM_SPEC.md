# llmlang: LLM-Only Specification (v1.0)
[TOKEN_OPTIMIZED: HIGH_DENSITY]

## 1. Syntax & Grammar
* **Form:** Prefix-arity AST.
* **Tokens:** Single-char ASCII and short keywords.
* **Comments:** `//` (Line comment).
* **Operators:** 
  * `+`, `-`, `*`, `/` : Binary Math. 
  * `>` : Move (Consume). `> ^idx`
  * `$` : Borrow (Read). `$ ^idx`
  * `~` : MutBorrow. `~ ^idx`
  * `=` , `<`, `gt`, `lt` : Binary Comparison (`<` or `lt` for less-than, `gt` for greater-than).
  * `&`, `|`, `xor` : Bitwise operations.
  * `:` : Define. `: name:ret_type args body`. Every function definition must declare its return type and every parameter type: `: late_fee:money b:Bill days:int memo:str` (see 3e).
  * `#` : Shape (SoA). `# Name f1:type1 f2:type2 ...`; every shape field must declare its type (`# Bill vendor:str cents:money`, §3a).
  * `?` : Branch. `? cond t f`
  * `` ` `` : Expand (Template). `` ` name ``
  * `N` : New (SoA). `N Shape count`
  * `G` : Get (SoA). `G inst field idx`
  * `S` : Set (SoA). `S inst field idx val`
  * `X` : Export. `X ...`
  * `L` : Let (Local). `L name val body`
  * `I` : Import. `I mod symbol` (Resolves arity/shape via `.llmi`).
  * `^` : De Bruijn or Trap. `^0`, `^1` refer to De Bruijn variables, while a standalone `^` acts as a Trap: `^ try fallback`.
  * `sl` : Len (String/Collection length). `sl string`
  * `sc` : Cat (String concatenation). `sc s1 s2`
  * `ss` : Sub (Substring). `ss s start len`
  * `sf` : Loc (String location/find). `sf s pat`
  * `sr` : Reg (Regex match). `sr s regex`
  * `(` : Read. `( handle` (takes a `handle`: `I io stdin`, `I file open`, or HTTP server; raw fds `0`/`1`/`2` are rejected with E024).
  * `)` : Write. `) handle string` (takes a `handle`: `I io stdout`, `I io stderr`, `I file open`, or HTTP request, plus a `str`).
  * `str` : Stringify. `str int|f64` -> string.
  * `sp` : Split. `sp str delim idx` returns field `idx` (from 0) of `str` split on `delim`, matched as a literal string. Empty fields are skipped (`sp "/orders/7" "/" 0` is `"orders"`; `sp "a,,b" "," 1` is `"b"`); an index past the last field gives `""`.
  * `jp` : Pack (Serialize). `jp inst` -> JSON string.
  * `ju` : Unpack (Deserialize). `ju json "Shape"` -> inst. Validated against each field's declared type (§3b).
  * `map` : Map (Iterator). `map inst "field" func` -> new inst.
  * `flt` : Filter (Iterator). `flt inst func` -> new inst.
  * `jn` : Join (In-memory inner hash join). `jn left right "key" "Out"` (or `"lkey=rkey"`) -> new `Out` inst (§3d).
  * `%` : Money. `%+`, `%-`, `%*`, `%/` (Fixed-point, 4 decimals; rejects `f64`, convert explicitly via `I num to_money` / `to_float`).
  * `% str` : Money to String. `% str money` -> `"X.XXXX"` (or `"-X.XXXX"`).
  * `!` : Panic. `! message` (Unwinds to nearest trap or aborts task/process).
  * `tn` : Time Now. Returns TAI64 label (`i64`).
  * `tns` : Time Nano. Returns TAI64 nanoseconds (`i64`).
  * `tz` : TimeZone. Returns local timezone name (string).
  * `tg` : Time Get. `tg T index` (0=Y, 1=M, 2=D, 3=H, 4=m, 5=S).
  * `ts` : Time Set. `ts Y M D H m S` -> TAI64 label.
  * `env` : Environment. `env key` (Returns string).
  * `http` : HTTP client. `http method url body` (Returns response payload).
  * `srv` : HTTP server. `srv op_code arg` (Manage HTTP socket connection).
  * `hdr` : HTTP header lookup. `hdr req name` (Returns header value string).
  * `rt` : HTTP router. `rt port N [method path handler]... fallback` (Expands to coroutine dispatcher `_rt_dispatch_N`; pass `--debug-router` or `LLM_DEBUG_ROUTER=1` to enable request trace prints).
  * `M` : Metadata. `M tag value target` (Attaches key-value metadata to a definition). Tags: `"test"`, `"otel"`, `"guard"`, `"deny"` (§3c); others are kept as annotations.
  * `oe` : OtelEmit. `oe type arg1 arg2 arg3` (Push telemetry payload to async MPSC queue).
  * `.` : Sequence. `. expr1 expr2` (Returns expr2).
  * `"` : String Literal. `"text"`
  * `-1` : Negative literal (no space after `-`; also `-2.5`). `- 5 3` (with a space) is subtraction.

## 2. Memory & Ownership (AFFINE_TYPING)
1. **Rule:** Bindings can be consumed at most ONCE. Unconsumed bindings are auto-dropped at end of scope.
2. **Move (`>`):** Transfer ownership.
3. **Borrow (`$`):** Read-only access.
4. **MutBorrow (`~`):** Mutable access.
5. **Calling user functions:** ownership of parameters is determined strictly by declared types (3e): `str`, `bytes`, and `handle` parameters are owned by the callee and dropped on return; `int`, `money`, `f64`, and `bool` are plain values; shapes are borrowed (the caller keeps and frees them). `$ x` keeps `x` with the caller (the callee gets its own reference); `> x` transfers ownership; a `G` cell stays owned by its instance.
6. **Returning an instance parameter:** a function that fills an instance it was given and returns it (`: fill:Row rows:Row i:int n:int` ending in `$ rows`) returns the caller's own instance. The caller keeps ownership; the result is not a second owner and is not released separately.
7. **Storing in a shape (`S`):** the instance owns the strings and buffers (`str` and `bytes` fields) stored in it and releases them when it is dropped. A fresh or moved value (`sc ...`, `> x`) is handed over; a borrowed one (`$ x`, a `G` cell) gets a reference of its own, so the cell stays valid after `x` is gone. A value replaced by a later `S` lives until the instance is dropped (a binding read from the cell may still use it). Numeric-typed fields (`int`, `money`, `f64`, `bool`) store plain values.

## 3. Data Layout (SoA)
* **Principle:** Struct of Arrays for SIMD-readiness.
* **Metadata:** Index 0 = Count. Index 1..n = Column Pointers.

## 3a. Typed Shape Fields
* **Syntax:** `field:type` (mandatory on every field, no spaces). Types: `int`, `money` (fixed-point, 4 decimals), `f64`, `bool`, `str`, `bytes`.
* **Layout:** unchanged. Every column is still 64 bits; the type is checked at compile time.
* **Checked (E024):** `S` of a value whose kind is known and incompatible; arithmetic on `str`/`bytes`; `sc`, `ss`, `sp`, `sf`, `sr` on numbers; `str`/`% str` on text; `)`/`(`/ `!` on incompatible operands. Kinds come from literals, operators (`sc`→str, `+`→int, `%+`→money, `=`→bool), typed fields read with `G`, parameters, declared function returns, and `L` bindings of those.
* **Compatible kinds:** `int` with `money` and `bool`. `f64` only with `f64`; `str`, `bytes`, and `handle` are distinct (literal `0` is accepted as null sentinel for pointer parameters).
* **Errors:** missing or unknown type or annotation outside a shape E022; duplicate field E023.
* **Interfaces:** `.llmi` shape lines take the same mandatory syntax: `# Row id:int label:str`.
* Example: `# Bill number:str cents:money qty:int` then `S $ b cents 0 "12.50"` fails with E024.

## 3b. Typed JSON and Named Parameters
* **`jp` on shape fields:** `str` → JSON string (0 → null), `money` → exact decimal number (`612345` → `61.2345`, at least 2 places), `int` → exact integer, `bool` → true/false, `f64` → number, `bytes` → base64 string. Layout stays columnar: `{"field":[v0,v1,...]}`.
* **`ju` on shape fields** validates: a value of the wrong JSON type returns 0 with error 400 naming the field (`ju: field 'cents' must be money, got a string`). `money` accepts a number or a decimal string (`"1250.00"`, at most 4 places); `bytes` accepts base64 or base64url; null reads as 0 for every type.
* **f64 fields** store IEEE bits: `G` yields a float, `S` of an integer converts it.
* **Named parameters:** in a literal SQL string passed to `db query`/`db exec`, `:name` binds the params field `name` (repeatable, any order). Checked at compile time (E025). Details: DB_CONNECTORS_GUIDE.md §5 B2.
* **Batch:** `db exec` binds row 0 of its params instance; one statement per row.

## 3c. Route Guards and Request Context
* **Guard:** `M "guard" "name" : h req ...` runs `name req` before `h`; `M "guard" "name:arg"` runs `name req "arg"`. Stack several (`M "guard" "a" M "guard" "b" : h ...`); they run in order and the first denial wins. A guarded function is guarded for every caller, not only the router.
* **Guard function:** borrows `req`, never replies, returns nonzero to allow and 0 to deny. To deny with a status, set the error first: `@2 fail 403 "requires approver"` (`I err fail`, returns 0) or let a component set it (`jose verify_iap` → 401). No error → `403 forbidden`. Each guard starts with a clear error.
* **Denial response:** default `guard_deny` replies with RFC 9457 `application/problem+json` (`type`, `title`, `status`, `detail`, `instance`). Override per handler with `M "deny" "fn"` (`fn` takes `req` and replies), or process-wide with `@1 set_guard_deny fn` (`I http set_guard_deny`; `0` resets).
* **Context:** typed accessors `@3 set_ctx_{int,str,bytes,handle} $ req "key" value` (`I http set_ctx_*`, returns 1; the request keeps its own reference for owned types) and `@2 ctx_{int,str,bytes,handle} $ req "key"` (`I http ctx_*`, returns owned value or 0 when unset). Typical guard tail: `@3 set_ctx_str $ req "email" $ email` (allows and records). Read-only connection details are exposed lazily under the reserved `conn.` prefix (`"conn.peer_ip"`, `"conn.peer_port"`, `"conn.local_port"`, `"conn.protocol"`, `"conn.scheme"`, `"conn.tls"`); `set_ctx_*` rejects `"conn."` keys.
* Read `ctx_*` before replying: `L who @2 ctx_str $ req "email"` then `@4 reply > req ...` (or `@4 reply_bytes > req ...` for `bytes` response bodies).
* **Errors:** E026 (see DIAGNOSTICS.md). Full design: SPEC-guards.md.

## 3d. Row Helpers and Joins
* **Insert:** `@3 insert $ db "table" $ rows` (`I db insert`) inserts every row; columns are the shape's field names. Returns rows inserted, or -1 with the error set ("row N: ..."). Not atomic: wrap in `pg begin`/`commit` (or `exec "BEGIN"`/`"COMMIT"`).
* **Get:** `@4 get $ db "table" "Out" $ key` (`I db get`) selects `Out`'s fields where every field of the key's shape equals its value (ANDed). Same result as `db query`.
* **Join:** `jn $ left $ right "key" "Out"` (or `"lkey=rkey"`): in-memory inner equi-join, one `Out` row per matching pair; fields filled by name, left first. Text keys compare by content; 0/NULL never matches. Left order, then right order.
* The row, key and join inputs need a known shape: from `N`, `ju`, `db query`/`get`, `jn`, a function result, or a shape-typed parameter (`: archive:int db:handle b:Bill`). A non-shape parameter's shape is unknown (E027). Table names are literal identifiers.
* **Escape hatch:** ordering, ranges, `OR`/`IN`, aggregates, outer joins, upserts, `RETURNING`: use `db query`/`db exec` with `:name` parameters.
* **Errors:** E027, E028 (see DIAGNOSTICS.md). Full design: SPEC-db-helpers.md.

## 3e. Typed Parameters, Return Types, and `handle`
* **Syntax:** `name:type` is mandatory on every function definition's return type and every parameter, no spaces: `: late_fee:money b:Bill days:int memo:str` or `: archive:int db:handle b:Bill`. Types are the field types (`int`, `money`, `f64`, `bool`, `str`, `bytes`), `handle` (managed component/runtime handles including `I io stdin`/`stdout`/`stderr`), or a shape name. A backtick follows the type: `n:int\``.
* **Ownership:** decided by the type, never by inference (section 2, rule 5). `str`, `bytes`, and `handle` are owned/dropped by the callee; `int`/`money`/`f64`/`bool` are plain values; shapes are borrowed. Missing types fail with E022.
* **Return types:** `: fn:type` is checked against the body (E024 on mismatch, E006 on unknown shape; literal `0` is allowed as null sentinel for pointer return types).
* **f64 FFI:** functions taking or returning `f64` (including `I json get_float`, `I num float`, `I num to_money`, `I num to_float`) use true IEEE 754 `double` ABI rather than `i64`.
* **Shape parameters** are borrowed and carry their shape inside the body: `G`/`S` fields are checked (E007), and `jn`, `insert` and `get` accept them.
* **Checked (E024):** inside the body, the parameter has its declared kind (arithmetic on a `str` parameter fails; `f64` in `%+`/`% str` fails). At a call, an argument whose kind, handle, or shape is known and does not match fails: text to `money`, `f64` to `money`, a `Vendor` to `b:Bill`, non-zero `int`/`str`/`f64`/`Shape` to `handle`, raw fds `0`/`1`/`2` in `(`/`)`, an instance to a scalar, a scalar to a shape.
* **Errors:** missing or unknown type E022 (`rate:float`); unknown shape E006 (`r:Reciept`).
* **Interfaces:** `.llmi` function lines require `-> ret_type` and `name:type` per parameter: `: late_fee 2 -> money b:Bill i:int`, `: get_float 2 -> f64 h:handle key:str`, `: wire_ref 1 -> str ref:str`. Importers check calls, result types/shapes, and match LLVM `f64`/`i64` ABI directly from them.
* Example: `: post:money ref:str cents:money` then `@2 post "PAY-1001" 12.50` fails with E024 (use `@1 to_money 12.50`).

## 4. Examples (Dense)
- Add: `+ 10 20`
- Let: `L x 10 + $ x 5`
- If: `? = $ x 10 "yes" "no"`
- Factorial (Recursion): `: fact:int n:int ? $ n * $ n @ fact - > n 1 > n`
- JSON Roundtrip: `: trip:User L u N User 1 . S $ u id 0 1 L j jp $ u ju > j "User"`
- Env Access: `: config:str env "API_KEY"`
- Sequence: `I io stdout\n: seq:int . ) @0 stdout "Part 1\n" ) @0 stdout "Part 2\n"`

## 5. Memory Safety (Affine Logic)
1.  **Consume-Once:** A variable is either **Moved** (`>`) once or **Dropped** (Auto-Drop).
2.  **Borrowing:** Use `$` for multiple reads.
3.  **Invalid Access:** Accessing a moved variable triggers `E004/E005`.
4.  **Capture Safety:** You cannot move (`>`) a variable inside a parallel task or trap (`^`) if it was captured from a parent scope (triggers `E016`).

## 6. Performance Strategy (SoA)
Always prefer columnar access. Instead of an array of objects, use a single instance of a large Shape:
*   `# Point x:int y:int`
*   `L p N Point 1000` -> Allocates 2 contiguous arrays of 1000 `i64`s.
*   `map p "x" func` -> Maps `func` over all `x` values with cache-friendly stride.

## 7. Error Handling
*   **Fatal:** Use `! "msg"` for unrecoverable errors.
*   **Recoverable:** Wrap risky code in trap (`^`).
*   **Panics unwind:** a panic runs back to the nearest trap (or the task's root, which ends the task), and every frame on the way releases what it owns: bound values, values passed in, and temporaries of the expression being evaluated (an earlier argument, the left side of `sc`, a `map` or `flt` result under construction). In an HTTP handler the server answers 500 and nothing the request touched leaks. A panic with no trap on the main thread prints its message and exits 1 without unwinding. C components release through cleanup handlers compiled with `-fexceptions`; Rust components never call back into llmlang code, so no Rust frame is ever unwound.
*   **Result Pattern:** Return `0` (null) for soft failures (common in `ju` JSON unpack).
*   **Last Error:** Runtime and component calls that fail set a per-task error. `I err code` (HTTP-style: 400, 401, 404, 409, 413, 503...), `I err msg`, `I err clear`.
*   **Numeric Parsing & Money/Float Conversions:** `I num ...`: `int` (strict decimal → `int`), `float` (strict finite decimal/scientific → `f64`), `money` (exact ≤4-decimal string → `money`, no binary float error), `to_money` (`f64` → `money`, `llround(x * 10000.0)` half away from zero, rejects NaN/Inf/overflow), `to_float` (`money` → `f64`). Bad input returns `0`/`0.0` with error 400; success clears the error (`? @0 code` right after). `I json get_float` returns a true `f64`; convert to `money` explicitly with `num to_money`.
*   **Bytes:** `I bytes ...`: `from_str to_str len at slice concat eq find rfind b64url b64 from_b64url from_b64 hex from_hex read_file write_file`. `find`/`rfind hay needle` return an offset or -1 and work on binary data; `sf` stops at the first NUL.
*   **Identifiers:** must not start with `N G S M X L I` (single-letter tokens): `InvoiceRow` fails with E002.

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
    %* $ bal $ rate
```

**Auto-Instrumented Function:**
```llm
M "otel" "process_order" : process_order req
    // Compiler auto-wraps with span entry/exit and timing
    + $ req 1
```
