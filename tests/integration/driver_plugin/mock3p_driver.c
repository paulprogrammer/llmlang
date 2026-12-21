#include "llmlang_driver.h"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef struct {
    char* k;
    char* v; /* NULL means SQL NULL */
    int64_t n;
    uint8_t* raw;
    size_t raw_len;
} MockRow;

typedef struct {
    MockRow rows[128];
    size_t count;
    int32_t last_code;
    char last_err[256];
} MockConn;

static const LlmHostApiV1* g_host = NULL;

static char* dup_cstr_range(const char* s, size_t len) {
    char* p = (char*)malloc(len + 1);
    if (!p) return NULL;
    if (len > 0) memcpy(p, s, len);
    p[len] = '\0';
    return p;
}

static void free_row(MockRow* r) {
    free(r->k);
    free(r->v);
    free(r->raw);
    memset(r, 0, sizeof(*r));
}

static int64_t mock_connect(const char* conn_str) {
    if (!conn_str || strcmp(conn_str, "bad://fail") == 0) {
        if (g_host && g_host->set_error) {
            g_host->set_error(503, "mock3p: connection refused");
        }
        return 0;
    }
    MockConn* c = (MockConn*)calloc(1, sizeof(MockConn));
    if (!c) {
        if (g_host && g_host->set_error) g_host->set_error(500, "mock3p: oom");
        return 0;
    }
    return (int64_t)(intptr_t)c;
}

static void mock_close(int64_t handle) {
    MockConn* c = (MockConn*)(intptr_t)handle;
    if (!c) return;
    for (size_t i = 0; i < c->count; i++) {
        free_row(&c->rows[i]);
    }
    free(c);
}

static int64_t mock_exec(int64_t handle, const char* sql, LlmParamsHandle params) {
    MockConn* c = (MockConn*)(intptr_t)handle;
    if (!c || !sql) return -1;
    c->last_code = 0;
    c->last_err[0] = '\0';

    if (strstr(sql, "BADSQL") != NULL) {
        c->last_code = 400;
        snprintf(c->last_err, sizeof(c->last_err), "mock3p: syntax error");
        return -1;
    }
    if (strstr(sql, "DELETE") != NULL) {
        int64_t deleted = (int64_t)c->count;
        for (size_t i = 0; i < c->count; i++) free_row(&c->rows[i]);
        c->count = 0;
        return deleted;
    }
    if (strstr(sql, "INSERT") != NULL) {
        if (c->count >= 128) {
            c->last_code = 507;
            snprintf(c->last_err, sizeof(c->last_err), "mock3p: table full");
            return -1;
        }
        size_t ncols = g_host->params_col_count(params);
        size_t klen = 0;
        const char* k = ncols > 0 ? g_host->params_get_str(params, 0, &klen) : "k";
        if (k && strcmp(k, "DUPLICATE") == 0) {
            c->last_code = 409;
            snprintf(c->last_err, sizeof(c->last_err), "mock3p: duplicate key 'DUPLICATE'");
            return -1;
        }
        MockRow* r = &c->rows[c->count];
        memset(r, 0, sizeof(*r));
        r->k = k ? dup_cstr_range(k, klen) : dup_cstr_range("", 0);
        if (ncols > 1 && !g_host->params_is_null(params, 1)) {
            size_t vlen = 0;
            const char* v = g_host->params_get_str(params, 1, &vlen);
            if (v) r->v = dup_cstr_range(v, vlen);
        }
        r->n = (ncols > 2 && !g_host->params_is_null(params, 2))
                   ? g_host->params_get_int(params, 2)
                   : 0;
        if (ncols > 3 && !g_host->params_is_null(params, 3)) {
            size_t blen = 0;
            const uint8_t* b = g_host->params_get_bytes(params, 3, &blen);
            if (b && blen > 0) {
                r->raw = (uint8_t*)malloc(blen);
                if (r->raw) {
                    memcpy(r->raw, b, blen);
                    r->raw_len = blen;
                }
            }
        }
        c->count++;
        return 1;
    }
    return 0;
}

