// store file backend: file:///abs/dir
//
// Objects are files under the base directory. Writes are atomic: content
// goes to .llm-tmp/<random>, is fsynced on the blocking pool, then renamed
// over the final path; a spool file on the same filesystem is renamed in
// with no copy. Metadata (content type, size, CRC32C) lives in a sidecar
// tree, .llm-meta/<key>.json. Every path is checked with realpath to stay
// inside the base directory, so a symlink planted in the tree cannot make
// the store read or delete files elsewhere.
#define _GNU_SOURCE
#include "common.h"
#include "spool/spool.h"
#include "store.h"
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <sys/random.h>
#include <sys/stat.h>

typedef struct {
    char base[PATH_MAX]; // realpath of the root, no trailing slash
} FileStore;

static void* fstore_open(const char* location) {
    // location: "/abs/dir" (from file:///abs/dir)
    if (location[0] != '/') {
        llm_set_error(400, "store: file URLs need an absolute path (file:///dir)");
        return NULL;
    }
    char real[PATH_MAX];
    if (!realpath(location, real)) {
        llm_set_error(404, "store: directory %s: %s", location, strerror(errno));
        return NULL;
    }
    struct stat st;
    if (stat(real, &st) != 0 || !S_ISDIR(st.st_mode)) {
        llm_set_error(400, "store: %s is not a directory", location);
        return NULL;
    }
    FileStore* fs = calloc(1, sizeof(FileStore));
    snprintf(fs->base, sizeof(fs->base), "%s", real);
    char sub[PATH_MAX + 16];
    snprintf(sub, sizeof(sub), "%s/.llm-tmp", fs->base);
    mkdir(sub, 0700);
    snprintf(sub, sizeof(sub), "%s/.llm-meta", fs->base);
    mkdir(sub, 0750);
    return fs;
}

static void fstore_close(void* ctx) {
    free(ctx);
}

static int mkdirs_for(const char* path) {
    char tmp[PATH_MAX + 1100];
    snprintf(tmp, sizeof(tmp), "%s", path);
    char* slash = strrchr(tmp, '/');
    if (!slash) return 0;
    *slash = 0;
    for (char* p = tmp + 1; *p; p++) {
        if (*p == '/') {
            *p = 0;
            if (mkdir(tmp, 0750) != 0 && errno != EEXIST) return -1;
            *p = '/';
        }
    }
    if (mkdir(tmp, 0750) != 0 && errno != EEXIST) return -1;
    return 0;
}

// The real path of base/rel must stay under base. For a path that does not
// exist yet, its nearest existing parent is checked.
static int inside(const FileStore* fs, const char* path) {
    char probe[PATH_MAX + 1100];
    snprintf(probe, sizeof(probe), "%s", path);
    char real[PATH_MAX];
    for (;;) {
        if (realpath(probe, real)) break;
        char* slash = strrchr(probe, '/');
        if (!slash || slash == probe) return 0;
        *slash = 0;
    }
    size_t bl = strlen(fs->base);
    return strncmp(real, fs->base, bl) == 0 && (real[bl] == 0 || real[bl] == '/');
}

static void obj_path(const FileStore* fs, const char* key, char* out, size_t n) {
    snprintf(out, n, "%s/%s", fs->base, key);
}

static void meta_path(const FileStore* fs, const char* key, char* out, size_t n) {
    snprintf(out, n, "%s/.llm-meta/%s.json", fs->base, key);
}

static int tmp_path(const FileStore* fs, char* out, size_t n) {
    unsigned char r[12];
#ifdef __APPLE__
    if (getentropy(r, sizeof(r)) != 0) return -1;
#else
    if (getrandom(r, sizeof(r), 0) != sizeof(r)) return -1;
#endif
    int off = snprintf(out, n, "%s/.llm-tmp/", fs->base);
    for (int i = 0; i < 12; i++) off += snprintf(out + off, n - off, "%02x", r[i]);
    return 0;
}

typedef struct {
    int fd;
    const unsigned char* data;
    size_t len;
    int src_fd; // copy source (cross-device spool), -1 if none
    int err;
} WriteJob;

// Runs on the blocking pool: copy/write, then fsync.
static long write_job(void* arg) {
    WriteJob* j = arg;
    if (j->src_fd >= 0) {
        unsigned char buf[65536];
        long off = 0;
        for (;;) {
            ssize_t n = pread(j->src_fd, buf, sizeof(buf), off);
            if (n < 0 && errno == EINTR) continue;
            if (n < 0) {
                j->err = errno;
                return -1;
            }
            if (n == 0) break;
            for (ssize_t w = 0; w < n;) {
                ssize_t k = write(j->fd, buf + w, (size_t)(n - w));
                if (k < 0 && errno == EINTR) continue;
                if (k < 0) {
                    j->err = errno;
                    return -1;
                }
                w += k;
            }
            off += n;
        }
    } else {
        size_t done = 0;
        while (done < j->len) {
            ssize_t k = write(j->fd, j->data + done, j->len - done);
            if (k < 0 && errno == EINTR) continue;
            if (k < 0) {
                j->err = errno;
                return -1;
            }
            done += (size_t)k;
        }
    }
    if (fsync(j->fd) != 0) {
        j->err = errno;
        return -1;
    }
    return 0;
}

