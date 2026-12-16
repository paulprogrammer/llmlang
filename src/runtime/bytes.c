// core-bytes: length-prefixed, binary-safe buffers.
//
// Strings in llmlang are NUL-terminated, so they cannot carry signatures,
// DER keys, file uploads or bytea columns. Bytes values carry an explicit
// length and are always followed by one NUL so text payloads can still be
// handed to C string APIs without a copy.
#include "common.h"
#include <errno.h>
#include <fcntl.h>
#include <sys/stat.h>

LlmBytes* llm_bytes_new(size_t len) {
    LlmBytes* b = llm_rt_alloc(sizeof(LlmBytes) + len + 1, RT_TYPE_BYTES);
    if (!b) return NULL;
    b->len = len;
    b->data[len] = 0;
    return b;
}

LlmBytes* llm_bytes_from(const void* data, size_t len) {
    LlmBytes* b = llm_bytes_new(len);
    if (!b) return NULL;
    if (len) memcpy(b->data, data, len);
    return b;
}

int llm_is_bytes(long v) {
    return llm_rt_is_type(v, RT_TYPE_BYTES);
}

// Accepts either a Bytes value or a string (managed or literal) and exposes
// it as a (pointer, length) pair. Returns 0 when v is neither.
int llm_bytes_view(long v, const unsigned char** data, size_t* len) {
    if (!LLM_MAYBE_PTR(v)) return 0;
    if (llm_is_bytes(v)) {
        LlmBytes* b = (LlmBytes*)v;
        *data = b->data;
        *len = b->len;
        return 1;
    }
    *data = (const unsigned char*)v;
    *len = strlen((const char*)v);
    return 1;
}

// --- base64 / base64url -------------------------------------------------

static const char B64_STD[] = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
static const char B64_URL[] = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

char* llm_b64_encode(const unsigned char* in, size_t len, int url) {
    const char* tbl = url ? B64_URL : B64_STD;
    size_t out_len = url ? (len * 4 + 2) / 3 : ((len + 2) / 3) * 4;
    char* out = llm_rt_alloc(out_len + 1, RT_TYPE_STRING);
    if (!out) return NULL;
    size_t o = 0, i = 0;
    while (i + 2 < len) {
        unsigned v = (in[i] << 16) | (in[i + 1] << 8) | in[i + 2];
        out[o++] = tbl[(v >> 18) & 63];
        out[o++] = tbl[(v >> 12) & 63];
        out[o++] = tbl[(v >> 6) & 63];
        out[o++] = tbl[v & 63];
        i += 3;
    }
    size_t rem = len - i;
    if (rem == 1) {
        unsigned v = in[i] << 16;
        out[o++] = tbl[(v >> 18) & 63];
        out[o++] = tbl[(v >> 12) & 63];
        if (!url) { out[o++] = '='; out[o++] = '='; }
    } else if (rem == 2) {
        unsigned v = (in[i] << 16) | (in[i + 1] << 8);
        out[o++] = tbl[(v >> 18) & 63];
        out[o++] = tbl[(v >> 12) & 63];
        out[o++] = tbl[(v >> 6) & 63];
        if (!url) out[o++] = '=';
    }
    out[o] = 0;
    return out;
}

static int b64_val(unsigned char c, int url) {
    if (c >= 'A' && c <= 'Z') return c - 'A';
    if (c >= 'a' && c <= 'z') return c - 'a' + 26;
    if (c >= '0' && c <= '9') return c - '0' + 52;
    if (url) {
        if (c == '-') return 62;
        if (c == '_') return 63;
    } else {
        if (c == '+') return 62;
        if (c == '/') return 63;
    }
    return -1;
}

