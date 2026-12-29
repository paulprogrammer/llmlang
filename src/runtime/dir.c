#if !defined(__APPLE__)
#ifndef _POSIX_C_SOURCE
#define _POSIX_C_SOURCE 200809L
#endif
#ifndef _DEFAULT_SOURCE
#define _DEFAULT_SOURCE
#endif
#endif
#include "common.h"
#include <dirent.h>
#include <errno.h>
#include <pthread.h>
#include <sys/stat.h>

enum {
    DIR_KIND_UNKNOWN = 0,
    DIR_KIND_FILE = 1,
    DIR_KIND_DIR = 2,
    DIR_KIND_SYMLINK = 3,
    DIR_KIND_OTHER = 4
};

typedef struct {
    int lock_init;
    pthread_mutex_t lock;
    DIR* dir;
    char* base_path;
    size_t base_len;
    int has_entry;
    char* entry_name;
    size_t entry_name_cap;
    size_t entry_name_len;
    char* entry_path;
    size_t entry_path_cap;
    int path_built;
    int entry_kind;
    int stat_loaded; // 0 = unloaded, 1 = loaded, -1 = failed
    struct stat st;
} LlmDir;

static pthread_once_t g_dir_type_once = PTHREAD_ONCE_INIT;
static unsigned int g_dir_type = 0;

static void io_dir_drop(long obj) {
    LlmDir* d = (LlmDir*)obj;
    if (!d) return;
    if (d->dir) {
        closedir(d->dir);
        d->dir = NULL;
    }
    free(d->base_path);
    free(d->entry_name);
    free(d->entry_path);
    if (d->lock_init) {
        pthread_mutex_destroy(&d->lock);
    }
}

static void init_dir_type(void) {
    g_dir_type = llm_rt_register_type("dir", io_dir_drop);
}

static unsigned int dir_type_id(void) {
    pthread_once(&g_dir_type_once, init_dir_type);
    return g_dir_type;
}

static LlmDir* unwrap_dir(long handle, const char* op) {
    if (!handle || !llm_rt_is_type(handle, dir_type_id())) {
        llm_set_error(400, "io %s: invalid directory handle", op);
        return NULL;
    }
    return (LlmDir*)handle;
}

static int ensure_buf_cap(char** buf, size_t* cap, size_t needed) {
    if (needed <= *cap) return 1;
    size_t new_cap = *cap ? *cap * 2 : 128;
    while (new_cap < needed) {
        new_cap *= 2;
    }
    char* tmp = (char*)realloc(*buf, new_cap);
    if (!tmp) return 0;
    *buf = tmp;
    *cap = new_cap;
    return 1;
}

static int ensure_entry_path_locked(LlmDir* d) {
    if (!d->has_entry || !d->entry_name) {
        llm_set_error(400, "io entry: no active directory entry");
        return 0;
    }
    if (d->path_built) return 1;
    int need_slash = (d->base_len > 0 && d->base_path[d->base_len - 1] != '/');
    size_t total = d->base_len + (size_t)need_slash + d->entry_name_len + 1;
    if (!ensure_buf_cap(&d->entry_path, &d->entry_path_cap, total)) {
        llm_set_error(500, "io entry_path: out of memory");
        return 0;
    }
    memcpy(d->entry_path, d->base_path, d->base_len);
    size_t pos = d->base_len;
    if (need_slash) d->entry_path[pos++] = '/';
    memcpy(d->entry_path + pos, d->entry_name, d->entry_name_len);
    d->entry_path[pos + d->entry_name_len] = '\0';
    d->path_built = 1;
    return 1;
}

static int kind_from_mode(mode_t mode) {
    if (S_ISREG(mode)) return DIR_KIND_FILE;
    if (S_ISDIR(mode)) return DIR_KIND_DIR;
    if (S_ISLNK(mode)) return DIR_KIND_SYMLINK;
    return DIR_KIND_OTHER;
}

static int ensure_entry_stat_locked(LlmDir* d) {
    if (!ensure_entry_path_locked(d)) {
        return 0;
    }
    if (d->stat_loaded == 1) return 1;
    if (d->stat_loaded == -1) return 0;
    if (lstat(d->entry_path, &d->st) != 0) {
        int err = errno;
        d->stat_loaded = -1;
        llm_set_error(llm_errno_to_http(err), "io entry lstat '%s': %s", d->entry_path, strerror(err));
        return 0;
    }
    d->stat_loaded = 1;
    if (d->entry_kind == DIR_KIND_UNKNOWN) {
        d->entry_kind = kind_from_mode(d->st.st_mode);
    }
    return 1;
}