static long fsync_job(void* arg) {
    return fsync(*(int*)arg) == 0 ? 0 : -1;
}

static int write_meta(const FileStore* fs, const char* key, const char* ctype, long size, uint32_t crc) {
    char mpath[PATH_MAX + 1100], tpath[PATH_MAX + 64];
    meta_path(fs, key, mpath, sizeof(mpath));
    if (mkdirs_for(mpath) != 0 || tmp_path(fs, tpath, sizeof(tpath)) != 0) return -1;
    char crc_b64[9];
    llm_crc32c_b64(crc, crc_b64);
    char* ek = llm_store_json_escape(key);
    char* ec = llm_store_json_escape(ctype);
    char* json = NULL;
    int n = asprintf(&json, "{\"key\":\"%s\",\"size\":%ld,\"content_type\":\"%s\",\"crc32c\":\"%s\"}", ek, size, ec, crc_b64);
    free(ek);
    free(ec);
    if (n < 0) return -1;
    int fd = open(tpath, O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC, 0640);
    if (fd < 0) {
        free(json);
        return -1;
    }
    WriteJob job = {fd, (unsigned char*)json, (size_t)n, -1, 0};
    long rc = llm_rt_blocking(write_job, &job);
    close(fd);
    free(json);
    if (rc != 0 || rename(tpath, mpath) != 0) {
        unlink(tpath);
        return -1;
    }
    return 0;
}

static int fstore_put(void* ctx, const char* key, long spool, const unsigned char* data, size_t len, const char* ctype,
                    uint32_t crc) {
    FileStore* fs = ctx;
    char path[PATH_MAX + 1100], tpath[PATH_MAX + 64];
    obj_path(fs, key, path, sizeof(path));
    if (!inside(fs, path)) {
        llm_set_error(403, "store: key '%s' resolves outside the store", key);
        return -1;
    }
    if (mkdirs_for(path) != 0) {
        llm_set_error(errno == ENOTDIR ? 409 : 500, "store: cannot create directories for '%s': %s", key,
                      strerror(errno));
        return -1;
    }
    struct stat st;
    if (stat(path, &st) == 0 && S_ISDIR(st.st_mode)) {
        llm_set_error(409, "store: key '%s' names a directory of other objects", key);
        return -1;
    }
    if (tmp_path(fs, tpath, sizeof(tpath)) != 0) {
        llm_set_error(500, "store: no randomness");
        return -1;
    }
    long size;
    if (spool) {
        size = llm_spool_size(spool);
        if (llm_spool_rename_to(spool, tpath) == 0) {
            int fd = open(tpath, O_RDONLY | O_CLOEXEC);
            long rc = fd >= 0 ? llm_rt_blocking(fsync_job, &fd) : -1;
            if (fd >= 0) close(fd);
            if (rc != 0) {
                unlink(tpath);
                llm_set_error(500, "store: fsync failed for '%s'", key);
                return -1;
            }
        } else if (errno == EXDEV) {
            int fd = open(tpath, O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC, 0640);
            WriteJob job = {fd, NULL, 0, llm_spool_fd(spool), 0};
            long rc = fd >= 0 ? llm_rt_blocking(write_job, &job) : -1;
            if (fd >= 0) close(fd);
            if (rc != 0) {
                unlink(tpath);
                llm_set_error(job.err == ENOSPC ? 507 : 500, "store: cannot write '%s': %s", key, strerror(job.err));
                return -1;
            }
        } else {
            llm_set_error(500, "store: cannot move spool file: %s", strerror(errno));
            return -1;
        }
        chmod(tpath, 0640);
    } else {
        size = (long)len;
        int fd = open(tpath, O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC, 0640);
        if (fd < 0) {
            llm_set_error(500, "store: cannot create temp file: %s", strerror(errno));
            return -1;
        }
        WriteJob job = {fd, data, len, -1, 0};
        long rc = llm_rt_blocking(write_job, &job);
        close(fd);
        if (rc != 0) {
            unlink(tpath);
            llm_set_error(job.err == ENOSPC ? 507 : 500, "store: cannot write '%s': %s", key, strerror(job.err));
            return -1;
        }
    }
    if (rename(tpath, path) != 0) {
        int e = errno;
        unlink(tpath);
        llm_set_error(500, "store: cannot commit '%s': %s", key, strerror(e));
        return -1;
    }
    if (write_meta(fs, key, ctype, size, crc) != 0) {
        llm_set_error(500, "store: stored '%s' but could not write its metadata", key);
        return -1;
    }
    return 0;
}