// Strict decoder: rejects characters outside the alphabet, impossible
// lengths and non-canonical trailing bits. Padding is optional for both
// alphabets but must be well formed when present. Returns NULL on error.
LlmBytes* llm_b64_decode(const char* in, size_t len, int url) {
    while (len > 0 && in[len - 1] == '=') len--;
    if (len % 4 == 1) return NULL;
    size_t out_len = (len * 3) / 4;
    LlmBytes* b = llm_bytes_new(out_len);
    if (!b) return NULL;
    size_t o = 0;
    unsigned acc = 0;
    int bits = 0;
    for (size_t i = 0; i < len; i++) {
        int v = b64_val((unsigned char)in[i], url);
        if (v < 0) {
            llm_drop((long)b);
            return NULL;
        }
        acc = (acc << 6) | (unsigned)v;
        bits += 6;
        if (bits >= 8) {
            bits -= 8;
            b->data[o++] = (unsigned char)((acc >> bits) & 0xFF);
        }
    }
    // Leftover bits must be zero for a canonical encoding.
    if (bits > 0 && (acc & ((1u << bits) - 1)) != 0) {
        llm_drop((long)b);
        return NULL;
    }
    b->len = o;
    b->data[o] = 0;
    return b;
}

// --- llmlang-facing API (module `bytes`) ---------------------------------

long bytes_from_str(long s) {
    if (!LLM_MAYBE_PTR(s)) return (long)llm_bytes_new(0);
    if (llm_is_bytes(s)) {
        LlmBytes* src = (LlmBytes*)s;
        return (long)llm_bytes_from(src->data, src->len);
    }
    return (long)llm_bytes_from((const char*)s, strlen((const char*)s));
}

long bytes_to_str(long b) {
    if (!llm_is_bytes(b)) return 0;
    LlmBytes* v = (LlmBytes*)b;
    if (memchr(v->data, 0, v->len)) return 0; // embedded NUL: not representable
    char* out = llm_rt_alloc(v->len + 1, RT_TYPE_STRING);
    memcpy(out, v->data, v->len);
    out[v->len] = 0;
    return (long)out;
}

long bytes_len(long b) {
    const unsigned char* d;
    size_t n;
    if (!llm_bytes_view(b, &d, &n)) return 0;
    return (long)n;
}

long bytes_at(long b, long idx) {
    if (!llm_is_bytes(b)) return -1;
    LlmBytes* v = (LlmBytes*)b;
    if (idx < 0 || (size_t)idx >= v->len) return -1;
    return v->data[idx];
}

long bytes_slice(long b, long off, long len) {
    if (!llm_is_bytes(b)) return 0;
    LlmBytes* v = (LlmBytes*)b;
    if (off < 0 || len < 0 || (size_t)off > v->len || (size_t)len > v->len - (size_t)off) return 0;
    return (long)llm_bytes_from(v->data + off, (size_t)len);
}

long bytes_concat(long a, long b) {
    const unsigned char *da, *db;
    size_t na, nb;
    if (!llm_bytes_view(a, &da, &na) || !llm_bytes_view(b, &db, &nb)) return 0;
    LlmBytes* out = llm_bytes_new(na + nb);
    if (!out) return 0;
    memcpy(out->data, da, na);
    memcpy(out->data + na, db, nb);
    return (long)out;
}

// bytes find hay needle / rfind hay needle: offset of the first (last)
// occurrence of needle (a string or Bytes) in hay, or -1. Works on binary
// data with embedded NULs, unlike sf on a converted string.
long bytes_find(long hay, long needle) {
    const unsigned char *h, *n;
    size_t hn, nn;
    if (!llm_bytes_view(hay, &h, &hn) || !llm_bytes_view(needle, &n, &nn)) return -1;
    if (nn == 0) return 0;
    if (nn > hn) return -1;
    const unsigned char* p = memmem(h, hn, n, nn);
    return p ? (long)(p - h) : -1;
}

long bytes_rfind(long hay, long needle) {
    const unsigned char *h, *n;
    size_t hn, nn;
    if (!llm_bytes_view(hay, &h, &hn) || !llm_bytes_view(needle, &n, &nn)) return -1;
    if (nn > hn) return -1;
    if (nn == 0) return (long)hn;
    for (size_t i = hn - nn + 1; i-- > 0;)
        if (h[i] == n[0] && memcmp(h + i, n, nn) == 0) return (long)i;
    return -1;
}

