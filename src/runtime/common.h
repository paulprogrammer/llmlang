#ifndef LLM_RT_COMMON_H
#define LLM_RT_COMMON_H

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <regex.h>
#include <pthread.h>
#include <unistd.h>
#include <time.h>
#include <setjmp.h>
#include <stdatomic.h>
#include <stddef.h>
#include <stdint.h>

typedef struct llm_trap_frame {
    jmp_buf buf;
    struct llm_trap_frame* next;
    // Address of this frame, a local of the function that owns the trap:
    // it lies below that function's CFA and at or above every callee's, on
    // every architecture (the frame pointer would not do: on RISC-V it is
    // the CFA itself). A panic unwinds every frame whose CFA is at or below
    // it, running their cleanups, and stops at the owner (llm_panic).
    uintptr_t anchor;
} llm_trap_frame_t;

extern __thread llm_trap_frame_t* llm_trap_stack;

typedef enum {
    RT_TYPE_RAW = 0,
    RT_TYPE_STRING = 1,
    RT_TYPE_JSON = 2,
    RT_TYPE_SOCKET = 3,
    RT_TYPE_DB = 4,
    RT_TYPE_FILE = 5,
    RT_TYPE_TLS_CONFIG = 6,
    RT_TYPE_TLS_CTX = 7,
    RT_TYPE_CRYPTO_KEY = 8,
    RT_TYPE_BYTES = 9,
    RT_TYPE_SOA = 10,
    // Types registered at runtime by components start here.
    RT_TYPE_FIRST_DYNAMIC = 64,
    RT_TYPE_MAX = 256
} LlmRtType;

#define LLM_RT_MAGIC 0x4C4C4D52u
// Fixed-point scale of the money type (4 decimals); must match MONEY_SCALE
// in src/compiler/codegen/mod.rs.
#define LLM_MONEY_SCALE 10000L
#define LLM_TAI_OFFSET 4611686018427387914LL

// Managed runtime object headers (LlmRtHeader): every heap object has a
// 16-byte prefix containing {magic, type, ref_cnt}. Built-in handles
// (stdin/stdout/stderr, DB NULL) use LLM_RT_IMMORTAL so llm_dup and
// llm_drop leave them untouched.
#define LLM_RT_IMMORTAL 0xFFFFFFFFu

// Layout note: this header is also materialized by the compiler for string
// constants (gen_string_constant in codegen/mod.rs emits {i32, i32, i32}),
// so the two definitions must stay in lockstep: three 4-byte fields, no
// padding, sizeof == 12. ref_cnt is atomic because structured concurrency tasks share managed
// pointers with pool threads, and it is 32-bit so it cannot realistically
// wrap.
typedef struct {
    unsigned int magic;
    unsigned int type;
    _Atomic unsigned int ref_cnt;
} LlmRtHeader;

// Heap objects reserve a 16-byte prefix and keep the header in its last 12
// bytes, so the payload is 16-byte aligned (as malloc's) while the header
// still sits exactly 12 bytes before it. With the header alone in front,
// every payload was 4-byte aligned: runtime structs holding pointers and
// 64-bit fields were misaligned (UBSan; atomics fault on aarch64).
#define LLM_RT_PREFIX 16
_Static_assert(sizeof(LlmRtHeader) == 12, "LlmRtHeader must stay 12 bytes (gen_string_constant)");
_Static_assert(LLM_RT_PREFIX >= sizeof(LlmRtHeader) && LLM_RT_PREFIX % 16 == 0, "prefix must hold the header and keep 16-byte alignment");

#define LLM_SOA_PREFIX 32
enum {
    SOA_COL_INT = 0,
    SOA_COL_F64 = 1,
    SOA_COL_STR = 2,
    SOA_COL_BYTES = 3
};
typedef struct {
    unsigned long long ptr_mask;
    unsigned long long capacity;
    unsigned int field_count;
    LlmRtHeader header;
} LlmSoaPrefix;
_Static_assert(sizeof(LlmSoaPrefix) == LLM_SOA_PREFIX, "LlmSoaPrefix must be 32 bytes");
_Static_assert(LLM_SOA_PREFIX - offsetof(LlmSoaPrefix, header) == sizeof(LlmRtHeader),
               "LlmSoaPrefix.header must sit 12 bytes before payload");

