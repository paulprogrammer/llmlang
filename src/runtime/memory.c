#include "common.h"

// --- core-fd-handles: startup self-check ---------------------------------
// LLM_MAYBE_PTR assumes every heap, stack and data address is >= 2^32. That
// holds for PIE binaries on 64-bit Linux and macOS. If a binary is ever built
// non-PIE (or for a platform that maps low), fail loudly at startup instead
// of misreading file descriptors as pointers later.
__attribute__((constructor)) static void llm_rt_selfcheck(void) {
    static int data_probe;
    int stack_probe;
    void* heap_probe = malloc(16);
    if (!LLM_MAYBE_PTR(heap_probe) || !LLM_MAYBE_PTR(&stack_probe) || !LLM_MAYBE_PTR(&data_probe)) {
        fprintf(stderr, "llmlang runtime: address space below 2^32 detected (heap %p, stack %p, data %p); "
                        "binaries must be linked as PIE on a 64-bit target\n",
                heap_probe, (void*)&stack_probe, (void*)&data_probe);
        abort();
    }
    free(heap_probe);
}

// --- core-component-abi: open type registry -------------------------------
typedef struct {
    const char* name;
    llm_rt_drop_fn drop_fn;
} LlmRtTypeEntry;

static LlmRtTypeEntry g_types[RT_TYPE_MAX];
static unsigned int g_next_type = RT_TYPE_FIRST_DYNAMIC;
static pthread_mutex_t g_types_lock = PTHREAD_MUTEX_INITIALIZER;

unsigned int llm_rt_register_type(const char* name, llm_rt_drop_fn drop_fn) {
    pthread_mutex_lock(&g_types_lock);
    // Re-registering the same name returns the existing id, so a component
    // linked twice (or initialized lazily from several paths) stays stable.
    for (unsigned int t = RT_TYPE_FIRST_DYNAMIC; t < g_next_type; t++) {
        if (g_types[t].name && strcmp(g_types[t].name, name) == 0) {
            pthread_mutex_unlock(&g_types_lock);
            return t;
        }
    }
    if (g_next_type >= RT_TYPE_MAX) {
        pthread_mutex_unlock(&g_types_lock);
        fprintf(stderr, "llmlang runtime: type registry full, cannot register '%s'\n", name);
        abort();
    }
    unsigned int t = g_next_type++;
    g_types[t].name = name;
    g_types[t].drop_fn = drop_fn;
    pthread_mutex_unlock(&g_types_lock);
    return t;
}

const char* llm_rt_type_name(unsigned int type) {
    static const char* builtin[] = {"raw", "string", "json", "socket", "db", "file",
                                    "tls_config", "tls_ctx", "crypto_key", "bytes"};
    if (type < sizeof(builtin) / sizeof(builtin[0])) return builtin[type];
    if (type < RT_TYPE_MAX && g_types[type].name) return g_types[type].name;
    return "unknown";
}

LlmRtHeader* llm_rt_header(long v) {
    if (!LLM_MAYBE_PTR(v)) return NULL;
    LlmRtHeader* header = (LlmRtHeader*)(v - sizeof(LlmRtHeader));
    if (header->magic != LLM_RT_MAGIC) return NULL;
    return header;
}

int llm_rt_is_type(long v, unsigned int type) {
    LlmRtHeader* h = llm_rt_header(v);
    return h && h->type == type;
}

void* llm_rt_alloc(size_t size, LlmRtType type) {
    LlmRtHeader* header = malloc(sizeof(LlmRtHeader) + size);
    if (!header) return NULL;
    header->magic = LLM_RT_MAGIC;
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
    if (!LLM_MAYBE_PTR(s)) return;
    LlmRtHeader* header = (LlmRtHeader*)(s - sizeof(LlmRtHeader));
    if (header->magic == LLM_RT_MAGIC) {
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
            case RT_TYPE_BYTES:
                break;
            default: {
                unsigned int t = header->type;
                if (t >= RT_TYPE_FIRST_DYNAMIC && t < RT_TYPE_MAX && g_types[t].drop_fn) {
                    g_types[t].drop_fn(s);
                }
                break;
            }
        }
        free(header);
    }
}

long llm_dup(long s) {
    if (!LLM_MAYBE_PTR(s)) return s;
    LlmRtHeader* header = (LlmRtHeader*)(s - sizeof(LlmRtHeader));
    if (header->magic == LLM_RT_MAGIC) {
        // relaxed is enough: taking a new reference needs no ordering,
        // only that the increment itself is not lost.
        atomic_fetch_add_explicit(&header->ref_cnt, 1, memory_order_relaxed);
    }
    return s;
}


void llm_drop_soa(long* instance, long field_count) {
    if (!LLM_MAYBE_PTR(instance)) return;
    
    // Free each column (index 1 to field_count)
    for (int i = 0; i < field_count; i++) {
        long col = instance[i + 1];
        if (LLM_MAYBE_PTR(col)) {
            free((void*)col);
        }
    }
    // Free the struct itself
    free(instance);
}
