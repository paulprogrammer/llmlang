#include "common.h"
#include "cJSON.h"
#include "db.h"
#include <ctype.h>
#include <limits.h>
#include <math.h> // isfinite (a macro; no libm)

// Every JSON value a program holds is a managed RT_TYPE_JSON handle. A root
// (from parse) owns its cJSON tree; a child (from get_obj, get_arr, arr_get)
// points into a tree and holds a reference to the root, which keeps the tree
// alive until the child is dropped too. Children used to be raw cJSON*
// pointers, told apart from roots by reading memory before them: an invalid
// read, and a crash when the node began a page.
typedef struct {
    cJSON* node;
    long root; // 0 for a root; otherwise the root handle (one reference)
} LlmJson;

void llm_drop_json(long s) {
    LlmJson* j = (LlmJson*)s;
    if (j->root) {
        llm_drop(j->root);
    } else if (j->node) {
        cJSON_Delete(j->node);
    }
    j->node = NULL;
    j->root = 0;
}

static long json_handle(cJSON* node, long root) {
    LlmJson* j = llm_rt_alloc(sizeof(LlmJson), RT_TYPE_JSON);
    if (!j) return 0;
    j->node = node;
    j->root = root;
    return (long)j;
}

// A child handle for `item` inside the tree `parent` belongs to.
static long json_child(long parent, cJSON* item) {
    if (!item) return 0;
    LlmJson* p = (LlmJson*)parent;
    long root = p->root ? p->root : parent;
    return json_handle(item, llm_dup(root));
}

static cJSON* get_node(long handle) {
    if (!LLM_MAYBE_PTR(handle) || !llm_rt_is_type(handle, RT_TYPE_JSON)) return NULL;
    return ((LlmJson*)handle)->node;
}

// Field lists from the compiler: "name" (untyped) or "name:type" with type
// int, money, f64, bool, str or bytes. Untyped fields keep the original
// behavior (numbers both ways).
#define LLM_JSON_MAX_FIELDS 32
typedef struct {
    char* buf;
    char* names[LLM_JSON_MAX_FIELDS];
    char types[LLM_JSON_MAX_FIELDS]; // 0 untyped, i m f b s y
    int n;
} FieldList;

static void fields_parse(FieldList* fl, const char* csv) {
    fl->buf = strdup(csv);
    fl->n = 0;
    char* saveptr = NULL;
    for (char* tok = strtok_r(fl->buf, ",", &saveptr); tok && fl->n < LLM_JSON_MAX_FIELDS; tok = strtok_r(NULL, ",", &saveptr)) {
        char* colon = strchr(tok, ':');
        char t = 0;
        if (colon) {
            *colon = 0;
            const char* ty = colon + 1;
            if (!strcmp(ty, "int")) t = 'i';
            else if (!strcmp(ty, "money")) t = 'm';
            else if (!strcmp(ty, "f64")) t = 'f';
            else if (!strcmp(ty, "bool")) t = 'b';
            else if (!strcmp(ty, "str")) t = 's';
            else if (!strcmp(ty, "bytes")) t = 'y';
        }
        fl->names[fl->n] = tok;
        fl->types[fl->n] = t;
        fl->n++;
    }
}

static const char* type_name(char t) {
    switch (t) {
        case 'i': return "int";
        case 'm': return "money";
        case 'f': return "f64";
        case 'b': return "bool";
        case 's': return "str";
        case 'y': return "bytes";
        default: return "untyped";
    }
}

// Money is fixed-point with 4 decimals. Rendered exactly (no double
// rounding), trailing zeros trimmed to 2 places: 612345 -> 61.2345,
// 1000000 -> 100.00, -50 -> -0.005.
static void money_format(long v, char* out, size_t cap) {
    unsigned long a = v < 0 ? (unsigned long)(-(v + 1)) + 1 : (unsigned long)v;
    char frac[8];
    snprintf(frac, sizeof(frac), "%04lu", a % 10000);
    int keep = 4;
    while (keep > 2 && frac[keep - 1] == '0') keep--;
    frac[keep] = 0;
    snprintf(out, cap, "%s%lu.%s", v < 0 ? "-" : "", a / 10000, frac);
}

