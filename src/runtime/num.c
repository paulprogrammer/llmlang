// num: strict parsing and conversions between strings, integers, floats and
// money (`I num int / float / money / to_money / to_float`). Bad input returns
// 0 / 0.0 and sets the last error to 400, so callers can tell 0 from garbage
// with `I err code`.
#include "common.h"
#include <errno.h>
#include <limits.h>
#include <math.h>
#include <stdint.h>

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

double num_float(long s_ptr) {
    const unsigned char* p;
    size_t len;
    if (!llm_bytes_view(s_ptr, &p, &len) || len == 0 || len > 63) {
        llm_set_error(400, "num float: expected a finite decimal number");
        return 0.0;
    }
    size_t i = (p[0] == '-' || p[0] == '+') ? 1 : 0;
    // Reject leading whitespace, hex floats (0x...), NaN, Inf.
    if (i == len || p[i] < '0' || p[i] > '9') {
        llm_set_error(400, "num float: '%.*s' is not a decimal number", (int)len, (const char*)p);
        return 0.0;
    }
    if (i + 1 < len && p[i] == '0' && (p[i + 1] == 'x' || p[i + 1] == 'X')) {
        llm_set_error(400, "num float: '%.*s' is not a decimal number", (int)len, (const char*)p);
        return 0.0;
    }
    char buf[64];
    memcpy(buf, p, len);
    buf[len] = 0;
    char* end = NULL;
    errno = 0;
    double v = strtod(buf, &end);
    if (end != buf + len || !isfinite(v) || (errno == ERANGE && fabs(v) > 1.0)) {
        llm_set_error(400, "num float: '%s' is not a valid finite float", buf);
        return 0.0;
    }
    llm_clear_error();
    return v;
}

long num_money(long s_ptr) {
    const unsigned char* p;
    size_t len;
    if (!llm_bytes_view(s_ptr, &p, &len) || len == 0 || len > 32) {
        llm_set_error(400, "num money: expected a decimal amount (at most 4 decimal places)");
        return 0;
    }
    size_t i = 0;
    int neg = 0;
    if (p[0] == '-') {
        neg = 1;
        i = 1;
    } else if (p[0] == '+') {
        i = 1;
    }
    if (i == len || p[i] < '0' || p[i] > '9') {
        llm_set_error(400, "num money: '%.*s' is not a decimal amount", (int)len, (const char*)p);
        return 0;
    }
    uint64_t limit = neg ? ((uint64_t)INT64_MAX + 1ULL) : (uint64_t)INT64_MAX;
    uint64_t whole = 0;
    while (i < len && p[i] >= '0' && p[i] <= '9') {
        uint64_t d = (uint64_t)(p[i] - '0');
        if (whole > (limit / (uint64_t)LLM_MONEY_SCALE - d) / 10ULL &&
            whole > (limit / (uint64_t)LLM_MONEY_SCALE)) {
            llm_set_error(400, "num money: '%.*s' is out of range", (int)len, (const char*)p);
            return 0;
        }
        if (whole > (UINT64_MAX - d) / 10ULL) {
            llm_set_error(400, "num money: '%.*s' is out of range", (int)len, (const char*)p);
            return 0;
        }
        whole = whole * 10ULL + d;
        i++;
    }
    uint64_t frac = 0;
    int frac_digits = 0;
    if (i < len && p[i] == '.') {
        i++;
        if (i == len) {
            llm_set_error(400, "num money: '%.*s' has trailing decimal point", (int)len, (const char*)p);
            return 0;
        }
        while (i < len && p[i] >= '0' && p[i] <= '9') {
            if (frac_digits >= 4) {
                llm_set_error(400, "num money: '%.*s' has more than 4 decimal places", (int)len, (const char*)p);
                return 0;
            }
            frac = frac * 10ULL + (uint64_t)(p[i] - '0');
            frac_digits++;
            i++;
        }
    }
    if (i != len) {
        llm_set_error(400, "num money: '%.*s' is not a decimal amount", (int)len, (const char*)p);
        return 0;
    }
    while (frac_digits < 4) {
        frac *= 10ULL;
        frac_digits++;
    }
    if (whole > limit / (uint64_t)LLM_MONEY_SCALE) {
        llm_set_error(400, "num money: '%.*s' is out of range", (int)len, (const char*)p);
        return 0;
    }
    uint64_t scaled = whole * (uint64_t)LLM_MONEY_SCALE;
    if (scaled > limit - frac) {
        llm_set_error(400, "num money: '%.*s' is out of range", (int)len, (const char*)p);
        return 0;
    }
    uint64_t mag = scaled + frac;
    int64_t out;
    if (neg) {
        if (mag == (uint64_t)INT64_MAX + 1ULL) {
            out = INT64_MIN;
        } else {
            out = -(int64_t)mag;
        }
    } else {
        out = (int64_t)mag;
    }
    llm_clear_error();
    return (long)out;
}

static long long round_half_away(double x) {
    // IEEE-754 doubles with |x| >= 2^52 are already exact integers.
    if (x >= 4503599627370496.0 || x <= -4503599627370496.0) {
        return (long long)x;
    }
    long long t = (long long)x;
    double frac = x - (double)t;
    if (frac >= 0.5) return t + 1;
    if (frac <= -0.5) return t - 1;
    return t;
}

long num_to_money(double x) {
    if (!isfinite(x)) {
        llm_set_error(400, "num to_money: non-finite float");
        return 0;
    }
    double scaled = x * (double)LLM_MONEY_SCALE;
    // Largest IEEE-754 double strictly below 2^63 is 9223372036854774784.0.
    if (!isfinite(scaled) || scaled > 9223372036854774784.0 || scaled < -9223372036854775808.0) {
        llm_set_error(400, "num to_money: value out of money range");
        return 0;
    }
    long long m = round_half_away(scaled);
    llm_clear_error();
    return (long)m;
}

double num_to_float(long m) {
    llm_clear_error();
    return (double)m / (double)LLM_MONEY_SCALE;
}
