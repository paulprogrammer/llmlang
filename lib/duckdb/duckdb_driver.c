// DuckDB driver for `I db connect "duckdb" "path?option=value&..."`.
//
// DuckDB is an in-process analytical engine: a query is CPU and disk work
// inside this process, with no socket to wait on. Every statement therefore
// runs on the runtime's blocking pool (llm_rt_blocking), so a long
// aggregation parks only the calling task and the carrier keeps serving.
//
// Databases are opened once per connection string and shared process-wide
// (DuckDB allows one read-write opener per file, and its database object is
// thread-safe). Each llmlang handle gets its own duckdb_connection, so
// transactions (BEGIN/COMMIT through exec) are per handle. ":memory:" or an
// empty path is one shared in-memory database per connection string.
//
// Results follow the driver v2 cell conventions: integer and boolean columns
// are i64, VARCHAR is text, BLOB is Bytes, NULL is llm_db_null(), and every
// other type (DECIMAL, DOUBLE, DATE, TIMESTAMP, UUID, LIST, ...) is returned
// as DuckDB's own text form. The text conversion is done by DuckDB: the
// query is wrapped as SELECT #1, CAST(#2 AS VARCHAR), ... FROM (<sql>), so
// DECIMAL stays exact and DOUBLE prints its shortest round-trip form.
// Statements that cannot be wrapped (INSERT ... RETURNING) run as written
// and fail with 400 if they return a column that would need conversion.
//
// Settings: DUCKDB_STATEMENT_TIMEOUT_MS (default 30000, 0 disables; expiry
// interrupts the query and reports 504), DUCKDB_MAX_ROWS (default 100000;
// larger results report 413).
#define _GNU_SOURCE
#include <ctype.h>
#include "common.h"
#include "db.h"
#include <duckdb.h>
#include <errno.h>
#include <pthread.h>
#include <stdarg.h>
#include <time.h>

typedef struct OpenDb {
    char* key;
    duckdb_database db;
    char* open_error; // set when duckdb_open_ext failed
    struct OpenDb* next;
} OpenDb;

static OpenDb* g_dbs;
static pthread_mutex_t g_dbs_lock = PTHREAD_MUTEX_INITIALIZER;

typedef struct {
    duckdb_connection conn;
    pthread_mutex_t lock; // one statement at a time per handle
    char* err;
    int err_code;
    long max_rows;
    long timeout_ms;
} DuckHandle;

static long env_long(const char* name, long def, long lo, long hi) {
    const char* v = getenv(name);
    if (!v || !*v) return def;
    char* end;
    long n = strtol(v, &end, 10);
    if (*end || n < lo || n > hi) return def;
    return n;
}

static void set_err(DuckHandle* h, int code, const char* fmt, ...) {
    char buf[1024];
    va_list ap;
    va_start(ap, fmt);
    vsnprintf(buf, sizeof buf, fmt, ap);
    va_end(ap);
    free(h->err);
    h->err = strdup(buf);
    h->err_code = code;
}

static int map_error(duckdb_error_type t) {
    switch (t) {
        case DUCKDB_ERROR_CONSTRAINT:
            return 409;
        case DUCKDB_ERROR_TRANSACTION:   // write-write conflict: retry
        case DUCKDB_ERROR_OUT_OF_MEMORY:
        case DUCKDB_ERROR_IO:
        case DUCKDB_ERROR_CONNECTION:
            return 503;
        case DUCKDB_ERROR_INTERRUPT:
            return 504;
        case DUCKDB_ERROR_PARSER:
        case DUCKDB_ERROR_SYNTAX:
        case DUCKDB_ERROR_BINDER:
        case DUCKDB_ERROR_CATALOG:
        case DUCKDB_ERROR_CONVERSION:
        case DUCKDB_ERROR_MISMATCH_TYPE:
        case DUCKDB_ERROR_INVALID_INPUT:
        case DUCKDB_ERROR_OUT_OF_RANGE:
        case DUCKDB_ERROR_DIVIDE_BY_ZERO:
        case DUCKDB_ERROR_PARAMETER_NOT_RESOLVED:
        case DUCKDB_ERROR_PARAMETER_NOT_ALLOWED:
        case DUCKDB_ERROR_PERMISSION:
            return 400;
        default:
            return 500;
    }
}

