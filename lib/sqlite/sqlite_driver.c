#include "db.h"
#include <sqlite3.h>
#include <string.h>
#include <stdlib.h>


typedef struct {
    sqlite3* db;
    char* err_msg;
    int err_code;
} SqliteConnV2;

// Driver v2 binding: Bytes -> BLOB, NULL sentinel -> NULL, string -> TEXT,
// anything else -> INTEGER.
static void bind_stmt_params(sqlite3_stmt* stmt, long params_soa) {
    if (!params_soa) return;
    int param_count = sqlite3_bind_parameter_count(stmt);
    for (int i = 0; i < param_count; i++) {
        long val = db_param(params_soa, i);
        switch (db_param_kind(val)) {
            case DB_PARAM_NULL:
                sqlite3_bind_null(stmt, i + 1);
                break;
            case DB_PARAM_BYTES: {
                const unsigned char* p;
                size_t len;
                llm_bytes_view(val, &p, &len);
                sqlite3_bind_blob64(stmt, i + 1, p, len, SQLITE_TRANSIENT);
                break;
            }
            case DB_PARAM_TEXT:
                sqlite3_bind_text(stmt, i + 1, (char*)val, -1, SQLITE_TRANSIENT);
                break;
            default:
                sqlite3_bind_int64(stmt, i + 1, (sqlite3_int64)val);
        }
    }
}

static int map_sqlite_error(int rc) {
    switch (rc & 0xff) {
        case SQLITE_CONSTRAINT: return 409;
        case SQLITE_BUSY:
        case SQLITE_LOCKED: return 503;
        case SQLITE_ERROR: return 400;
        default: return 500;
    }
}

static long sqlite_connect_impl(const char* conn_str) {
    sqlite3* db = NULL;
    // Skip protocol prefix if present, e.g. "sqlite://test.db" -> "test.db"
    const char* path = conn_str;
    if (strncmp(conn_str, "sqlite://", 9) == 0) {
        path = conn_str + 9;
    }
    
    int rc = sqlite3_open_v2(path, &db, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_FULLMUTEX, NULL);
    if (rc != SQLITE_OK) {
        if (db) sqlite3_close(db);
        return 0;
    }
    
    SqliteConnV2* conn = calloc(1, sizeof(SqliteConnV2));
    conn->db = db;
    return (long)conn;
}

static long sqlite_query_impl(long conn_val, const char* sql, const char* fields_csv, long params_soa) {
    SqliteConnV2* conn = (SqliteConnV2*)conn_val;
    if (!conn) return 0;
    
    if (conn->err_msg) {
        free(conn->err_msg);
        conn->err_msg = NULL;
    }
    
    sqlite3_stmt* stmt = NULL;
    int rc = sqlite3_prepare_v2(conn->db, sql, -1, &stmt, NULL);
    if (rc != SQLITE_OK) {
        conn->err_msg = strdup(sqlite3_errmsg(conn->db));
        conn->err_code = map_sqlite_error(rc);
        return 0;
    }
    
    bind_stmt_params(stmt, params_soa);
    
    // Parse the fields
    char* fields = strdup(fields_csv);
    char* field_names[32];
    int field_count = 0;
    char* saveptr = NULL;
    char* token = strtok_r(fields, ",", &saveptr);
    while (token && field_count < 32) {
        field_names[field_count++] = token;
        token = strtok_r(NULL, ",", &saveptr);
    }
    
    // Step through the rows: driver v2 cell typing (see db.h).
    DbRows rows;
    db_rows_init(&rows, field_count);
    long row[32];
    unsigned char owned[32];
    while ((rc = sqlite3_step(stmt)) == SQLITE_ROW) {
        int ncols = sqlite3_column_count(stmt);
        for (int c = 0; c < field_count; c++) {
            int col_type = c < ncols ? sqlite3_column_type(stmt, c) : SQLITE_NULL;
            owned[c] = col_type != SQLITE_INTEGER;
            if (col_type == SQLITE_INTEGER) {
                row[c] = (long)sqlite3_column_int64(stmt, c);
            } else if (col_type == SQLITE_NULL) {
                row[c] = llm_db_null();
            } else if (col_type == SQLITE_BLOB) {
                row[c] = (long)llm_bytes_from(sqlite3_column_blob(stmt, c), (size_t)sqlite3_column_bytes(stmt, c));
            } else {
                // TEXT, and REAL as SQLite's own shortest round-trip text
                // (19.99 stays "19.99"; v1 truncated it to 19).
                const unsigned char* text = sqlite3_column_text(stmt, c);
                row[c] = (long)llm_rt_strdup(text ? (char*)text : "");
            }
        }
        db_rows_add(&rows, row, owned);
    }
    
    sqlite3_finalize(stmt);
    free(fields);
    
    if (rc != SQLITE_DONE) {
        conn->err_msg = strdup(sqlite3_errmsg(conn->db));
        conn->err_code = map_sqlite_error(rc);
        db_rows_abort(&rows);
        return 0;
    }
    return db_rows_finish(&rows);
}

static long sqlite_exec_impl(long conn_val, const char* sql, long params_soa) {
    SqliteConnV2* conn = (SqliteConnV2*)conn_val;
    if (!conn) return -1;
    
    if (conn->err_msg) {
        free(conn->err_msg);
        conn->err_msg = NULL;
    }
    
    sqlite3_stmt* stmt = NULL;
    int rc = sqlite3_prepare_v2(conn->db, sql, -1, &stmt, NULL);
    if (rc != SQLITE_OK) {
        conn->err_msg = strdup(sqlite3_errmsg(conn->db));
        conn->err_code = map_sqlite_error(rc);
        return -1;
    }
    
    bind_stmt_params(stmt, params_soa);
    
    rc = sqlite3_step(stmt);
    sqlite3_finalize(stmt);
    
    if (rc != SQLITE_DONE && rc != SQLITE_OK && rc != SQLITE_ROW) {
        conn->err_msg = strdup(sqlite3_errmsg(conn->db));
        conn->err_code = map_sqlite_error(rc);
        return -1;
    }
    
    return (long)sqlite3_changes(conn->db);
}

static void sqlite_close_impl(long conn_val) {
    SqliteConnV2* conn = (SqliteConnV2*)conn_val;
    if (!conn) return;
    if (conn->db) {
        sqlite3_close_v2(conn->db);
    }
    if (conn->err_msg) {
        free(conn->err_msg);
    }
    free(conn);
}

static int sqlite_error_code_impl(long conn_val) {
    SqliteConnV2* conn = (SqliteConnV2*)conn_val;
    return conn && conn->err_code ? conn->err_code : 500;
}

static const char* sqlite_error_impl(long conn_val) {
    SqliteConnV2* conn = (SqliteConnV2*)conn_val;
    if (!conn) return "Invalid connection";
    return conn->err_msg ? conn->err_msg : "";
}

static DatabaseDriver sqlite_driver = {
    .name = "sqlite",
    .connect = sqlite_connect_impl,
    .query = sqlite_query_impl,
    .exec = sqlite_exec_impl,
    .close = sqlite_close_impl,
    .get_error = sqlite_error_impl,
    .error_code = sqlite_error_code_impl,
    .next = NULL
};

// Component init (lib/sqlite/component.toml).
void sqlite_component_register(void) {
    db_register_driver(&sqlite_driver);
}

long sqlite_enabled(void) {
    return 1;
}