// "61.2345", "-12", "0.5" -> fixed-point units. Returns 0 on bad text or
// more than 4 decimal places.
static int money_parse(const char* s, long* out) {
    int neg = 0;
    if (*s == '-') { neg = 1; s++; }
    if (!isdigit((unsigned char)*s)) return 0;
    long whole = 0;
    while (isdigit((unsigned char)*s)) {
        if (whole > (LONG_MAX / 10000 - 9) / 10) return 0;
        whole = whole * 10 + (*s++ - '0');
    }
    long frac = 0;
    int places = 0;
    if (*s == '.') {
        s++;
        while (isdigit((unsigned char)*s)) {
            if (++places > 4) return 0;
            frac = frac * 10 + (*s++ - '0');
        }
        if (places == 0) return 0;
    }
    if (*s) return 0;
    while (places++ < 4) frac *= 10;
    *out = (whole * 10000 + frac) * (neg ? -1 : 1);
    return 1;
}

// A typed numeric cell that holds text: drivers return some columns as text
// (pg numeric, DuckDB casts). Parse it for the declared type; NULL when it
// does not parse.
static cJSON* pack_text_as(char t, const char* s) {
    char num[48];
    char* end = NULL;
    switch (t) {
        case 'i': {
            long v = strtol(s, &end, 10);
            if (!*s || *end) return cJSON_CreateNull();
            snprintf(num, sizeof(num), "%ld", v);
            return cJSON_CreateRaw(num);
        }
        case 'm': {
            long v;
            if (!money_parse(s, &v)) return cJSON_CreateNull();
            money_format(v, num, sizeof(num));
            return cJSON_CreateRaw(num);
        }
        case 'f': {
            double d = strtod(s, &end);
            if (!*s || *end || !isfinite(d)) return cJSON_CreateNull();
            return cJSON_CreateNumber(d);
        }
        case 'b':
            if (!strcmp(s, "t") || !strcmp(s, "true") || !strcmp(s, "1")) return cJSON_CreateTrue();
            if (!strcmp(s, "f") || !strcmp(s, "false") || !strcmp(s, "0")) return cJSON_CreateFalse();
            return cJSON_CreateNull();
    }
    return cJSON_CreateNull();
}

static cJSON* pack_cell(char t, long v) {
    char num[48];
    // db_param_kind probes safely: an integer above the pointer floor (a
    // large amount) is not dereferenced.
    if ((t == 'i' || t == 'm' || t == 'f' || t == 'b') && db_param_kind(v) == DB_PARAM_TEXT) {
        return pack_text_as(t, (const char*)v);
    }
    switch (t) {
        case 'i':
            snprintf(num, sizeof(num), "%ld", v);
            return cJSON_CreateRaw(num);
        case 'm':
            money_format(v, num, sizeof(num));
            return cJSON_CreateRaw(num);
        case 'f': {
            double d;
            memcpy(&d, &v, sizeof(d));
            return isfinite(d) ? cJSON_CreateNumber(d) : cJSON_CreateNull();
        }
        case 'b':
            return cJSON_CreateBool(v != 0);
        case 's': {
            // A str field may hold an integer from the driver (an id column
            // declared str): write its digits, never dereference it.
            int kind = db_param_kind(v);
            if (kind == DB_PARAM_NULL || v == 0) return cJSON_CreateNull();
            if (kind == DB_PARAM_INT) {
                snprintf(num, sizeof(num), "%ld", v);
                return cJSON_CreateString(num);
            }
            const unsigned char* d;
            size_t n;
            if (llm_bytes_view(v, &d, &n)) return cJSON_CreateString((const char*)d);
            return cJSON_CreateNull();
        }
        case 'y': {
            const unsigned char* d;
            size_t n;
            int kind = db_param_kind(v);
            if ((kind != DB_PARAM_BYTES && kind != DB_PARAM_TEXT) || !llm_bytes_view(v, &d, &n)) return cJSON_CreateNull();
            char* enc = llm_b64_encode(d, n, 0);
            cJSON* item = cJSON_CreateString(enc ? enc : "");
            if (enc) llm_drop((long)enc);
            return item;
        }
        default:
            return cJSON_CreateNumber((double)v);
    }
}

static int cmp_cell(const void* a, const void* b) {
    long x = *(const long*)a, y = *(const long*)b;
    return (x > y) - (x < y);
}