static void push_field_for_row(LlmRowsHandle rows, const MockRow* r, const char* col) {
    if (strcmp(col, "k") == 0) {
        if (r->k) g_host->rows_push_text(rows, r->k, strlen(r->k));
        else g_host->rows_push_null(rows);
    } else if (strcmp(col, "v") == 0) {
        if (r->v) g_host->rows_push_text(rows, r->v, strlen(r->v));
        else g_host->rows_push_null(rows);
    } else if (strcmp(col, "n") == 0) {
        g_host->rows_push_int(rows, r->n);
    } else if (strcmp(col, "raw") == 0) {
        if (r->raw) g_host->rows_push_bytes(rows, r->raw, r->raw_len);
        else g_host->rows_push_bytes(rows, (const uint8_t*)"", 0);
    } else {
        g_host->rows_push_null(rows);
    }
}

static int64_t mock_query(int64_t handle, const char* sql, const char* fields_csv, LlmParamsHandle params) {
    MockConn* c = (MockConn*)(intptr_t)handle;
    if (!c || !sql || !fields_csv) return 0;
    c->last_code = 0;
    c->last_err[0] = '\0';

    if (strstr(sql, "BADSQL") != NULL) {
        c->last_code = 400;
        snprintf(c->last_err, sizeof(c->last_err), "mock3p: invalid query");
        return 0;
    }

    const char* filter_k = NULL;
    size_t filter_klen = 0;
    if (strstr(sql, "WHERE k = ") != NULL && g_host->params_col_count(params) > 0 &&
        !g_host->params_is_null(params, 0)) {
        filter_k = g_host->params_get_str(params, 0, &filter_klen);
    }

    LlmRowsHandle rows = g_host->rows_new(fields_csv);
    if (!rows) {
        c->last_code = 500;
        snprintf(c->last_err, sizeof(c->last_err), "mock3p: rows_new failed");
        return 0;
    }

    /* Parse comma-separated field specs `name:type` cleanly. */
    char csv_buf[256];
    snprintf(csv_buf, sizeof(csv_buf), "%s", fields_csv);
    char* col_names[16];
    size_t ncols = 0;
    char* p = csv_buf;
    while (p && *p && ncols < 16) {
        char* comma = strchr(p, ',');
        if (comma) *comma = '\0';
        char* colon = strrchr(p, ':');
        if (colon) *colon = '\0';
        col_names[ncols++] = p;
        p = comma ? (comma + 1) : NULL;
    }

    for (size_t i = 0; i < c->count; i++) {
        const MockRow* r = &c->rows[i];
        if (filter_k && (!r->k || strlen(r->k) != filter_klen || memcmp(r->k, filter_k, filter_klen) != 0)) {
            continue;
        }
        for (size_t col = 0; col < ncols; col++) {
            push_field_for_row(rows, r, col_names[col]);
        }
        g_host->rows_end_row(rows);
    }

    return g_host->rows_finish(rows);
}

static const char* mock_get_error(int64_t handle) {
    MockConn* c = (MockConn*)(intptr_t)handle;
    return c ? c->last_err : "";
}

static int32_t mock_error_code(int64_t handle) {
    MockConn* c = (MockConn*)(intptr_t)handle;
    return c && c->last_code ? c->last_code : 500;
}

static void mock_shutdown(void) {
    g_host = NULL;
}

static const char* const kAliases[] = {"mock3p_alt", NULL};

int32_t llm_db_driver_init_v1(const LlmHostApiV1* host, LlmDriverV1* out_driver) {
    if (!host || !out_driver) return 400;
    if (host->magic != LLM_DRIVER_ABI_MAGIC || host->abi_version != LLM_DRIVER_ABI_VERSION) {
        return 400;
    }
    g_host = host;
    out_driver->magic = LLM_DRIVER_ABI_MAGIC;
    out_driver->abi_version = LLM_DRIVER_ABI_VERSION;
    out_driver->struct_size = (uint32_t)sizeof(LlmDriverV1);
    out_driver->reserved = 0;
    out_driver->name = "mock3p";
    out_driver->aliases = kAliases;
    out_driver->connect = mock_connect;
    out_driver->query = mock_query;
    out_driver->exec = mock_exec;
    out_driver->close = mock_close;
    out_driver->get_error = mock_get_error;
    out_driver->error_code = mock_error_code;
    out_driver->shutdown = mock_shutdown;
    return 0;
}
