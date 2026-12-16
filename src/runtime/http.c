#include "common.h"

// Outbound requests (http_get, http_post) live in http_fetch.c.

static int hex_val(char c) {
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return 10 + c - 'a';
    if (c >= 'A' && c <= 'F') return 10 + c - 'A';
    return -1;
}

long http_decode(long s) {
    char* src = (char*)s;
    if (!src) return (long)llm_rt_strdup("");
    size_t len = strlen(src);
    char* dest = llm_rt_alloc(len + 1, RT_TYPE_STRING);
    size_t j = 0;
    for (size_t i = 0; i < len; i++) {
        if (src[i] == '+') {
            dest[j++] = ' ';
        } else if (src[i] == '%' && i + 2 < len) {
            int h1 = hex_val(src[i+1]);
            int h2 = hex_val(src[i+2]);
            if (h1 >= 0 && h2 >= 0) {
                dest[j++] = (char)((h1 << 4) | h2);
                i += 2;
            } else {
                dest[j++] = '%';
            }
        } else {
            dest[j++] = src[i];
        }
    }
    dest[j] = '\0';
    return (long)dest;
}

long llm_http_get_header(long req_ptr, long name_ptr) {
    HttpRequest* req = (HttpRequest*)req_ptr;
    char* name = (char*)name_ptr;
    if (!llm_is_http_request(req_ptr) || !LLM_MAYBE_PTR(name_ptr)) {
        return (long)llm_rt_strdup("");
    }
    for (int i = 0; i < req->header_count; i++) {
        if (strcasecmp(req->headers[i].name, name) == 0) {
            return llm_dup((long)req->headers[i].value);
        }
    }
    return (long)llm_rt_strdup("");
}
