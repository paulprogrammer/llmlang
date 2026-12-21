# 3rd-Party Database Driver SDK Guide (`LlmDriverV1`)

`llmlang` supports dynamically loaded (`dlopen`) database drivers without recompiling the `llmlang` compiler or runtime. Any shared library (`.so` on Linux, `.dylib` on macOS) implementing the standalone C ABI declared in [include/llmlang_driver.h](../include/llmlang_driver.h) can register primary driver names and aliases usable directly from `I db connect` and `I db connect_binding`.

---

## 1. SDK Header & Distribution

- **Source checkout:** `include/llmlang_driver.h`
- **Prebuilt release artifacts:** `prebuilt/driver-sdk/llmlang_driver.h` (verified automatically by `tests/test_prebuilt_dist.sh`)
- Zero Rust, Cargo, or `llmlang` internal headers are required to build a 3rd-party driver plugin; any C, C++, Rust (`cdylib`), or Zig toolchain can compile against `include/llmlang_driver.h`.

---

## 2. ABI Reference (`LlmHostApiV1` & `LlmDriverV1`)

### 2.1 ABI Constants & Entry Point

| Symbol / Constant | Value / Signature | Notes |
| :--- | :--- | :--- |
| `LLM_DRIVER_ABI_MAGIC` | `0x4C445256u` (`"LDRV"`) | Set in `LlmDriverV1.magic` and checked on `LlmHostApiV1.magic`. |
| `LLM_DRIVER_ABI_VERSION` | `1u` | Set in `LlmDriverV1.abi_version`. |
| `LLM_DRIVER_INIT_SYMBOL` | `"llm_db_driver_init_v1"` | Exported plugin constructor. |
| `llm_db_driver_init_v1` | `int32_t fn(const LlmHostApiV1* host, LlmDriverV1* out_driver)` | Return `0` on success; non-zero aborts load (sets `host->set_error` or HTTP-style code in `400..=599`). |

### 2.2 `LlmDriverV1` Descriptor

Populate all required fields in `out_driver`:
- `magic` (`LLM_DRIVER_ABI_MAGIC`), `abi_version` (`LLM_DRIVER_ABI_VERSION`), `struct_size` (`sizeof(LlmDriverV1)`), `reserved` (`0`).
- `name`: valid identifier (`[A-Za-z0-9_-]{1,64}`), non-NULL, UTF-8, static lifetime (valid until `shutdown()` returns).
- `aliases`: optional `NULL`-terminated pointer array (up to 16 alias strings sharing the same identifier rule), or `NULL`.
- `connect(conn_str) -> int64_t` (**required**): returns opaque positive connection handle (`> 0`) on success, or `0` on failure (calling `host->set_error(code, msg)`).
- `query(conn, sql, fields_csv, params) -> int64_t` (**required**): returns an SoA result handle finalized by `host->rows_finish`, or `0` on failure.
- `exec(conn, sql, params) -> int64_t` (**required**): returns affected row count (`>= 0`) on success, or `< 0` on failure.
- `close(conn) -> void` (**required**): closes/frees the driver handle returned by `connect`.
- `get_error(conn) -> const char*` (*optional*): returns connection-scoped NUL-terminated error message (or `NULL`).
- `error_code(conn) -> int32_t` (*optional*): returns HTTP-style error status (`400`, `409`, `503`, etc., or `0` to fall back to `I err code`).
- `shutdown() -> void` (*optional*): invoked cleanly inside `llm_runtime_shutdown()` immediately before `dlclose`.

### 2.3 `LlmHostApiV1`, Parameter Accessors, & SoA Result Builder

- **Errors & values:** `set_error`, `clear_error`, `new_string`, `new_bytes`, `db_null`, `db_is_null`, `dup_value`, `drop_value`.
- **Parameters (`LlmParamsHandle`):**
  - `params_row_count(params)`, `params_col_count(params)`
  - `params_col_type(params, col)` -> `LLM_SOA_COL_INT` (`0`), `LLM_SOA_COL_F64` (`1`), `LLM_SOA_COL_STR` (`2`), `LLM_SOA_COL_BYTES` (`3`)
  - `params_is_null(params, col)`, `params_get_int(params, col)`, `params_get_str(params, col, &len)`, `params_get_bytes(params, col, &len)`
  - **Lifetime:** `params` handles and pointers returned by `params_get_str` / `params_get_bytes` live in a stack-pinned scratch arena inside `llmlang` for the duration of a single synchronous `query` or `exec` call. Never store them past `query`/`exec` return and never free them manually.
- **SoA Result Builder (`LlmRowsHandle`):**
  - Start with `rows_new(fields_csv)` (pass `fields_csv` received by `query`).
  - For each row, push cells in column order using `rows_push_int`, `rows_push_text`, `rows_push_bytes`, `rows_push_null`, then call `rows_end_row(rows)`.
  - Finish with `rows_finish(rows)` (returns an owned SoA handle to return from `query`), or cancel cleanly via `rows_abort(rows)` on any error before returning `0`. Every `rows_new` **must** end with either `rows_finish` or `rows_abort`.

### 2.4 Concurrency & Unwind Rules

- `connect`, `query`, `exec`, `close`, and `shutdown` must be thread-safe when invoked concurrently from multiple OS carrier threads.
- Never cache `LlmParamsHandle` or `LlmRowsHandle` across threads or coroutine yields.
- Plugins must never unwind C++ exceptions across C ABI boundaries (`-fno-exceptions` or catch internally and report via `host->set_error` + error return).

---

## 3. Loading Mechanisms (3 Supported Modes)

### 3.1 Explicit Runtime Load (`I db load_driver`)

