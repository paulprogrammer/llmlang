# llmlang Spec: HTTP, Routing, Guards, and Crypto
[OPTIONAL PART — Core spec: `LLM_SPEC.md`]

Load this part when building HTTP/HTTPS servers, routers (`rt`), route guards (`M "guard"` / `M "deny"`), request context (`ctx_*`), outbound HTTP (`http`, `I http fetch`), or TLS/crypto (`I crypto`, `I cms`).

## 1. Operators
* `http` : Outbound HTTP client. `http method url body` -> response `str`.
* `srv` : HTTP server primitive. `srv op arg` (`0`=listen on `str` port -> `handle`, `1`=req method -> `str`, `2`=req path -> `str`, `3`=req body -> `str`, `4`=close server -> `int`).
* `hdr` : HTTP header lookup. `hdr req name` -> header value `str` (rejects duplicate headers with `""` and error `400`).
* `rt` : HTTP router. `rt port num_routes [method path handler]... fallback` (`3 + 3 * N` args; `num_routes` is a non-negative integer literal).
  * `port`: `str` expression (e.g. `"8080"` or `env "PORT"` — not an integer).
  * `method` / `path`: compile-time string literals. Segments starting with `:` match `[^/]+` and are passed as trailing `str` arguments to `handler`.
  * `handler`: function of arity `1 + P` (`P` = `:param` count in `path`), consuming `req:handle` first.
  * `fallback`: arity-1 function consuming `req:handle` when no route matches.

## 2. Route Guards and Request Context
* **Guard:** `M "guard" "name" : h:int req:handle ...` runs `name req` before `h`; `M "guard" "name:arg"` runs `name req "arg"`. Stack several (`M "guard" "a" M "guard" "b" : h ...`); they run in order and the first denial wins. A guarded function is guarded for every caller, not only the router.
* **Guard function:** borrows `req`, never replies, returns nonzero to allow and `0` to deny. To deny with a status, set the error first: `fail 403 "requires approver"` (`I err fail`, returns `0`) or let a component set it (`jose verify_iap` -> `401`). No error -> `403 forbidden`. Each guard starts with a clear error.
* **Denial response:** default `guard_deny` replies with RFC 9457 `application/problem+json` (`type`, `title`, `status`, `detail`, `instance`) using a generic status-derived `"detail"` while logging internal error text to `stderr`. Override per handler with `M "deny" "fn"` (`fn` takes `req` and replies), or process-wide with `set_guard_deny fn` (`I http set_guard_deny`; `0` resets).
* **Context:** `set_ctx_{int,str,bytes,handle} req "key" value` (`I http set_ctx_*`, returns `1`) and `ctx_{int,str,bytes,handle} req "key"` (`I http ctx_*`, returns owned value or `0` when unset). Read-only connection details are available under the reserved `conn.` prefix (`"conn.peer_ip"`, `"conn.peer_port"`, `"conn.local_port"`, `"conn.protocol"`, `"conn.scheme"`, `"conn.tls"`); `set_ctx_*` rejects `"conn."` keys.
* Read `ctx_*` before replying: `L who ctx_str req "email"` then `reply > req ...` (or `reply_bytes > req ...` for `bytes` response bodies).
* **Errors:** `E026` (see `docs/diagnostics.md`). Full design: `docs/design/SPEC-guards.md`.

## 3. Outbound `I http fetch`
* `fetch method url headers body` returns `"<status>\n<body>"` (or `""` on transport error), accepting up to 32 `\n`-separated `"Name: value"` request headers.
* Private/loopback/metadata IPs are blocked by default (`403`; override via env vars in `docs/runtime-internals.md`).
* Parse status with `sp res "\n" 0`; for multi-line bodies, slice past the first newline: `L nl sf res "\n" ss res + nl 1 - sl res + nl 1`.

