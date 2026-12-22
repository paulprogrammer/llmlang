#include "common.h"
#include <ctype.h>
#include <stdint.h>

long llm_len(long s) {
    if (s == 0) return 0;
    return (long)strlen((char*)s);
}

long llm_cat(long l, long r) {
    char* s1 = (char*)l;
    char* s2 = (char*)r;
    size_t len1 = s1 ? strlen(s1) : 0;
    size_t len2 = s2 ? strlen(s2) : 0;
    if (len1 > SIZE_MAX - len2 - 1) return 0;
    char* res = llm_rt_alloc(len1 + len2 + 1, RT_TYPE_STRING);
    if (!res) return 0;
    if (s1) memcpy(res, s1, len1);
    if (s2) memcpy(res + len1, s2, len2);
    res[len1 + len2] = '\0';
    return (long)res;
}

long llm_sub(long s, long start, long len) {
    char* src = (char*)s;
    if (!src) return 0;
    size_t src_len = strlen(src);
    if (start < 0) start = 0;
    if ((size_t)start >= src_len) return (long)llm_rt_strdup("");
    if (len < 0) len = 0;
    if ((size_t)len > src_len - (size_t)start) len = (long)(src_len - (size_t)start);
    char* res = llm_rt_alloc((size_t)len + 1, RT_TYPE_STRING);
    if (!res) return 0;
    if (len > 0) memcpy(res, src + start, (size_t)len);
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

#define LLM_REGEX_CACHE_OFF 0
#define LLM_REGEX_CACHE_LRU 1
#define LLM_REGEX_CACHE_FIFO 2
#define LLM_REGEX_CACHE_DEFAULT_CAP 64
#define LLM_REGEX_CACHE_MAX_CAP 4096

typedef struct LlmRegexEntry {
    char* pattern;
    size_t len;
    uint64_t hash;
    regex_t re;
    struct LlmRegexEntry* prev;
    struct LlmRegexEntry* next;
} LlmRegexEntry;

typedef struct {
    LlmRegexEntry* head; // MRU / newest
    LlmRegexEntry* tail; // LRU / oldest
    size_t count;
    size_t cap;
    int policy;
    unsigned long gen;
    unsigned long long hits;
    unsigned long long misses;
    unsigned long long evictions;
} LlmRegexCache;

static pthread_key_t g_regex_key;
static pthread_once_t g_regex_key_once = PTHREAD_ONCE_INIT;
static _Atomic int g_regex_key_ready = 0;

static _Atomic size_t g_regex_cap = LLM_REGEX_CACHE_DEFAULT_CAP;
static _Atomic int g_regex_policy = LLM_REGEX_CACHE_LRU;
static _Atomic int g_regex_env_loaded = 0;
static _Atomic unsigned long g_regex_gen = 1;

static uint64_t fnv1a_hash(const char* s, size_t len) {
    uint64_t h = 14695981039346656037ULL;
    for (size_t i = 0; i < len; i++) {
        h ^= (unsigned char)s[i];
        h *= 1099511628211ULL;
    }
    return h;
}

static void regex_cache_clear_entries(LlmRegexCache* c) {
    LlmRegexEntry* cur = c->head;
    while (cur) {
        LlmRegexEntry* nxt = cur->next;
        regfree(&cur->re);
        free(cur->pattern);
        free(cur);
        cur = nxt;
    }
    c->head = NULL;
    c->tail = NULL;
    c->count = 0;
}

static void regex_cache_destroy(void* ptr) {
    LlmRegexCache* c = (LlmRegexCache*)ptr;
    if (!c) return;
    regex_cache_clear_entries(c);
    free(c);
}

static void init_regex_key(void) {
    if (pthread_key_create(&g_regex_key, regex_cache_destroy) == 0) {
        atomic_store_explicit(&g_regex_key_ready, 1, memory_order_release);
    }
}

__attribute__((destructor)) static void llm_regex_cache_fini(void) {
    if (!atomic_load_explicit(&g_regex_key_ready, memory_order_acquire)) {
        return;
    }
    LlmRegexCache* c = (LlmRegexCache*)pthread_getspecific(g_regex_key);
    if (c) {
        pthread_setspecific(g_regex_key, NULL);
        regex_cache_destroy(c);
    }
}

static int parse_regex_policy(const char* raw, int* out_policy) {
    if (!raw) return 0;
    char buf[16];
    size_t i = 0;
    while (raw[i] && i + 1 < sizeof(buf)) {
        buf[i] = (char)tolower((unsigned char)raw[i]);
        i++;
    }
    if (raw[i] != '\0') return 0;
    buf[i] = '\0';
    if (strcmp(buf, "lru") == 0) {
        *out_policy = LLM_REGEX_CACHE_LRU;
        return 1;
    }
    if (strcmp(buf, "fifo") == 0) {
        *out_policy = LLM_REGEX_CACHE_FIFO;
        return 1;
    }
    if (strcmp(buf, "off") == 0 || strcmp(buf, "none") == 0 || strcmp(buf, "disabled") == 0) {
        *out_policy = LLM_REGEX_CACHE_OFF;
        return 1;
    }
    return 0;
}

static const char* regex_policy_name(int policy) {
    switch (policy) {
        case LLM_REGEX_CACHE_LRU: return "lru";
        case LLM_REGEX_CACHE_FIFO: return "fifo";
        default: return "off";
    }
}

static void ensure_regex_env_config(void) {
    if (atomic_load_explicit(&g_regex_env_loaded, memory_order_acquire) != 0) {
        return;
    }
    if (atomic_exchange_explicit(&g_regex_env_loaded, 1, memory_order_acq_rel) != 0) {
        return;
    }
    const char* raw_cap = getenv("LLM_REGEX_CACHE_SIZE");
    if (raw_cap && *raw_cap) {
        char* end = NULL;
        long val = strtol(raw_cap, &end, 10);
        if (end != raw_cap && *end == '\0') {
            if (val < 0) val = 0;
            if (val > LLM_REGEX_CACHE_MAX_CAP) val = LLM_REGEX_CACHE_MAX_CAP;
            atomic_store_explicit(&g_regex_cap, (size_t)val, memory_order_release);
        }
    }
    const char* raw_pol = getenv("LLM_REGEX_CACHE_POLICY");
    int pol = LLM_REGEX_CACHE_LRU;
    if (raw_pol && *raw_pol && parse_regex_policy(raw_pol, &pol)) {
        atomic_store_explicit(&g_regex_policy, pol, memory_order_release);
    }
}

static void regex_cache_unlink(LlmRegexCache* c, LlmRegexEntry* e) {
    if (e->prev) e->prev->next = e->next;
    else c->head = e->next;
    if (e->next) e->next->prev = e->prev;
    else c->tail = e->prev;
    e->prev = NULL;
    e->next = NULL;
}

static void regex_cache_push_front(LlmRegexCache* c, LlmRegexEntry* e) {
    e->prev = NULL;
    e->next = c->head;
    if (c->head) c->head->prev = e;
    else c->tail = e;
    c->head = e;
}

static LlmRegexCache* get_thread_regex_cache(void) {
    ensure_regex_env_config();
    pthread_once(&g_regex_key_once, init_regex_key);
    if (!atomic_load_explicit(&g_regex_key_ready, memory_order_acquire)) {
        return NULL;
    }
    LlmRegexCache* c = (LlmRegexCache*)pthread_getspecific(g_regex_key);
    unsigned long cur_gen = atomic_load_explicit(&g_regex_gen, memory_order_acquire);
    size_t cur_cap = atomic_load_explicit(&g_regex_cap, memory_order_acquire);
    int cur_pol = atomic_load_explicit(&g_regex_policy, memory_order_acquire);
    if (!c) {
        c = (LlmRegexCache*)calloc(1, sizeof(LlmRegexCache));
        if (!c) return NULL;
        c->cap = cur_cap;
        c->policy = cur_pol;
        c->gen = cur_gen;
        pthread_setspecific(g_regex_key, c);
        return c;
    }
    if (c->gen != cur_gen) {
        regex_cache_clear_entries(c);
        c->cap = cur_cap;
        c->policy = cur_pol;
        c->gen = cur_gen;
        c->hits = 0;
        c->misses = 0;
        c->evictions = 0;
    }
    return c;
}

long llm_regex_cache_configure(long capacity, const char* policy) {
    int pol = LLM_REGEX_CACHE_LRU;
    if (capacity < 0 || capacity > LLM_REGEX_CACHE_MAX_CAP) {
        llm_set_error(400, "regex cache: capacity %ld out of range (0..%d)", capacity, LLM_REGEX_CACHE_MAX_CAP);
        return 0;
    }
    if (!policy || !parse_regex_policy(policy, &pol)) {
        llm_set_error(400, "regex cache: policy must be \"lru\", \"fifo\", or \"off\"");
        return 0;
    }
    atomic_store_explicit(&g_regex_cap, (size_t)capacity, memory_order_release);
    atomic_store_explicit(&g_regex_policy, pol, memory_order_release);
    atomic_store_explicit(&g_regex_env_loaded, 1, memory_order_release);
    atomic_fetch_add_explicit(&g_regex_gen, 1, memory_order_acq_rel);
    (void)get_thread_regex_cache();
    llm_clear_error();
    return 1;
}

long llm_regex_cache_clear(void) {
    ensure_regex_env_config();
    atomic_fetch_add_explicit(&g_regex_gen, 1, memory_order_acq_rel);
    (void)get_thread_regex_cache();
    llm_clear_error();
    return 1;
}

long llm_regex_cache_stats(void) {
    LlmRegexCache* c = get_thread_regex_cache();
    char buf[256];
    if (!c) {
        snprintf(buf, sizeof(buf),
                 "{\"capacity\":%zu,\"policy\":\"%s\",\"entries\":0,\"hits\":0,\"misses\":0,\"evictions\":0}",
                 atomic_load_explicit(&g_regex_cap, memory_order_acquire),
                 regex_policy_name(atomic_load_explicit(&g_regex_policy, memory_order_acquire)));
    } else {
        snprintf(buf, sizeof(buf),
                 "{\"capacity\":%zu,\"policy\":\"%s\",\"entries\":%zu,\"hits\":%llu,\"misses\":%llu,\"evictions\":%llu}",
                 c->cap, regex_policy_name(c->policy), c->count, c->hits, c->misses, c->evictions);
    }
    llm_clear_error();
    return (long)llm_rt_strdup(buf);
}

long str_regex_cache_config(long capacity, long policy_ptr) {
    return llm_regex_cache_configure(capacity, (const char*)policy_ptr);
}

long str_regex_cache_clear(void) {
    return llm_regex_cache_clear();
}

long str_regex_cache_stats(void) {
    return llm_regex_cache_stats();
}

static size_t regex_max_pattern_len(void) {
    const char* env = getenv("LLM_REGEX_MAX_PATTERN");
    if (!env || !*env) return 4096;
    char* end = NULL;
    long val = strtol(env, &end, 10);
    if (end == env || *end != '\0') return 4096;
    if (val < 64) return 64;
    if (val > 65536) return 65536;
    return (size_t)val;
}

long llm_reg(long s, long r) {
    const char* src = (const char*)s;
    const char* re = (const char*)r;
    if (!src || !re) {
        llm_set_error(400, "regex: null input");
        return 0;
    }
    size_t pat_len = strlen(re);
    if (pat_len > regex_max_pattern_len()) {
        llm_set_error(400, "regex: pattern exceeds maximum length");
        return 0;
    }

    LlmRegexCache* cache = get_thread_regex_cache();
    if (cache && cache->policy != LLM_REGEX_CACHE_OFF && cache->cap > 0) {
        uint64_t h = fnv1a_hash(re, pat_len);
        for (LlmRegexEntry* e = cache->head; e != NULL; e = e->next) {
            if (e->hash == h && e->len == pat_len && memcmp(e->pattern, re, pat_len) == 0) {
                cache->hits++;
                if (cache->policy == LLM_REGEX_CACHE_LRU && e != cache->head) {
                    regex_cache_unlink(cache, e);
                    regex_cache_push_front(cache, e);
                }
                int reti = regexec(&e->re, src, 0, NULL, 0);
                llm_clear_error();
                return reti == 0 ? 1 : 0;
            }
        }

        cache->misses++;
        regex_t compiled;
        int cflags = REG_EXTENDED | REG_NOSUB;
        int reti = regcomp(&compiled, re, cflags);
        if (reti) {
            char errbuf[256];
            regerror(reti, &compiled, errbuf, sizeof(errbuf));
            llm_set_error(400, "regex: %s", errbuf);
            return 0;
        }

        LlmRegexEntry* slot = NULL;
        if (cache->count >= cache->cap && cache->tail) {
            slot = cache->tail;
            regex_cache_unlink(cache, slot);
            regfree(&slot->re);
            free(slot->pattern);
            cache->count--;
            cache->evictions++;
        } else {
            slot = (LlmRegexEntry*)calloc(1, sizeof(LlmRegexEntry));
        }

        char* pat_copy = (char*)malloc(pat_len + 1);
        if (slot && pat_copy) {
            memcpy(pat_copy, re, pat_len + 1);
            slot->pattern = pat_copy;
            slot->len = pat_len;
            slot->hash = h;
            slot->re = compiled;
            regex_cache_push_front(cache, slot);
            cache->count++;

            llm_clear_error();
            int matched = regexec(&slot->re, src, 0, NULL, 0);
            return matched == 0 ? 1 : 0;
        }
        free(pat_copy);
        if (slot) free(slot);
        llm_clear_error();
        int matched = regexec(&compiled, src, 0, NULL, 0);
        regfree(&compiled);
        return matched == 0 ? 1 : 0;
    }

    if (cache) {
        cache->misses++;
    }
    regex_t regex;
    int reti = regcomp(&regex, re, REG_EXTENDED | REG_NOSUB);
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
    if (!buffer) return 0;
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
            if (!res) return 0;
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
