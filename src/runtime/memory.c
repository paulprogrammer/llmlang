#include "common.h"
#include <stdint.h>

void* llm_rt_alloc(size_t size, LlmRtType type) {
    LlmRtHeader* header = malloc(sizeof(LlmRtHeader) + size);
    if (!header) return NULL;
    header->magic = 0x4C4C4D52;
    header->type = type;
    atomic_init(&header->ref_cnt, 1);
    return (void*)((char*)header + sizeof(LlmRtHeader));
}

char* llm_rt_strdup(const char* s) {
    if (!s) return NULL;
    size_t len = strlen(s);
    char* copy = llm_rt_alloc(len + 1, RT_TYPE_STRING);
    if (copy) {
        strcpy(copy, s);
    }
    return copy;
}

void* llm_alloc(long size) {
    void* ptr = NULL;
    if (posix_memalign(&ptr, 64, (size_t)size) != 0) {
        return NULL;
    }
    return ptr;
}

void llm_drop(long s) {
    if (s <= 1000) return;
    LlmRtHeader* header = (LlmRtHeader*)(s - sizeof(LlmRtHeader));
    if (header->magic == 0x4C4C4D52) {
        // fetch_sub returns the pre-decrement value: only the caller that
        // releases the last reference proceeds to destroy. acq_rel pairs
        // the release of every other drop with the acquire of the final
        // one, so writes made through the object are visible before free.
        if (atomic_fetch_sub_explicit(&header->ref_cnt, 1, memory_order_acq_rel) != 1) return;
        header->magic = 0; // Prevent double drop!
        switch (header->type) {
            case RT_TYPE_JSON: {
                if (llm_drop_json) {
                    llm_drop_json(s);
                }
                break;
            }
            case RT_TYPE_SOCKET: {
                if (llm_drop_socket) {
                    llm_drop_socket(s);
                }
                break;
            }
            case RT_TYPE_FILE: {
                LlmFile* lf = (LlmFile*)s;
                if (lf->fp) {
                    fclose(lf->fp);
                    lf->fp = NULL;
                }
                break;
            }
            case RT_TYPE_TLS_CONFIG: {
                if (llm_drop_tls_config) {
                    llm_drop_tls_config(s);
                }
                break;
            }
            case RT_TYPE_TLS_CTX: {
                if (llm_drop_tls_ctx) {
                    llm_drop_tls_ctx(s);
                }
                break;
            }
            case RT_TYPE_CRYPTO_KEY: {
                if (llm_drop_crypto_key) {
                    llm_drop_crypto_key(s);
                }
                break;
            }
            case RT_TYPE_DB: {
                if (llm_drop_db) {
                    llm_drop_db(s);
                }
                break;
            }
            case RT_TYPE_STRING:
            case RT_TYPE_RAW:
            default:
                break;
        }
        free(header);
    }
}

long llm_dup(long s) {
    if (s <= 1000) return s;
    LlmRtHeader* header = (LlmRtHeader*)(s - sizeof(LlmRtHeader));
    if (header->magic == 0x4C4C4D52) {
        // relaxed is enough: taking a new reference needs no ordering,
        // only that the increment itself is not lost.
        atomic_fetch_add_explicit(&header->ref_cnt, 1, memory_order_relaxed);
    }
    return s;
}


// Adopted-cell registry: instance -> values to drop with it. Buckets keyed
// by instance address; g_adopted_live lets llm_drop_soa skip the lock when
// no instance has adopted anything (programs without database results).
typedef struct Adopted {
    long* instance;
    long* vals;
    long n;
    struct Adopted* next;
} Adopted;
#define ADOPT_BUCKETS 1024
static Adopted* g_adopted[ADOPT_BUCKETS];
static pthread_mutex_t g_adopted_lock = PTHREAD_MUTEX_INITIALIZER;
static atomic_long g_adopted_live;

static size_t adopt_bucket(long* instance) {
    uintptr_t p = (uintptr_t)instance;
    return (size_t)((p >> 4) ^ (p >> 14)) % ADOPT_BUCKETS;
}

void llm_soa_adopt_cells(long* instance, const long* vals, long n) {
    if (!instance || n <= 0) return;
    Adopted* a = malloc(sizeof *a);
    a->instance = instance;
    a->n = n;
    a->vals = malloc((size_t)n * sizeof(long));
    memcpy(a->vals, vals, (size_t)n * sizeof(long));
    size_t b = adopt_bucket(instance);
    pthread_mutex_lock(&g_adopted_lock);
    a->next = g_adopted[b];
    g_adopted[b] = a;
    atomic_fetch_add(&g_adopted_live, 1);
    pthread_mutex_unlock(&g_adopted_lock);
}

static int cmp_long(const void* a, const void* b) {
    long x = *(const long*)a, y = *(const long*)b;
    return (x > y) - (x < y);
}

long llm_soa_adopted_sorted(long* instance, long** out) {
    *out = NULL;
    if (!instance || atomic_load_explicit(&g_adopted_live, memory_order_relaxed) == 0) return 0;
    size_t b = adopt_bucket(instance);
    long n = 0;
    pthread_mutex_lock(&g_adopted_lock);
    for (Adopted* a = g_adopted[b]; a; a = a->next) {
        if (a->instance == instance) {
            n = a->n;
            *out = malloc((size_t)n * sizeof(long));
            memcpy(*out, a->vals, (size_t)n * sizeof(long));
            break;
        }
    }
    pthread_mutex_unlock(&g_adopted_lock);
    if (n > 1) qsort(*out, (size_t)n, sizeof(long), cmp_long);
    return n;
}

static void release_adopted(long* instance) {
    if (atomic_load_explicit(&g_adopted_live, memory_order_relaxed) == 0) return;
    size_t b = adopt_bucket(instance);
    Adopted* found = NULL;
    pthread_mutex_lock(&g_adopted_lock);
    for (Adopted** pp = &g_adopted[b]; *pp; pp = &(*pp)->next) {
        if ((*pp)->instance == instance) {
            found = *pp;
            *pp = found->next;
            atomic_fetch_sub(&g_adopted_live, 1);
            break;
        }
    }
    pthread_mutex_unlock(&g_adopted_lock);
    if (!found) return;
    for (long i = 0; i < found->n; i++) llm_drop(found->vals[i]);
    free(found->vals);
    free(found);
}

void llm_drop_soa(long* instance, long field_count) {
    if (!instance || (long)instance < 1000) return;
    release_adopted(instance);
    
    // Free each column (index 1 to field_count)
    for (int i = 0; i < field_count; i++) {
        long col = instance[i + 1];
        if (col > 1000) {
            free((void*)col);
        }
    }
    // Free the struct itself
    free(instance);
}
