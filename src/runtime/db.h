#ifndef LLM_DB_H
#define LLM_DB_H

#include "common.h"

typedef struct DatabaseDriver {
    const char* name;
    
    // Core Operations
    long (*connect)(const char* conn_str);
    long (*query)(long conn, const char* sql, const char* fields_csv, long params_soa);
    long (*exec)(long conn, const char* sql, long params_soa);
    void (*close)(long conn);
    const char* (*get_error)(long conn);
    // Optional (driver v2): HTTP-style code for the last error, used for the
    // per-task last error (409 constraint violation, 503 unavailable or
    // retryable, 400 bad SQL, 500 otherwise).
    int (*error_code)(long conn);
    
    struct DatabaseDriver* next;
} DatabaseDriver;

void db_register_driver(DatabaseDriver* driver);

// --- Driver v2 cell conventions -------------------------------------------
// Result cells: integers (and booleans as 1/0) are plain i64; text, floating
// point and NUMERIC values are strings (decimal text, never a binary float,
// so money survives); binary columns are Bytes; SQL NULL is the immortal
// sentinel llm_db_null() (an empty string, so text code that ignores NULL
// sees ""). Parameters: integers, strings, Bytes (binary), llm_db_null().
long llm_db_null(void);
int llm_db_is_null(long v);
int db_cell_is_string(long v);
// Parameter classification. Values are untyped i64, and integers at or
// above llm_ptr_floor (the RLIMIT_NOFILE hard limit, often 524288) are
// indistinguishable from pointers by range alone: an invoice total of
// 600000 cents would be dereferenced. db_param_kind reads the candidate
// header with process_vm_readv, which fails with EFAULT on unmapped memory
// instead of crashing, and classifies anything without a valid header as
// an integer.
enum { DB_PARAM_INT, DB_PARAM_TEXT, DB_PARAM_BYTES, DB_PARAM_NULL };
int db_param_kind(long v);
// Wraps a driver connection as an llmlang db handle (RT_TYPE_DB); dropping
// the handle calls driver->close(raw). Used for pinned transactions.
long llm_db_wrap(DatabaseDriver* driver, long raw);

// Parameter i of the params shape instance (row 0). Shape instances do not
// record their column count: drivers must bound i by the SQL's own
// placeholder count, and programs must pass a shape with at least that many
// fields.
long db_param(long params_soa, int i);
// Result builder: rows of nfields cells, turned into the SoA instance the
// llmlang shape expects. abort drops every buffered cell.
// owned[c] != 0 marks row[c] as a value the driver allocated (text, Bytes,
// llm_db_null()); the finished instance adopts those and drops them when it
// is dropped (llm_soa_adopt_cells). Integer cells must be marked 0. owned
// may be NULL when no cell in the row was allocated.
typedef struct {
    int nfields;
    long count, cap;
    long* cells; // row-major
    long* owned_vals;
    long n_owned, cap_owned;
} DbRows;
void db_rows_init(DbRows* r, int nfields);
void db_rows_add(DbRows* r, const long* row, const unsigned char* owned);
long db_rows_finish(DbRows* r);
void db_rows_abort(DbRows* r);
DatabaseDriver* db_find_driver(const char* name);

// FFI Entry Points
long llm_db_connect(long driver_name_ptr, long conn_str_ptr);
long llm_db_connect_binding(long driver_name_ptr, long binding_name_ptr);
long llm_db_query(long conn_ptr, long sql_ptr, long fields_csv_ptr, long params_soa);
long llm_db_exec(long conn_ptr, long sql_ptr, long params_soa);
long llm_db_error(long conn_ptr);

long db_connect(long driver_name_ptr, long conn_str_ptr);
long db_connect_binding(long driver_name_ptr, long binding_name_ptr);
long db_query(long conn_ptr, long sql_ptr, long fields_csv_ptr, long params_soa);
long db_exec(long conn_ptr, long sql_ptr, long params_soa);
long db_error(long conn_ptr);

#endif // LLM_DB_H