```llm
I db load_driver
I db connect
I err code
I err msg

: main:int
    L ok @1 load_driver "/opt/llmlang/drivers/libllm_driver_custom.so"
    . ? = $ ok 0 ! sc "load failed: " @0 msg 0
    L c @2 connect "custom" "mem://ok"
    0
```

Returns `1` on success (clearing `I err code`) or `0` on failure with `I err code` / `I err msg` populated. Reloading the exact same canonical path is idempotent (`1`).

### 3.2 Environment Auto-Load (`LLM_DB_DRIVER_PATH`)

Set `LLM_DB_DRIVER_PATH` to a colon-separated (`:`) list of absolute `.so`/`.dylib` file paths or directories (all regular `.so`/`.dylib` files inside listed directories are scanned in sorted order). Plugins load automatically on the first `I db connect` / `connect_binding` call with zero source changes.

### 3.3 Component Manifest Auto-Implication (`-I <dir>` + `component.toml`)

Package a plugin alongside a `<driver>/component.toml` and `<driver>/<driver>.llmi` (optional minimal `.llmi` exposing `: enabled 0 -> int`) in an include directory passed with `-I`:

```toml
name = "custom"
plugin = "libcustom_driver.so"
implies_drivers = ["custom"]
```

Relative `plugin` paths resolve against the component's directory (absolute paths are also supported). When a program uses `@2 connect "custom" ...` and is compiled with `llm-clang app.llm -I /path/to/ext_libs -o app`, the compiler automatically emits startup initialization loading the plugin before `main()`.

---

## 4. Security Model & Error Codes

`load_driver_path` validates paths and descriptors before registering any driver:

| Code | Condition |
| :--- | :--- |
| `400` | Empty path, non-regular file/directory passed to `load_driver`, NUL byte, corrupt shared library / missing `llm_db_driver_init_v1`, bad `magic` / `abi_version` / `struct_size`, missing required vtable function, invalid `name`/`aliases`, or generic non-HTTP init return code. |
| `403` | Relative path, path containing `..` parent traversal segments, world-writable `.so`/`.dylib` (`mode & 0o002 != 0`), or `.so`/`.dylib` inside a world-writable parent directory without sticky bit. |
| `404` | Shared object file does not exist. |
| `409` | Driver `name` or alias collides with a reserved built-in (`sqlite`, `postgresql`, `postgres`, `duckdb`) or an already-loaded 3rd-party plugin from a different canonical path. |
| `501` | Connected driver name not registered (or missing optional callback), or attempt to connect without loading. |
| `503` | Plugin `init`/`connect` unavailable error (`host->set_error(503, ...)` or `connect` failure fallback). |

---

## 5. Minimal C Driver Example & Build Commands

```c
#include "llmlang_driver.h"
#include <string.h>

static const LlmHostApiV1* g_host = NULL;

static int64_t demo_connect(const char* conn_str) {
    if (!conn_str || conn_str[0] == '\0') {
        g_host->set_error(400, "empty connection string");
        return 0;
    }
    return 1; /* opaque handle */
}

static int64_t demo_query(int64_t conn, const char* sql, const char* fields_csv, LlmParamsHandle params) {
    (void)conn; (void)sql; (void)params;
    LlmRowsHandle rows = g_host->rows_new(fields_csv);
    if (!rows) return 0;
    if (g_host->rows_push_int(rows, 42) != 0 ||
        g_host->rows_push_text(rows, "ok", 2) != 0 ||
        g_host->rows_end_row(rows) != 0) {
        g_host->rows_abort(rows);
        return 0;
    }
    return g_host->rows_finish(rows);
}

static int64_t demo_exec(int64_t conn, const char* sql, LlmParamsHandle params) {
    (void)conn; (void)sql; (void)params;
    return 1;
}

static void demo_close(int64_t conn) { (void)conn; }

int32_t llm_db_driver_init_v1(const LlmHostApiV1* host, LlmDriverV1* out) {
    if (!host || !out || host->magic != LLM_DRIVER_ABI_MAGIC) return -1;
    g_host = host;
    memset(out, 0, sizeof(*out));
    out->magic = LLM_DRIVER_ABI_MAGIC;
    out->abi_version = LLM_DRIVER_ABI_VERSION;
    out->struct_size = sizeof(*out);
    out->name = "demo3p";
    out->connect = demo_connect;
    out->query = demo_query;
    out->exec = demo_exec;
    out->close = demo_close;
    return 0;
}
```

**Compile:**
- **Linux:** `clang -O2 -shared -fPIC -Iinclude demo3p.c -o libllm_driver_demo3p.so && chmod 755 libllm_driver_demo3p.so`
- **macOS:** `clang -O2 -shared -fPIC -undefined dynamic_lookup -Iinclude demo3p.c -o libllm_driver_demo3p.dylib`
- **Rust (`cdylib`) / Zig (`-shared`):** define `#[repr(C)]` / `extern struct` matching `LlmHostApiV1` and `LlmDriverV1` byte-for-byte against `include/llmlang_driver.h` and export `#[no_mangle] pub extern "C" fn llm_db_driver_init_v1(...) -> i32`.

---

## 6. Testing & Sanitizer Verification

Run the reference positive and negative plugin test suite (covering explicit load, `LLM_DB_DRIVER_PATH` file/dir, `-I` `component.toml` auto-implication, `query`/`exec`/`insert`/`get`/NULL/Bytes/errors, path traversal/world-write rejection, malformed ABI checks, and built-in/3P name collisions):

```bash
LLM_SUITES=driver_plugin bash tests/integration/run_integration.sh
LLM_SANITIZE=1 LLM_SUITES=driver_plugin bash tests/integration/run_integration.sh
```
