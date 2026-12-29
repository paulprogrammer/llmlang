#include "common.h"
#include <errno.h>

long llm_file_open(long path, long mode) {
    const char* path_str = (const char*)path;
    const char* mode_str = (const char*)mode;
    if (!path_str || !mode_str) {
        llm_set_error(400, "file open: null path or mode");
        return 0;
    }

    FILE* fp = fopen(path_str, mode_str);
    if (!fp) {
        int err = errno;
        llm_set_error(llm_errno_to_http(err), "file open '%s': %s", path_str, strerror(err));
        return 0;
    }

    LlmFile* lf = (LlmFile*)llm_rt_alloc(sizeof(LlmFile), RT_TYPE_FILE);
    if (!lf) {
        fclose(fp);
        llm_set_error(500, "file open: allocation failed");
        return 0;
    }
    if (pthread_mutex_init(&lf->lock, NULL) != 0) {
        fclose(fp);
        lf->fp = NULL;
        llm_drop((long)lf);
        llm_set_error(500, "file open: mutex init failed");
        return 0;
    }
    lf->fp = fp;
    llm_clear_error();
    return (long)lf;
}

long file_open(long path, long mode) {
    return llm_file_open(path, mode);
}

long file_close(long handle) {
    if (!handle) {
        llm_set_error(400, "file close: null handle");
        return 0;
    }
    LlmRtHeader* header = llm_rt_header(handle);
    if (!header) {
        llm_set_error(400, "file close: invalid handle");
        return 0;
    }
    if (header->magic == LLM_RT_MAGIC && header->type == RT_TYPE_FILE) {
        if (atomic_load(&header->ref_cnt) == LLM_RT_IMMORTAL) {
            llm_clear_error();
            return 0;
        }
        LlmFile* lf = (LlmFile*)handle;
        pthread_mutex_lock(&lf->lock);
        if (lf->fp) {
            fclose(lf->fp);
            lf->fp = NULL;
        }
        pthread_mutex_unlock(&lf->lock);
        llm_clear_error();
        return 0;
    }
    llm_set_error(400, "file close: invalid handle");
    return 0;
}
