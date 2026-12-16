#ifdef __linux__
#define _GNU_SOURCE // process_vm_readv (llm_rt_probe)
#endif
#include "common.h"
#include <stdint.h>

// --- core-fd-handles: pointer floor and startup self-check -----------------
#include <sys/resource.h>
#ifdef __linux__
#include <sys/uio.h>
#elif defined(__APPLE__)
#include <mach/mach.h>
#include <mach/mach_vm.h>
#endif

// Conservative until the constructor runs: no fd can be >= 2^31.
unsigned long llm_ptr_floor = 1UL << 31;

// Runs before other constructors (drivers register from constructors).
__attribute__((constructor(101))) static void llm_rt_selfcheck(void) {
    unsigned long floor = 1UL << 31;
    struct rlimit rl;
    if (getrlimit(RLIMIT_NOFILE, &rl) == 0 && rl.rlim_max != RLIM_INFINITY && rl.rlim_max < floor) {
        floor = (unsigned long)rl.rlim_max;
    }
    if (floor < 65536) floor = 65536; // below vm.mmap_min_addr nothing is mapped anyway
    static int data_probe;
    int stack_probe;
    void* heap_probe = malloc(16);
    unsigned long lowest = (unsigned long)heap_probe;
    if ((unsigned long)&stack_probe < lowest) lowest = (unsigned long)&stack_probe;
    if ((unsigned long)&data_probe < lowest) lowest = (unsigned long)&data_probe;
    free(heap_probe);
    if (lowest < floor) {
        fprintf(stderr, "llmlang runtime: address %#lx is below the fd limit %#lx; binaries must be "
                        "linked as PIE (llm-clang does this) and RLIMIT_NOFILE must stay below the address space\n",
                lowest, floor);
        abort();
    }
    llm_ptr_floor = floor;
}

// --- core-component-abi: open type registry -------------------------------
typedef struct {
    const char* name;
    llm_rt_drop_fn drop_fn;
} LlmRtTypeEntry;

static LlmRtTypeEntry g_types[RT_TYPE_MAX];
static unsigned int g_next_type = RT_TYPE_FIRST_DYNAMIC;
static pthread_mutex_t g_types_lock = PTHREAD_MUTEX_INITIALIZER;

void llm_rt_set_builtin_drop(unsigned int type, const char* name, llm_rt_drop_fn fn) {
    if (type == 0 || type >= RT_TYPE_FIRST_DYNAMIC) return;
    if (!g_types[type].name) g_types[type].name = strdup(name);
    g_types[type].drop_fn = fn;
}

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
    // Copied: callers (the Rust components) pass temporary strings.
    g_types[t].name = strdup(name);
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

int llm_rt_probe(long v) {
    if (!LLM_MAYBE_PTR(v)) return -1;
    LlmRtHeader h;
#ifdef __linux__
    struct iovec local = {&h, sizeof h};
    struct iovec remote = {(void*)(v - (long)sizeof h), sizeof h};
    if (process_vm_readv(getpid(), &local, 1, &remote, 1, 0) != (ssize_t)sizeof h) return -1;
#elif defined(__APPLE__)
    mach_vm_size_t out_size = 0;
    if (mach_vm_read_overwrite(mach_task_self(),
                               (mach_vm_address_t)(uintptr_t)(v - (long)sizeof h),
                               (mach_vm_size_t)sizeof h,
                               (mach_vm_address_t)(uintptr_t)&h,
                               &out_size) != KERN_SUCCESS || out_size != sizeof h)
        return -1;
#else
    memcpy(&h, (const void*)(v - (long)sizeof h), sizeof h);
#endif
    return h.magic == LLM_RT_MAGIC ? (int)h.type : -1;
}

int llm_rt_is_type(long v, unsigned int type) {
    LlmRtHeader* h = llm_rt_header(v);
    return h && h->type == type;
}

