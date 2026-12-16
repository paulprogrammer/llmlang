#ifdef __linux__
#define _GNU_SOURCE
#endif
#include "db.h"
#include <string.h>
#include <unistd.h>
#ifdef __linux__
#include <sys/uio.h>
#elif defined(__APPLE__)
#include <mach/mach.h>
#include <mach/mach_vm.h>
#include <stdint.h>
#endif

typedef struct {
    int type; // 4 = RT_TYPE_DB
    DatabaseDriver* driver;
    long conn; // Underlying driver connection representation
    char* last_error;
} LlmDbConn;

static DatabaseDriver* g_drivers = NULL;

// The NULL sentinel: laid out exactly like an llm_rt_alloc'd string.
static struct {
    LlmRtHeader header;
    char text[4];
} g_null = {{LLM_RT_MAGIC, RT_TYPE_STRING, LLM_RT_IMMORTAL}, ""};

long llm_db_null(void) {
    return (long)g_null.text;
}

int llm_db_is_null(long v) {
    return v == (long)g_null.text;
}

int db_param_kind(long v) {
    if (llm_db_is_null(v)) return DB_PARAM_NULL;
    if (!LLM_MAYBE_PTR(v)) return DB_PARAM_INT;
    LlmRtHeader h;
#ifdef __linux__
    struct iovec local = {&h, sizeof h};
    struct iovec remote = {(void*)(v - (long)sizeof h), sizeof h};
    if (process_vm_readv(getpid(), &local, 1, &remote, 1, 0) != (ssize_t)sizeof h) return DB_PARAM_INT;
#elif defined(__APPLE__)
    mach_vm_size_t out_size = 0;
    if (mach_vm_read_overwrite(mach_task_self(),
                               (mach_vm_address_t)(uintptr_t)(v - (long)sizeof h),
                               (mach_vm_size_t)sizeof h,
                               (mach_vm_address_t)(uintptr_t)&h,
                               &out_size) != KERN_SUCCESS || out_size != sizeof h)
        return DB_PARAM_INT;
#else
    memcpy(&h, (const void*)(v - (long)sizeof h), sizeof h);
#endif
    if (h.magic == LLM_RT_MAGIC && h.type == RT_TYPE_BYTES) return DB_PARAM_BYTES;
    if (h.type == RT_TYPE_STRING && (h.magic == LLM_RT_MAGIC || h.magic == 0)) return DB_PARAM_TEXT;
    return DB_PARAM_INT;
}

long llm_db_wrap(DatabaseDriver* driver, long raw) {
    LlmDbConn* conn = (LlmDbConn*)llm_rt_alloc(sizeof(LlmDbConn), RT_TYPE_DB);
    conn->type = 4;
    conn->driver = driver;
    conn->conn = raw;
    conn->last_error = NULL;
    return (long)conn;
}

int db_cell_is_string(long v) {
    return llm_rt_is_type(v, RT_TYPE_STRING);
}

long db_param(long params_soa, int i) {
    if (!LLM_MAYBE_PTR(params_soa)) return 0;
    long* inst = (long*)params_soa;
    if (!inst || inst[0] <= 0) return 0;
    long* col = (long*)inst[i + 1];
    return col ? col[0] : 0;
}

void db_rows_init(DbRows* r, int nfields) {
    r->nfields = nfields;
    r->count = 0;
    r->cap = 16;
    r->cells = malloc((size_t)(r->cap * (nfields ? nfields : 1)) * sizeof(long));
    r->owned_vals = NULL;
    r->n_owned = r->cap_owned = 0;
}

void db_rows_add(DbRows* r, const long* row, const unsigned char* owned) {
    for (int c = 0; owned && c < r->nfields; c++) {
        if (!owned[c]) continue;
        if (r->n_owned == r->cap_owned) {
            r->cap_owned = r->cap_owned ? r->cap_owned * 2 : 64;
            r->owned_vals = realloc(r->owned_vals, (size_t)r->cap_owned * sizeof(long));
        }
        r->owned_vals[r->n_owned++] = row[c];
    }
    if (r->count == r->cap) {
        r->cap *= 2;
        r->cells = realloc(r->cells, (size_t)(r->cap * (r->nfields ? r->nfields : 1)) * sizeof(long));
    }
    memcpy(r->cells + r->count * r->nfields, row, (size_t)r->nfields * sizeof(long));
    r->count++;
}

