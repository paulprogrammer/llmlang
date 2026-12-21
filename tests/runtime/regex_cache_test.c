// Per-OS-thread LRU/FIFO regex cache tests (src/runtime/strings.c).
#include "common.h"
#include "test_util.h"
#include <pthread.h>

long llm_reg(long s, long r);

static int parse_stat_u64(const char* json, const char* key, unsigned long long* out) {
    char needle[64];
    snprintf(needle, sizeof(needle), "\"%s\":", key);
    const char* p = strstr(json, needle);
    if (!p) return 0;
    p += strlen(needle);
    char* end = NULL;
    unsigned long long val = strtoull(p, &end, 10);
    if (end == p) return 0;
    *out = val;
    return 1;
}

static void check_stats(size_t exp_cap, const char* exp_pol, size_t exp_entries,
                        unsigned long long exp_hits, unsigned long long exp_misses,
                        unsigned long long exp_evictions, const char* tag) {
    long raw = llm_regex_cache_stats();
    const char* s = (const char*)raw;
    CHECK(s != NULL, "%s: stats non-null", tag);
    if (!s) return;

    unsigned long long cap = 0, entries = 0, hits = 0, misses = 0, evict = 0;
    CHECK(parse_stat_u64(s, "capacity", &cap) && cap == exp_cap, "%s: cap=%llu want %zu (%s)", tag, cap, exp_cap, s);
    CHECK(parse_stat_u64(s, "entries", &entries) && entries == exp_entries, "%s: entries=%llu want %zu (%s)", tag, entries, exp_entries, s);
    CHECK(parse_stat_u64(s, "hits", &hits) && hits == exp_hits, "%s: hits=%llu want %llu (%s)", tag, hits, exp_hits, s);
    CHECK(parse_stat_u64(s, "misses", &misses) && misses == exp_misses, "%s: misses=%llu want %llu (%s)", tag, misses, exp_misses, s);
    CHECK(parse_stat_u64(s, "evictions", &evict) && evict == exp_evictions, "%s: evictions=%llu want %llu (%s)", tag, evict, exp_evictions, s);

    char pol_pat[64];
    snprintf(pol_pat, sizeof(pol_pat), "\"policy\":\"%s\"", exp_pol);
    CHECK(strstr(s, pol_pat) != NULL, "%s: policy want %s (%s)", tag, exp_pol, s);
    llm_drop(raw);
}

static void test_default_64_lru_eviction(void) {
    CHECK(llm_regex_cache_clear() == 1, "clear default");
    char pat[32];
    char txt[32];

    // Fill all 64 slots cleanly.
    for (int i = 0; i < 64; i++) {
        snprintf(pat, sizeof(pat), "^k%d$", i);
        snprintf(txt, sizeof(txt), "k%d", i);
        CHECK(llm_reg((long)txt, (long)pat) == 1, "fill %d", i);
    }
    check_stats(64, "lru", 64, 0, 64, 0, "after_64_fill");

    // Touch entry 0 to promote it to MRU before adding the 65th pattern.
    CHECK(llm_reg((long)"k0", (long)"^k0$") == 1, "touch k0");
    CHECK(llm_reg((long)"k64", (long)"^k64$") == 1, "insert k64");
    check_stats(64, "lru", 64, 1, 65, 1, "after_65th");

    // Entry 0 stayed cached (hit), while entry 1 was LRU-evicted (miss + evict).
    CHECK(llm_reg((long)"k0", (long)"^k0$") == 1, "k0 still hit");
    check_stats(64, "lru", 64, 2, 65, 1, "k0_hit");

    CHECK(llm_reg((long)"k1", (long)"^k1$") == 1, "k1 evicted -> miss");
    check_stats(64, "lru", 64, 2, 66, 2, "k1_miss");
}

static void test_fifo_and_off_and_nosub(void) {
    // FIFO with capacity 2
    CHECK(llm_regex_cache_configure(2, "fifo") == 1, "cfg fifo 2");
    CHECK(llm_reg((long)"aa", (long)"^(a|b)+$") == 1, "nosub group 1");
    CHECK(llm_reg((long)"x9", (long)"^([x-z]+)([0-9]+)$") == 1, "nosub group 2");
    // Touch oldest entry ("^(a|b)+$") — FIFO must NOT promote it!
    CHECK(llm_reg((long)"ab", (long)"^(a|b)+$") == 1, "hit oldest in fifo");
    // Insert 3rd pattern -> FIFO evicts "^(a|b)+$".
    CHECK(llm_reg((long)"zz", (long)"^zz$") == 1, "3rd pattern");
    // Re-checking "^(a|b)+$" must miss under FIFO.
    CHECK(llm_reg((long)"ba", (long)"^(a|b)+$") == 1, "recheck evicted");
    check_stats(2, "fifo", 2, 1, 4, 2, "fifo_eviction");

    // OFF policy bypasses caching completely.
    CHECK(llm_regex_cache_configure(64, "off") == 1, "cfg off");
    CHECK(llm_reg((long)"hello", (long)"^hel+o$") == 1, "off match");
    CHECK(llm_reg((long)"hello", (long)"^hel+o$") == 1, "off second match");
    check_stats(64, "off", 0, 0, 2, 0, "off_bypass");

    // Restore default 64 LRU and check error handling.
    CHECK(llm_regex_cache_configure(64, "lru") == 1, "restore default");
    CHECK(llm_regex_cache_configure(-1, "lru") == 0 && llm_error_code() == 400, "neg cap -> 400");
    CHECK(llm_regex_cache_configure(64, "bogus") == 0 && llm_error_code() == 400, "bad policy -> 400");
    CHECK(llm_reg((long)"abc", (long)"[unclosed") == 0 && llm_error_code() == 400, "bad regex -> 400");
    check_stats(64, "lru", 0, 0, 1, 0, "bad_regex_not_cached");
    // Compile valid regex, verify invalid regex did not poison error on cached hit.
    CHECK(llm_reg((long)"abc", (long)"^abc$") == 1 && llm_error_code() == 0, "miss clears error");
    llm_set_error(418, "teapot");
    CHECK(llm_reg((long)"abc", (long)"^abc$") == 1 && llm_error_code() == 0, "hit clears error");
}

static void* thread_worker(void* arg) {
    int tid = *(int*)arg;
    char pat[32];
    snprintf(pat, sizeof(pat), "^t%d_[0-9]+$", tid);
    char txt[32];
    snprintf(txt, sizeof(txt), "t%d_42", tid);
    for (int r = 0; r < 10; r++) {
        CHECK(llm_reg((long)txt, (long)pat) == 1, "thread %d iter %d", tid, r);
    }
    check_stats(64, "lru", 1, 9, 1, 0, "thread_isolated_stats");
    return NULL;
}

static void test_per_os_thread_isolation(void) {
    CHECK(llm_regex_cache_configure(64, "lru") == 1, "reset before threads");
    pthread_t th[4];
    int ids[4] = {0, 1, 2, 3};
    for (int i = 0; i < 4; i++) {
        CHECK(pthread_create(&th[i], NULL, thread_worker, &ids[i]) == 0, "spawn %d", i);
    }
    for (int i = 0; i < 4; i++) {
        pthread_join(th[i], NULL);
    }
    // Main thread cache remains empty (0 misses/hits/entries) across worker runs.
    check_stats(64, "lru", 0, 0, 0, 0, "main_thread_untouched");
}

int main(void) {
    RUN(test_default_64_lru_eviction);
    RUN(test_fifo_and_off_and_nosub);
    RUN(test_per_os_thread_isolation);
    TEST_EXIT();
}
