# Spec: Route Guards (`M "guard"`) and Request Context (`ctx`)

Status: Shipped in v0.6.0. Assumptions in section 9 have been reviewed and incorporated (RFC 9457 `problem+json` denials, `M "deny"`, `set_guard_deny`, and lazy read-only `conn.*` context).

## 1. Problem

Every authenticated handler repeats the same preamble. From `tests/integration/e2e/payables.llm` before this change:

```llm
: h_submit:int req:handle
    L who @1 identity $ req
    ? = $ who 0
        @1 deny > req
        ... the actual handler, one indent deeper ...
```

Five handlers carry this block. It costs a nesting level per check, and the failure mode is silent: a handler that forgets the preamble is an unauthenticated endpoint, and nothing in the compiler or the router notices. Role checks (approver vs. clerk) stack a second block on the first. The identity the check produced has nowhere to live except a local, so helpers that need it take it as an extra parameter.

## 2. Design

A guard is an ordinary function that inspects a request and says yes or no. It is attached to a handler with metadata:

```llm
// The caller's email from the IAP assertion, stored for the handler.
: iap:int req:handle
    L claims @2 verify_iap hdr $ req "x-goog-iap-jwt-assertion" env "IAP_AUDIENCE"
    ? = $ claims 0
        0
        @3 set_ctx_str $ req "email" @2 claim $ claims "email"

: role:int req:handle wanted:str
    ? = sf hdr $ req "x-roles" $ wanted -1
        . @2 fail 403 sc "requires role " $ wanted 0
        1

M "guard" "iap"
M "guard" "role:approver"
: h_approve:int req:handle no:str
    L who @2 ctx_str $ req "email"
    ...
```

### 2.1 Syntax

| Form | Meaning |
|---|---|
| `M "guard" "name" : handler ...` | Run guard `name req` before `handler`. |
| `M "guard" "name:arg" : handler ...` | Run guard `name req "arg"` (arg passed as a string). |
| `M "guard" "a" M "guard" "b" : handler ...` | Stack: `a` runs first, then `b`, then the handler. |
| `M "deny" "fn" M "guard" "a" : handler ...` | Use `fn req` instead of the default denial responder for `handler`. |

`M "guard"` and `M "deny"` compose with each other and with other metadata (`M "otel" "span"`) in any order. At most one `M "deny"` may be attached to a guarded handler.

### 2.2 Guard contract