static int ensure_entry_kind_locked(LlmDir* d) {
    if (!d->has_entry) {
        llm_set_error(400, "io entry: no active directory entry");
        return DIR_KIND_UNKNOWN;
    }
    if (d->entry_kind != DIR_KIND_UNKNOWN) {
        llm_clear_error();
        return d->entry_kind;
    }
    if (!ensure_entry_stat_locked(d)) {
        return DIR_KIND_UNKNOWN;
    }
    llm_clear_error();
    return d->entry_kind;
}

long io_dir_open(long path_ptr) {
    const char* path = (const char*)path_ptr;
    if (!path || !path[0]) {
        llm_set_error(400, "io dir_open: empty or null path");
        return 0;
    }
    DIR* dir = opendir(path);
    if (!dir) {
        int err = errno;
        llm_set_error(llm_errno_to_http(err), "io dir_open '%s': %s", path, strerror(err));
        return 0;
    }
    LlmDir* d = (LlmDir*)llm_rt_alloc(sizeof(LlmDir), (LlmRtType)dir_type_id());
    if (!d) {
        closedir(dir);
        llm_set_error(500, "io dir_open: allocation failed");
        return 0;
    }
    memset(d, 0, sizeof(*d));
    if (pthread_mutex_init(&d->lock, NULL) != 0) {
        closedir(dir);
        llm_drop((long)d);
        llm_set_error(500, "io dir_open: mutex init failed");
        return 0;
    }
    d->lock_init = 1;
    d->base_path = strdup(path);
    if (!d->base_path) {
        closedir(dir);
        llm_drop((long)d);
        llm_set_error(500, "io dir_open: out of memory");
        return 0;
    }
    d->base_len = strlen(d->base_path);
    d->dir = dir;
    llm_clear_error();
    return (long)d;
}

long io_dir_next(long dir_handle) {
    LlmDir* d = unwrap_dir(dir_handle, "dir_next");
    if (!d) return 0;
    pthread_mutex_lock(&d->lock);
    d->has_entry = 0;
    d->path_built = 0;
    d->stat_loaded = 0;
    d->entry_kind = DIR_KIND_UNKNOWN;

    if (!d->dir) {
        pthread_mutex_unlock(&d->lock);
        llm_set_error(400, "io dir_next: closed directory handle");
        return 0;
    }

    struct dirent* ent = NULL;
    for (;;) {
        errno = 0;
        ent = readdir(d->dir);
        if (!ent) {
            int err = errno;
            pthread_mutex_unlock(&d->lock);
            if (err != 0) {
                llm_set_error(llm_errno_to_http(err), "io dir_next: %s", strerror(err));
            } else {
                llm_clear_error();
            }
            return 0;
        }
        if (strcmp(ent->d_name, ".") == 0 || strcmp(ent->d_name, "..") == 0) {
            continue;
        }
        break;
    }

    size_t nlen = strlen(ent->d_name);
    if (!ensure_buf_cap(&d->entry_name, &d->entry_name_cap, nlen + 1)) {
        pthread_mutex_unlock(&d->lock);
        llm_set_error(500, "io dir_next: out of memory");
        return 0;
    }
    memcpy(d->entry_name, ent->d_name, nlen + 1);
    d->entry_name_len = nlen;
#if defined(_DIRENT_HAVE_D_TYPE) || defined(__APPLE__) || defined(__linux__)
    switch (ent->d_type) {
        case DT_REG:
            d->entry_kind = DIR_KIND_FILE;
            break;
        case DT_DIR:
            d->entry_kind = DIR_KIND_DIR;
            break;
        case DT_LNK:
            d->entry_kind = DIR_KIND_SYMLINK;
            break;
        case DT_UNKNOWN:
            d->entry_kind = DIR_KIND_UNKNOWN;
            break;
        default:
            d->entry_kind = DIR_KIND_OTHER;
            break;
    }
#else
    d->entry_kind = DIR_KIND_UNKNOWN;
#endif
    d->has_entry = 1;
    pthread_mutex_unlock(&d->lock);
    llm_clear_error();
    return 1;
}

