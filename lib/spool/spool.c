// spool: managed upload files in a private local directory.
//
// Directory: LLM_SPOOL_DIR, default $TMPDIR/llm-spool-<uid>. Created 0700;
// an existing directory must be ours and not group/world accessible, or the
// component refuses to use it (another local user could read uploads or
// plant symlinks). Files are "up-<32 hex>" created with
// O_EXCL|O_NOFOLLOW, mode 0600. Dropping a handle deletes its file unless a
// consumer moved it out (llm_spool_rename_to). At first use, files older
// than LLM_SPOOL_MAX_AGE_S (default 3600) left by crashed processes are
// swept.
//
// Writes go straight to the page cache from the calling task; fsync is the
// consumer's call (store does it on the blocking pool).
#define _GNU_SOURCE
#include "common.h"
#include "spool.h"
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <sys/random.h>
#include <sys/stat.h>
#include <time.h>

typedef struct {
    int fd;
    char* path; // NULL once moved out
    long size;
} LlmSpool;

static unsigned int g_type;
static char g_dir[4096];
static int g_dir_ok;
static char g_dir_err[512];
static pthread_once_t g_once = PTHREAD_ONCE_INIT;

static void spool_drop(long obj) {
    LlmSpool* s = (LlmSpool*)obj;
    if (s->fd >= 0) close(s->fd);
    s->fd = -1;
    if (s->path) {
        unlink(s->path);
        free(s->path);
        s->path = NULL;
    }
}

static void sweep(void) {
    long max_age = 3600;
    const char* v = getenv("LLM_SPOOL_MAX_AGE_S");
    if (v && atol(v) > 0) max_age = atol(v);
    DIR* d = opendir(g_dir);
    if (!d) return;
    time_t now = time(NULL);
    struct dirent* e;
    int swept = 0;
    while ((e = readdir(d))) {
        if (strncmp(e->d_name, "up-", 3) != 0) continue;
        struct stat st;
        if (fstatat(dirfd(d), e->d_name, &st, AT_SYMLINK_NOFOLLOW) != 0) continue;
        if (S_ISREG(st.st_mode) && now - st.st_mtime > max_age) {
            if (unlinkat(dirfd(d), e->d_name, 0) == 0) swept++;
        }
    }
    closedir(d);
    if (swept) fprintf(stderr, "spool: removed %d stale upload file(s) from %s\n", swept, g_dir);
}

static void init_once(void) {
    g_type = llm_rt_register_type("spool.file", spool_drop);
    const char* dir = getenv("LLM_SPOOL_DIR");
    if (dir && *dir) {
        snprintf(g_dir, sizeof(g_dir), "%s", dir);
    } else {
        const char* tmp = getenv("TMPDIR");
        snprintf(g_dir, sizeof(g_dir), "%s/llm-spool-%u", tmp && *tmp ? tmp : "/tmp", (unsigned)geteuid());
    }
    if (mkdir(g_dir, 0700) != 0 && errno != EEXIST) {
        snprintf(g_dir_err, sizeof(g_dir_err), "cannot create spool directory %s: %s", g_dir, strerror(errno));
        return;
    }
    struct stat st;
    if (lstat(g_dir, &st) != 0 || !S_ISDIR(st.st_mode)) {
        snprintf(g_dir_err, sizeof(g_dir_err), "spool path %s is not a directory", g_dir);
        return;
    }
    if (st.st_uid != geteuid() || (st.st_mode & 077)) {
        snprintf(g_dir_err, sizeof(g_dir_err), "spool directory %s must be owned by uid %u with mode 0700 (is uid %u, mode %o)",
                 g_dir, (unsigned)geteuid(), (unsigned)st.st_uid, (unsigned)(st.st_mode & 0777));
        return;
    }
    g_dir_ok = 1;
    sweep();
}

const char* llm_spool_dir(void) {
    pthread_once(&g_once, init_once);
    return g_dir;
}

int llm_spool_is(long h) {
    pthread_once(&g_once, init_once);
    return llm_rt_is_type(h, g_type);
}