// --- opening ---------------------------------------------------------------

typedef struct {
    const char* conn_str;
    OpenDb* out;
} OpenJob;

static long open_job(void* arg) {
    OpenJob* j = arg;
    OpenDb* d = calloc(1, sizeof *d);
    d->key = strdup(j->conn_str);
    char* copy = strdup(j->conn_str);
    char* q = strchr(copy, '?');
    if (q) *q++ = 0;
    const char* path = (!*copy || strcmp(copy, ":memory:") == 0) ? NULL : copy;
    duckdb_config cfg = NULL;
    if (duckdb_create_config(&cfg) == DuckDBError) {
        d->open_error = strdup("duckdb: cannot create a configuration");
    }
    char* save = NULL;
    for (char* kv = q ? strtok_r(q, "&", &save) : NULL; kv && !d->open_error; kv = strtok_r(NULL, "&", &save)) {
        char* eq = strchr(kv, '=');
        if (!eq) {
            asprintf(&d->open_error, "duckdb: option '%s' needs a value", kv);
            break;
        }
        *eq = 0;
        if (duckdb_set_config(cfg, kv, eq + 1) == DuckDBError) asprintf(&d->open_error, "duckdb: unknown or invalid option '%s'", kv);
    }
    if (!d->open_error) {
        char* oerr = NULL;
        if (duckdb_open_ext(path, &d->db, cfg, &oerr) == DuckDBError) {
            asprintf(&d->open_error, "duckdb: cannot open '%s': %s", path ? path : ":memory:", oerr ? oerr : "unknown error");
            d->db = NULL;
        }
        if (oerr) duckdb_free(oerr);
    }
    if (cfg) duckdb_destroy_config(&cfg);
    free(copy);
    j->out = d;
    return 0;
}

// Opens (once) the database for conn_str. Failed opens are not cached, so a
// database that was locked by another process can be retried.
static OpenDb* get_db(const char* conn_str) {
    pthread_mutex_lock(&g_dbs_lock);
    for (OpenDb* d = g_dbs; d; d = d->next) {
        if (strcmp(d->key, conn_str) == 0) {
            pthread_mutex_unlock(&g_dbs_lock);
            return d;
        }
    }
    pthread_mutex_unlock(&g_dbs_lock);
    OpenJob j = {conn_str, NULL};
    llm_rt_blocking(open_job, &j);
    OpenDb* d = j.out;
    if (d->open_error) return d; // caller reports and frees
    pthread_mutex_lock(&g_dbs_lock);
    for (OpenDb* e = g_dbs; e; e = e->next) {
        if (strcmp(e->key, conn_str) == 0) {
            // Another task opened it meanwhile: keep theirs.
            pthread_mutex_unlock(&g_dbs_lock);
            duckdb_close(&d->db);
            free(d->key);
            free(d);
            return e;
        }
    }
    d->next = g_dbs;
    g_dbs = d;
    pthread_mutex_unlock(&g_dbs_lock);
    return d;
}

static long duck_connect_impl(const char* conn_str) {
    DuckHandle* h = calloc(1, sizeof *h);
    pthread_mutex_init(&h->lock, NULL);
    h->max_rows = env_long("DUCKDB_MAX_ROWS", 100000, 1, 100000000);
    h->timeout_ms = env_long("DUCKDB_STATEMENT_TIMEOUT_MS", 30000, 0, 86400000);
    OpenDb* d = get_db(conn_str ? conn_str : "");
    if (d->open_error) {
        // Reported on first use, like the other drivers.
        set_err(h, strstr(d->open_error, "option") ? 400 : 503, "%s", d->open_error);
        free(d->open_error);
        free(d->key);
        free(d);
        return (long)h;
    }
    if (duckdb_connect(d->db, &h->conn) == DuckDBError) set_err(h, 503, "duckdb: cannot create a connection");
    return (long)h;
}

// --- statements --------------------------------------------------------------