long io_dir_close(long dir_handle) {
    LlmDir* d = unwrap_dir(dir_handle, "dir_close");
    if (!d) return 0;
    pthread_mutex_lock(&d->lock);
    if (d->dir) {
        closedir(d->dir);
        d->dir = NULL;
    }
    d->has_entry = 0;
    d->stat_loaded = 0;
    pthread_mutex_unlock(&d->lock);
    llm_clear_error();
    return 0;
}

long io_entry_name(long dir_handle) {
    LlmDir* d = unwrap_dir(dir_handle, "entry_name");
    if (!d) return (long)llm_rt_strdup("");
    pthread_mutex_lock(&d->lock);
    if (!d->has_entry || !d->entry_name) {
        pthread_mutex_unlock(&d->lock);
        llm_set_error(400, "io entry_name: no active directory entry");
        return (long)llm_rt_strdup("");
    }
    char* res = llm_rt_strdup(d->entry_name);
    pthread_mutex_unlock(&d->lock);
    llm_clear_error();
    return (long)res;
}

long io_entry_path(long dir_handle) {
    LlmDir* d = unwrap_dir(dir_handle, "entry_path");
    if (!d) return (long)llm_rt_strdup("");
    pthread_mutex_lock(&d->lock);
    if (!ensure_entry_path_locked(d)) {
        pthread_mutex_unlock(&d->lock);
        return (long)llm_rt_strdup("");
    }
    char* res = llm_rt_strdup(d->entry_path);
    pthread_mutex_unlock(&d->lock);
    llm_clear_error();
    return (long)res;
}

long io_entry_type(long dir_handle) {
    LlmDir* d = unwrap_dir(dir_handle, "entry_type");
    if (!d) return (long)llm_rt_strdup("");
    pthread_mutex_lock(&d->lock);
    int kind = ensure_entry_kind_locked(d);
    pthread_mutex_unlock(&d->lock);
    switch (kind) {
        case DIR_KIND_FILE:
            return (long)llm_rt_strdup("file");
        case DIR_KIND_DIR:
            return (long)llm_rt_strdup("dir");
        case DIR_KIND_SYMLINK:
            return (long)llm_rt_strdup("symlink");
        case DIR_KIND_OTHER:
            return (long)llm_rt_strdup("other");
        default:
            return (long)llm_rt_strdup("");
    }
}

long io_entry_is_dir(long dir_handle) {
    LlmDir* d = unwrap_dir(dir_handle, "entry_is_dir");
    if (!d) return 0;
    pthread_mutex_lock(&d->lock);
    int kind = ensure_entry_kind_locked(d);
    pthread_mutex_unlock(&d->lock);
    return kind == DIR_KIND_DIR ? 1 : 0;
}

long io_entry_is_file(long dir_handle) {
    LlmDir* d = unwrap_dir(dir_handle, "entry_is_file");
    if (!d) return 0;
    pthread_mutex_lock(&d->lock);
    int kind = ensure_entry_kind_locked(d);
    pthread_mutex_unlock(&d->lock);
    return kind == DIR_KIND_FILE ? 1 : 0;
}

long io_entry_is_symlink(long dir_handle) {
    LlmDir* d = unwrap_dir(dir_handle, "entry_is_symlink");
    if (!d) return 0;
    pthread_mutex_lock(&d->lock);
    int kind = ensure_entry_kind_locked(d);
    pthread_mutex_unlock(&d->lock);
    return kind == DIR_KIND_SYMLINK ? 1 : 0;
}

long io_entry_size(long dir_handle) {
    LlmDir* d = unwrap_dir(dir_handle, "entry_size");
    if (!d) return -1;
    pthread_mutex_lock(&d->lock);
    if (!ensure_entry_stat_locked(d)) {
        pthread_mutex_unlock(&d->lock);
        return -1;
    }
    long sz = (long)d->st.st_size;
    pthread_mutex_unlock(&d->lock);
    llm_clear_error();
    return sz;
}

long io_entry_mtime(long dir_handle) {
    LlmDir* d = unwrap_dir(dir_handle, "entry_mtime");
    if (!d) return 0;
    pthread_mutex_lock(&d->lock);
    if (!ensure_entry_stat_locked(d)) {
        pthread_mutex_unlock(&d->lock);
        return 0;
    }
    long tai = (long)LLM_TAI_OFFSET + (long)d->st.st_mtime;
    pthread_mutex_unlock(&d->lock);
    llm_clear_error();
    return tai;
}
