#if !defined(__APPLE__) && !defined(_POSIX_C_SOURCE)
#define _POSIX_C_SOURCE 200809L
#endif
#include "common.h"
#include <errno.h>
#include <pthread.h>
#include <stddef.h>
#include <unwind.h>

typedef struct {
    unsigned char pad[LLM_RT_PREFIX - sizeof(LlmRtHeader)];
    LlmRtHeader hdr;
    LlmFile file;
} StaticLlmFile;

_Static_assert(offsetof(StaticLlmFile, file) - offsetof(StaticLlmFile, hdr) == sizeof(LlmRtHeader),
               "StaticLlmFile header must sit directly before LlmFile");

_Alignas(16) static StaticLlmFile g_stdin_handle = {
    .hdr = {LLM_RT_MAGIC, RT_TYPE_FILE, LLM_RT_IMMORTAL},
    .file = {NULL},
};
_Alignas(16) static StaticLlmFile g_stdout_handle = {
    .hdr = {LLM_RT_MAGIC, RT_TYPE_FILE, LLM_RT_IMMORTAL},
    .file = {NULL},
};
_Alignas(16) static StaticLlmFile g_stderr_handle = {
    .hdr = {LLM_RT_MAGIC, RT_TYPE_FILE, LLM_RT_IMMORTAL},
    .file = {NULL},
};
static pthread_once_t g_stdio_once = PTHREAD_ONCE_INIT;

static void init_stdio_handles(void) {
    g_stdin_handle.file.fp = stdin;
    g_stdout_handle.file.fp = stdout;
    g_stderr_handle.file.fp = stderr;
}

long io_stdin(void) {
    pthread_once(&g_stdio_once, init_stdio_handles);
    return (long)&g_stdin_handle.file;
}

long io_stdout(void) {
    pthread_once(&g_stdio_once, init_stdio_handles);
    return (long)&g_stdout_handle.file;
}

long io_stderr(void) {
    pthread_once(&g_stdio_once, init_stdio_handles);
    return (long)&g_stderr_handle.file;
}

long llm_read(long handle) {
    if (!handle) {
        llm_set_error(400, "io read: null handle");
        return 0;
    }
    LlmRtHeader* header = (LlmRtHeader*)(handle - sizeof(LlmRtHeader));
    if (header->magic == LLM_RT_MAGIC && header->type == RT_TYPE_SOCKET) {
        int* sub_type = (int*)handle;
        if (*sub_type == 1) { // HttpServer
            if (llm_http_server_accept) {
                return llm_http_server_accept((HttpServer*)handle);
            }
        }
        llm_set_error(400, "io read: unsupported socket handle");
        return 0;
    }
    if (header->magic == LLM_RT_MAGIC && header->type == RT_TYPE_FILE) {
        LlmFile* lf = (LlmFile*)handle;
        if (!lf->fp) {
            llm_set_error(400, "io read: closed file handle");
            return 0;
        }
        char* line = NULL;
        size_t cap = 0;
        ssize_t nread = getline(&line, &cap, lf->fp);
        if (nread < 0) {
            int err = errno;
            free(line);
            if (ferror(lf->fp)) {
                llm_set_error(500, "io read: %s", strerror(err));
            } else {
                llm_clear_error();
            }
            return 0;
        }
        if (nread > 0 && line[nread - 1] == '\n') {
            line[nread - 1] = '\0';
        }
        char* dup = llm_rt_strdup(line);
        free(line);
        llm_clear_error();
        return (long)dup;
    }
    llm_set_error(400, "io read: invalid handle");
    return 0;
}

long llm_write(long handle, long s) {
    if (!handle || !s) {
        llm_set_error(400, "io write: null handle or data");
        return 0;
    }
    LlmRtHeader* header = (LlmRtHeader*)(handle - sizeof(LlmRtHeader));
    if (header->magic == LLM_RT_MAGIC && header->type == RT_TYPE_SOCKET) {
        int* sub_type = (int*)handle;
        if (*sub_type == 2) { // HttpRequest
            if (llm_http_server_respond) {
                return llm_http_server_respond((HttpRequest*)handle, (char*)s);
            }
        }
        llm_set_error(400, "io write: unsupported socket handle");
        return 0;
    }
    if (header->magic == LLM_RT_MAGIC && header->type == RT_TYPE_FILE) {
        LlmFile* lf = (LlmFile*)handle;
        if (!lf->fp) {
            llm_set_error(400, "io write: closed file handle");
            return 0;
        }
        char* src = (char*)s;
        size_t len = strlen(src);
        size_t written = fwrite(src, 1, len, lf->fp);
        if (lf->fp == stdout || lf->fp == stderr) {
            fflush(lf->fp);
        }
        if (written < len && ferror(lf->fp)) {
            llm_set_error(500, "io write: %s", strerror(errno));
        } else {
            llm_clear_error();
        }
        return (long)written;
    }
    llm_set_error(400, "io write: invalid handle");
    return 0;
}

long llm_getenv(long k) {
    char* key = (char*)k;
    if (!key) return (long)llm_rt_strdup("");
    if (strcmp(key, "LLM_PANIC_MSG") == 0 && llm_panic_msg) {
        return (long)llm_rt_strdup(llm_panic_msg);
    }
    char* val = getenv(key);
    if (!val) return (long)llm_rt_strdup("");
    return (long)llm_rt_strdup(val);
}

__thread llm_trap_frame_t* llm_trap_stack = NULL;
__thread char* llm_panic_msg = NULL;