typedef struct {
    DuckHandle* h;
    const char* sql;
    const char* fields_csv; // NULL for exec
    long params;
    long result;
    // statement timeout watchdog
    pthread_mutex_t mu;
    pthread_cond_t cv;
    int done;
} StmtJob;

static void* watchdog(void* arg) {
    StmtJob* j = arg;
    struct timespec until;
    clock_gettime(CLOCK_REALTIME, &until);
    until.tv_sec += j->h->timeout_ms / 1000;
    until.tv_nsec += (j->h->timeout_ms % 1000) * 1000000L;
    if (until.tv_nsec >= 1000000000L) {
        until.tv_sec++;
        until.tv_nsec -= 1000000000L;
    }
    pthread_mutex_lock(&j->mu);
    int rc = 0;
    while (!j->done && rc != ETIMEDOUT) rc = pthread_cond_timedwait(&j->cv, &j->mu, &until);
    int fire = !j->done;
    pthread_mutex_unlock(&j->mu);
    if (fire) duckdb_interrupt(j->h->conn);
    return NULL;
}

static int is_int_type(duckdb_type t) {
    switch (t) {
        case DUCKDB_TYPE_BOOLEAN:
        case DUCKDB_TYPE_TINYINT:
        case DUCKDB_TYPE_SMALLINT:
        case DUCKDB_TYPE_INTEGER:
        case DUCKDB_TYPE_BIGINT:
        case DUCKDB_TYPE_UTINYINT:
        case DUCKDB_TYPE_USMALLINT:
        case DUCKDB_TYPE_UINTEGER:
            return 1;
        default:
            return 0;
    }
}

static int is_native(duckdb_type t) {
    return is_int_type(t) || t == DUCKDB_TYPE_VARCHAR || t == DUCKDB_TYPE_BLOB;
}

static char* trim_sql(const char* sql) {
    char* s = strdup(sql);
    size_t n = strlen(s);
    while (n && (s[n - 1] == ';' || s[n - 1] == ' ' || s[n - 1] == '\n' || s[n - 1] == '\t' || s[n - 1] == '\r')) s[--n] = 0;
    return s;
}

// Prepares sql; for queries with columns DuckDB would need to convert,
// prepares the text-converting wrapper instead when possible.
static duckdb_prepared_statement prepare(DuckHandle* h, const char* sql, int is_query) {
    duckdb_prepared_statement st = NULL;
    if (duckdb_prepare(h->conn, sql, &st) == DuckDBError) {
        const char* e = duckdb_prepare_error(st);
        set_err(h, 400, "duckdb: %s", e ? e : "cannot prepare statement");
        duckdb_destroy_prepare(&st);
        return NULL;
    }
    if (!is_query) return st;
    idx_t ncols = duckdb_prepared_statement_column_count(st);
    int convert = 0;
    for (idx_t c = 0; c < ncols; c++)
        if (!is_native(duckdb_prepared_statement_column_type(st, c))) convert = 1;
    if (!convert) return st;
    size_t cap = strlen(sql) + 64 + ncols * 40;
    char* wrapped = malloc(cap);
    size_t off = (size_t)snprintf(wrapped, cap, "SELECT ");
    for (idx_t c = 0; c < ncols; c++) {
        duckdb_type t = duckdb_prepared_statement_column_type(st, c);
        off += (size_t)snprintf(wrapped + off, cap - off, is_native(t) ? "%s#%llu" : "%sCAST(#%llu AS VARCHAR)", c ? ", " : "",
                                (unsigned long long)(c + 1));
    }
    snprintf(wrapped + off, cap - off, " FROM (%s) AS llm_q", sql);
    duckdb_prepared_statement st2 = NULL;
    if (duckdb_prepare(h->conn, wrapped, &st2) == DuckDBError) {
        duckdb_destroy_prepare(&st2); // not wrappable: run as written
    } else {
        duckdb_destroy_prepare(&st);
        st = st2;
    }
    free(wrapped);
    return st;
}

