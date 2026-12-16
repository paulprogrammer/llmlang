// Minimal assertion helpers shared by the runtime C tests.
#ifndef LLM_TEST_UTIL_H
#define LLM_TEST_UTIL_H

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

// The compiler normally emits these into every llmlang module.
const long llm_max_threads = 4;
const long llm_queue_size = 64;

static int g_failures = 0;
static int g_checks = 0;

#define CHECK(cond, ...)                                                    \
    do {                                                                    \
        g_checks++;                                                         \
        if (!(cond)) {                                                      \
            g_failures++;                                                   \
            fprintf(stderr, "  FAIL %s:%d: ", __FILE__, __LINE__);          \
            fprintf(stderr, __VA_ARGS__);                                   \
            fprintf(stderr, "\n");                                          \
        }                                                                   \
    } while (0)

#define CHECK_STR(a, b, what)                                               \
    do {                                                                    \
        const char* _a = (const char*)(a);                                  \
        const char* _b = (const char*)(b);                                  \
        CHECK(_a && _b && strcmp(_a, _b) == 0, "%s: got '%s', want '%s'",   \
              what, _a ? _a : "(null)", _b ? _b : "(null)");                \
    } while (0)

#define RUN(test)                                                           \
    do {                                                                    \
        int _before = g_failures;                                           \
        test();                                                             \
        fprintf(stderr, "%s %s\n", g_failures == _before ? "ok  " : "FAIL", #test); \
    } while (0)

#define TEST_EXIT()                                                         \
    do {                                                                    \
        fprintf(stderr, "%d checks, %d failures\n", g_checks, g_failures);  \
        return g_failures ? 1 : 0;                                          \
    } while (0)

#endif
