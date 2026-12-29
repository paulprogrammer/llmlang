#if !defined(__APPLE__) && !defined(_POSIX_C_SOURCE)
#define _POSIX_C_SOURCE 200809L
#endif
#include "common.h"
#include <errno.h>
#include <sys/stat.h>

long io_mkdir(long path_ptr) {
    const char* path = (const char*)path_ptr;
    if (!path || !path[0]) {
        llm_set_error(400, "io mkdir: empty or null path");
        return 0;
    }
    if (mkdir(path, 0755) != 0) {
        int err = errno;
        llm_set_error(llm_errno_to_http(err), "io mkdir '%s': %s", path, strerror(err));
        return 0;
    }
    llm_clear_error();
    return 1;
}

long io_mkdir_all(long path_ptr) {
    const char* path = (const char*)path_ptr;
    if (!path || !path[0]) {
        llm_set_error(400, "io mkdir_all: empty or null path");
        return 0;
    }
    char* buf = strdup(path);
    if (!buf) {
        llm_set_error(500, "io mkdir_all: out of memory");
        return 0;
    }
    size_t len = strlen(buf);
    while (len > 1 && buf[len - 1] == '/') {
        buf[--len] = '\0';
    }
    for (char* p = buf + 1; *p; p++) {
        if (*p == '/') {
            *p = '\0';
            if (mkdir(buf, 0755) != 0) {
                int err = errno;
                if (err == EEXIST) {
                    struct stat st;
                    if (stat(buf, &st) != 0 || !S_ISDIR(st.st_mode)) {
                        free(buf);
                        llm_set_error(409, "io mkdir_all '%s': path component is not a directory", path);
                        return 0;
                    }
                } else {
                    free(buf);
                    llm_set_error(llm_errno_to_http(err), "io mkdir_all '%s': %s", path, strerror(err));
                    return 0;
                }
            }
            *p = '/';
        }
    }
    if (mkdir(buf, 0755) != 0) {
        int err = errno;
        if (err == EEXIST) {
            struct stat st;
            if (stat(buf, &st) != 0 || !S_ISDIR(st.st_mode)) {
                free(buf);
                llm_set_error(409, "io mkdir_all '%s': path exists and is not a directory", path);
                return 0;
            }
        } else {
            free(buf);
            llm_set_error(llm_errno_to_http(err), "io mkdir_all '%s': %s", path, strerror(err));
            return 0;
        }
    }
    free(buf);
    llm_clear_error();
    return 1;
}

long io_rmdir(long path_ptr) {
    const char* path = (const char*)path_ptr;
    if (!path || !path[0]) {
        llm_set_error(400, "io rmdir: empty or null path");
        return 0;
    }
    if (rmdir(path) != 0) {
        int err = errno;
        llm_set_error(llm_errno_to_http(err), "io rmdir '%s': %s", path, strerror(err));
        return 0;
    }
    llm_clear_error();
    return 1;
}

long io_remove(long path_ptr) {
    const char* path = (const char*)path_ptr;
    if (!path || !path[0]) {
        llm_set_error(400, "io remove: empty or null path");
        return 0;
    }
    if (unlink(path) != 0) {
        int err = errno;
        llm_set_error(llm_errno_to_http(err), "io remove '%s': %s", path, strerror(err));
        return 0;
    }
    llm_clear_error();
    return 1;
}

long io_rename(long old_ptr, long new_ptr) {
    const char* old_p = (const char*)old_ptr;
    const char* new_p = (const char*)new_ptr;
    if (!old_p || !old_p[0] || !new_p || !new_p[0]) {
        llm_set_error(400, "io rename: empty or null path");
        return 0;
    }
    if (rename(old_p, new_p) != 0) {
        int err = errno;
        llm_set_error(llm_errno_to_http(err), "io rename '%s' -> '%s': %s", old_p, new_p, strerror(err));
        return 0;
    }
    llm_clear_error();
    return 1;
}