// --- parameters -------------------------------------------------------------
// Named :params compile to ?N by field position, so a statement may use ?2
// and ?3 but not ?1. DuckDB's C API counts such a statement as having two
// parameters and refuses to bind index 3, so numbered placeholders ($N or
// ?N) are renumbered densely in order of first use before preparing, and
// `fields` maps each new number back to its params field. Quoted text,
// comments and dollar quotes are left alone. Returns the number of distinct
// placeholders, or 0 (and *out NULL) when the SQL has no numbered ones.
#define DUCK_MAX_PARAMS 256
static int renumber(const char* sql, char** out, int* fields) {
    size_t n = strlen(sql);
    char* o = malloc(n * 2 + 16);
    size_t j = 0;
    int m = 0;
    for (size_t i = 0; i < n;) {
        char ch = sql[i];
        size_t start = i;
        if (ch == '\'' || ch == '"') {
            i++;
            while (i < n && !(sql[i] == ch && (i + 1 >= n || sql[i + 1] != ch))) i += (sql[i] == ch) ? 2 : 1;
            i++;
        } else if (ch == '-' && i + 1 < n && sql[i + 1] == '-') {
            while (i < n && sql[i] != '\n') i++;
        } else if (ch == '/' && i + 1 < n && sql[i + 1] == '*') {
            i += 2;
            while (i + 1 < n && !(sql[i] == '*' && sql[i + 1] == '/')) i++;
            i += 2;
        } else if ((ch == '?' || ch == '$') && i + 1 < n && isdigit((unsigned char)sql[i + 1])) {
            int k = 0;
            i++;
            while (i < n && isdigit((unsigned char)sql[i])) k = k * 10 + (sql[i++] - '0');
            int slot = -1;
            for (int q = 0; q < m; q++) if (fields[q] == k) slot = q;
            if (slot < 0 && m < DUCK_MAX_PARAMS) {
                fields[m] = k;
                slot = m++;
            }
            j += (size_t)sprintf(o + j, "$%d", slot + 1);
            continue;
        } else if (ch == '$') {
            size_t t = i + 1;
            while (t < n && (sql[t] == '_' || isalnum((unsigned char)sql[t]))) t++;
            if (t < n && sql[t] == '$') {
                size_t taglen = t - i + 1;
                i = t + 1;
                while (i < n && strncmp(sql + i, sql + start, taglen)) i++;
                i += taglen;
            } else {
                i++;
            }
        } else {
            i++;
        }
        if (i > n) i = n;
        memcpy(o + j, sql + start, i - start);
        j += i - start;
    }
    o[j] = 0;
    if (m == 0) {
        free(o);
        *out = NULL;
        return 0;
    }
    *out = o;
    return m;
}

// Binds parameter i (1-based) from params field fields[i-1] when the SQL was
// renumbered, else from field i.
static int bind_params(DuckHandle* h, duckdb_prepared_statement st, long params, const int* fields, int nfields) {
    idx_t n = duckdb_nparams(st);
    for (idx_t i = 1; i <= n; i++) {
        int field = (nfields && (int)i <= nfields) ? fields[i - 1] : (int)i;
        long v = db_param(params, field - 1);
        duckdb_state rc;
        switch (db_param_kind(v)) {
            case DB_PARAM_NULL:
                rc = duckdb_bind_null(st, i);
                break;
            case DB_PARAM_BYTES: {
                const unsigned char* p;
                size_t len;
                llm_bytes_view(v, &p, &len);
                rc = duckdb_bind_blob(st, i, p, len);
                break;
            }
            case DB_PARAM_TEXT:
                rc = duckdb_bind_varchar_length(st, i, (const char*)v, strlen((const char*)v));
                break;
            default:
                rc = duckdb_bind_int64(st, i, v);
        }
        if (rc == DuckDBError) {
            set_err(h, 400, "duckdb: cannot bind parameter %d", field);
            return -1;
        }
    }
    return 0;
}

