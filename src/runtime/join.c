// jn left right "key" "Out" (SPEC-db-helpers.md section 2.3): in-memory inner
// equi-join of two shape instances. The compiler resolves field positions
// and passes a plan: "L0,R2,L1" lists, for each output field, the input side
// and column it comes from.
//
// Keys compare by content when both are text (string or Bytes), otherwise as
// integers; 0 and the database NULL never match. Output order is left order,
// then right order within a key. Text cells are shared with the inputs: each
// gets its own reference, adopted by the output instance.
#include "common.h"
#include "db.h"
#include <stdlib.h>
#include <string.h>

typedef struct {
    int kind;              // DB_PARAM_*
    const unsigned char* p;
    size_t len;
    long v;
} JKey;

static JKey key_of(long v) {
    JKey k = {db_param_kind(v), NULL, 0, v};
    if (k.kind == DB_PARAM_TEXT) {
        k.p = (const unsigned char*)v;
        k.len = strlen((const char*)v);
    } else if (k.kind == DB_PARAM_BYTES) {
        const LlmBytes* b = (const LlmBytes*)v;
        k.p = b->data;
        k.len = b->len;
        k.kind = DB_PARAM_TEXT;
    }
    return k;
}

static int key_null(const JKey* k) {
    return k->kind == DB_PARAM_NULL || (k->kind == DB_PARAM_INT && k->v == 0);
}

static unsigned long key_hash(const JKey* k) {
    unsigned long h = 1469598103934665603UL;
    if (k->kind == DB_PARAM_TEXT) {
        for (size_t i = 0; i < k->len; i++) h = (h ^ k->p[i]) * 1099511628211UL;
        return h ^ 0x5bd1e995UL;
    }
    unsigned long v = (unsigned long)k->v;
    for (int i = 0; i < 8; i++) h = (h ^ ((v >> (i * 8)) & 0xff)) * 1099511628211UL;
    return h;
}

static int key_eq(const JKey* a, const JKey* b) {
    if (a->kind != b->kind) return 0;
    if (a->kind == DB_PARAM_TEXT) return a->len == b->len && memcmp(a->p, b->p, a->len) == 0;
    return a->v == b->v;
}

static long cell(long inst, long col, long row) {
    return ((long*)((long*)inst)[col + 1])[row];
}

long llm_shape_join(long left, long right, long lkey, long rkey, long plan_ptr) {
    const char* plan = (const char*)plan_ptr;
    int ncols = 0;
    unsigned char sides[256];
    long cols[256];
    for (const char* p = plan; p && *p && ncols < 256;) {
        sides[ncols] = (*p == 'R');
        cols[ncols] = strtol(p + 1, (char**)&p, 10);
        ncols++;
        if (*p == ',') p++;
    }
    long nl = LLM_MAYBE_PTR(left) ? ((long*)left)[0] : 0;
    long nr = LLM_MAYBE_PTR(right) ? ((long*)right)[0] : 0;

    // Hash the right side: buckets keep right order (head/tail chains).
    size_t nb = 16;
    while (nb < (size_t)nr * 2) nb <<= 1;
    long* head = malloc(nb * sizeof(long));
    long* tail = malloc(nb * sizeof(long));
    long* next = malloc((size_t)(nr ? nr : 1) * sizeof(long));
    JKey* rk = malloc((size_t)(nr ? nr : 1) * sizeof(JKey));
    for (size_t b = 0; b < nb; b++) head[b] = tail[b] = -1;
    for (long r = 0; r < nr; r++) {
        rk[r] = key_of(cell(right, rkey, r));
        next[r] = -1;
        if (key_null(&rk[r])) continue;
        size_t b = key_hash(&rk[r]) & (nb - 1);
        if (tail[b] < 0) head[b] = r; else next[tail[b]] = r;
        tail[b] = r;
    }

    // Collect matching (left, right) pairs in output order.
    long cap = 16, n = 0;
    long* pairs = malloc((size_t)cap * 2 * sizeof(long));
    for (long l = 0; l < nl; l++) {
        JKey k = key_of(cell(left, lkey, l));
        if (key_null(&k)) continue;
        for (long r = head[key_hash(&k) & (nb - 1)]; r >= 0; r = next[r]) {
            if (!key_eq(&k, &rk[r])) continue;
            if (n == cap) {
                cap *= 2;
                pairs = realloc(pairs, (size_t)cap * 2 * sizeof(long));
            }
            pairs[n * 2] = l;
            pairs[n * 2 + 1] = r;
            n++;
        }
    }
    free(head); free(tail); free(next); free(rk);

    long* out = malloc((size_t)(ncols + 1) * sizeof(long));
    out[0] = n;
    long n_owned = 0, cap_owned = 16;
    long* owned = malloc((size_t)cap_owned * sizeof(long));
    for (int c = 0; c < ncols; c++) {
        long* col = malloc((size_t)(n ? n : 1) * sizeof(long));
        long src = sides[c] ? right : left;
        for (long i = 0; i < n; i++) {
            long v = cell(src, cols[c], pairs[i * 2 + sides[c]]);
            int kind = db_param_kind(v);
            if (kind == DB_PARAM_TEXT || kind == DB_PARAM_BYTES) {
                v = llm_dup(v);
                if (n_owned == cap_owned) {
                    cap_owned *= 2;
                    owned = realloc(owned, (size_t)cap_owned * sizeof(long));
                }
                owned[n_owned++] = v;
            }
            col[i] = v;
        }
        out[c + 1] = (long)col;
    }
    free(pairs);
    llm_soa_adopt_cells(out, owned, n_owned);
    free(owned);
    return (long)out;
}