long db_rows_finish(DbRows* r) {
    long* instance = malloc((size_t)(r->nfields + 1) * sizeof(long));
    instance[0] = r->count;
    for (int c = 0; c < r->nfields; c++) {
        long* col = malloc((size_t)(r->count ? r->count : 1) * sizeof(long));
        for (long i = 0; i < r->count; i++) col[i] = r->cells[i * r->nfields + c];
        instance[c + 1] = (long)col;
    }
    free(r->cells);
    r->cells = NULL;
    llm_soa_adopt_cells(instance, r->owned_vals, r->n_owned);
    free(r->owned_vals);
    r->owned_vals = NULL;
    r->n_owned = r->cap_owned = 0;
    return (long)instance;
}

// Drops only the cells the driver marked as allocated: integer cells may be
// above llm_ptr_floor and must never be dereferenced.
void db_rows_abort(DbRows* r) {
    for (long i = 0; i < r->n_owned; i++) llm_drop(r->owned_vals[i]);
    free(r->owned_vals);
    r->owned_vals = NULL;
    r->n_owned = r->cap_owned = 0;
    free(r->cells);
    r->cells = NULL;
    r->count = 0;
}

long db_null(void) {
    return llm_db_null();
}

long db_is_null(long v) {
    return llm_db_is_null(v);
}

static void record_error(LlmDbConn* conn) {
    const char* err = conn->driver->get_error(conn->conn);
    if (conn->last_error) free(conn->last_error);
    conn->last_error = err ? strdup(err) : NULL;
    int code = conn->driver->error_code ? conn->driver->error_code(conn->conn) : 500;
    llm_set_error(code, "%s", err && *err ? err : "database error");
}

void db_register_driver(DatabaseDriver* driver) {
    driver->next = g_drivers;
    g_drivers = driver;
}

DatabaseDriver* db_find_driver(const char* name) {
    DatabaseDriver* curr = g_drivers;
    while (curr) {
        if (strcmp(curr->name, name) == 0) {
            return curr;
        }
        curr = curr->next;
    }
    return NULL;
}

void llm_drop_db(long s) {
    LlmDbConn* conn = (LlmDbConn*)s;
    if (!conn) return;
    if (conn->driver && conn->driver->close) {
        conn->driver->close(conn->conn);
    }
    if (conn->last_error) {
        free(conn->last_error);
    }
}

long llm_db_connect(long driver_name_ptr, long conn_str_ptr) {
    char* driver_name = (char*)driver_name_ptr;
    char* conn_str = (char*)conn_str_ptr;
    if (!driver_name || !conn_str) return 0;
    
    DatabaseDriver* driver = db_find_driver(driver_name);
    if (!driver) {
        llm_set_error(501, "db: no driver '%s' (link it: I sqlite enabled, I pg enabled or I duckdb enabled)", driver_name);
        return 0;
    }
    
    long raw_conn = driver->connect(conn_str);
    if (!raw_conn) {
        if (!llm_error_code()) llm_set_error(503, "db: %s connection failed", driver_name);
        return 0;
    }
    
    LlmDbConn* conn = (LlmDbConn*)llm_rt_alloc(sizeof(LlmDbConn), RT_TYPE_DB);
    conn->type = 4;
    conn->driver = driver;
    conn->conn = raw_conn;
    conn->last_error = NULL;
    return (long)conn;
}

long llm_db_query(long conn_ptr, long sql_ptr, long fields_csv_ptr, long params_soa) {
    LlmDbConn* conn = (LlmDbConn*)conn_ptr;
    char* sql = (char*)sql_ptr;
    char* fields_csv = (char*)fields_csv_ptr;
    if (!conn || conn->type != 4 || !sql || !fields_csv) {
        if (!llm_error_code()) llm_set_error(400, "db query: no connection (db connect failed or was not called)");
        return 0;
    }
    
    long res = conn->driver->query(conn->conn, sql, fields_csv, params_soa);
    if (!res) record_error(conn);
    else llm_clear_error();
    return res;
}