static long cell(duckdb_type t, void* data, idx_t row) {
    switch (t) {
        case DUCKDB_TYPE_BOOLEAN: return ((bool*)data)[row] ? 1 : 0;
        case DUCKDB_TYPE_TINYINT: return ((int8_t*)data)[row];
        case DUCKDB_TYPE_SMALLINT: return ((int16_t*)data)[row];
        case DUCKDB_TYPE_INTEGER: return ((int32_t*)data)[row];
        case DUCKDB_TYPE_BIGINT: return (long)((int64_t*)data)[row];
        case DUCKDB_TYPE_UTINYINT: return ((uint8_t*)data)[row];
        case DUCKDB_TYPE_USMALLINT: return ((uint16_t*)data)[row];
        case DUCKDB_TYPE_UINTEGER: return (long)((uint32_t*)data)[row];
        case DUCKDB_TYPE_BLOB: {
            duckdb_string_t* s = &((duckdb_string_t*)data)[row];
            return (long)llm_bytes_from((const unsigned char*)duckdb_string_t_data(s), duckdb_string_t_length(*s));
        }
        default: { // VARCHAR
            duckdb_string_t* s = &((duckdb_string_t*)data)[row];
            uint32_t len = duckdb_string_t_length(*s);
            char* out = llm_rt_alloc(len + 1, RT_TYPE_STRING);
            memcpy(out, duckdb_string_t_data(s), len);
            out[len] = 0;
            return (long)out;
        }
    }
}

static long read_rows(DuckHandle* h, duckdb_result* res, const char* fields_csv) {
    int nfields = 0;
    for (const char* p = fields_csv; *p; p++) nfields += *p == ',';
    nfields += *fields_csv ? 1 : 0;
    idx_t ncols = duckdb_column_count(res);
    duckdb_type* types = calloc(ncols + 1, sizeof(duckdb_type));
    for (idx_t c = 0; c < ncols; c++) {
        types[c] = duckdb_column_type(res, c);
        if ((int)c < nfields && !is_native(types[c])) {
            set_err(h, 400, "duckdb: column %llu (%s) needs CAST(... AS VARCHAR) in this statement", (unsigned long long)(c + 1),
                    duckdb_column_name(res, c));
            free(types);
            return 0;
        }
    }
    DbRows out;
    db_rows_init(&out, nfields);
    long* row = calloc((size_t)nfields + 1, sizeof(long));
    unsigned char* owned = calloc((size_t)nfields + 1, 1);
    long total = 0;
    duckdb_data_chunk chunk;
    while ((chunk = duckdb_fetch_chunk(*res)) != NULL) {
        idx_t n = duckdb_data_chunk_get_size(chunk);
        total += (long)n;
        if (total > h->max_rows) {
            duckdb_destroy_data_chunk(&chunk);
            db_rows_abort(&out);
            free(owned);
            free(row);
            free(types);
            set_err(h, 413, "duckdb: more than DUCKDB_MAX_ROWS=%ld rows; aggregate or add LIMIT/OFFSET", h->max_rows);
            return 0;
        }
        void* data[256];
        uint64_t* valid[256];
        idx_t used = ncols < 256 ? ncols : 256;
        for (idx_t c = 0; c < used; c++) {
            duckdb_vector v = duckdb_data_chunk_get_vector(chunk, c);
            data[c] = duckdb_vector_get_data(v);
            valid[c] = duckdb_vector_get_validity(v);
        }
        for (idx_t r = 0; r < n; r++) {
            for (int c = 0; c < nfields; c++) {
                if ((idx_t)c >= used || (valid[c] && !duckdb_validity_row_is_valid(valid[c], r))) {
                    row[c] = llm_db_null();
                    owned[c] = 1;
                } else {
                    row[c] = cell(types[c], data[c], r);
                    owned[c] = !is_int_type(types[c]);
                }
            }
            db_rows_add(&out, row, owned);
        }
        duckdb_destroy_data_chunk(&chunk);
    }
    free(owned);
    free(row);
    free(types);
    return db_rows_finish(&out);
}