// Header type of a managed runtime value, or -1 for null / non-managed.
int llm_rt_probe(long v);

// Bytes (core-bytes): length-prefixed, binary-safe buffer. A Bytes value is a
// pointer to this struct, allocated with RT_TYPE_BYTES. data is always
// followed by one NUL byte so text payloads can be used as C strings.
typedef struct {
    size_t len;
    unsigned char data[];
} LlmBytes;
LlmBytes* llm_bytes_new(size_t len);
LlmBytes* llm_bytes_from(const void* data, size_t len);
int llm_is_bytes(long v);

typedef struct HttpConn HttpConn;

typedef struct {
    int type; // 1 = HttpServer
    int fd;
    int local_port;
    void* tls_config;
    // core-http-server limits (defaults from LLM_HTTP_* env, then set_limit)
    long max_body;          // bytes, default 10 MiB
    long max_header;        // bytes of request head, default 64 KiB
    long header_timeout_ms; // time to receive a complete request head
    long body_timeout_ms;   // time to receive the whole body
    long idle_timeout_ms;   // keep-alive wait for the next request
    long write_timeout_ms;
    long max_connections;
    long drain_ms;          // graceful shutdown budget
    _Atomic long active;    // open connections
    _Atomic long served;    // completed requests
    _Atomic int shutting_down;
    _Atomic int acceptor_done; // the acceptor released its reference
    long (*dispatch)(long req);
} HttpServer;

typedef struct {
    char* name;
    char* value;
} HttpHeader;

typedef struct {
    int type; // 2 = HttpRequest
    int client_fd;          // mirrors conn->fd (legacy readers)
    char* method;
    char* path;
    char* body;             // cached by `srv 3` (string view of the body)
    void* tls_ctx;          // unused, kept for layout compatibility
    HttpHeader* headers;
    int header_count;
    // core-http-server
    HttpConn* conn;
    int owns_conn;          // legacy accept: dropping the request closes it
    int minor_version;
    int chunked;
    long content_length;    // -1 when absent
    long body_remaining;    // content-length mode
    long body_total;        // bytes delivered so far
    int body_done;
    int body_error;         // HTTP status describing a body failure
    int expect_continue;
    int continue_sent;
    long chunk_remaining;
    int chunk_state;
    long body_deadline;
    struct LlmCtxEntry* ctx;  // request context (http set_ctx / ctx)
    int in_guard_deny;        // re-entrancy guard for custom guard_deny hook
} HttpRequest;

// C API for components that need the request (multipart, spool, jose).
// Reads up to cap body bytes: >0 bytes read, 0 end of body, -1 error (the
// request's body_error then holds 400, 408 or 413).
long llm_http_req_body_read(HttpRequest* req, unsigned char* buf, size_t cap);
// Borrowed header value (case-insensitive), or NULL.
const char* llm_http_req_header(HttpRequest* req, const char* name);
// Sends a complete response. headers: "Name: value" lines separated by \n
// (CR and NUL are rejected). Returns 1 on success, 0 if already responded
// or the write failed.
int llm_http_req_reply(HttpRequest* req, int status, const char* headers, const unsigned char* body, size_t len);
long llm_http_req_max_body(HttpRequest* req);
int llm_is_http_request(long v);

// Outbound HTTP for runtime and components (curl, task-aware).
typedef struct {
    const char* method;
    const char* url;
    const char* const* headers;   // "Name: value"
    int nheaders;
    const unsigned char* body;
    size_t body_len;
    int upload_fd;                // >= 0: stream the body from this file
    long upload_offset;
    long upload_len;
    long timeout_ms;              // whole request, default 30 s
    size_t max_response;          // default 64 MiB
} LlmFetch;

typedef struct {
    long status;                  // HTTP status, 0 on transport failure
    LlmBytes* body;               // managed; caller drops
    char* headers;                // raw response headers (malloc)
    char error[256];
} LlmFetchResult;

int llm_fetch(const LlmFetch* req, LlmFetchResult* res);
// Response header lookup (case-insensitive, last occurrence). Returns a
// malloc'd copy or NULL.
char* llm_fetch_header(const LlmFetchResult* res, const char* name);
void llm_fetch_free(LlmFetchResult* res);