long llm_pack(long* instance, const char* fields_csv) {
    if (!instance || !fields_csv) return (long)llm_rt_strdup("{}");

    long count = instance[0];
    FieldList fl;
    fields_parse(&fl, fields_csv);

    // Untyped cells the instance owns as strings (from ju or a driver) are
    // written as JSON strings. Ownership is looked up, never probed.
    long* strs = NULL;
    long n_strs = llm_soa_adopted_sorted(instance, &strs);
    cJSON* root = cJSON_CreateObject();
    for (int i = 0; i < fl.n; i++) {
        cJSON* arr = cJSON_CreateArray();
        long* col = (long*)instance[i + 1];
        for (long j = 0; j < count; j++) {
            long v = col[j];
            if (fl.types[i] == 0 && n_strs && bsearch(&v, strs, (size_t)n_strs, sizeof(long), cmp_cell)
                && db_param_kind(v) == DB_PARAM_TEXT) {
                cJSON_AddItemToArray(arr, cJSON_CreateString((const char*)v));
            } else {
                cJSON_AddItemToArray(arr, pack_cell(fl.types[i], v));
            }
        }
        cJSON_AddItemToObject(root, fl.names[i], arr);
    }
    free(strs);

    char* s = cJSON_PrintUnformatted(root);
    long res = (long)llm_rt_strdup(s);
    free(s);
    cJSON_Delete(root);
    free(fl.buf);
    return res;
}

// One JSON value into a typed cell. Returns 0 (and sets the error) when the
// value cannot be that type; null is accepted for every type and reads as 0.
// *owned is set when the cell is a fresh runtime value the instance owns.
static int unpack_cell(char t, const char* field, cJSON* item, long* out, int* owned) {
    *out = 0;
    *owned = 0;
    if (!item || cJSON_IsNull(item)) return 1;
    switch (t) {
        case 0:
            // Untyped: numbers as integers, true/false as 1/0, strings as
            // runtime strings owned by the instance.
            if (cJSON_IsNumber(item)) {
                *out = (long)item->valuedouble;
            } else if (cJSON_IsBool(item)) {
                *out = cJSON_IsTrue(item) ? 1 : 0;
            } else if (cJSON_IsString(item)) {
                *out = (long)llm_rt_strdup(item->valuestring);
                *owned = 1;
            }
            return 1;
        case 'i':
            if (cJSON_IsNumber(item) && item->valuedouble == (double)(long)item->valuedouble) {
                *out = (long)item->valuedouble;
                return 1;
            }
            break;
        case 'm':
            if (cJSON_IsNumber(item)) {
                double units = item->valuedouble * 10000.0; // round half away from zero
                *out = (long)(units < 0 ? units - 0.5 : units + 0.5);
                return 1;
            }
            if (cJSON_IsString(item) && money_parse(item->valuestring, out)) return 1;
            break;
        case 'f':
            if (cJSON_IsNumber(item)) {
                memcpy(out, &item->valuedouble, sizeof(double));
                return 1;
            }
            break;
        case 'b':
            if (cJSON_IsBool(item)) {
                *out = cJSON_IsTrue(item) ? 1 : 0;
                return 1;
            }
            break;
        case 's':
            if (cJSON_IsString(item)) {
                *out = (long)llm_rt_strdup(item->valuestring);
                *owned = 1;
                return 1;
            }
            break;
        case 'y':
            if (cJSON_IsString(item)) {
                size_t n = strlen(item->valuestring);
                LlmBytes* b = llm_b64_decode(item->valuestring, n, 0);
                if (!b) b = llm_b64_decode(item->valuestring, n, 1);
                if (b) {
                    *out = (long)b;
                    *owned = 1;
                    return 1;
                }
                llm_set_error(400, "ju: field '%s' must be base64 bytes", field);
                return 0;
            }
            break;
    }
    const char* got = cJSON_IsString(item) ? "a string" : cJSON_IsNumber(item) ? "a number"
                    : cJSON_IsBool(item) ? "a boolean" : cJSON_IsArray(item) ? "an array" : "an object";
    llm_set_error(400, "ju: field '%s' must be %s, got %s", field, type_name(t), got);
    return 0;
}