long llm_spool_create(void) {
    pthread_once(&g_once, init_once);
    if (!g_dir_ok) {
        fprintf(stderr, "spool: %s\n", g_dir_err);
        llm_set_error(500, "%s", g_dir_err);
        return 0;
    }
    unsigned char rnd[16];
    char path[4200];
    int fd = -1;
    for (int attempt = 0; attempt < 4 && fd < 0; attempt++) {
#ifdef __APPLE__
        if (getentropy(rnd, sizeof(rnd)) != 0) {
#else
        if (getrandom(rnd, sizeof(rnd), 0) != sizeof(rnd)) {
#endif
            llm_set_error(500, "spool: no randomness");
            return 0;
        }
        int off = snprintf(path, sizeof(path), "%s/up-", g_dir);
        for (int i = 0; i < 16; i++) off += snprintf(path + off, sizeof(path) - off, "%02x", rnd[i]);
        fd = open(path, O_RDWR | O_CREAT | O_EXCL | O_CLOEXEC | O_NOFOLLOW, 0600);
        if (fd < 0 && errno != EEXIST) break;
    }
    if (fd < 0) {
        llm_set_error(errno == ENOSPC || errno == EDQUOT ? 507 : 500, "spool: cannot create file in %s: %s", g_dir, strerror(errno));
        return 0;
    }
    LlmSpool* s = llm_rt_alloc(sizeof(LlmSpool), g_type);
    s->fd = fd;
    s->path = strdup(path);
    s->size = 0;
    return (long)s;
}

int llm_spool_write(long h, const void* data, size_t len) {
    if (!llm_spool_is(h)) {
        llm_set_error(400, "spool: not a spool handle");
        return -1;
    }
    LlmSpool* s = (LlmSpool*)h;
    if (s->fd < 0 || !s->path) {
        llm_set_error(409, "spool: file was already moved");
        return -1;
    }
    const unsigned char* p = data;
    while (len > 0) {
        ssize_t n = write(s->fd, p, len);
        if (n < 0) {
            if (errno == EINTR) continue;
            llm_set_error(errno == ENOSPC || errno == EDQUOT ? 507 : 500, "spool: write failed: %s", strerror(errno));
            return -1;
        }
        p += n;
        len -= (size_t)n;
        s->size += n;
    }
    return 0;
}

int llm_spool_fd(long h) {
    return llm_spool_is(h) ? ((LlmSpool*)h)->fd : -1;
}

long llm_spool_size(long h) {
    return llm_spool_is(h) ? ((LlmSpool*)h)->size : -1;
}

const char* llm_spool_path(long h) {
    return llm_spool_is(h) ? ((LlmSpool*)h)->path : NULL;
}

int llm_spool_rename_to(long h, const char* dest) {
    if (!llm_spool_is(h) || !((LlmSpool*)h)->path) {
        errno = EINVAL;
        return -1;
    }
    LlmSpool* s = (LlmSpool*)h;
    if (rename(s->path, dest) != 0) return -1;
    free(s->path);
    s->path = NULL;
    return 0;
}

// ------------------------------------------------------------ llmlang API

long spool_create(void) {
    return llm_spool_create();
}

// Streams the whole request body into a new spool file (bounded by the
// server's max body). 0 with the last error set (413, 408, 400) on failure.
long spool_from_body(long req) {
    if (!llm_is_http_request(req)) {
        llm_set_error(400, "spool from_body: not an HTTP request");
        return 0;
    }
    long h = llm_spool_create();
    if (!h) return 0;
    unsigned char buf[65536];
    for (;;) {
        long n = llm_http_req_body_read((HttpRequest*)req, buf, sizeof(buf));
        if (n == 0) break;
        if (n < 0) {
            int code = ((HttpRequest*)req)->body_error;
            llm_set_error(code ? code : 400, code == 413 ? "request body too large" : code == 408 ? "request body timed out" : "malformed request body");
            llm_drop(h);
            return 0;
        }
        if (llm_spool_write(h, buf, (size_t)n) != 0) {
            llm_drop(h);
            return 0;
        }
    }
    return h;
}

long spool_write(long h, long data) {
    const unsigned char* p;
    size_t len;
    if (!llm_bytes_view(data, &p, &len)) {
        llm_set_error(400, "spool write: data must be a string or Bytes");
        return 0;
    }
    return llm_spool_write(h, p, len) == 0 ? (long)len : 0;
}

long spool_size(long h) {
    return llm_spool_size(h);
}

long spool_path(long h) {
    const char* p = llm_spool_path(h);
    return (long)llm_rt_strdup(p ? p : "");
}

// Whole file as Bytes when it is at most max bytes; 0 otherwise.
long spool_contents(long h, long max) {
    if (!llm_spool_is(h)) {
        llm_set_error(400, "spool contents: not a spool handle");
        return 0;
    }
    LlmSpool* s = (LlmSpool*)h;
    if (max <= 0) max = 64L << 20;
    if (s->size > max) {
        llm_set_error(413, "spool contents: file is %ld bytes, limit %ld", s->size, max);
        return 0;
    }
    if (s->fd < 0) {
        llm_set_error(409, "spool: file was already moved");
        return 0;
    }
    LlmBytes* b = llm_bytes_new((size_t)s->size);
    long off = 0;
    while (off < s->size) {
        ssize_t n = pread(s->fd, b->data + off, (size_t)(s->size - off), off);
        if (n <= 0) {
            if (n < 0 && errno == EINTR) continue;
            llm_drop((long)b);
            llm_set_error(500, "spool contents: read failed");
            return 0;
        }
        off += n;
    }
    b->data[s->size] = 0;
    return (long)b;
}
