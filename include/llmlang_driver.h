/*
 * Public C ABI for 3rd-party dynamic database driver plugins (`LlmDriverV1`).
 *
 * Versioning policy:
 *   - `LLM_DRIVER_ABI_MAGIC` and `LLM_DRIVER_ABI_VERSION` identify this binary
 *     contract. Additive extensions to `LlmHostApiV1` or `LlmDriverV1` append
 *     fields at the end of structs and check `struct_size` before dereferencing.
 *
 * Entry point exported by every shared-library plugin (.so / .dylib):
 *   int32_t llm_db_driver_init_v1(const LlmHostApiV1* host, LlmDriverV1* out_driver);
 *   Returns 0 on success, non-zero on initialization failure.
 */
#ifndef LLMLANG_DRIVER_H
#define LLMLANG_DRIVER_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define LLM_DRIVER_ABI_MAGIC   0x4C445256u /* "LDRV" */
#define LLM_DRIVER_ABI_VERSION 1u
#define LLM_DRIVER_INIT_SYMBOL "llm_db_driver_init_v1"

/* SoA column type tags returned by LlmHostApiV1::params_col_type */
#define LLM_SOA_COL_INT   0u
#define LLM_SOA_COL_F64   1u
#define LLM_SOA_COL_STR   2u
#define LLM_SOA_COL_BYTES 3u

/* Opaque handles passed between host and driver */
typedef void* LlmParamsHandle;
typedef void* LlmRowsHandle;

/*
 * Host API table supplied by llmlang to `llm_db_driver_init_v1`.
 * Valid for the entire lifetime of the loaded plugin.
 * Plugins must never cross threads with an LlmParamsHandle or LlmRowsHandle
 * created for a single query/exec invocation.
 */
typedef struct LlmHostApiV1 {
    uint32_t magic;       /* LLM_DRIVER_ABI_MAGIC */
    uint32_t abi_version; /* LLM_DRIVER_ABI_VERSION */
    uint32_t struct_size; /* sizeof(LlmHostApiV1) */
    uint32_t reserved;

    /* Value constructors & refcounting */
    int64_t (*new_string)(const char* data, size_t len);
    int64_t (*new_bytes)(const uint8_t* data, size_t len);
    int64_t (*db_null)(void);
    int32_t (*db_is_null)(int64_t val);

    /* Per-task last error (`I err code` / `I err msg`) */
    void (*set_error)(int32_t code, const char* msg);
    void (*clear_error)(void);

    /* Reference-counting helpers */
    int64_t (*dup_value)(int64_t val);
    void (*drop_value)(int64_t val);

    /* Read-only parameter accessors (valid during query/exec call;
     * returned string/bytes pointers remain valid until query/exec returns) */
    size_t (*params_row_count)(LlmParamsHandle params);
    size_t (*params_col_count)(LlmParamsHandle params);
    uint8_t (*params_col_type)(LlmParamsHandle params, size_t col);
    int64_t (*params_get_int)(LlmParamsHandle params, size_t col);
    const char* (*params_get_str)(LlmParamsHandle params, size_t col, size_t* out_len);
    const uint8_t* (*params_get_bytes)(LlmParamsHandle params, size_t col, size_t* out_len);
    int32_t (*params_is_null)(LlmParamsHandle params, size_t col);

    /* SoA result builder; every `rows_new` MUST terminate with `rows_finish` or `rows_abort` */
    LlmRowsHandle (*rows_new)(const char* fields_csv);
    int32_t (*rows_push_int)(LlmRowsHandle rows, int64_t val);
    int32_t (*rows_push_text)(LlmRowsHandle rows, const char* data, size_t len);
    int32_t (*rows_push_bytes)(LlmRowsHandle rows, const uint8_t* data, size_t len);
    int32_t (*rows_push_null)(LlmRowsHandle rows);
    int32_t (*rows_end_row)(LlmRowsHandle rows);
    int64_t (*rows_finish)(LlmRowsHandle rows);
    void (*rows_abort)(LlmRowsHandle rows);
} LlmHostApiV1;

/*
 * Driver descriptor filled out by `llm_db_driver_init_v1`.
 * The `name`, `aliases`, and string arrays referenced by it must remain valid
 * until `shutdown()` returns.
 */
typedef struct LlmDriverV1 {
    uint32_t magic;       /* Must be LLM_DRIVER_ABI_MAGIC */
    uint32_t abi_version; /* Must be LLM_DRIVER_ABI_VERSION */
    uint32_t struct_size; /* sizeof(LlmDriverV1) */
    uint32_t reserved;

    const char* name;            /* Primary driver name (`[A-Za-z0-9_-]{1,64}`) */
    const char* const* aliases;  /* Optional NULL-terminated array of aliases (or NULL) */

    /* Returns opaque connection handle (> 0 on success, 0 on failure).
     * On failure, record error via host->set_error or *out_err_code/msg. */
    int64_t (*connect)(const char* conn_str);

    /* Returns owned SoA result handle from host->rows_finish, or 0 on failure. */
    int64_t (*query)(int64_t conn, const char* sql, const char* fields_csv, LlmParamsHandle params);

    /* Returns rows affected (>= 0) on success, or < 0 on failure. */
    int64_t (*exec)(int64_t conn, const char* sql, LlmParamsHandle params);

    /* Closes connection handle opened by `connect`. */
    void (*close)(int64_t conn);

    /* Optional: last connection-scoped error message (NULL or "" if none). */
    const char* (*get_error)(int64_t conn);

    /* Optional: HTTP-style error code for last failure (400, 409, 503, ...). */
    int32_t (*error_code)(int64_t conn);

    /* Optional: process-exit cleanup before `dlclose`. */
    void (*shutdown)(void);
} LlmDriverV1;

typedef int32_t (*LlmDriverInitV1Fn)(const LlmHostApiV1* host, LlmDriverV1* out_driver);

#ifdef __cplusplus
}
#endif

#endif /* LLMLANG_DRIVER_H */