long llm_unpack(const char* json, const char* fields_csv) {
    if (!json || !fields_csv) return 0;

    cJSON* root = cJSON_Parse(json);
    if (!root) {
        llm_set_error(400, "ju: not valid JSON");
        return 0;
    }

    FieldList fl;
    fields_parse(&fl, fields_csv);

    long count = 0;
    if (fl.n > 0) {
        cJSON* arr = cJSON_GetObjectItemCaseSensitive(root, fl.names[0]);
        if (cJSON_IsArray(arr)) {
            count = cJSON_GetArraySize(arr);
        }
    }

    if (count <= 0) {
        cJSON_Delete(root);
        free(fl.buf);
        return 0;
    }

    long* instance = malloc((fl.n + 1) * sizeof(long));
    instance[0] = count;
    long* owned_vals = NULL;
    long n_owned = 0, cap_owned = 0;
    int ok = 1;
    for (int i = 0; i < fl.n; i++) {
        instance[i + 1] = (long)calloc((size_t)count, sizeof(long));
        cJSON* arr = cJSON_GetObjectItemCaseSensitive(root, fl.names[i]);
        long* col = (long*)instance[i + 1];
        if (!ok || !cJSON_IsArray(arr)) continue;
        for (long j = 0; j < count && ok; j++) {
            int owned = 0;
            ok = unpack_cell(fl.types[i], fl.names[i], cJSON_GetArrayItem(arr, (int)j), &col[j], &owned);
            if (owned) {
                if (n_owned == cap_owned) {
                    cap_owned = cap_owned ? cap_owned * 2 : 16;
                    owned_vals = realloc(owned_vals, (size_t)cap_owned * sizeof(long));
                }
                owned_vals[n_owned++] = col[j];
            }
        }
    }

    if (!ok) {
        // Typed validation failed: release what was built and return 0 with
        // the 400 error naming the field.
        for (long k = 0; k < n_owned; k++) llm_drop(owned_vals[k]);
        for (int i = 0; i < fl.n; i++) free((void*)instance[i + 1]);
        free(instance);
        instance = NULL;
    } else {
        if (n_owned) llm_soa_adopt_cells(instance, owned_vals, n_owned);
        llm_clear_error();
    }
    free(owned_vals);
    cJSON_Delete(root);
    free(fl.buf);
    return (long)instance;
}

long json_parse(long str_ptr) {
    char* json_str = (char*)str_ptr;
    if (!json_str) return 0;
    cJSON* root = cJSON_Parse(json_str);
    if (!root) return 0;
    long h = json_handle(root, 0);
    if (!h) cJSON_Delete(root);
    return h;
}

long json_stringify(long handle) {
    cJSON* node = get_node(handle);
    if (!node) return (long)llm_rt_strdup("");
    char* s = cJSON_PrintUnformatted(node);
    long res = (long)llm_rt_strdup(s);
    free(s);
    return res;
}

long json_get_int(long handle, long key_ptr) {
    cJSON* node = get_node(handle);
    if (!node || !key_ptr) return 0;
    cJSON* item = cJSON_GetObjectItemCaseSensitive(node, (char*)key_ptr);
    if (cJSON_IsNumber(item)) {
        return (long)item->valuedouble;
    }
    return 0;
}

long json_get_float(long handle, long key_ptr) {
    return json_get_int(handle, key_ptr);
}

long json_get_str(long handle, long key_ptr) {
    cJSON* node = get_node(handle);
    if (!node || !key_ptr) return (long)llm_rt_strdup("");
    cJSON* item = cJSON_GetObjectItemCaseSensitive(node, (char*)key_ptr);
    if (cJSON_IsString(item) && item->valuestring) {
        return (long)llm_rt_strdup(item->valuestring);
    }
    return (long)llm_rt_strdup("");
}

long json_get_obj(long handle, long key_ptr) {
    cJSON* node = get_node(handle);
    if (!node || !key_ptr) return 0;
    cJSON* item = cJSON_GetObjectItemCaseSensitive(node, (char*)key_ptr);
    if (cJSON_IsObject(item)) {
        return json_child(handle, item);
    }
    return 0;
}

long json_get_arr(long handle, long key_ptr) {
    cJSON* node = get_node(handle);
    if (!node || !key_ptr) return 0;
    cJSON* item = cJSON_GetObjectItemCaseSensitive(node, (char*)key_ptr);
    if (cJSON_IsArray(item)) {
        return json_child(handle, item);
    }
    return 0;
}

long json_arr_len(long handle) {
    cJSON* node = get_node(handle);
    if (!node || !cJSON_IsArray(node)) return 0;
    return (long)cJSON_GetArraySize(node);
}

long json_arr_get(long handle, long index) {
    cJSON* node = get_node(handle);
    if (!node || !cJSON_IsArray(node)) return 0;
    return json_child(handle, cJSON_GetArrayItem(node, (int)index));
}