long llm_db_exec(long conn_ptr, long sql_ptr, long params_soa) {
    LlmDbConn* conn = (LlmDbConn*)conn_ptr;
    char* sql = (char*)sql_ptr;
    if (!conn || conn->type != 4 || !sql) {
        if (!llm_error_code()) llm_set_error(400, "db exec: no connection (db connect failed or was not called)");
        return -1;
    }
    
    long res = conn->driver->exec(conn->conn, sql, params_soa);
    if (res < 0) record_error(conn);
    else llm_clear_error();
    return res;
}

long llm_db_error(long conn_ptr) {
    LlmDbConn* conn = (LlmDbConn*)conn_ptr;
    if (!conn || conn->type != 4) return (long)llm_rt_strdup("");
    if (conn->last_error) {
        return (long)llm_rt_strdup(conn->last_error);
    }
    return (long)llm_rt_strdup("");
}

// Percent-encodes URL userinfo (RFC 3986 unreserved characters pass
// through), so generated passwords containing @ : / ? # do not corrupt the
// connection URL.
static char* userinfo_encode(const char* in) {
    if (!in) return NULL;
    size_t n = strlen(in);
    char* out = malloc(n * 3 + 1);
    char* o = out;
    for (const unsigned char* p = (const unsigned char*)in; *p; p++) {
        if ((*p >= 'A' && *p <= 'Z') || (*p >= 'a' && *p <= 'z') || (*p >= '0' && *p <= '9') ||
            *p == '-' || *p == '.' || *p == '_' || *p == '~') {
            *o++ = (char)*p;
        } else {
            o += sprintf(o, "%%%02X", *p);
        }
    }
    *o = 0;
    return out;
}

static char* read_binding_file(const char* dir, const char* key) {
    char path[512];
    snprintf(path, sizeof(path), "%s/%s", dir, key);
    FILE* fp = fopen(path, "r");
    if (!fp) return NULL;
    
    char buf[1024];
    if (!fgets(buf, sizeof(buf), fp)) {
        fclose(fp);
        return NULL;
    }
    fclose(fp);
    
    // Trim trailing newlines and spaces
    size_t len = strlen(buf);
    while (len > 0 && (buf[len - 1] == '\n' || buf[len - 1] == '\r' || buf[len - 1] == ' ' || buf[len - 1] == '\t')) {
        buf[len - 1] = '\0';
        len--;
    }
    return strdup(buf);
}

long llm_db_connect_binding(long driver_name_ptr, long binding_name_ptr) {
    char* driver_name = (char*)driver_name_ptr;
    char* binding_name = (char*)binding_name_ptr;
    if (!driver_name || !binding_name) return 0;
    
    const char* root = getenv("SERVICE_BINDING_ROOT");
    if (!root) {
        root = "/bindings";
    }
    
    char dir[512];
    snprintf(dir, sizeof(dir), "%s/%s", root, binding_name);
    
    char* conn_str = NULL;
    
    // 1. Try "url" or "connection-string" first
    char* url = read_binding_file(dir, "url");
    if (!url) {
        url = read_binding_file(dir, "connection-string");
    }
    
    if (url) {
        conn_str = url;
    } else {
        // If not found, construct based on credentials
        if (strcmp(driver_name, "sqlite") == 0) {
            char* db_path = read_binding_file(dir, "database");
            if (!db_path) {
                db_path = read_binding_file(dir, "path");
            }
            if (db_path) {
                // sqlite://path
                size_t len = 9 + strlen(db_path) + 1;
                conn_str = malloc(len);
                snprintf(conn_str, len, "sqlite://%s", db_path);
                free(db_path);
            }
        } else {
            // General driver credentials
            char* host = read_binding_file(dir, "host");
            char* port = read_binding_file(dir, "port");
            char* raw_user = read_binding_file(dir, "username");
            if (!raw_user) raw_user = read_binding_file(dir, "user");
            char* raw_pass = read_binding_file(dir, "password");
            char* username = userinfo_encode(raw_user);
            char* password = userinfo_encode(raw_pass);
            free(raw_user);
            free(raw_pass);
            char* database = read_binding_file(dir, "database");
            
            // Build: driver://username:password@host:port/database
            if (host) {
                size_t len = strlen(driver_name) + 4; // driver://
                if (username) len += strlen(username) + 1; // username: or username@
                if (password) len += strlen(password) + 1; // :password
                len += strlen(host);
                if (port) len += strlen(port) + 1; // :port
                if (database) len += strlen(database) + 1; // /database
                len += 1;
                
                conn_str = malloc(len);
                char* p = conn_str;
                p += sprintf(p, "%s://", driver_name);
                if (username) {
                    p += sprintf(p, "%s", username);
                    if (password) {
                        p += sprintf(p, ":%s", password);
                    }
                    p += sprintf(p, "@");
                }
                p += sprintf(p, "%s", host);
                if (port) {
                    p += sprintf(p, ":%s", port);
                }
                if (database) {
                    p += sprintf(p, "/%s", database);
                }
                
                if (host) free(host);
                if (port) free(port);
                if (username) free(username);
                if (password) free(password);
                if (database) free(database);
            }
        }
    }
    
    if (!conn_str) {
        conn_str = strdup("");
    }
    
    long res = llm_db_connect((long)driver_name, (long)conn_str);
    free(conn_str);
    return res;
}

