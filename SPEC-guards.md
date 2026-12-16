# Spec: Route Guards (`M "guard"`) and Request Context (`ctx`)

Status: built on branch `claude/guards-and-helpers`. The design discussion that motivated this feature was not recorded; the design and every assumption below were chosen during the build and are listed for review (section 9).

## 1. Problem

Every authenticated handler repeats the same preamble. From `tests/integration/e2e/payables.llm` before this change:

```llm
: h_submit req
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
: iap req
    L claims @2 verify_iap hdr $ req "x-goog-iap-jwt-assertion" env "IAP_AUDIENCE"
    ? = $ claims 0
        0
        @3 set_ctx $ req "email" @2 claim $ claims "email"

: role req wanted
    ? = sf hdr $ req "x-roles" $ wanted -1
        . @2 fail 403 sc "requires role " $ wanted 0
        1

M "guard" "iap"
M "guard" "role:approver"
: h_approve req no
    L who @2 ctx $ req "email"
    ...
```

### 2.1 Syntax

| Form | Meaning |
|---|---|
| `M "guard" "name" : handler ...` | Run guard `name req` before `handler`. |
| `M "guard" "name:arg" : handler ...` | Run guard `name req "arg"` (arg passed as a string). |
| `M "guard" "a" M "guard" "b" : handler ...` | Stack: `a` runs first, then `b`, then the handler. |

`M "guard"` composes with other metadata (`M "otel" "span"`) in any order.

### 2.2 Guard contract

* A guard is a function of arity 1 (`req`) or 2 (`req arg`), defined in the module or imported.
* It borrows the request. It must not reply (it cannot: replying consumes `req`).
* It returns nonzero to allow, 0 to deny. Guards should return integers (1/0), not owned values.
* To deny with a specific status, it sets the per-task error before returning 0: components already do this (`jose verify_iap` sets 401 with the reason), and `I err fail` sets one directly (new: `@2 fail code msg` returns 0, so `@2 fail 403 "..."` can be a guard's last expression).

### 2.3 What the compiler generates

`M "guard"` is desugared after parsing, so declaration order does not matter and every caller (the router, a test, another function) gets the guarded behavior. For

```llm
M "guard" "a" M "guard" "b:x" : h req id
    BODY
```

the compiler emits

```llm
: h__guarded req id
    BODY
: h req id
    ? . @0 guard_reset @1 a $ req
        ? . @0 guard_reset @2 b $ req "x"
            @2 h__guarded > req $ id
            @1 guard_deny > req
        @1 guard_deny > req
```

* `guard_reset` clears the per-task error before each guard, so a stale code from earlier work cannot leak into a denial.
* `guard_deny req` replies with the per-task error when its code is 400-599, else `403 forbidden`, as `text/plain`. A guard that returns 0 without setting an error therefore yields 403.
* Route parameters other than `req` are passed borrowed (`$`), so both branches leave them in the same state (E009) and the inner handler gets its own reference.
* Guards run in order and stop at the first denial.

### 2.4 Request context

| Builtin | Meaning |
|---|---|
| `@3 http set_ctx req key value` | Stores `value` under `key` on the request; returns 1. The request takes its own reference (strings, Bytes, JSON handles, shapes from the runtime) and drops it when the request is dropped. Setting a key again replaces and drops the old value. Integers are stored as is. |
| `@2 http ctx req key` | The value stored under `key`, or 0. Borrowed: the request keeps ownership. |

Keys are strings, so stacked guards do not collide (`"email"` from `iap`, `"tenant"` from a tenant guard). `ctx` works in any function that has the request, guarded or not.

### 2.5 Diagnostics

* **E026** (compile time): `M "guard"` on something that is not a function definition; a guarded function with no parameters (it must take `req` first); a malformed guard string (empty name, or a name that is not an identifier); a guard function that does not exist; a guard whose arity does not match (1 without `:arg`, 2 with).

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
| `src/compiler/parser/mod.rs` | `http` builtins `ctx`, `set_ctx`, `guard_reset`, `guard_deny`; `err fail`; records guard metadata lines. |
| `src/main.rs`, `src/testing/mod.rs` | Generate functions under any metadata chain (previously an unknown tag dropped the function). |
| `src/compiler/codegen/expr.rs` | `sl` drops an owned operand. |
| `src/runtime/http_server.c` | Context list on `HttpRequest`, the four builtins. |
| `src/runtime/errors.c` | `err_fail`. |
| `src/runtime/memory.c` | `llm_rt_probe`, a safe header probe used to decide what to reference-count. |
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

## 9. Assumptions to review

1. **Guard granularity is the handler function.** A guarded function is guarded everywhere it is called, including direct calls from other functions. If you wanted route-level guards (same handler, different guards per route), this is the wrong unit.
2. **Deny response format** is `text/plain` with the error message, status from the per-task error (400-599) else 403. No `WWW-Authenticate` header on 401, no JSON error body. A JSON API might want `{"error": ...}`.
3. **Guard return value is a boolean.** Allow = nonzero. A guard that returns an owned value (claims) leaks it; guards are expected to store such values with `set_ctx` and return 1.
4. **`ctx` is keyed by string**, request-scoped, and owned by the request. There is no global (per-connection or per-process) context.
5. **One argument per guard**, a string after `:`. `"role:approver"` is supported; `"role:approver,admin"` is passed as one string for the guard to split.
6. **Non-`req` route parameters are passed borrowed** to the inner handler. Observable only through reference counts; semantics are unchanged.
7. **`M "guard"` on a non-HTTP function** is allowed (the first parameter is whatever it is); the generated `guard_deny` only replies when that parameter is a request, and otherwise returns 0.
8. **Error reset per guard**: each guard starts with a clear per-task error. A guard cannot read an error left by the previous guard.
9. **`ctx` naming**: `ctx`/`set_ctx` in the `http` module. If "ctx" in the original discussion meant something broader (a context object passed as a handler parameter), this is the narrower reading.
