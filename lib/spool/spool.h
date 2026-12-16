// spool: C interface for other components (multipart, store).
#ifndef LLM_SPOOL_H
#define LLM_SPOOL_H
#include <stddef.h>

// A new empty spool file, or 0 with the last error set.
long llm_spool_create(void);
int llm_spool_is(long h);
// Appends data. 0 on success; -1 with the last error set (507 when the disk
// is full).
int llm_spool_write(long h, const void* data, size_t len);
int llm_spool_fd(long h);
long llm_spool_size(long h);
const char* llm_spool_path(long h);
// Moves the file to dest (same filesystem). On success the handle no longer
// owns a file and dropping it deletes nothing. -1 with errno on failure
// (EXDEV: copy instead).
int llm_spool_rename_to(long h, const char* dest);
const char* llm_spool_dir(void);
#endif