* A guard is a function of arity 1 (`req`) or 2 (`req arg`), defined in the module or imported.
* It borrows the request. It must not reply (it cannot: replying consumes `req`).
* It returns nonzero to allow, 0 to deny. Guards should return integers (1/0), not owned values.
* To deny with a specific status, it sets the per-task error before returning 0: components already do this (`jose verify_iap` sets 401 with the reason), and `I err fail` sets one directly (new: `@2 fail code msg` returns 0, so `@2 fail 403 "..."` can be a guard's last expression).

### 2.3 What the compiler generates

`M "guard"` is desugared after parsing, so declaration order does not matter and every caller (the router, a test, another function) gets the guarded behavior. For

```llm
M "guard" "a" M "guard" "b:x" : h:int req:handle id:str
    BODY
```

the compiler emits

```llm
: h__guarded:int req:handle id:str
    BODY
: h:int req:handle id:str
    ? . @0 guard_reset @1 a $ req
        ? . @0 guard_reset @2 b $ req "x"
            @2 h__guarded > req $ id
            @1 guard_deny > req
        @1 guard_deny > req
```

* `guard_reset` clears the per-task error before each guard, so a stale code from earlier work cannot leak into a denial.
* `guard_deny req` replies with an RFC 9457 Problem Details response (`Content-Type: application/problem+json`):
  ```json
  {"type":"about:blank","title":"Unauthorized","status":401,"detail":"unauthorized","instance":"/expenses/EXP-7"}
  ```
  `status` comes from the per-task error when in 400–599, else `403`; `title` is the standard HTTP reason phrase; `detail` is a generic status-derived message (`"unauthorized"` for 401, `"forbidden"` for 403, or the lowercase HTTP reason phrase) to avoid leaking internal failure details (which are logged to `stderr`); `instance` is the request path with any query string stripped.
* Custom denials: attach `M "deny" "fn"` on a guarded handler to emit `@1 fn > req` instead of `@1 guard_deny > req`, or call `@1 set_guard_deny fn` (`I http set_guard_deny`, pass `0` to reset) to install a process-wide default deny hook invoked by `guard_deny`. A deny function takes `req:handle` (arity 1), can inspect `@0 code`, `@0 msg`, headers, and `@2 ctx_{str,int,bytes,handle} $ req "..."`, and replies with `@4 reply > req ...` (for custom `type` URIs, extension fields, `WWW-Authenticate` headers, or `text/plain`). Calling `@1 guard_deny > req` from inside the global hook falls back to the built-in RFC 9457 responder without recursing.
* Route parameters other than `req` are passed borrowed (`$`), so both branches leave them in the same state (E009) and the inner handler gets its own reference.
* Guards run in order and stop at the first denial.

### 2.4 Request context and connection metadata

| Builtin | Meaning |
|---|---|
| `@3 http set_ctx_{int,str,bytes,handle} req key value` | Typed request-context setters; returns 1. The request takes its own reference for `str`/`bytes`/`handle` and drops it when the request is dropped. Setting a key again replaces and drops the old value. Keys prefixed with `"conn."` are reserved and read-only (`set_ctx_*` returns 0 without modifying context). |
| `@2 http ctx_{int,str,bytes,handle} req key` | Typed request-context getters, returning the value stored under `key`, or `0`. Owned types (`str`/`bytes`/`handle`) return a new reference for the caller. |

Keys are strings, so stacked guards do not collide (`"email"` from `iap`, `"tenant"` from a tenant guard). `ctx` works in any function that has the request, guarded or not.

Mutable `set_ctx` entries are strictly **request-scoped**: under HTTP/2 and HTTP/3 stream multiplexing, concurrent requests share a connection and must not overwrite each other's guard state. Read-only **connection metadata** is exposed lazily from `HttpConn` under the reserved `conn.` prefix (zero allocation unless queried, safe across HTTP/1.1 keep-alive, HTTP/2 streams, and HTTP/3 connection migration):

| Key | Type | Value |
|---|---|---|
| `"conn.peer_ip"` | `str` (owned) | Peer IP address (`AF_INET` / `AF_INET6`), or `0` if unavailable. |
| `"conn.peer_port"` | `int` | Peer TCP/UDP port, or `0` if unavailable. |
| `"conn.local_port"` | `int` | Local server port, or `0` if unavailable. |
| `"conn.protocol"` | `str` (owned) | `"HTTP/1.0"`, `"HTTP/1.1"`, `"HTTP/2"`, or `"HTTP/3"`. |
| `"conn.scheme"` | `str` (owned) | `"https"` when TLS is active, else `"http"`. |
| `"conn.tls"` | `int` | `1` when TLS is active, else `0`. |

### 2.5 Diagnostics

* **E026** (compile time): `M "guard"` or `M "deny"` on something that is not a function definition; a guarded function with no parameters (it must take `req` first); a malformed guard string (empty name, or a name that is not an identifier); a guard function that does not exist; a guard whose arity does not match (1 without `:arg`, 2 with); `M "deny"` without any `M "guard"`, more than one `M "deny"` on a handler, a malformed deny function name, or a deny function that does not exist or does not have arity 1.

## 3. Alternatives considered

| Option | Why not |
|---|---|
| Guards listed on the route table (`rt ... "GET" "/x" h_x guard ...`) | Changes the `rt` grammar and its route count, and a handler called from anywhere other than the router (tests, other handlers) would be unguarded. Metadata on the handler protects the function itself. |
| Guards that reply themselves | The guard would have to consume `req`, so the handler could not run afterwards. Borrow-and-return-a-bit keeps the ownership rules simple. |
| A single untyped `ctx` value per request | Stacked guards would overwrite each other. Keys cost one string compare. |
| `ctx` as a new language token | A builtin import is enough, and it keeps the token table and the parser unchanged. |
| Middleware functions that wrap handlers by hand | That is what users write today. The repetition and the "forgot the check" failure mode are the problem. |

## 4. Commands

```
cargo build --release
./llm-test                                    # everything, including the suites below
LLM_SUITES=guards tests/integration/run_integration.sh
LLM_SUITES=e2e_payables tests/integration/run_integration.sh
```

## 5. Project structure

| Path | Change |
|---|---|
| `src/compiler/parser/guards.rs` | Desugaring pass and E026 checks. |
| `src/compiler/parser/mod.rs` | `http` builtins `ctx_*`, `set_ctx_*`, `reply_bytes`, `guard_reset`, `guard_deny`, `set_guard_deny`; `io` builtins `stdin`, `stdout`, `stderr`; `err fail`; records guard and deny metadata lines. |
| `src/main.rs`, `src/testing/mod.rs` | Generate functions under any metadata chain (previously an unknown tag dropped the function). |
| `src/compiler/codegen/expr.rs` | `sl` drops an owned operand. |
| `lib/http/src/` *(originally `src/runtime/http_server.c`)* | Context map on `HttpRequest`, connection metadata on `HttpConn`, RFC 9457 `guard_deny`, `set_guard_deny`, and the context builtins. |
| `src/runtime/errors.c` | `err_fail`. |
| `lib/memory/src/` *(originally `src/runtime/memory.c`)* | Direct-header atomic refcounting (`LlmRtHeader`, `LLM_RT_IMMORTAL`) and schema-driven SoA drops (`RT_TYPE_SOA`). |
| `tests/integration/guards/expense_api.llm`, `tests/integration/test_guards.py` | Business-case server and tests (14). |
| `tests/lang/leak/len_of_temporary.llm` | Regression for a leak found while building this: `sl` did not free a fresh string (`sl hdr $ req "x"` in every guard). |
| `tests/lang/negative/guard_*.llm` | E026 cases. |
| `tests/integration/e2e/payables.llm` | Converted to guards; its existing suite must pass unchanged. |

## 6. Testing strategy

* Integration (Python, real HTTP): an internal expense-approval API with three guards (service token from env, role from an upstream-proxy header, tenant from a header with a lookup) covering allow, deny with component/explicit codes, default 403, stacked order (first denial wins, later guards not run), `ctx` values visible to the handler, replaced `ctx` keys, guard with argument, unguarded routes unaffected, and the error not leaking between requests.
* Regression: the payables end-to-end suite, converted from hand-written checks to `M "guard"`, must pass with no test changes.
* Negative compile tests for each E026 condition.
* Memory: valgrind on the guarded server for `ctx` values (strings, JSON claims).

## 7. Boundaries

* Always: guards borrow `req`; the denial path is generated, never hand-written.
* Ask first: changing `rt` grammar; per-route guard lists.
* Never: run the handler after a denial; reply from inside a guard.

## 8. Success criteria

* A guarded handler cannot run unless every guard returned nonzero, from any caller.
* Denials carry the guard's status and message, or 403.
* The payables app drops its hand-written preambles and passes its suite.
* `./llm-test` passes.

## 9. Assumptions (reviewed)

1. **Guard granularity is the handler function.** A guarded function is guarded everywhere it is called, including direct calls from other functions. *(Confirmed.)*
2. **Deny response format** defaults to RFC 9457 `application/problem+json` (`type`, `title`, `status`, `detail`, `instance` with query stripped), status from the per-task error (400–599) else 403. Apps needing custom `type` URIs, extension fields, `WWW-Authenticate` headers, or `text/plain` override via `M "deny" "fn"` (per-handler) or `@1 set_guard_deny fn` (process-wide). *(Updated per review.)*
3. **Guard return value is a boolean.** Allow = nonzero. A guard that returns an owned value (claims) leaks it; guards are expected to store such values with `set_ctx` and return 1. *(Confirmed.)*
4. **`ctx_*` is keyed by string**: mutable entries (`set_ctx_*`) are strictly request-scoped (safe under HTTP/2 and HTTP/3 stream multiplexing), while read-only transport/connection details (`conn.peer_ip`, `conn.peer_port`, `conn.local_port`, `conn.protocol`, `conn.scheme`, `conn.tls`) are resolved lazily from `HttpConn` under the reserved `conn.` prefix. *(Updated per review.)*
5. **One argument per guard**, a string after `:`. `"role:approver"` is supported; `"role:approver,admin"` is passed as one string for the guard to split. *(Confirmed.)*
6. **Non-`req` route parameters are passed borrowed** to the inner handler. Observable only through reference counts; semantics are unchanged. *(Confirmed.)*
7. **`M "guard"` on a non-HTTP function** is allowed (the first parameter is whatever it is); the generated `guard_deny` only replies when that parameter is a request, and otherwise returns 0. *(Confirmed.)*
8. **Error reset per guard**: each guard starts with a clear per-task error. A guard cannot read an error left by the previous guard. *(Confirmed.)*
9. **Typed `ctx_*` naming**: `ctx_{int,str,bytes,handle}` / `set_ctx_{int,str,bytes,handle}` in the `http` module. *(Updated in Phase 1.)*