void* llm_rt_alloc(size_t size, LlmRtType type);
// Returns the header of a managed object, or NULL when v is not one.
LlmRtHeader* llm_rt_header(long v);
// True when v is a live managed object of the given type.
int llm_rt_is_type(long v, unsigned int type);

// Open type registry (core-component-abi). A component registers its handle
// type once (typically from a constructor) and gets a type id for
// llm_rt_alloc; llm_drop calls drop_fn before freeing the object.
typedef void (*llm_rt_drop_fn)(long obj);
// name is copied; registering an existing name returns its id.
unsigned int llm_rt_register_type(const char* name, llm_rt_drop_fn drop_fn);
const char* llm_rt_type_name(unsigned int type);


// Tasks (core-tasks). Outside a task these degrade to plain blocking calls,
// so components can use them unconditionally.
typedef long (*llm_blocking_fn)(void* arg);
long llm_rt_blocking(llm_blocking_fn fn, void* arg);
#define LLM_WAIT_READ 1
#define LLM_WAIT_WRITE 2
// Waits until fd is ready. deadline_ns is an absolute CLOCK_MONOTONIC time,
// or 0 for no deadline. Returns the ready mask, 0 on timeout, -1 on error.
int llm_wait_fd(int fd, int events, long deadline_ns);
long llm_monotonic_ns(void);
int llm_in_task(void);

// Lower-level task API used by core and components.
typedef struct LlmTask LlmTask;
typedef void (*llm_task_fn)(void* arg);
// Spawns a task. Inside a task it lands on the current carrier; otherwise
// carriers are chosen round-robin. Returns NULL if no stack could be mapped.
LlmTask* llm_task_spawn(llm_task_fn fn, void* arg);
LlmTask* llm_task_spawn_on(int carrier, llm_task_fn fn, void* arg);
LlmTask* llm_task_current(void);
int llm_task_carrier_count(void);
int llm_task_carrier_index(void);
void llm_task_yield(void);
void llm_task_sleep_ns(long ns);
// Park protocol: prepare returns a token; llm_task_wake(task, token) from
// any thread resumes the task exactly once; park returns 1 when woken and 0
// when the deadline (absolute monotonic ns, 0 = none) passed first.
unsigned long llm_task_prepare_park(void);
int llm_task_park(long deadline_ns);
void llm_task_wake(LlmTask* t, unsigned long token);
// Called when an unhandled panic ends a task. Components may chain it.
typedef void (*llm_task_panic_hook)(LlmTask* t, const char* msg);
void llm_task_set_panic_hook(llm_task_panic_hook hook);
void* llm_task_get_data(LlmTask* t);
void llm_task_set_data(LlmTask* t, void* data);
// Number of live tasks (all carriers).
long llm_task_live_count(void);

#include <poll.h>
// Waits for any of several fds (poll semantics: revents filled in).
// Returns the number of ready fds, 0 on timeout, -1 on error.
int llm_wait_fds(struct pollfd* fds, int n, long deadline_ns);

// Wait queue usable from tasks and plain threads alike. The caller holds m.
typedef struct LlmWaiter LlmWaiter;
typedef struct {
    LlmWaiter* head;
    LlmWaiter* tail;
} LlmWaitQueue;
// Returns 1 when signaled, 0 on timeout. m is released while waiting and
// re-acquired before returning.
int llm_waitq_wait(LlmWaitQueue* q, pthread_mutex_t* m, long deadline_ns);
// Wakes one waiter (FIFO). Returns 1 if a waiter was woken.
int llm_waitq_signal(LlmWaitQueue* q);
void llm_waitq_broadcast(LlmWaitQueue* q);

// Shared helpers from bytes.c
int llm_bytes_view(long v, const unsigned char** data, size_t* len);
char* llm_b64_encode(const unsigned char* in, size_t len, int url);
LlmBytes* llm_b64_decode(const char* in, size_t len, int url);
char* llm_rt_strdup(const char* s);

