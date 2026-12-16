// store: URL-addressed object storage with pluggable backends.
//
//   store open "file:///srv/acme/uploads"     local directory
//   store open "gs://acme-invoices/2026"      GCS bucket + prefix (store_gcs)
//   store open_binding "invoices"             $SERVICE_BINDING_ROOT/invoices/
//
// The core validates keys, computes CRC32C, and dispatches to the backend
// registered for the URL scheme. Backends register at startup through the
// component init mechanism (the file backend is built in).
#define _GNU_SOURCE
#include "common.h"
#include "spool/spool.h"
#include "store.h"
#include <errno.h>
#include <fcntl.h>
#include <sys/stat.h>

#define MAX_BACKENDS 8

static const LlmStoreBackend* g_backends[MAX_BACKENDS];
static int g_nbackends;
static pthread_mutex_t g_lock = PTHREAD_MUTEX_INITIALIZER;
static unsigned int g_type;
static pthread_once_t g_once = PTHREAD_ONCE_INIT;

extern const LlmStoreBackend llm_store_file_backend;

typedef struct {
    const LlmStoreBackend* backend;
    void* ctx;
} LlmStore;

static void store_drop(long obj) {
    LlmStore* s = (LlmStore*)obj;
    if (s->backend && s->ctx) s->backend->close(s->ctx);
    s->ctx = NULL;
}

static void init_once(void) {
    g_type = llm_rt_register_type("store.handle", store_drop);
}

void llm_store_register_backend(const LlmStoreBackend* b) {
    pthread_mutex_lock(&g_lock);
    for (int i = 0; i < g_nbackends; i++) {
        if (strcmp(g_backends[i]->scheme, b->scheme) == 0) {
            g_backends[i] = b;
            pthread_mutex_unlock(&g_lock);
            return;
        }
    }
    if (g_nbackends < MAX_BACKENDS) g_backends[g_nbackends++] = b;
    pthread_mutex_unlock(&g_lock);
}

__attribute__((constructor(210))) static void register_builtin(void) {
    llm_store_register_backend(&llm_store_file_backend);
}

char* llm_store_json_escape(const char* s) {
    size_t n = strlen(s);
    char* out = malloc(n * 6 + 1);
    char* o = out;
    for (const unsigned char* p = (const unsigned char*)s; *p; p++) {
        if (*p == '"' || *p == '\\') {
            *o++ = '\\';
            *o++ = (char)*p;
        } else if (*p < 0x20) {
            o += sprintf(o, "\\u%04x", *p);
        } else {
            *o++ = (char)*p;
        }
    }
    *o = 0;
    return out;
}

// Keys: 1..1024 bytes of UTF-8, '/'-separated, no empty, "." or ".."
// segments, no leading '/', no control characters or backslashes, and no
// segment starting with ".llm-" (reserved by the file backend).
static int key_ok(const char* key, const char* what) {
    if (!key || !*key) {
        llm_set_error(400, "store: %s must not be empty", what);
        return 0;
    }
    size_t n = strlen(key);
    if (n > 1024) {
        llm_set_error(400, "store: %s longer than 1024 bytes", what);
        return 0;
    }
    if (key[0] == '/' || key[n - 1] == '/') {
        llm_set_error(400, "store: %s must not start or end with '/'", what);
        return 0;
    }
    for (const unsigned char* p = (const unsigned char*)key; *p; p++) {
        if (*p < 0x20 || *p == 0x7f || *p == '\\') {
            llm_set_error(400, "store: %s contains a control character or backslash", what);
            return 0;
        }
    }
    const char* seg = key;
    while (seg) {
        const char* end = strchr(seg, '/');
        size_t len = end ? (size_t)(end - seg) : strlen(seg);
        if (len == 0 || (len == 1 && seg[0] == '.') || (len == 2 && seg[0] == '.' && seg[1] == '.')) {
            llm_set_error(400, "store: %s has an empty, '.' or '..' segment", what);
            return 0;
        }
        if (len >= 5 && strncmp(seg, ".llm-", 5) == 0) {
            llm_set_error(400, "store: %s uses the reserved '.llm-' prefix", what);
            return 0;
        }
        seg = end ? end + 1 : NULL;
    }
    return 1;
}

static LlmStore* get_store(long h) {
    pthread_once(&g_once, init_once);
    // A 0 handle from a failed open: keep open's error (the root cause).
    if (h == 0 && llm_error_code()) return NULL;
    if (!llm_rt_is_type(h, g_type) || !((LlmStore*)h)->ctx) {
        llm_set_error(400, "store: not an open store");
        return NULL;
    }
    return (LlmStore*)h;
}

static const char* str_arg(long v) {
    return LLM_MAYBE_PTR(v) && !llm_is_bytes(v) ? (const char*)v : NULL;
}