void* llm_rt_alloc(size_t size, LlmRtType type) {
    char* base = malloc(LLM_RT_PREFIX + size);
    if (!base) return NULL;
    LlmRtHeader* header = (LlmRtHeader*)(base + LLM_RT_PREFIX - sizeof(LlmRtHeader));
    header->magic = LLM_RT_MAGIC;
    header->type = type;
    atomic_init(&header->ref_cnt, 1);
    return base + LLM_RT_PREFIX;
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

// Shape (SoA) storage: the descriptor and each column. Zeroed, so a field
// the program never sets reads as 0 (null to jp) instead of leftover heap
// contents. Out of memory is fatal: generated code stores through the
// result without checking it.
void* llm_alloc(long size) {
    void* ptr = NULL;
    if (size < 0 || posix_memalign(&ptr, 64, size ? (size_t)size : 1) != 0) {
        fprintf(stderr, "llmlang: out of memory allocating a shape instance (%ld bytes)\n", size);
        abort();
    }
    memset(ptr, 0, (size_t)size);
    return ptr;
}

void llm_drop(long s) {
    if (!LLM_MAYBE_PTR(s)) return;
    LlmRtHeader* header = (LlmRtHeader*)(s - sizeof(LlmRtHeader));
    if (header->magic == LLM_RT_MAGIC) {
        if (atomic_load_explicit(&header->ref_cnt, memory_order_relaxed) == LLM_RT_IMMORTAL) return;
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
            case RT_TYPE_TLS_CONFIG:
            case RT_TYPE_TLS_CTX:
            case RT_TYPE_CRYPTO_KEY: {
                // Owned by the tls / crypto components (llm_rt_set_builtin_drop).
                unsigned int t = header->type;
                if (g_types[t].drop_fn) g_types[t].drop_fn(s);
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
        free((char*)header + sizeof(LlmRtHeader) - LLM_RT_PREFIX);
    }
}

long llm_dup(long s) {
    if (!LLM_MAYBE_PTR(s)) return s;
    LlmRtHeader* header = (LlmRtHeader*)(s - sizeof(LlmRtHeader));
    if (header->magic == LLM_RT_MAGIC) {
        if (atomic_load_explicit(&header->ref_cnt, memory_order_relaxed) == LLM_RT_IMMORTAL) return s;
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
    size_t b = adopt_bucket(instance);
    pthread_mutex_lock(&g_adopted_lock);
    // One entry per instance: later adoptions (S storing an owned value)
    // append to it, so release and lookup see every value.
    for (Adopted* a = g_adopted[b]; a; a = a->next) {
        if (a->instance == instance) {
            long* grown = realloc(a->vals, (size_t)(a->n + n) * sizeof(long));
            if (grown) {
                memcpy(grown + a->n, vals, (size_t)n * sizeof(long));
                a->vals = grown;
                a->n += n;
            }
            pthread_mutex_unlock(&g_adopted_lock);
            return;
        }
    }
    Adopted* a = malloc(sizeof *a);
    long* copy = malloc((size_t)n * sizeof(long));
    if (!a || !copy) {
        free(a);
        free(copy);
        pthread_mutex_unlock(&g_adopted_lock);
        return;
    }
    memcpy(copy, vals, (size_t)n * sizeof(long));
    a->instance = instance;
    a->n = n;
    a->vals = copy;
    a->next = g_adopted[b];
    g_adopted[b] = a;
    atomic_fetch_add(&g_adopted_live, 1);
    pthread_mutex_unlock(&g_adopted_lock);
}

// S of a runtime pointer into a cell: the instance owns one reference to it
// and drops it with the instance. A value replaced by a later S stays alive
// until then (a binding read from the cell with G may still use it).
void llm_soa_adopt(long instance, long val) {
    llm_soa_adopt_cells((long*)instance, &val, 1);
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
    if (!LLM_MAYBE_PTR(instance)) return;
    release_adopted(instance);
    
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
