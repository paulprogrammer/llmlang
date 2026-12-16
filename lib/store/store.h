// store: backend interface for object storage components.
#ifndef LLM_STORE_H
#define LLM_STORE_H
#include <stddef.h>
#include <stdint.h>

// Every function sets the per-task last error (llm_set_error) on failure,
// with an HTTP-style code: 400 bad argument, 403 denied, 404 not found,
// 413 too large, 501 unsupported, 502/503 backend failure.
typedef struct LlmStoreBackend {
    const char* scheme; // "file", "gs"
    // location: the URL without "scheme://". Returns a backend context.
    void* (*open)(const char* location);
    void (*close)(void* ctx);
    // Exactly one of spool (a spool handle, 0 if none) or data/len is the
    // content. crc32c is the CRC32C of the content, computed by the core.
    // A backend may move the spool file (llm_spool_rename_to). 0 or -1.
    int (*put)(void* ctx, const char* key, long spool, const unsigned char* data, size_t len,
               const char* content_type, uint32_t crc32c);
    // len < 0: to the end. offset == -1: the last len bytes (the whole
    // object when it is shorter). Fails with 413 when the result would
    // exceed max. generation NULL or "": any version; otherwise the read
    // fails with 412 unless the object is still at that generation.
    // Returns a Bytes value or 0.
    long (*get)(void* ctx, const char* key, long offset, long len, long max, const char* generation);
    // Returns a managed JSON string
    // {"key","size","content_type","crc32c","generation"} (crc32c base64
    // big-endian, the GCS convention; generation an opaque string that
    // changes on every write) or 0.
    long (*stat)(void* ctx, const char* key);
    // Returns a managed JSON string {"items":[{"key","size"}],"next_page_token"}
    // (token "" on the last page) or 0. Keys are relative to the store root.
    long (*list)(void* ctx, const char* prefix, const char* page_token, long max);
    int (*del)(void* ctx, const char* key);
    // Returns a managed string or 0 (501 when the backend cannot sign).
    long (*signed_url)(void* ctx, const char* key, const char* method, long expires_s);
} LlmStoreBackend;

void llm_store_register_backend(const LlmStoreBackend* backend);
uint32_t llm_crc32c(uint32_t crc, const void* data, size_t len);
// base64 of the big-endian CRC (8 chars + NUL).
void llm_crc32c_b64(uint32_t crc, char out[9]);
// JSON string escaping into a malloc'd buffer (quotes not included).
char* llm_store_json_escape(const char* s);
#endif
