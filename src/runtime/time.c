#include "common.h"
#include <errno.h>
#include <limits.h>

#define TAI_OFFSET 4611686018427387914LL

long llm_tai_now() {
    return TAI_OFFSET + (long)time(NULL);
}

long llm_tai_nano() {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (long)ts.tv_sec * 1000000000LL + (long)ts.tv_nsec;
}

long llm_tai_get(long tai, long component) {
    if (tai < (long)(INT64_MIN + TAI_OFFSET)) {
        llm_set_error(400, "tg: timestamp out of range");
        return 0;
    }
    long s = tai - TAI_OFFSET;
    struct tm tm = {0};
    time_t t = (time_t)s;
    if (!gmtime_r(&t, &tm)) {
        llm_set_error(400, "tg: timestamp out of range");
        return 0;
    }
    llm_clear_error();

    switch(component) {
        case 0: return (long)tm.tm_year + 1900;
        case 1: return (long)tm.tm_mon + 1;
        case 2: return (long)tm.tm_mday;
        case 3: return (long)tm.tm_hour;
        case 4: return (long)tm.tm_min;
        case 5: return (long)tm.tm_sec;
        default: return 0;
    }
}

long llm_tai_set(long y, long m, long d, long h, long mn, long s) {
    if (y < (long)INT_MIN + 1900 || y > (long)INT_MAX + 1900 ||
        m < (long)INT_MIN + 1 || m > (long)INT_MAX ||
        d < (long)INT_MIN || d > (long)INT_MAX ||
        h < (long)INT_MIN || h > (long)INT_MAX ||
        mn < (long)INT_MIN || mn > (long)INT_MAX ||
        s < (long)INT_MIN || s > (long)INT_MAX) {
        llm_set_error(400, "ts: date/time component out of range");
        return 0;
    }
    struct tm tm = {0};
    tm.tm_year = (int)(y - 1900);
    tm.tm_mon = (int)(m - 1);
    tm.tm_mday = (int)d;
    tm.tm_hour = (int)h;
    tm.tm_min = (int)mn;
    tm.tm_sec = (int)s;
    errno = 0;
    time_t t = timegm(&tm);
    if (t == (time_t)-1 && errno != 0) {
        llm_set_error(400, "ts: timestamp out of range");
        return 0;
    }
    if ((int64_t)t > INT64_MAX - TAI_OFFSET || (int64_t)t < INT64_MIN + TAI_OFFSET) {
        llm_set_error(400, "ts: timestamp out of range");
        return 0;
    }
    llm_clear_error();
    return TAI_OFFSET + (long)t;
}

long llm_timezone() {
    char* tz = getenv("TZ");
    if (tz) return (long)llm_rt_strdup(tz);

    FILE* f = fopen("/etc/timezone", "r");
    if (f) {
        char buf[128];
        if (fgets(buf, sizeof(buf), f)) {
            buf[strcspn(buf, "\n")] = 0;
            fclose(f);
            return (long)llm_rt_strdup(buf);
        }
        fclose(f);
    }

    char link[256];
    ssize_t len = readlink("/etc/localtime", link, sizeof(link)-1);
    if (len != -1) {
        link[len] = '\0';
        char* p = strstr(link, "zoneinfo/");
        if (p) return (long)llm_rt_strdup(p + 9);
    }

    return (long)llm_rt_strdup("UTC");
}