// Panics unwind (SPEC-panic-unwinding.md). llm_panic raises a forced
// unwind, the mechanism pthread cancellation uses: every frame between the
// panic and the nearest trap runs its cleanup (the compiler's landing pads,
// C cleanup attributes) and the stop function then jumps into the trap's
// setjmp. Frames without unwind information end the walk early; the trap
// is still reached, only their cleanups are lost (the old behavior).
static __thread struct _Unwind_Exception tl_panic_exc;

static void panic_exc_cleanup(_Unwind_Reason_Code reason, struct _Unwind_Exception* exc) {
    (void)reason;
    (void)exc;
}

static _Unwind_Reason_Code panic_stop(int version, _Unwind_Action actions,
                                      _Unwind_Exception_Class cls,
                                      struct _Unwind_Exception* exc,
                                      struct _Unwind_Context* ctx, void* arg) {
    (void)version;
    (void)cls;
    (void)exc;
    llm_trap_frame_t* trap = arg;
    // The trap owner's own frame is next (its CFA lies above the trap
    // frame; every frame it called has a CFA at or below it), or the walk
    // cannot continue: land in the trap.
    if ((actions & _UA_END_OF_STACK) || _Unwind_GetCFA(ctx) > trap->anchor) {
        longjmp(trap->buf, 1);
    }
    return _URC_NO_REASON;
}

void llm_panic(long msg) {
    char* s = (char*)msg;
    // Record the message so trap fallbacks can recover it via
    // `env "LLM_PANIC_MSG"`. Per thread (and per task, swapped by
    // core-tasks): setenv is not safe once requests run concurrently.
    free(llm_panic_msg);
    llm_panic_msg = strdup(s ? s : "Unknown error");
    llm_trap_frame_t* trap = llm_trap_stack;
    if (trap) {
        memset(&tl_panic_exc, 0, sizeof(tl_panic_exc));
        tl_panic_exc.exception_class = 0x4C4C4D0050414E43ull; // "LLM\0PANC"
        tl_panic_exc.exception_cleanup = panic_exc_cleanup;
        _Unwind_ForcedUnwind(&tl_panic_exc, panic_stop, trap);
        // Only reached if the unwinder could not start at all.
        static _Atomic int warned;
        if (!atomic_exchange(&warned, 1))
            fprintf(stderr, "llmlang: panic unwinding unavailable; skipped frames are not released\n");
        longjmp(trap->buf, 1);
    }
    fprintf(stderr, "🚨 PANIC: %s\n", s ? s : "Unknown error");
    exit(1);
}

// The last panic message stays readable by trap fallbacks until the next
// panic; the main thread's copy is released at exit (task copies are
// released with their tasks).
__attribute__((destructor)) static void free_panic_msg(void) {
    free(llm_panic_msg);
    llm_panic_msg = NULL;
}

void llm_push_trap(llm_trap_frame_t* frame) {
    frame->next = llm_trap_stack;
    llm_trap_stack = frame;
}

void llm_pop_trap() {
    if (llm_trap_stack) {
        llm_trap_stack = llm_trap_stack->next;
    }
}

long llm_try(long (*body)(void*), void* arg, long (*fallback)(void*), void* farg) {
    llm_trap_frame_t frame;
    frame.anchor = (uintptr_t)&frame;
    llm_push_trap(&frame);
    if (setjmp(frame.buf) == 0) {
        long res = body(arg);
        llm_pop_trap();
        return res;
    } else {
        llm_pop_trap();
        return fallback(farg);
    }
}

// Per-task C thread-local state swapped by lib/tasks across coroutine switches.
__thread long current_trace_id = 0;
__thread long current_span_id = 0;

typedef struct {
    void* trap_stack;
    char* panic_msg;
    int err_code;
    char* err_msg;
    long trace_id;
    long span_id;
} LlmTaskTls;

void llm_task_tls_enter(const LlmTaskTls* task_tls, LlmTaskTls* saved) {
    saved->trap_stack = llm_trap_stack;
    saved->panic_msg = llm_panic_msg;
    saved->err_code = llm_last_error.code;
    saved->err_msg = llm_last_error.msg;
    saved->trace_id = current_trace_id;
    saved->span_id = current_span_id;

    llm_trap_stack = (llm_trap_frame_t*)task_tls->trap_stack;
    llm_panic_msg = task_tls->panic_msg;
    llm_last_error.code = task_tls->err_code;
    llm_last_error.msg = task_tls->err_msg;
    current_trace_id = task_tls->trace_id;
    current_span_id = task_tls->span_id;
}

void llm_task_tls_leave(LlmTaskTls* task_tls, const LlmTaskTls* saved) {
    task_tls->trap_stack = llm_trap_stack;
    task_tls->panic_msg = llm_panic_msg;
    task_tls->err_code = llm_last_error.code;
    task_tls->err_msg = llm_last_error.msg;
    task_tls->trace_id = current_trace_id;
    task_tls->span_id = current_span_id;

    llm_trap_stack = (llm_trap_frame_t*)saved->trap_stack;
    llm_panic_msg = saved->panic_msg;
    llm_last_error.code = saved->err_code;
    llm_last_error.msg = saved->err_msg;
    current_trace_id = saved->trace_id;
    current_span_id = saved->span_id;
}

const char* llm_task_panic_msg_get(void) {
    return llm_panic_msg;
}

void llm_otel_get_ids(long* trace_id, long* span_id) {
    *trace_id = current_trace_id;
    *span_id = current_span_id;
}

void llm_otel_set_ids(long trace_id, long span_id) {
    current_trace_id = trace_id;
    current_span_id = span_id;
}