// Generation of a stored file. Writes are temp file + rename, so every write
// yields a new inode and mtime; size guards against inode reuse within one
// mtime tick.
static void generation_of(const struct stat* st, char out[96]) {
#ifdef __APPLE__
    snprintf(out, 96, "%llu.%lld%09ld.%lld", (unsigned long long)st->st_ino, (long long)st->st_mtimespec.tv_sec,
             (long)st->st_mtimespec.tv_nsec, (long long)st->st_size);
#else
    snprintf(out, 96, "%llu.%lld%09ld.%lld", (unsigned long long)st->st_ino, (long long)st->st_mtim.tv_sec,
             (long)st->st_mtim.tv_nsec, (long long)st->st_size);
#endif
}

static long fstore_get(void* ctx, const char* key, long offset, long len, long max, const char* generation) {
    FileStore* fs = ctx;
    char path[PATH_MAX + 1100];
    obj_path(fs, key, path, sizeof(path));
    if (!inside(fs, path)) {
        llm_set_error(403, "store: key '%s' resolves outside the store", key);
        return 0;
    }
    int fd = open(path, O_RDONLY | O_CLOEXEC | O_NOFOLLOW);
    struct stat st;
    if (fd < 0 || fstat(fd, &st) != 0 || !S_ISREG(st.st_mode)) {
        if (fd >= 0) close(fd);
        llm_set_error(404, "store: no object '%s'", key);
        return 0;
    }
    // The generation is taken from the open descriptor, and the reads below
    // use the same descriptor: a concurrent replace (rename) cannot mix two
    // versions into one result.
    if (generation && *generation) {
        char gen[96];
        generation_of(&st, gen);
        if (strcmp(gen, generation) != 0) {
            close(fd);
            llm_set_error(412, "store: object '%s' changed (generation %s, expected %s)", key, gen, generation);
            return 0;
        }
    }
    if (offset == -1) {
        // Suffix: the last len bytes.
        offset = len >= st.st_size ? 0 : st.st_size - len;
        len = st.st_size - offset;
    }
    if (offset > st.st_size) offset = st.st_size;
    long want = len < 0 ? st.st_size - offset : len;
    if (offset + want > st.st_size) want = st.st_size - offset;
    if (want > max) {
        close(fd);
        llm_set_error(413, "store: object '%s' is %ld bytes, limit %ld", key, want, max);
        return 0;
    }
    LlmBytes* b = llm_bytes_new((size_t)want);
    long got = 0;
    while (got < want) {
        ssize_t n = pread(fd, b->data + got, (size_t)(want - got), offset + got);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) break;
        got += n;
    }
    close(fd);
    b->len = (size_t)got;
    b->data[got] = 0;
    return (long)b;
}

static long fstore_stat(void* ctx, const char* key) {
    FileStore* fs = ctx;
    char path[PATH_MAX + 1100], mpath[PATH_MAX + 1100];
    obj_path(fs, key, path, sizeof(path));
    struct stat st;
    if (!inside(fs, path) || lstat(path, &st) != 0 || !S_ISREG(st.st_mode)) {
        llm_set_error(404, "store: no object '%s'", key);
        return 0;
    }
    char gen[96];
    generation_of(&st, gen);
    meta_path(fs, key, mpath, sizeof(mpath));
    FILE* f = fopen(mpath, "r");
    if (f) {
        char buf[8192];
        size_t n = fread(buf, 1, sizeof(buf) - 1, f);
        fclose(f);
        buf[n] = 0;
        if (n > 1 && buf[0] == '{') {
            char* json = NULL;
            asprintf(&json, "{\"generation\":\"%s\",%s", gen, buf + 1);
            long out = (long)llm_rt_strdup(json);
            free(json);
            return out;
        }
    }
    // An object placed by hand, without metadata.
    char* ek = llm_store_json_escape(key);
    char* json = NULL;
    asprintf(&json,
             "{\"generation\":\"%s\",\"key\":\"%s\",\"size\":%ld,\"content_type\":\"application/octet-stream\",\"crc32c\":\"\"}",
             gen, ek, (long)st.st_size);
    free(ek);
    long out = (long)llm_rt_strdup(json);
    free(json);
    return out;
}

typedef struct {
    char** keys;
    long* sizes;
    size_t n, cap;
} KeyList;