// Last error (per task, like errno). Components set it when they return
// their failure value; llmlang reads it with `I err code` / `I err msg`.
// code is an HTTP-style status where one applies (400, 401, 404, 413, 502),
// otherwise 500. Success paths do not clear it; llm_clear_error does.
typedef struct {
    int code;
    char* msg; // malloc'd
} LlmError;
extern __thread LlmError llm_last_error;
void llm_set_error(int code, const char* fmt, ...) __attribute__((format(printf, 2, 3)));
void llm_set_error_str(int code, const char* msg);
void llm_clear_error(void);
int llm_errno_to_http(int err);
int llm_error_code(void);
const char* llm_error_msg(void); // "" when none
void llm_drop(long s);
long llm_dup(long s);
long llm_str_eq(long a, long b);
long llm_regex_cache_configure(long capacity, const char* policy);
long llm_regex_cache_clear(void);
long llm_regex_cache_stats(void);
long str_regex_cache_config(long capacity, long policy_ptr);
long str_regex_cache_clear(void);
long str_regex_cache_stats(void);
long io_stdin(void);
long io_stdout(void);
long io_stderr(void);
long io_dir_open(long path_ptr);
long io_dir_next(long dir_handle);
long io_dir_close(long dir_handle);
long io_entry_name(long dir_handle);
long io_entry_path(long dir_handle);
long io_entry_type(long dir_handle);
long io_entry_is_dir(long dir_handle);
long io_entry_is_file(long dir_handle);
long io_entry_is_symlink(long dir_handle);
long io_entry_size(long dir_handle);
long io_entry_mtime(long dir_handle);
long io_mkdir(long path_ptr);
long io_mkdir_all(long path_ptr);
long io_rmdir(long path_ptr);
long io_remove(long path_ptr);
long io_rename(long old_ptr, long new_ptr);
long io_exists(long path_ptr);
long io_is_dir(long path_ptr);
long io_is_file(long path_ptr);
long io_is_symlink(long path_ptr);
long io_file_size(long path_ptr);
long io_file_mtime(long path_ptr);
long io_cwd(void);
long io_chdir(long path_ptr);

void llm_args_init(int argc, char** argv);
long args_count(void);
long args_get(long idx);
long args_program(void);
long args_parser(long spec_ptr);
long args_parser_from(long spec_ptr, long args_nl_ptr);
long args_add_arg(long handle, long arg_ptr);
long args_add_opt(long handle, long short_ptr, long long_ptr, long has_arg);
long args_next(long handle);
long args_value(long handle);
long args_opt(long handle);
long args_parse(long handle);
long args_has(long handle, long name_ptr);
long args_opt_count(long handle, long name_ptr);
long args_get_opt(long handle, long name_ptr);
long args_get_opt_or(long handle, long name_ptr, long fallback_ptr);
long args_pos_count(long handle);
long args_pos(long handle, long idx);
// Shape (SoA) instances carry LlmSoaPrefix (including LlmRtHeader with
// RT_TYPE_SOA) and trailing column-type tags, so llm_dup / llm_drop manage
// their lifetimes and release refcounted string/bytes cells automatically.
long* llm_soa_alloc(long count, long field_count, const unsigned char* col_types);
long llm_soa_append(long* inst);

extern __thread long current_trace_id;
extern __thread long current_span_id;

#define LLM_OTEL_STACK_DEPTH 256
typedef struct {
    long trace_id;
    long span_id;
} LlmOtelFrame;
extern __thread LlmOtelFrame* llm_otel_stack;
extern __thread int llm_otel_depth;
// Last panic message for the running thread or task (read back through
// `env "LLM_PANIC_MSG"` in trap fallbacks). Replaces a process-wide setenv,
// which races with getenv once requests run concurrently.
extern __thread char* llm_panic_msg;

long llm_otel_enter_span();
void llm_otel_exit_span();
long llm_otel_get_context();

long llm_emit_async(long type, long arg1, long arg2, long arg3);
void llm_emit_wait_all();
__attribute__((weak)) void llm_runtime_shutdown(void);