long io_exists(long path_ptr) {
    const char* path = (const char*)path_ptr;
    if (!path || !path[0]) {
        llm_clear_error();
        return 0;
    }
    struct stat st;
    llm_clear_error();
    return lstat(path, &st) == 0 ? 1 : 0;
}

long io_is_dir(long path_ptr) {
    const char* path = (const char*)path_ptr;
    if (!path || !path[0]) {
        llm_clear_error();
        return 0;
    }
    struct stat st;
    llm_clear_error();
    return (stat(path, &st) == 0 && S_ISDIR(st.st_mode)) ? 1 : 0;
}

long io_is_file(long path_ptr) {
    const char* path = (const char*)path_ptr;
    if (!path || !path[0]) {
        llm_clear_error();
        return 0;
    }
    struct stat st;
    llm_clear_error();
    return (stat(path, &st) == 0 && S_ISREG(st.st_mode)) ? 1 : 0;
}

long io_is_symlink(long path_ptr) {
    const char* path = (const char*)path_ptr;
    if (!path || !path[0]) {
        llm_clear_error();
        return 0;
    }
    struct stat st;
    llm_clear_error();
    return (lstat(path, &st) == 0 && S_ISLNK(st.st_mode)) ? 1 : 0;
}

long io_file_size(long path_ptr) {
    const char* path = (const char*)path_ptr;
    if (!path || !path[0]) {
        llm_set_error(400, "io file_size: empty or null path");
        return -1;
    }
    struct stat st;
    if (stat(path, &st) != 0) {
        int err = errno;
        llm_set_error(llm_errno_to_http(err), "io file_size '%s': %s", path, strerror(err));
        return -1;
    }
    llm_clear_error();
    return (long)st.st_size;
}

long io_file_mtime(long path_ptr) {
    const char* path = (const char*)path_ptr;
    if (!path || !path[0]) {
        llm_set_error(400, "io file_mtime: empty or null path");
        return 0;
    }
    struct stat st;
    if (stat(path, &st) != 0) {
        int err = errno;
        llm_set_error(llm_errno_to_http(err), "io file_mtime '%s': %s", path, strerror(err));
        return 0;
    }
    llm_clear_error();
    return (long)LLM_TAI_OFFSET + (long)st.st_mtime;
}

long io_cwd(void) {
    char stack_buf[1024];
    if (getcwd(stack_buf, sizeof(stack_buf)) != NULL) {
        llm_clear_error();
        return (long)llm_rt_strdup(stack_buf);
    }
    if (errno != ERANGE) {
        int err = errno;
        llm_set_error(llm_errno_to_http(err), "io cwd: %s", strerror(err));
        return (long)llm_rt_strdup("");
    }
    size_t cap = 2048;
    while (cap <= 65536) {
        char* buf = (char*)malloc(cap);
        if (!buf) {
            llm_set_error(500, "io cwd: out of memory");
            return (long)llm_rt_strdup("");
        }
        if (getcwd(buf, cap) != NULL) {
            char* res = llm_rt_strdup(buf);
            free(buf);
            llm_clear_error();
            return (long)res;
        }
        int err = errno;
        free(buf);
        if (err == ERANGE) {
            cap *= 2;
            continue;
        }
        llm_set_error(llm_errno_to_http(err), "io cwd: %s", strerror(err));
        return (long)llm_rt_strdup("");
    }
    llm_set_error(500, "io cwd: path exceeds maximum length");
    return (long)llm_rt_strdup("");
}

long io_chdir(long path_ptr) {
    const char* path = (const char*)path_ptr;
    if (!path || !path[0]) {
        llm_set_error(400, "io chdir: empty or null path");
        return 0;
    }
    if (chdir(path) != 0) {
        int err = errno;
        llm_set_error(llm_errno_to_http(err), "io chdir '%s': %s", path, strerror(err));
        return 0;
    }
    llm_clear_error();
    return 1;
}