static void walk(const char* base, const char* rel, KeyList* out) {
    char dir[PATH_MAX + 1100];
    snprintf(dir, sizeof(dir), "%s%s%s", base, *rel ? "/" : "", rel);
    DIR* d = opendir(dir);
    if (!d) return;
    struct dirent* e;
    while ((e = readdir(d))) {
        if (strcmp(e->d_name, ".") == 0 || strcmp(e->d_name, "..") == 0) continue;
        if (!*rel && strncmp(e->d_name, ".llm-", 5) == 0) continue;
        char child[PATH_MAX + 1100];
        snprintf(child, sizeof(child), "%s%s%s", rel, *rel ? "/" : "", e->d_name);
        struct stat st;
        if (fstatat(dirfd(d), e->d_name, &st, AT_SYMLINK_NOFOLLOW) != 0) continue;
        if (S_ISDIR(st.st_mode)) {
            walk(base, child, out);
        } else if (S_ISREG(st.st_mode)) {
            if (out->n == out->cap) {
                out->cap = out->cap ? out->cap * 2 : 64;
                out->keys = realloc(out->keys, out->cap * sizeof(char*));
                out->sizes = realloc(out->sizes, out->cap * sizeof(long));
            }
            out->keys[out->n] = strdup(child);
            out->sizes[out->n] = (long)st.st_size;
            out->n++;
        }
    }
    closedir(d);
}

#ifdef __APPLE__
static int cmp_idx(void* keys, const void* a, const void* b) {
#else
static int cmp_idx(const void* a, const void* b, void* keys) {
#endif
    char** k = keys;
    return strcmp(k[*(const size_t*)a], k[*(const size_t*)b]);
}

static long fstore_list(void* ctx, const char* prefix, const char* token, long max) {
    FileStore* fs = ctx;
    KeyList kl = {0};
    walk(fs->base, "", &kl);
    size_t* idx = malloc((kl.n ? kl.n : 1) * sizeof(size_t));
    for (size_t i = 0; i < kl.n; i++) idx[i] = i;
#ifdef __APPLE__
    qsort_r(idx, kl.n, sizeof(size_t), kl.keys, cmp_idx);
#else
    qsort_r(idx, kl.n, sizeof(size_t), cmp_idx, kl.keys);
#endif
    size_t cap = 256, len = 0;
    char* json = malloc(cap);
    len += (size_t)snprintf(json, cap, "{\"items\":[");
    long count = 0;
    const char* last = NULL;
    int more = 0;
    size_t plen = strlen(prefix);
    for (size_t i = 0; i < kl.n; i++) {
        const char* k = kl.keys[idx[i]];
        if (strncmp(k, prefix, plen) != 0) continue;
        if (*token && strcmp(k, token) <= 0) continue;
        if (count == max) {
            more = 1;
            break;
        }
        char* ek = llm_store_json_escape(k);
        size_t need = strlen(ek) + 64;
        if (len + need >= cap) {
            while (len + need >= cap) cap *= 2;
            json = realloc(json, cap);
        }
        len += (size_t)snprintf(json + len, cap - len, "%s{\"key\":\"%s\",\"size\":%ld}", count ? "," : "", ek, kl.sizes[idx[i]]);
        free(ek);
        last = k;
        count++;
    }
    char* et = more && last ? llm_store_json_escape(last) : strdup("");
    size_t need = strlen(et) + 32;
    if (len + need >= cap) json = realloc(json, cap = len + need + 1);
    snprintf(json + len, cap - len, "],\"next_page_token\":\"%s\"}", et);
    free(et);
    long out = (long)llm_rt_strdup(json);
    free(json);
    for (size_t i = 0; i < kl.n; i++) free(kl.keys[i]);
    free(kl.keys);
    free(kl.sizes);
    free(idx);
    return out;
}

static int fstore_del(void* ctx, const char* key) {
    FileStore* fs = ctx;
    char path[PATH_MAX + 1100], mpath[PATH_MAX + 1100];
    obj_path(fs, key, path, sizeof(path));
    struct stat st;
    if (!inside(fs, path) || lstat(path, &st) != 0 || !S_ISREG(st.st_mode)) {
        llm_set_error(404, "store: no object '%s'", key);
        return -1;
    }
    if (unlink(path) != 0) {
        llm_set_error(500, "store: cannot delete '%s': %s", key, strerror(errno));
        return -1;
    }
    meta_path(fs, key, mpath, sizeof(mpath));
    unlink(mpath);
    return 0;
}

const LlmStoreBackend llm_store_file_backend = {
    .scheme = "file",
    .open = fstore_open,
    .close = fstore_close,
    .put = fstore_put,
    .get = fstore_get,
    .stat = fstore_stat,
    .list = fstore_list,
    .del = fstore_del,
    .signed_url = NULL,
};
