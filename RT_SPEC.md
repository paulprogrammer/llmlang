# llmlang: HTTP Router Specification (`rt`)
[TOKEN_OPTIMIZED: HIGH_DENSITY]

## 1. Syntax & Grammar
* **Form:** `rt port num_routes [method path handler]... fallback`
* **Arity:** Variadic, determined by `num_routes` (`N`). Total arguments = `3 + 3 * N`.
* **Arguments:**
  * `port` : Port string expression (e.g. `"8080"` or `env "PORT"` — must evaluate to `str`, not an integer literal).
  * `num_routes` : Compile-time integer literal specifying the number of routes.
  * `method` : Route HTTP method string literal (e.g. `"GET"`, `"POST"`).
  * `path` : Route path pattern string literal (e.g. `"/api"` or `"/users/:id"`). Segments beginning with `:` match `[^/]+` and are extracted in order as extra `str` arguments to `handler`.
  * `handler` : Function of arity `1 + P` (where `P` is the count of `:param` segments in `path`), consuming `req` as its first argument.
  * `fallback` : Arity 1 function consuming `req`, called when no route matches.

## 2. AST Expansion
The parser expands `rt` at parse time into a generated per-request dispatcher function (`_rt_dispatch_N`) paired with the nonblocking coroutine server loop (`I http serve_rt`).

### 2.1 Generated Dispatcher (`_rt_dispatch_N`)
* **Signature:** `: _rt_dispatch_N:int req:handle`
* **Request Parsing:**
  * `L raw_path srv 2 $ req` : Extracts the raw request target (path + optional `?query`).
  * `L path sp $ raw_path "?" 0` : Strips any query string for route matching.
  * `L method srv 1 $ req` : Extracts the HTTP method string.
* **Optional Debug Tracing (`--debug-router` / `LLM_DEBUG_ROUTER=1`):**
  * Disabled by default (zero runtime overhead on the hot path).
  * When compiled with `--debug-router` (or `LLM_DEBUG_ROUTER=1`), `_rt_dispatch_N` logs `raw_path: ...`, `path: ...`, and `method: ...` to stdout before dispatch.
* **Dispatch Tree:**
  * Nested `If` (`?`) and Bitwise And (`&`) checks comparing `method` and `path`.
  * **Exact matching for static routes and methods:** Both HTTP methods (`"GET"`, `"POST"`, etc.) and static paths without `:param` segments lower directly to `=` (`llm_str_eq`), eliminating router regex overhead and preserving per-thread regex cache slots.
  * **Dynamic `:param` routes:** Paths containing `:param` segments lower to `sr` (`llm_reg`, backed by `REG_NOSUB` and a 64-entry per-OS-thread LRU cache) with regex metacharacters in literal segments escaped and `:param` compiled to `[^/]+`.
  * For each `:param` at segment index `idx` (0-based across `/`-separated segments including the leading empty segment before `/`), the dispatcher passes `sp $ path "/" idx` as an additional argument after `> req`.
  * Falls through to `@1 fallback > req` when no route matches.

### 2.2 Entry Point & Concurrency
The in-place `rt` expression expands to:
* `L s srv 0 port @2 serve_rt > s _rt_dispatch_N`

`serve_rt` runs the nonblocking acceptor and spawns each accepted connection on its own lightweight coroutine task across carrier threads (`epoll`/`kqueue`), supporting HTTP/1.1 keep-alive, header/body/idle timeouts, connection caps, panic containment (500 without crashing the process), and graceful `SIGTERM` drain. Default server limits: `LLM_HTTP_MAX_BODY` (10 MiB), `LLM_HTTP_MAX_HEADER` (64 KiB), `MAX_HEADERS` (100 headers/request), and `LLM_HTTP_MAX_CONNECTIONS` (1024).

## 3. Ownership, Guards, and Memory
* **Request consumption:** Handlers and fallbacks consume `req` (`> req`), typically via `@4 reply > req ...` or `) > req ...`.
* **Route guards:** Handlers may be annotated with `M "guard" "name"` / `M "guard" "name:arg"` and `M "deny" "fn"` (see [SPEC-guards.md](./SPEC-guards.md)). Because guards wrap the handler function itself, `_rt_dispatch_N` automatically enforces them.
* **Auto-Drop & Unwinding:** `raw_path`, `path`, `method`, and extracted `:param` strings are automatically dropped on return and released cleanly if a handler panics.

## 4. Code Example (Dense)
```llm
I http reply

: h_home:int req:handle
    @4 reply > req 200 "Content-Type: text/plain" "Home Page"

: h_user:int req:handle id:str
    @4 reply > req 200 "Content-Type: text/plain" sc "User " > id

: h_404:int req:handle
    @4 reply > req 404 "Content-Type: text/plain" "404 Not Found"

: main:int
    rt "8082" 2
        "GET" "/home" h_home
        "GET" "/users/:id" h_user
        h_404
```