// Compiler-compatible Wrappers (without llm_ prefix)
long db_connect(long driver_name_ptr, long conn_str_ptr) {
    return llm_db_connect(driver_name_ptr, conn_str_ptr);
}

long db_connect_binding(long driver_name_ptr, long binding_name_ptr) {
    return llm_db_connect_binding(driver_name_ptr, binding_name_ptr);
}

long db_query(long conn_ptr, long sql_ptr, long fields_csv_ptr, long params_soa) {
    return llm_db_query(conn_ptr, sql_ptr, fields_csv_ptr, params_soa);
}

long db_exec(long conn_ptr, long sql_ptr, long params_soa) {
    return llm_db_exec(conn_ptr, sql_ptr, params_soa);
}

long db_error(long conn_ptr) {
    return llm_db_error(conn_ptr);
}


// db insert conn "table" rows (SPEC-db-helpers.md). The compiler passes the
// generated statement ("INSERT INTO t (a, b) VALUES (?1, ?2)") in place of
// the table name. Executes it once per row through a one-row view of the
// instance (no cells are copied or re-owned). Returns rows inserted, or -1
// with the error set and "row N" in the message at the first failure.
long db_insert(long conn_ptr, long sql_ptr, long rows_soa) {
    LlmDbConn* conn = (LlmDbConn*)conn_ptr;
    const char* sql = (const char*)sql_ptr;
    if (!conn || conn->type != 4 || !sql) {
        if (!llm_error_code()) llm_set_error(400, "db insert: no connection (db connect failed or was not called)");
        return -1;
    }
    if (!LLM_MAYBE_PTR(rows_soa)) {
        llm_set_error(400, "db insert: no rows");
        return -1;
    }
    int nfields = 0;
    for (const char* p = sql; *p; p++) if (*p == '?') nfields++;
    long* inst = (long*)rows_soa;
    long count = inst[0];
    long* view = malloc((size_t)(nfields + 1) * sizeof(long));
    view[0] = 1;
    long done = 0;
    for (long r = 0; r < count; r++) {
        for (int c = 0; c < nfields; c++) view[c + 1] = (long)((long*)inst[c + 1] + r);
        long n = conn->driver->exec(conn->conn, sql, (long)view);
        if (n < 0) {
            record_error(conn);
            int code = llm_error_code() ? (int)llm_error_code() : 500;
            llm_set_error(code, "db insert: row %ld: %s", r, conn->last_error ? conn->last_error : "failed");
            free(view);
            return -1;
        }
        done++;
    }
    free(view);
    llm_clear_error();
    return done;
}

// db get conn "table" "Shape" key: the compiler passes the generated SELECT
// and the result shape's field list, so this is db query.
long db_get(long conn_ptr, long sql_ptr, long fields_csv_ptr, long key_soa) {
    return llm_db_query(conn_ptr, sql_ptr, fields_csv_ptr, key_soa);
}
