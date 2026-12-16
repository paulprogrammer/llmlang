// num: string to integer for request parsing (`I num int`). Strict: an
// optional sign and decimal digits only, no whitespace, no overflow. Bad
// input returns 0 and sets the last error to 400, so callers can tell "0"
// from garbage with `I err code`.
#include "common.h"
#include <errno.h>
#include <limits.h>

long num_int(long s_ptr) {
    const unsigned char* p;
    size_t len;
    if (!llm_bytes_view(s_ptr, &p, &len) || len == 0 || len > 20) {
        llm_set_error(400, "num int: expected a decimal integer");
        return 0;
    }
    size_t i = (p[0] == '-' || p[0] == '+') ? 1 : 0;
    if (i == len) {
        llm_set_error(400, "num int: expected a decimal integer");
        return 0;
    }
    for (size_t k = i; k < len; k++) {
        if (p[k] < '0' || p[k] > '9') {
            llm_set_error(400, "num int: '%.*s' is not a decimal integer", (int)len, (const char*)p);
            return 0;
        }
    }
    char buf[24];
    memcpy(buf, p, len);
    buf[len] = 0;
    errno = 0;
    long v = strtol(buf, NULL, 10);
    if (errno == ERANGE) {
        llm_set_error(400, "num int: '%s' is out of range", buf);
        return 0;
    }
    llm_clear_error();
    return v;
}