## 4. Built-in Modules (`http`, `crypto`, `cms`)
| Module | Signatures (`: sym arity -> ret params...`) |
| :--- | :--- |
| `http` | `get 1 -> str url:str`, `post 2 -> str url:str body:str`, `serve 1 -> handle port:str`, `https_serve 4 -> handle port:str cert:str key:str legacy:int`, `accept 1 -> handle srv:handle`, `respond 2 -> int req:handle data:str`, `decode 1 -> str s:str`, `encode 1 -> str s:str`, `get_header 2 -> str req:handle name:str`, `cookie 2 -> str req:handle name:str`, `query_param 2 -> str req:handle key:str`, `form_param 2 -> str body:str key:str`, `bearer_token 1 -> str req:handle`, `serve_rt 2 -> int srv:handle dispatch:fn`, `set_limit 3 -> int srv:handle name:str value:int`, `reply 4 -> int req:handle status:int headers:str body:str`, `reply_bytes 4 -> int req:handle status:int headers:str body:bytes`, `problem 4 -> int req:handle status:int detail:str extra_hdrs:str`, `body 1 -> bytes req:handle`, `read_body 2 -> bytes req:handle max:int`, `body_error 1 -> int req:handle`, `fetch 4 -> str method:str url:str headers:str body:str`, `ctx_int 2 -> int req:handle key:str`, `ctx_str 2 -> str req:handle key:str`, `ctx_bytes 2 -> bytes req:handle key:str`, `ctx_handle 2 -> handle req:handle key:str`, `set_ctx_int 3 -> int req:handle key:str value:int`, `set_ctx_str 3 -> int req:handle key:str value:str`, `set_ctx_bytes 3 -> int req:handle key:str value:bytes`, `set_ctx_handle 3 -> int req:handle key:str value:handle`, `guard_reset 0 -> int`, `guard_deny 1 -> int req:handle`, `set_guard_deny 1 -> int fn_ptr:fn` |
| `crypto` | `sign 2 -> str key:str data:str`, `verify 3 -> int key:str sig:str data:str`, `encrypt 2 -> str key:str data:str`, `decrypt 2 -> str key:str data:str`, `random_bytes 1 -> bytes n:int`, `sha256 1 -> bytes data:bytes`, `hmac_sha256 2 -> bytes key:bytes data:bytes`, `ct_eq 2 -> bool a:str b:str`, `ct_eq_bytes 2 -> bool a:bytes b:bytes` |
| `cms` | `unwrap 2 -> str data:str key:str` |

* `I http` helper notes:
  * `encode`: RFC 3986 §2.3 percent-encoding (counterpart to `decode`, leaving `A-Za-z0-9-._~` unescaped).
  * `cookie`: exact cookie name match in `Cookie` (trims OWS and optional surrounding `"..."`; returns `""` when absent, or `""` with error `400` on duplicate `Cookie` headers).
  * `query_param` / `form_param`: exact key match over `&`-separated pairs, decoding `%XX` and `+` as space (`query_param` reads the request target's query before any `#`).
  * `bearer_token`: case-insensitive `Bearer ` extraction from `Authorization` (returns `""` when missing, non-Bearer, or malformed, or `""` with error `400` on duplicate `Authorization` headers).
  * `problem`: sends RFC 9457 `{"type":"about:blank","title":"...","status":...,"detail":"...","instance":"<path-without-query>"}` with `Content-Type: application/problem+json; charset=utf-8`, `Cache-Control: no-store`, and validated `\n`-separated `extra_hdrs` (rejecting CRLF injection or `Content-Type` overrides with `0`).

* `I crypto` notes:
  * `random_bytes`: generates `1..=65536` CSPRNG bytes via OpenSSL `RAND_bytes`; out-of-range lengths return `0` with error `400`.
  * `sha256` / `hmac_sha256`: return raw 32-byte `bytes` digests (compose with `I bytes hex` / `I bytes b64url`); `hmac_sha256` rejects empty keys with `0` and error `400`.
  * `ct_eq` / `ct_eq_bytes`: constant-time comparison (`CRYPTO_memcmp`) when lengths match; mismatched lengths return `0` immediately, and null/invalid arguments return `0` with error `400`.

## 5. Canonical Handler Pattern (Early Return + `match`)
```llm
I http reply

: route_status:int req:handle kind:str
    . ?! = kind 0
        R reply > req 400 "Content-Type: text/plain" "missing kind"
    L msg match kind 2
        "paid" "200 paid"
        "pending" "202 pending"
        "404 unknown"
    reply > req 200 "Content-Type: text/plain" > msg
```