// Constant-time comparison: safe for MACs and tokens.
long bytes_eq(long a, long b) {
    const unsigned char *da, *db;
    size_t na, nb;
    if (!llm_bytes_view(a, &da, &na) || !llm_bytes_view(b, &db, &nb)) return 0;
    if (na != nb) return 0;
    unsigned char diff = 0;
    for (size_t i = 0; i < na; i++) diff |= da[i] ^ db[i];
    return diff == 0;
}

long bytes_b64url(long b) {
    const unsigned char* d;
    size_t n;
    if (!llm_bytes_view(b, &d, &n)) return (long)llm_rt_strdup("");
    return (long)llm_b64_encode(d, n, 1);
}

long bytes_b64(long b) {
    const unsigned char* d;
    size_t n;
    if (!llm_bytes_view(b, &d, &n)) return (long)llm_rt_strdup("");
    return (long)llm_b64_encode(d, n, 0);
}

long bytes_from_b64url(long s) {
    if (!LLM_MAYBE_PTR(s)) return 0;
    const char* str = (const char*)s;
    return (long)llm_b64_decode(str, strlen(str), 1);
}

long bytes_from_b64(long s) {
    if (!LLM_MAYBE_PTR(s)) return 0;
    const char* str = (const char*)s;
    return (long)llm_b64_decode(str, strlen(str), 0);
}

long bytes_hex(long b) {
    static const char HEX[] = "0123456789abcdef";
    const unsigned char* d;
    size_t n;
    if (!llm_bytes_view(b, &d, &n)) return (long)llm_rt_strdup("");
    char* out = llm_rt_alloc(n * 2 + 1, RT_TYPE_STRING);
    for (size_t i = 0; i < n; i++) {
        out[i * 2] = HEX[d[i] >> 4];
        out[i * 2 + 1] = HEX[d[i] & 15];
    }
    out[n * 2] = 0;
    return (long)out;
}

static int hex_nibble(char c) {
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return c - 'a' + 10;
    if (c >= 'A' && c <= 'F') return c - 'A' + 10;
    return -1;
}

long bytes_from_hex(long s) {
    if (!LLM_MAYBE_PTR(s)) return 0;
    const char* str = (const char*)s;
    size_t n = strlen(str);
    if (n % 2) return 0;
    LlmBytes* out = llm_bytes_new(n / 2);
    for (size_t i = 0; i < n / 2; i++) {
        int hi = hex_nibble(str[i * 2]), lo = hex_nibble(str[i * 2 + 1]);
        if (hi < 0 || lo < 0) {
            llm_drop((long)out);
            return 0;
        }
        out->data[i] = (unsigned char)((hi << 4) | lo);
    }
    return (long)out;
}

// Reads a whole file, refusing anything larger than max_len (0 = 64 MiB).
long bytes_read_file(long path, long max_len) {
    if (!LLM_MAYBE_PTR(path)) return 0;
    size_t cap = max_len > 0 ? (size_t)max_len : (64u << 20);
    int fd = open((const char*)path, O_RDONLY | O_CLOEXEC);
    if (fd < 0) return 0;
    struct stat st;
    if (fstat(fd, &st) != 0 || !S_ISREG(st.st_mode) || (size_t)st.st_size > cap) {
        close(fd);
        return 0;
    }
    LlmBytes* b = llm_bytes_new((size_t)st.st_size);
    size_t got = 0;
    while (got < b->len) {
        ssize_t r = read(fd, b->data + got, b->len - got);
        if (r < 0 && errno == EINTR) continue;
        if (r <= 0) break;
        got += (size_t)r;
    }
    close(fd);
    b->len = got;
    b->data[got] = 0;
    return (long)b;
}

long bytes_write_file(long path, long b) {
    const unsigned char* d;
    size_t n;
    if (!LLM_MAYBE_PTR(path) || !llm_bytes_view(b, &d, &n)) return -1;
    int fd = open((const char*)path, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0644);
    if (fd < 0) return -1;
    size_t put = 0;
    while (put < n) {
        ssize_t w = write(fd, d + put, n - put);
        if (w < 0 && errno == EINTR) continue;
        if (w <= 0) {
            close(fd);
            return -1;
        }
        put += (size_t)w;
    }
    close(fd);
    return (long)n;
}