long store_open(long url_ptr) {
    pthread_once(&g_once, init_once);
    const char* url = str_arg(url_ptr);
    const char* sep = url ? strstr(url, "://") : NULL;
    if (!sep) {
        llm_set_error(400, "store: expected a URL like file:///path or gs://bucket/prefix");
        return 0;
    }
    size_t slen = (size_t)(sep - url);
    const LlmStoreBackend* b = NULL;
    pthread_mutex_lock(&g_lock);
    for (int i = 0; i < g_nbackends; i++) {
        if (strlen(g_backends[i]->scheme) == slen && strncmp(g_backends[i]->scheme, url, slen) == 0) b = g_backends[i];
    }
    pthread_mutex_unlock(&g_lock);
    if (!b) {
        llm_set_error(501, "store: no backend for scheme '%.*s' (gs:// needs I store_gcs ...)", (int)slen, url);
        return 0;
    }
    void* ctx = b->open(sep + 3);
    if (!ctx) return 0;
    LlmStore* s = llm_rt_alloc(sizeof(LlmStore), g_type);
    s->backend = b;
    s->ctx = ctx;
    llm_clear_error();
    return (long)s;
}

static char* binding_file(const char* dir, const char* name) {
    char path[4200];
    snprintf(path, sizeof(path), "%s/%s", dir, name);
    FILE* f = fopen(path, "r");
    if (!f) return NULL;
    char buf[2048];
    size_t n = fread(buf, 1, sizeof(buf) - 1, f);
    fclose(f);
    buf[n] = 0;
    while (n > 0 && (buf[n - 1] == '\n' || buf[n - 1] == '\r' || buf[n - 1] == ' ')) buf[--n] = 0;
    return strdup(buf);
}

// Service Binding (servicebinding.io): <root>/<name>/url, or type=gcs with
// bucket [prefix] [credentials.json], or type=file with path.
long store_open_binding(long name_ptr) {
    const char* name = str_arg(name_ptr);
    if (!name || !*name || strchr(name, '/') || strcmp(name, "..") == 0) {
        llm_set_error(400, "store: bad binding name");
        return 0;
    }
    const char* root = getenv("SERVICE_BINDING_ROOT");
    char dir[4096];
    snprintf(dir, sizeof(dir), "%s/%s", root && *root ? root : "/bindings", name);
    char* url = binding_file(dir, "url");
    if (!url) {
        char* type = binding_file(dir, "type");
        if (type && (strcmp(type, "gcs") == 0 || strcmp(type, "gs") == 0)) {
            char* bucket = binding_file(dir, "bucket");
            char* prefix = binding_file(dir, "prefix");
            char cred[4200];
            snprintf(cred, sizeof(cred), "%s/credentials.json", dir);
            int has_cred = access(cred, R_OK) == 0;
            if (bucket) {
                size_t n = strlen(bucket) + (prefix ? strlen(prefix) : 0) + strlen(cred) + 32;
                url = malloc(n);
                snprintf(url, n, "gs://%s%s%s%s%s", bucket, prefix && *prefix ? "/" : "", prefix ? prefix : "",
                         has_cred ? "?credentials=" : "", has_cred ? cred : "");
            }
            free(bucket);
            free(prefix);
        } else if (type && strcmp(type, "file") == 0) {
            char* path = binding_file(dir, "path");
            if (path) {
                size_t n = strlen(path) + 8;
                url = malloc(n);
                snprintf(url, n, "file://%s", path);
                free(path);
            }
        }
        free(type);
    }
    if (!url) {
        llm_set_error(404, "store: binding '%s' has no url (or type with bucket/path) in %s", name, dir);
        return 0;
    }
    long h = store_open((long)url);
    free(url);
    return h;
}

typedef struct {
    int fd;
    uint32_t crc;
    int err;
} CrcJob;

static long crc_file_job(void* arg) {
    CrcJob* j = arg;
    unsigned char buf[65536];
    uint32_t crc = 0;
    long off = 0;
    for (;;) {
        ssize_t n = pread(j->fd, buf, sizeof(buf), off);
        if (n < 0 && errno == EINTR) continue;
        if (n < 0) {
            j->err = errno;
            return -1;
        }
        if (n == 0) break;
        crc = llm_crc32c(crc, buf, (size_t)n);
        off += n;
    }
    j->crc = crc;
    return 0;
}

static const char* ctype_arg(long v) {
    const char* c = str_arg(v);
    if (!c || !*c) return "application/octet-stream";
    return c;
}

static int ctype_ok(const char* c) {
    for (const unsigned char* p = (const unsigned char*)c; *p; p++) {
        if (*p < 0x20 || *p == 0x7f) {
            llm_set_error(400, "store: content type contains control characters");
            return 0;
        }
    }
    return strlen(c) <= 255;
}

// store put_file st key spool content_type: stores a spool file. The spool
// handle is consumed by the caller's move; the backend may rename it.
long store_put_file(long st, long key_ptr, long spool, long ctype_ptr) {
    LlmStore* s = get_store(st);
    const char* key = str_arg(key_ptr);
    const char* ctype = ctype_arg(ctype_ptr);
    if (!s || !key_ok(key, "key") || !ctype_ok(ctype)) return 0;
    if (!llm_spool_is(spool) || llm_spool_fd(spool) < 0) {
        llm_set_error(400, "store put_file: not a spool handle (or its file was already stored)");
        return 0;
    }
    CrcJob job = {llm_spool_fd(spool), 0, 0};
    if (llm_rt_blocking(crc_file_job, &job) != 0) {
        llm_set_error(500, "store put_file: cannot read spool file: %s", strerror(job.err));
        return 0;
    }
    if (s->backend->put(s->ctx, key, spool, NULL, 0, ctype, job.crc) != 0) return 0;
    llm_clear_error();
    return 1;
}

