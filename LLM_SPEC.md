# llmlang: Core Language Specification (v2.1)
[TOKEN_OPTIMIZED: HIGH_DENSITY — Plain-text model copy: `LLM_SPEC.txt`]

## Optional Spec Parts (Load Only When Needed)
* `docs/spec/http.md` (`docs/spec/http.txt`): Load for HTTP/HTTPS servers, routers (`rt`), route guards (`M "guard"` / `M "deny"`), request context (`ctx_*`), outbound HTTP (`http`, `I http fetch`), or TLS/crypto (`I crypto`, `I cms`).
* `docs/spec/databases.md` (`docs/spec/databases.txt`): Load for SQL databases (`I db`), named `:param` queries, row helpers (`insert`, `get`), or in-memory joins (`jn`).
* `docs/spec/concurrency.md` (`docs/spec/concurrency.txt`): Load for structured concurrency (`par`, `fan`, `pmap`), typed channels (`chan`/`csend`/`crecv`/`cclose`), or `M "max_fork_depth"`.
* `docs/runtime-internals.md`: Load only when tuning `LLM_*` limits, regex cache, SSRF env vars, or inspecting ABI/unwinding internals.

## 1. Syntax & Grammar
* **Form:** Prefix-arity AST.
* **Tokens:** Single-char ASCII and short keywords.
* **Comments:** `//` (Line comment only; no `/* */`). Use `///` for doc comments directly above top-level definitions (carried into `.llmi` as `//` lines by `--emit-sig`, returned by `llm-mcp`, and extracted/stripped via `llmlang docs` / `llmlang strip-docs`); document return-value meaning, error codes, edge cases, and units in one line rather than restating parameter names/types. File-level `///` comments are separated from the first declaration by a blank line.
* **Operators:**
  * `+`, `-`, `*`, `/` : Binary Math.
  * `%` : Modulo. `% a b` (`% 10 3` is `1`, `% + a b 3` is `(a + b) % 3`). Truncates like `/`, so the sign follows `a` (`% -7 3` is `-1`). Operands are `int` or `money`; `f64` is `E024`. Traps on zero divisor and `INT64_MIN % -1`. `%` is never money; money is `💰`. Python `%`/`//` floor instead of truncating; when signs may differ, translate `a % b` as `L m % a b ? = m 0 0 ? lt xor m b 0 + m b m`, and `a // b` as `L m % a b L q / a b ? = m 0 q ? lt xor m b 0 - q 1 q`. Always write the space: `%5`, `%+`, `%-`, `%*`, `%/`, `%str` are `E033`.
  * `@` / `@N` : Apply (Function call; **optional** for known functions in scope). `@0 fn`, `@ fn a` or `@1 fn a` (`@` defaults to arity 1), `@N fn a1 ... aN`, or bare `fn a1 ... aN` (works for forward references and 0-arg functions like `stdin`, `code`, `new`). Explicit `@N` with a wrong count still fails with `E024`. Locals/params shadow functions. Bare names in callback positions (`map`, `flt`, `pmap`, `rt`, `ParamType::Fn` args) stay callback references. Call imported symbols by bare symbol name (`I bytes len` -> `len b` or `@1 len b`, never `@1 bytes len`).
  * `>` : Move (Consume). `> x` or `> ^idx`
  * `$` : Borrow (Read). **Preferred form inside expressions is the bare name (`x`)**, which borrows automatically; keep `$` where a function body starts with a variable (`: id:int x:int $ x`; bare body start is `E022`) or for De Bruijn borrows (`$ ^idx`).
  * `~` : MutBorrow (currently lowers as borrow). `~ x` or `~ ^idx`
  * `=`, `ne`, `<`, `lt`, `gt`, `ge`, `le` : Binary Comparison returning `bool` (`1`/`0`). `=` and `ne` perform value equality/inequality on `int`/`money`/`f64`/`bool`, `str`/`json` (UTF-8 byte equality), and `bytes`, while `= ref 0` / `ne ref 0` check null (`str`/`bytes` vs non-zero `int` is `E024`). `ge`/`le`/`gt`/`lt`/`<` accept `int`, `money`, and `f64` (ordered IEEE 754 `oge`/`ole`, so `NaN` returns `0`; `ne` is `une`, inverse of `oeq`). For case/diacritic-insensitive string equality, use `I str eq_ci`/`eq_flat`/`eq_opts`. No `true`/`false` literals (use `1`/`0`; `?` branches on non-zero).
  * `&`, `|`, `xor` : Bitwise operations.
  * `:` : Define. `: name:ret_type args body`. Every function definition must declare its return type and every parameter type: `: late_fee:money b:Bill days:int memo:str` (§3e).
  * `#` : Shape (SoA). `# Name f1:type1 f2:type2 ...`; every shape field must declare its type (`# Bill vendor:str cents:money`, §3a).
  * `?` : Branch. `? cond t f` (branches on non-zero). When a branch diverges via `R`, outer moves in the diverging branch do not trigger `E009`.
  * `?!` : Guard (no dummy else `0`). `?! cond body` desugars to `? cond body 0` (ideal for early-return guards inside `.` chains: `. ?! = n 0 R -1 + n 1`).
  * `[ ... ]` : Optional grouping. `[ expr ]` must contain exactly one complete expression (no codegen effect). Useful for long nested expressions so a miscounted operand reports `E001` at the `[` or `]` boundary instead of shifting later code.
  * `R` : Return. `R expr` early-returns from the current function, dropping remaining live owned bindings in LIFO order. Disallowed inside `^` trap bodies/fallbacks or concurrent task/reducer bodies (`E029`).
  * `match` : Multi-way value match. `match scrutinee N [pat body]... default`, where `N` is a non-negative integer literal, evaluating `scrutinee` once (supports `int`/`money`/`bool`/`f64`/`str`/`json`/`bytes`/`handle`/`<Shape>`, plus `0` null sentinel for pointer-like scrutinees; patterns cannot move variables (`E009`), pattern/arm types are checked (`E024`), and arm ownership moves are reconciled (`E009`, excluding diverging arms ending in `R`)).
  * `` ` `` : Expand (Template). `` ` name ``
  * `N` : New (SoA). `N Shape count` (allocates `count` zero-initialized rows; `count` may be `0`).
  * `G` : Get (SoA). `G inst field idx`
  * `S` : Set (SoA). `S inst field idx val`
  * `x.f` / `S x.f val` : Row-0 shape access (no spaces around `.`). `x.f` lowers to `G $ x f 0`; `S x.f val` lowers to `S $ x f 0 val`. Passes the same checks (`E007`, `E024`, `E032`).
  * `A` : Append (SoA). `A inst` -> `int` (appends one zero-initialized row, growing column storage geometrically in place, and returns the new row index; `sl inst` tracks rows in use separately from capacity. Borrowed `G` cells remain valid across `A`; appending through a second reference updates the shared shape in place; disallowed on captured shapes in `par`/`fan` with `E032`).
  * `X` : Export. `X ...`
  * `L` : Let (Local). `L name val body` (infers type from `val`; MUST NOT carry `:type`, `L x:int 5` is `E022`).
  * `I` : Import. `I mod sym1 [sym2 ...]` (one or more space-separated symbols from `mod` on the same line; resolves via built-in modules §3f or `<mod>.llmi`).
  * `^` : De Bruijn or Trap. `^0`, `^1` refer to De Bruijn variables; standalone `^` is Trap: `^ try fallback`.
  * `sl` : Len. `sl str` (byte length), `sl inst` (rows in use on `<Shape>`), or `sl ch` (buffered count on `chan:<T>`; for `bytes`, use `I bytes len`).
  * `sc` : Cat (String concatenation). `sc s1 s2`
  * `ss` : Sub (Substring). `ss s start len`
  * `sf` : Loc (String location/find). `sf s pat` (returns byte offset or `-1`; stops at first NUL).
  * `sr` : Reg (Regex match). `sr s regex` (POSIX extended regex; prefer `=` for exact string matching).
  * `fo` : File Open. `fo path mode` -> `handle` (same as `I file open`).
  * `(` : Read. `( handle` (takes a `handle`: `I io stdin`, `fo`, `I file open`, or HTTP server; reads a full line dynamically; raw fds `0`/`1`/`2` are `E024`).
  * `)` : Write. `) handle string` (takes a `handle`: `I io stdout`, `I io stderr`, `fo`, `I file open`, or HTTP request, plus a `str`).
  * `str` : Stringify. `str int|f64` -> `str`.
  * `sp` : Split. `sp str delim idx` returns field `idx` (0-based) split on literal `delim`. Empty fields are preserved (`sp "/orders/7" "/" 0` is `""`, `2` is `"7"`; `sp "a,,b" "," 1` is `""`, `2` is `"b"`); past-end index returns `""`.
  * `jp` : Pack (Columnar SoA JSON). `jp inst` -> JSON string (`{"col":[...]}`).
  * `jpo` : Pack Object (Single row). `jpo inst idx` -> JSON object string (`{"col":val,...}`, or `"null"` if empty/OOB).
  * `jpa` : Pack Array (All rows). `jpa inst` -> JSON array of objects (`[{...},...]` or `"[]"` if empty).
  * `ju` : Unpack (Deserialize). `ju json "Shape"` -> inst (validated against each field's declared type, §3b).
  * `map` : Map (Iterator). `map inst "field" func` -> new inst (`func` takes 1 arg of that column's type and returns the same type; untouched columns are copied/duped).
  * `flt` : Filter (Iterator). `flt inst func` -> new inst (`func` takes ALL fields of the shape in declared order and returns non-zero to keep the row).
  * `💰` : Money. Literals `💰12.50`, `💰5` (scaled by 10000, 4 fixed decimals) and ops `💰+`, `💰-`, `💰*`, `💰/` (rejects `f64`; convert via `I num to_money` / `to_float`).
  * `💰str` : Money to String. `💰str money` -> `"X.XXXX"` (or `"-X.XXXX"`).
  * `!` : Panic (NOT logical NOT). `! message` (unwinds to nearest trap or aborts task/process).
  * `tn` / `tn+` / `tn-` : Time Now & arithmetic. `tn` returns TAI64 label (`i64`); `tn+ t secs` and `tn- t1 t2` add/subtract seconds (space after `+`/`-`).
  * `tns` : Time Nano. Returns TAI64 nanoseconds (`i64`).
  * `tz` : TimeZone. Returns local timezone name (`str`).
  * `tg` : Time Get. `tg T index` (0=Y, 1=M, 2=D, 3=H, 4=m, 5=S).
  * `ts` : Time Set. `ts Y M D H m S` -> TAI64 label.
  * `env` : Environment. `env key` -> `str`.
  * `M` : Metadata. `M tag value target` (`"test"`, `"otel"`, `"guard"`, `"deny"`, `"max_fork_depth"`).
  * `oe` : OtelEmit. `oe type arg1 arg2 arg3`.
  * `.` : Sequence. `. expr1 expr2` (returns `expr2`).
  * `"` : String Literal. `"text"` (escapes: `\n`, `\t`, `\r`, `\\`, `\"`).
  * `"""` : Raw Multiline String Literal. `"""..."""` passes quotes, newlines, and backslashes verbatim (strips one leading newline after opening `"""`; allows up to two trailing `"` before closing `"""`). Unterminated is `E000`.
  * `-1` : Negative literal (no space after `-`; also `-2.5`). `- 5 3` (with a space) is subtraction.
* **Critical Lexical & Grammar Rules:**
  * **Reserved exact-word uppercase keywords:** `N`, `G`, `S`, `A`, `M`, `X`, `L`, `I`, `R` cannot be standalone identifiers (`E002`); multi-character identifiers starting with them (`InvoiceRow`, `Node`, `Amount`) are valid.
  * **Reserved lowercase keywords:** `match par fan pmap chan csend csend_to crecv crecv_to cclose map flt http srv rt hdr env fo jp jpo jpa ju jn oe sl sc ss sf sr sp tn tns tz tg ts str gt lt ge le ne xor` cannot be identifiers.
  * **Function body start:** A function body CANNOT begin with a bare variable **or bare function call** (`: id:int x:int x` and `: main:int dbl 3` are both `E022`). Always prefix with `$`, `>`, `@N`, or `[...]`, or use `^0`.
  * **Bare names in expressions:** Inside an expression, bare names are the **preferred borrow form** for locals/params (same as `$`). A bare name of a known function calls it (unless in a callback position, where it evaluates to a `fn` callback reference).
  * **Top-level declarations:** Only `:`, `#`, `I`, `X`, and `M` are allowed at module top level; stray expressions or extra trailing tokens fail with `E001`.

## 2. Memory & Ownership (Affine Typing)
1. **Consume-Once:** Bindings are moved (`>`) at most once; unconsumed bindings auto-drop at scope exit. Accessing a moved variable fails with `E004`/`E005`.
2. **Borrow (`$`) / MutBorrow (`~`):** Use `$` for reads and non-consuming calls. You cannot move (`>`) a variable captured from a parent scope inside a `^` trap or concurrent scope (`E016`).
3. **Calling user functions:** Ownership is determined by declared parameter types (§3e): `str`, `bytes`, `json`, `handle`, and `chan:<T>` are owned/dropped by the callee; `int`/`money`/`f64`/`bool` are plain values; shapes are borrowed (caller keeps and frees them). `$ x` keeps `x` with the caller; `> x` transfers ownership.
4. **Returning an instance parameter:** Shapes are reference-counted. Returning a borrowed shape parameter (`$ rows`) duplicates the handle and returns an independent owned reference.
5. **Storing in a shape (`S`):** The shape owns `str`, `json`, and `bytes` cells stored in it and releases them on drop. Overwriting a `str`/`json`/`bytes` cell via `S` **immediately drops the replaced cell** — do not keep a borrowed `G` reference across an overwriting `S` on the same slot. Returning a `G` cell past its owner's scope automatically emits a dup.

## 3. Shapes, Types, and JSON

### 3a. Typed Shape Fields & Zero-Initialization
* **Syntax:** `# Name field:type ...` (mandatory on every field, no spaces). Types: `int`, `money` (fixed-point, 4 decimals), `f64`, `bool`, `str`, `bytes`, `json` (raw JSON text spliced verbatim in `jp`/`jpo`/`jpa`, or `null` when `0`/unset/invalid JSON).
* **Zero-Initialization (`N Shape count` / `A inst`):** Every newly allocated or appended row is zero-initialized: `int`/`money`/`bool` start at `0`, `f64` starts at `0.0`, and `str`/`bytes`/`json` start as null (`0`). Null (`0`) is distinct from `""`: `= G r s 0 ""` is false on a fresh row (`= G r s 0 0` is true), so text fields that must be empty need `S r s idx ""`.
* **Checked (`E024`):** Incompatible `S` stores; arithmetic on `str`/`bytes`/`json`; `sc`/`ss`/`sp`/`sf`/`sr` on numbers; `str`/`💰str` on text/`json`; `)`/`(`/ `!` on incompatible operands.
* **Compatible kinds:** `int` with `money` and `bool`. `str` with `json`. `f64` only with `f64`; `bytes` and `handle` are distinct (literal `0` is accepted as null sentinel for pointer parameters and refcounted `str`/`bytes`/`json` fields).
* **Errors:** Missing/unknown type or annotation outside shape `E022`; duplicate field `E023`.

### 3b. Typed JSON (`jp`, `jpo`, `jpa`, `ju`)
* **`jp` / `jpo` / `jpa` on shape fields:** `str` -> JSON string (`0` -> `null`), `json` -> raw JSON text spliced verbatim (`0`/invalid -> `null`), `money` -> exact decimal (`612345` -> `61.2345`, at least 2 decimals), `int` -> exact integer, `bool` -> `true`/`false`, `f64` -> number, `bytes` -> base64 string.
* **`ju` on shape fields:** Accepts columnar SoA (`{"col":[...]}`), a single JSON object (`{"Path":"a"}`), or a JSON array of row objects (`[{...},...]`), validating every field. Wrong JSON type, empty/unmatched object, or empty array returns `0` with error `400`. `money` accepts a number or decimal string (at most 4 places); `bytes` accepts base64 or base64url; `json` accepts any JSON value; `null` reads as `0`.
* **`f64` fields:** `G` yields `f64`; `S` of an integer converts it to `f64`.

### 3e. Typed Parameters, Return Types, and `handle`
* **Syntax:** `name:type` is mandatory on every function return type and parameter (no spaces): `: late_fee:money b:Bill days:int memo:str`, `: pipe:int q:chan:Bill`. Allowed types: field types, `handle`, `<Shape>`, `chan:<Elem>`. A backtick follows the type: `n:int\``.
* **Checking:** Return types are checked against the body (`E024` mismatch, `E006` unknown shape; `0` allowed as null sentinel for pointer returns). Calls check argument kinds/handles/shapes (`E024`). Missing/unknown types are `E022`.
* **Interfaces (`.llmi`):** `# Row id:int label:str` and `: late_fee 2 -> money b:Bill i:int`.

### 3f. Everyday Built-in Modules (`I mod sym`)
Import symbols (`I mod sym1 [sym2 ...]`) and call by bare symbol name (`sym ...` or `@N sym ...`). For `http`/`crypto`/`cms` see `docs/spec/http.md`; for `db` see `docs/spec/databases.md`; for optional `lib/<name>/` components see `docs/components.md`.

| Module | Signatures (`: sym arity -> ret params...`) |
| :--- | :--- |
| `io` | `stdin 0 -> handle`, `stdout 0 -> handle`, `stderr 0 -> handle`, `dir_open 1 -> handle path:str`, `dir_next 1 -> bool dir:handle`, `dir_close 1 -> int dir:handle`, `entry_name 1 -> str dir:handle`, `entry_path 1 -> str dir:handle`, `entry_type 1 -> str dir:handle` (`"file"`, `"dir"`, `"symlink"`, `"other"`), `entry_is_dir 1 -> bool dir:handle`, `entry_is_file 1 -> bool dir:handle`, `entry_is_symlink 1 -> bool dir:handle`, `entry_size 1 -> int dir:handle`, `entry_mtime 1 -> int dir:handle` (TAI64), `mkdir 1 -> bool path:str`, `mkdir_all 1 -> bool path:str`, `rmdir 1 -> bool path:str`, `remove 1 -> bool path:str`, `rename 2 -> bool old_path:str new_path:str`, `exists 1 -> bool path:str`, `is_dir 1 -> bool path:str`, `is_file 1 -> bool path:str`, `is_symlink 1 -> bool path:str`, `file_size 1 -> int path:str`, `file_mtime 1 -> int path:str` (TAI64), `cwd 0 -> str`, `chdir 1 -> bool path:str` |
| `args` | `count 0 -> int`, `get 1 -> str idx:int`, `program 0 -> str`, `parser 1 -> handle spec:str`, `parser_from 2 -> handle spec:str args_nl:str`, `add_arg 2 -> int p:handle arg:str`, `add_opt 4 -> int p:handle short_opt:str long_opt:str has_arg:int` (`0`=flag, `1`=required, `2`=optional), `next 1 -> str p:handle` (`""`=done, `"?"`=unknown/unexpected, `":"`=missing arg), `value 1 -> str p:handle`, `opt 1 -> str p:handle`, `parse 1 -> bool p:handle`, `has 2 -> bool p:handle name:str`, `opt_count 2 -> int p:handle name:str`, `get_opt 2 -> str p:handle name:str`, `get_opt_or 3 -> str p:handle name:str fallback:str`, `pos_count 1 -> int p:handle`, `pos 2 -> str p:handle idx:int` |
| `err` | `code 0 -> int`, `msg 0 -> str`, `clear 0 -> int`, `fail 2 -> int code:int msg:str` |
| `num` | `int 1 -> int s:str`, `float 1 -> f64 s:str`, `money 1 -> money s:str`, `to_money 1 -> money x:f64`, `to_float 1 -> f64 m:money` |
| `file` | `open 2 -> handle path:str mode:str`, `close 1 -> int h:handle` |
| `json` | `parse 1 -> handle s:str`, `stringify 1 -> str h:handle`, `get 2 -> handle h:handle key:str`, `get_int 2 -> int h:handle key:str`, `get_float 2 -> f64 h:handle key:str`, `get_bool 2 -> bool h:handle key:str`, `get_money 2 -> money h:handle key:str`, `get_str 2 -> str h:handle key:str`, `get_obj 2 -> handle h:handle key:str`, `get_arr 2 -> handle h:handle key:str`, `has 2 -> bool h:handle key:str`, `is_null 1 -> bool h:handle`, `type_of 1 -> str h:handle` (`"null"`, `"bool"`, `"number"`, `"string"`, `"array"`, `"object"`), `as_int 1 -> int h:handle`, `as_float 1 -> f64 h:handle`, `as_bool 1 -> bool h:handle`, `as_money 1 -> money h:handle`, `as_str 1 -> str h:handle`, `obj_len 1 -> int h:handle`, `obj_key 2 -> str h:handle idx:int` (sorted order), `keys 1 -> handle h:handle` (sorted order), `arr_len 1 -> int h:handle`, `arr_get 2 -> handle h:handle idx:int`, `arr_contains_str 2 -> bool arr:handle target:str` |
| `dict` | `new 0 -> handle`, `len 1 -> int d:handle`, `has 2 -> bool d:handle key:str`, `remove 2 -> bool d:handle key:str`, `clear 1 -> int d:handle`, `key_at 2 -> str d:handle idx:int` (insertion order), `set_int 3 -> int d:handle key:str val:int`, `get_int 2 -> int d:handle key:str`, `get_int_or 3 -> int d:handle key:str fb:int`, `set_money 3 -> int d:handle key:str val:money`, `get_money 2 -> money d:handle key:str`, `get_money_or 3 -> money d:handle key:str fb:money`, `set_float 3 -> int d:handle key:str val:f64`, `get_float 2 -> f64 d:handle key:str`, `get_float_or 3 -> f64 d:handle key:str fb:f64`, `set_str 3 -> int d:handle key:str val:str`, `get_str 2 -> str d:handle key:str`, `get_str_or 3 -> str d:handle key:str fb:str`, `set_bytes 3 -> int d:handle key:str val:bytes`, `get_bytes 2 -> bytes d:handle key:str` (`int` and `money` share the same 64-bit slot; `get_money` reads raw `int` / 10000 with no error) |
| `bytes` | `from_str 1 -> bytes s:str`, `to_str 1 -> str b:bytes`, `len 1 -> int b:bytes`, `at 2 -> int b:bytes idx:int`, `slice 3 -> bytes b:bytes off:int len:int`, `concat 2 -> bytes a:bytes b:bytes`, `eq 2 -> bool a:bytes b:bytes`, `cmp 2 -> int a:bytes b:bytes` (`-1`/`0`/`1`), `find 2 -> int hay:bytes needle:bytes`, `rfind 2 -> int hay:bytes needle:bytes`, `b64url 1 -> str b:bytes`, `b64 1 -> str b:bytes`, `from_b64url 1 -> bytes s:str`, `from_b64 1 -> bytes s:str`, `hex 1 -> str b:bytes`, `from_hex 1 -> bytes s:str`, `read_file 2 -> bytes path:str max_len:int`, `write_file 2 -> int path:str b:bytes` |
| `str` | `eq 2 -> bool a:str b:str`, `eq_ci 2 -> bool a:str b:str`, `eq_flat 2 -> bool a:str b:str`, `eq_opts 3 -> bool a:str b:str flags:int` (`0`=exact, `1`=case-fold, `2`=diacritic-flatten, `3`=both), `fold 2 -> str s:str flags:int`, `cmp 2 -> int a:str b:str` (`-1`/`0`/`1`), `trim 1 -> str s:str`, `trim_left 1 -> str s:str`, `trim_right 1 -> str s:str`, `repeat 2 -> str s:str n:int`, `pad_left 2 -> str s:str width:int` (Unicode char width), `pad_right 2 -> str s:str width:int` (Unicode char width), `rfind 2 -> int hay:str needle:str`, `starts_with 2 -> bool s:str prefix:str`, `ends_with 2 -> bool s:str suffix:str`, `contains 2 -> bool s:str needle:str`, `regex_cache_config 2 -> int cap:int policy:str`, `regex_cache_clear 0 -> int`, `regex_cache_stats 0 -> str` |
| `env` | `get 1 -> str key:str`, `get_or 2 -> str key:str fallback:str` (fallback when unset or empty), `get_int_or 3 -> int key:str fallback:int min_val:int`, `get_bool_or 2 -> bool key:str fallback:bool` |

## 4. Examples (Dense)
* Add: `+ 10 20`
* Let: `L x 10 + x 5`
* If: `? = x 10 "yes" "no"`
* Factorial: `: fact:int n:int ? $ n * n fact - > n 1 > n`
* Growable Shape: `L rows N Row 0 L i A rows . S rows id i 42 sl rows`
* Row-0 Record: `L s N State 1 . S s.count + s.count 1 s.count`
* JSON Roundtrip: `: trip:User L u N User 1 . S u.id 1 L j jp u ju > j "User"`
* Value Equality & Folding: `= s "ok"`, `ne s "err"`, `= s 0`, `I str eq_ci` -> `eq_ci "Straße" "STRASSE"`
* Early Return Guard: `: check:int n:int . ?! = n 0 R -1 + n 1`
* Grouped Expr: `[ ? ge x 0 [ + x 1 ] [ - x 1 ] ]`
* Multi-way Match: `: code_msg:str code:int match $ code 2 200 "ok" 404 "missing" "err"`
* Sequence:
  ```llm
  I io stdout
  : seq:int . ) stdout "Part 1\n" ) stdout "Part 2\n"
  ```

## 5. Error Handling
* **Fatal / Trap:** `! "msg"` panics and unwinds to the nearest `^ try fallback` (or task root), releasing all owned locals and temporaries on unwound frames. An uncaught panic on the main thread prints its message and exits `1`.
* **Result Pattern:** Soft failures return `0` (null) or `-1`.
* **Last Error:** Failing runtime/module calls set a per-task error (`I err code` HTTP-style codes 400/401/403/404/409/413/..., `I err msg`, `I err clear`) and clear it on success. `I num` returns `0`/`0.0` with error `400` on bad input. Exception: `I bytes` decoders (`from_b64`, `from_b64url`, `from_hex`) and `read_file` return null (`0`) on failure without setting `I err`.
* **Bytes vs Strings:** `I bytes find`/`rfind` work on binary data containing NUL; `sf` stops at the first NUL.
* **Limits & Internals:** Compiler nesting limit is `128` (`E030`); runtime limits and env vars are in `docs/runtime-internals.md`.

## 6. Canonical Patterns
**Recursive Loop:**
```llm
: loop:int i:int count:int
    ? < i count
        . ... // Work
          loop + i 1 count
        0
```

**Financial Calculation:**
```llm
: calc_interest:money bal:money rate:money
    💰* bal rate
```

**Auto-Instrumented Function:**
```llm
M "otel" "process_order" : process_order:int req:int
    + req 1
```

## 7. Common Mistakes (Wrong vs Right)
* **Steps without `.`:** A function body is one expression. Leaving a second expression or trailing `0` without `.` ends the function early and fails with `E001` (`L` already takes its body as its 3rd operand, so do not put `.` between `L` and its body).
  * Wrong: `: main:int` followed by `rt "8080" 0 h_404` and `0` (extra token `0` -> `E001`).
  * Right: `: main:int` followed by `. rt "8080" 0 h_404 0` (or just `rt "8080" 0 h_404`).
* **Operand counts (`?` vs `?!` and `ne`):** `?` always takes 3 operands (`? cond then else`), never 2; use `?! cond body` for a 2-operand guard without dummy `0`. There is no `!=` operator, and `!` is panic (expects `str`, not logical NOT); use `ne x y`.
  * Wrong: `? = x 0 1` (missing else -> `E001`), `!= x y` or `! = x y` (`!` is panic -> `E024`).
  * Right: `?! = x 0 R 1` (or `? = x 0 1 0`) and `ne x y`.
* **Command-line options (`I args`):** `parser` accepts short-option specs only (e.g. `"vo:"`); long options require `add_opt`. `next` returns the declared canonical name without dashes (short name if declared, e.g. `"v"` for both `-v` and `--verbose`, else the long name), whereas `opt` returns the raw token the user typed with leading dashes (`"-v"` or `"--verbose"`). `has`, `opt_count`, `get_opt`, and `get_opt_or` take option names without dashes and silently return the default (clearing `I err`) for an undeclared or dashed name.
  * Wrong: `parser "--verbose"`, `= opt p "--verbose"` (misses `-v`), or `get_opt_or p "--port" "8080"` (always returns `"8080"`).
  * Right: `L p parser "v" . add_opt p "v" "verbose" 0 ... = next p "v"`, and `get_opt_or p "port" "8080"`.
* **Last error (`I err`):** `code` and `msg` describe only the most recent runtime call; any later successful runtime call (including `program`, `stdout`) clears them. Read `code` and `msg` immediately before calling anything else.
  * Wrong: `L d dir_open path L prog program ? code ...` (`program` cleared the error).
  * Right: `L d dir_open path L ec code L em msg ? ec ...`.
* **Missing directories (`I io dir_open`):** `dir_open` on a missing directory does not panic; it returns `0` and sets last error to `404`. Without checking `= d 0` or `code`, `dir_next` returns `0` immediately and the directory looks empty.
  * Wrong: `L d dir_open path walk d` (silently treats missing dir as empty).
  * Right: `L d dir_open path . ?! = d 0 ! sc "open failed: " msg walk d`.

