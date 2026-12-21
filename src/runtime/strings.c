#include "common.h"

long llm_len(long s) {
    if (s == 0) return 0;
    return (long)strlen((char*)s);
}

long llm_cat(long l, long r) {
    char* s1 = (char*)l;
    char* s2 = (char*)r;
    size_t len1 = s1 ? strlen(s1) : 0;
    size_t len2 = s2 ? strlen(s2) : 0;
    char* res = llm_rt_alloc(len1 + len2 + 1, RT_TYPE_STRING);
    if (s1) strcpy(res, s1);
    else res[0] = '\0';
    if (s2) strcpy(res + len1, s2);
    res[len1 + len2] = '\0';
    return (long)res;
}

long llm_sub(long s, long start, long len) {
    char* src = (char*)s;
    if (!src) return 0;
    size_t src_len = strlen(src);
    if (start < 0) start = 0;
    if (start >= src_len) return (long)llm_rt_strdup("");
    if (len < 0) len = 0;
    if (start + len > src_len) len = src_len - start;
    char* res = llm_rt_alloc(len + 1, RT_TYPE_STRING);
    strncpy(res, src + start, len);
    res[len] = '\0';
    return (long)res;
}

long llm_loc(long s, long p) {
    char* src = (char*)s;
    char* pat = (char*)p;
    if (!src || !pat) return -1;
    char* found = strstr(src, pat);
    if (!found) return -1;
    return (long)(found - src);
}

long llm_reg(long s, long r) {
    char* src = (char*)s;
    char* re = (char*)r;
    if (!src || !re) {
        llm_set_error(400, "regex: null input");
        return 0;
    }
    regex_t regex;
    int reti = regcomp(&regex, re, REG_EXTENDED);
    if (reti) {
        char errbuf[256];
        regerror(reti, &regex, errbuf, sizeof(errbuf));
        llm_set_error(400, "regex: %s", errbuf);
        return 0;
    }
    llm_clear_error();
    reti = regexec(&regex, src, 0, NULL, 0);
    regfree(&regex);
    return reti == 0 ? 1 : 0;
}

long llm_itoa(long n) {
    char* buffer = llm_rt_alloc(32, RT_TYPE_STRING);
    sprintf(buffer, "%ld", n);
    return (long)buffer;
}

long llm_ftoa(double d) {
    char buf[64];
    snprintf(buf, sizeof(buf), "%.15g", d);
    return (long)llm_rt_strdup(buf);
}

long llm_strdup(long s) {
    if (s == 0) return 0;
    return (long)llm_rt_strdup((char*)s);
}

long llm_str_eq(long a, long b) {
    if (a == b) return 1;
    if (!a || !b) return 0;
    return strcmp((const char*)a, (const char*)b) == 0 ? 1 : 0;
}

// Splits on `delim` as a literal substring and returns field `index`,
// skipping empty fields (so "/orders/7" on "/" gives "orders", "7", and
// "a,,b" on "," gives "a", "b"). strtok_r treated the delimiter as a set of
// characters, so ", " also split on a lone space or comma.
long llm_split(long s, long d, long index) {
    const char* src = (const char*)s;
    const char* delim = (const char*)d;
    if (!src || !delim || !*delim || index < 0) return (long)llm_rt_strdup("");
    size_t delim_len = strlen(delim);
    const char* cursor = src;
    long current = 0;
    for (;;) {
        const char* found = strstr(cursor, delim);
        size_t tok_len = found ? (size_t)(found - cursor) : strlen(cursor);
        if (current == index) {
            char* res = llm_rt_alloc(tok_len + 1, RT_TYPE_STRING);
            if (tok_len > 0) {
                memcpy(res, cursor, tok_len);
            }
            res[tok_len] = '\0';
            return (long)res;
        }
        current++;
        if (!found) break;
        cursor = found + delim_len;
    }
    return (long)llm_rt_strdup("");
}

long llm_money_format(long val) {
    char buf[64];
    int neg = val < 0;
    unsigned long mag = neg ? (unsigned long)(-(val + 1)) + 1UL : (unsigned long)val;
    unsigned long whole = mag / (unsigned long)LLM_MONEY_SCALE;
    unsigned long frac = mag % (unsigned long)LLM_MONEY_SCALE;
    snprintf(buf, sizeof(buf), "%s%lu.%04lu", neg ? "-" : "", whole, frac);
    return (long)llm_rt_strdup(buf);
}
