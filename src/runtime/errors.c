// Per-task last error (see common.h). tasks.c saves and restores
// llm_last_error on every switch, so each task sees only its own failures.
#include "common.h"
#include <errno.h>
#include <stdarg.h>

__thread LlmError llm_last_error = {0, NULL};

void llm_set_error(int code, const char* fmt, ...) {
    char buf[512];
    va_list ap;
    va_start(ap, fmt);
    vsnprintf(buf, sizeof(buf), fmt, ap);
    va_end(ap);
    free(llm_last_error.msg);
    llm_last_error.code = code > 0 ? code : 500;
    llm_last_error.msg = strdup(buf);
}

void llm_set_error_str(int code, const char* msg) {
    free(llm_last_error.msg);
    llm_last_error.code = code > 0 ? code : 500;
    llm_last_error.msg = strdup(msg ? msg : "");
}

void llm_clear_error(void) {
    free(llm_last_error.msg);
    llm_last_error.code = 0;
    llm_last_error.msg = NULL;
}

int llm_errno_to_http(int err) {
    switch (err) {
        case ENOENT:
            return 404;
        case EACCES:
        case EPERM:
            return 403;
        case EEXIST:
        case ENOTEMPTY:
            return 409;
        case ENOTDIR:
        case EISDIR:
        case EINVAL:
        case ENAMETOOLONG:
            return 400;
        default:
            return 500;
    }
}

int llm_error_code(void) {
    return llm_last_error.code;
}

const char* llm_error_msg(void) {
    return llm_last_error.msg ? llm_last_error.msg : "";
}

// llmlang: I err code / I err msg / I err clear
long err_code(void) {
    return llm_last_error.code;
}

long err_msg(void) {
    return (long)llm_rt_strdup(llm_error_msg());
}

// err fail code msg: sets the per-task error and returns 0, so a guard can
// deny with a status in one expression: `@2 fail 403 "requires approver"`.
long err_fail(long code, long msg_ptr) {
    if (code < 100 || code > 599) code = 500;
    llm_set_error((int)code, "%s", msg_ptr ? (const char*)msg_ptr : "denied");
    return 0;
}

long err_clear(void) {
    llm_clear_error();
    return 0;
}