long llm_chan_new(long cap, int elem_is_ref);
long llm_chan_send(long ch, long val, long timeout_ms);
long llm_chan_recv(long ch, long timeout_ms);
long llm_chan_close(long ch);
long llm_chan_len(long ch);
long llm_scope_run_par(long limit, long max_depth, long n, const long* fn_ptrs, const unsigned char* ret_is_ref, const long* cap_vals, const unsigned char* cap_is_ref, long num_caps, long* out_vals);
long llm_scope_run_fan(long limit, long count, long max_depth, const long* cap_vals, const unsigned char* cap_is_ref, long num_caps, long task_fn, int val_is_ref, long init_val, int acc_is_ref, long reduce_fn);
long llm_scope_run_pmap(long limit, long max_depth, long inst, long field_idx, const unsigned char* col_types_ptr, long num_cols, long thunk_fn);

long llm_http_client(long method, long url, long body); // core trampoline to the fetch component
__attribute__((weak)) long llm_http_server(long op, long arg);
__attribute__((weak)) long llm_https_server(long port, long cert, long key, long legacy);
__attribute__((weak)) long llm_http_server_accept(HttpServer* server);
__attribute__((weak)) long llm_http_server_respond(HttpRequest* req, char* data_str);
__attribute__((weak)) long llm_http_get_header(long req_ptr, long name_ptr);
__attribute__((weak)) void llm_drop_json(long s);
typedef struct {
    FILE* fp;
    pthread_mutex_t lock;
} LlmFile;

__attribute__((weak)) long llm_file_open(long path, long mode);
__attribute__((weak)) long file_open(long path, long mode);
__attribute__((weak)) long file_close(long handle);
__attribute__((weak)) void llm_drop_socket(long s);
__attribute__((weak)) void llm_drop_db(long s);

__attribute__((weak)) long db_connect(long driver_name_ptr, long conn_str_ptr);
__attribute__((weak)) long db_connect_binding(long driver_name_ptr, long binding_name_ptr);
__attribute__((weak)) long db_query(long conn_ptr, long sql_ptr, long fields_csv_ptr, long params_soa);
__attribute__((weak)) long db_exec(long conn_ptr, long sql_ptr, long params_soa);
__attribute__((weak)) long db_error(long conn_ptr);

__attribute__((weak)) long llm_db_connect(long driver_name_ptr, long conn_str_ptr);
__attribute__((weak)) long llm_db_connect_binding(long driver_name_ptr, long binding_name_ptr);
__attribute__((weak)) long llm_db_query(long conn_ptr, long sql_ptr, long fields_csv_ptr, long params_soa);
__attribute__((weak)) long llm_db_exec(long conn_ptr, long sql_ptr, long params_soa);
__attribute__((weak)) long llm_db_error(long conn_ptr);


__attribute__((weak)) long http_serve(long port_ptr);
__attribute__((weak)) long http_https_serve(long port_ptr, long cert_ptr, long key_ptr, long legacy);
__attribute__((weak)) long http_accept(long server_ptr);
__attribute__((weak)) long http_respond(long req_ptr, long data_ptr);

// --- Opt-in component hooks ----------------------------------------------
// OpenSSL 3 (fetch, tls, crypto, pg, jose) and libsqlite3 (sqlite) live in
// components linked only when a program uses them (see lib/<name>). The core
// reaches them through these hooks, which the components set from their
// init functions; a hook left NULL means the component is not linked.
typedef struct {
    void* (*config_init)(const char* cert_pem, const char* key_pem, int enable_legacy);
    void* (*ctx_init)(void* config, int* fd_ptr);
    int (*handshake_until)(void* ctx, int fd, long deadline_ns);
    ssize_t (*read)(void* ctx, unsigned char* buf, size_t len);
    ssize_t (*write)(void* ctx, const unsigned char* buf, size_t len);
} LlmTlsOps;
extern const LlmTlsOps* llm_tls_ops;
void llm_tls_register(const LlmTlsOps* ops);
// Outbound HTTP (the `http` expression, otel export): set by fetch.
extern long (*llm_http_client_hook)(long method_ptr, long url_ptr, long body_ptr);
// Drop function for a fixed builtin type id (RT_TYPE_TLS_CONFIG,
// RT_TYPE_TLS_CTX, RT_TYPE_CRYPTO_KEY) owned by a component.
void llm_rt_set_builtin_drop(unsigned int type, const char* name, llm_rt_drop_fn fn);

#endif