static long stmt_job(void* arg) {
    StmtJob* j = arg;
    DuckHandle* h = j->h;
    int is_query = j->fields_csv != NULL;
    j->result = is_query ? 0 : -1;
    char* sql = trim_sql(j->sql);
    int fields[DUCK_MAX_PARAMS];
    char* dense = NULL;
    int nfields = renumber(sql, &dense, fields);
    duckdb_prepared_statement st = prepare(h, dense ? dense : sql, is_query);
    free(dense);
    free(sql);
    if (!st) return 0;
    if (bind_params(h, st, j->params, fields, nfields) != 0) {
        duckdb_destroy_prepare(&st);
        return 0;
    }
    pthread_t dog;
    int have_dog = 0;
    if (h->timeout_ms > 0) {
        pthread_mutex_init(&j->mu, NULL);
        pthread_cond_init(&j->cv, NULL);
        j->done = 0;
        have_dog = pthread_create(&dog, NULL, watchdog, j) == 0;
    }
    duckdb_result res;
    duckdb_state rc = duckdb_execute_prepared(st, &res);
    if (have_dog) {
        pthread_mutex_lock(&j->mu);
        j->done = 1;
        pthread_cond_signal(&j->cv);
        pthread_mutex_unlock(&j->mu);
        pthread_join(dog, NULL);
        pthread_cond_destroy(&j->cv);
        pthread_mutex_destroy(&j->mu);
    }
    duckdb_destroy_prepare(&st);
    if (rc == DuckDBError) {
        duckdb_error_type t = duckdb_result_error_type(&res);
        const char* e = duckdb_result_error(&res);
        if (t == DUCKDB_ERROR_INTERRUPT)
            set_err(h, 504, "duckdb: statement exceeded DUCKDB_STATEMENT_TIMEOUT_MS=%ld", h->timeout_ms);
        else if (t == DUCKDB_ERROR_IO && e && strstr(e, "No files found"))
            // read_csv/read_parquet on a path that does not exist: the
            // caller named a missing file, nothing to retry.
            set_err(h, 404, "duckdb: %s", e);
        else
            set_err(h, map_error(t), "duckdb: %s", e ? e : "statement failed");
        duckdb_destroy_result(&res);
        return 0;
    }
    if (is_query)
        j->result = read_rows(h, &res, j->fields_csv);
    else
        j->result = (long)duckdb_rows_changed(&res);
    duckdb_destroy_result(&res);
    return 0;
}

static long run_stmt(long hv, const char* sql, const char* fields_csv, long params) {
    DuckHandle* h = (DuckHandle*)hv;
    if (!h || !h->conn) {
        if (h && !h->err) set_err(h, 503, "duckdb: not connected");
        return fields_csv ? 0 : -1;
    }
    pthread_mutex_lock(&h->lock);
    free(h->err);
    h->err = NULL;
    h->err_code = 0;
    StmtJob j = {.h = h, .sql = sql, .fields_csv = fields_csv, .params = params};
    llm_rt_blocking(stmt_job, &j);
    pthread_mutex_unlock(&h->lock);
    return j.result;
}

static long duck_query_impl(long hv, const char* sql, const char* fields_csv, long params) {
    return run_stmt(hv, sql, fields_csv ? fields_csv : "", params);
}

static long duck_exec_impl(long hv, const char* sql, long params) {
    return run_stmt(hv, sql, NULL, params);
}

static void duck_close_impl(long hv) {
    DuckHandle* h = (DuckHandle*)hv;
    if (!h) return;
    // Disconnecting rolls back an open transaction.
    if (h->conn) duckdb_disconnect(&h->conn);
    pthread_mutex_destroy(&h->lock);
    free(h->err);
    free(h);
}

static const char* duck_error_impl(long hv) {
    DuckHandle* h = (DuckHandle*)hv;
    return h && h->err ? h->err : "";
}

static int duck_error_code_impl(long hv) {
    DuckHandle* h = (DuckHandle*)hv;
    return h && h->err_code ? h->err_code : 500;
}

static DatabaseDriver duck_driver = {
    .name = "duckdb",
    .connect = duck_connect_impl,
    .query = duck_query_impl,
    .exec = duck_exec_impl,
    .close = duck_close_impl,
    .get_error = duck_error_impl,
    .error_code = duck_error_code_impl,
};

void duckdb_component_register(void) {
    db_register_driver(&duck_driver);
}

long duckdb_enabled(void) {
    return 1;
}