long store_put_bytes(long st, long key_ptr, long data, long ctype_ptr) {
    LlmStore* s = get_store(st);
    const char* key = str_arg(key_ptr);
    const char* ctype = ctype_arg(ctype_ptr);
    if (!s || !key_ok(key, "key") || !ctype_ok(ctype)) return 0;
    const unsigned char* p;
    size_t len;
    if (!llm_bytes_view(data, &p, &len)) {
        llm_set_error(400, "store put_bytes: data must be a string or Bytes");
        return 0;
    }
    if (s->backend->put(s->ctx, key, 0, p, len, ctype, llm_crc32c(0, p, len)) != 0) return 0;
    llm_clear_error();
    return 1;
}

static long max_download(long max) {
    long cap = 64L << 20;
    const char* v = getenv("LLM_STORE_MAX_DOWNLOAD");
    if (v && atol(v) > 0) cap = atol(v);
    return (max <= 0 || max > cap) ? cap : max;
}

long store_get_bytes(long st, long key_ptr, long max) {
    LlmStore* s = get_store(st);
    const char* key = str_arg(key_ptr);
    if (!s || !key_ok(key, "key")) return 0;
    return s->backend->get(s->ctx, key, 0, -1, max_download(max));
}

long store_get_range(long st, long key_ptr, long offset, long len) {
    LlmStore* s = get_store(st);
    const char* key = str_arg(key_ptr);
    if (!s || !key_ok(key, "key")) return 0;
    if (offset < 0 || len <= 0) {
        llm_set_error(400, "store get_range: offset must be >= 0 and len > 0");
        return 0;
    }
    return s->backend->get(s->ctx, key, offset, len, max_download(len));
}

// Downloads into a new spool file (bounded by LLM_STORE_MAX_DOWNLOAD).
long store_get_file(long st, long key_ptr) {
    long b = store_get_bytes(st, key_ptr, 0);
    if (!b) return 0;
    const unsigned char* p;
    size_t len;
    llm_bytes_view(b, &p, &len);
    long h = llm_spool_create();
    if (h && llm_spool_write(h, p, len) != 0) {
        llm_drop(h);
        h = 0;
    }
    llm_drop(b);
    return h;
}

long store_stat(long st, long key_ptr) {
    LlmStore* s = get_store(st);
    const char* key = str_arg(key_ptr);
    if (!s || !key_ok(key, "key")) return 0;
    return s->backend->stat(s->ctx, key);
}

long store_list(long st, long prefix_ptr, long token_ptr) {
    LlmStore* s = get_store(st);
    if (!s) return 0;
    const char* prefix = str_arg(prefix_ptr);
    const char* token = str_arg(token_ptr);
    if (prefix && *prefix) {
        for (const unsigned char* p = (const unsigned char*)prefix; *p; p++) {
            if (*p < 0x20 || *p == '\\') {
                llm_set_error(400, "store list: bad prefix");
                return 0;
            }
        }
        if (strstr(prefix, "..")) {
            llm_set_error(400, "store list: prefix must not contain '..'");
            return 0;
        }
    }
    long max = 1000;
    const char* v = getenv("LLM_STORE_LIST_PAGE");
    if (v && atol(v) > 0 && atol(v) < 1000) max = atol(v);
    return s->backend->list(s->ctx, prefix ? prefix : "", token ? token : "", max);
}

long store_delete(long st, long key_ptr) {
    LlmStore* s = get_store(st);
    const char* key = str_arg(key_ptr);
    if (!s || !key_ok(key, "key")) return 0;
    if (s->backend->del(s->ctx, key) != 0) return 0;
    llm_clear_error();
    return 1;
}

long store_signed_url(long st, long key_ptr, long method_ptr, long expires_s) {
    LlmStore* s = get_store(st);
    const char* key = str_arg(key_ptr);
    const char* method = str_arg(method_ptr);
    if (!s || !key_ok(key, "key")) return 0;
    if (!method || (strcmp(method, "GET") != 0 && strcmp(method, "PUT") != 0 && strcmp(method, "HEAD") != 0)) {
        llm_set_error(400, "store signed_url: method must be GET, PUT or HEAD");
        return 0;
    }
    if (expires_s <= 0 || expires_s > 604800) {
        llm_set_error(400, "store signed_url: expiry must be 1..604800 seconds");
        return 0;
    }
    if (!s->backend->signed_url) {
        llm_set_error(501, "store: the %s backend cannot sign URLs", s->backend->scheme);
        return 0;
    }
    return s->backend->signed_url(s->ctx, key, method, expires_s);
}
