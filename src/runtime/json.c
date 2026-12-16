#include "common.h"
#include "cJSON.h"

#define MAX_ACTIVE_ROOTS 256
static __thread void* active_json_roots[MAX_ACTIVE_ROOTS];
static __thread int active_json_roots_count = 0;

void register_json_root(void* cell) {
    if (active_json_roots_count < MAX_ACTIVE_ROOTS) {
        active_json_roots[active_json_roots_count++] = cell;
    }
}

void unregister_json_root(void* cell) {
    for (int i = 0; i < active_json_roots_count; i++) {
        if (active_json_roots[i] == cell) {
            active_json_roots[i] = active_json_roots[--active_json_roots_count];
            return;
        }
    }
}

void llm_drop_json(long s) {
    void** cell = (void**)s;
    unregister_json_root(cell);
    if (*cell) {
        cJSON_Delete(*cell);
    }
}

static int is_json_root(long handle) {
    for (int i = 0; i < active_json_roots_count; i++) {
        if ((long)active_json_roots[i] == handle) {
            return 1;
        }
    }
    return 0;
}

static cJSON* get_node(long handle) {
    if (handle <= 1000) return NULL;
    if (is_json_root(handle)) {
        return *(cJSON**)handle;
    }
    return (cJSON*)handle;
}

static int cmp_cell(const void* a, const void* b) {
    long x = *(const long*)a, y = *(const long*)b;
    return (x > y) - (x < y);
}

long llm_pack(long* instance, const char* fields_csv) {
    if (!instance || !fields_csv) return (long)llm_rt_strdup("{}");

    long count = instance[0];
    char* fields = strdup(fields_csv);
    char* field_names[32];
    int field_count = 0;
    char* saveptr = NULL;
    char* token = strtok_r(fields, ",", &saveptr);
    while (token && field_count < 32) {
        field_names[field_count++] = token;
        token = strtok_r(NULL, ",", &saveptr);
    }

    // Cells the instance owns as strings (from ju) are written as JSON
    // strings; every other cell is a number. Ownership is looked up, never
    // probed: an integer cell is not dereferenced.
    long* strs = NULL;
    long n_strs = llm_soa_adopted_sorted(instance, &strs);
    cJSON* root = cJSON_CreateObject();
    for (int i = 0; i < field_count; i++) {
        cJSON* arr = cJSON_CreateArray();
        long* col = (long*)instance[i + 1];
        for (long j = 0; j < count; j++) {
            long v = col[j];
            if (n_strs && bsearch(&v, strs, (size_t)n_strs, sizeof(long), cmp_cell)) {
                cJSON_AddItemToArray(arr, cJSON_CreateString((const char*)v));
            } else {
                cJSON_AddItemToArray(arr, cJSON_CreateNumber((double)v));
            }
        }
        cJSON_AddItemToObject(root, field_names[i], arr);
    }
    free(strs);

    char* s = cJSON_PrintUnformatted(root);
    long res = (long)llm_rt_strdup(s);
    free(s);
    cJSON_Delete(root);
    free(fields);
    return res;
}

long llm_unpack(const char* json, const char* fields_csv) {
    if (!json || !fields_csv) return 0;

    cJSON* root = cJSON_Parse(json);
    if (!root) return 0;

    char* fields = strdup(fields_csv);
    char* field_names[32];
    int field_count = 0;
    char* saveptr = NULL;
    char* token = strtok_r(fields, ",", &saveptr);
    while (token && field_count < 32) {
        field_names[field_count++] = token;
        token = strtok_r(NULL, ",", &saveptr);
    }

    long count = 0;
    if (field_count > 0) {
        cJSON* arr = cJSON_GetObjectItemCaseSensitive(root, field_names[0]);
        if (cJSON_IsArray(arr)) {
            count = cJSON_GetArraySize(arr);
        }
    }

    if (count <= 0) {
        cJSON_Delete(root);
        free(fields);
        return 0;
    }

    long* instance = malloc((field_count + 1) * sizeof(long));
    instance[0] = count;
    // Cells: numbers as integers, true/false as 1/0, strings as runtime
    // strings owned by the instance (dropped with it), null or missing as 0.
    long* owned = NULL;
    long n_owned = 0, cap_owned = 0;
    for (int i = 0; i < field_count; i++) {
        instance[i + 1] = (long)malloc(count * sizeof(long));
        cJSON* arr = cJSON_GetObjectItemCaseSensitive(root, field_names[i]);
        long* col = (long*)instance[i + 1];
        for (long j = 0; j < count; j++) {
            cJSON* item = cJSON_IsArray(arr) ? cJSON_GetArrayItem(arr, (int)j) : NULL;
            if (cJSON_IsNumber(item)) {
                col[j] = (long)item->valuedouble;
            } else if (cJSON_IsBool(item)) {
                col[j] = cJSON_IsTrue(item) ? 1 : 0;
            } else if (cJSON_IsString(item)) {
                col[j] = (long)llm_rt_strdup(item->valuestring);
                if (n_owned == cap_owned) {
                    cap_owned = cap_owned ? cap_owned * 2 : 16;
                    owned = realloc(owned, (size_t)cap_owned * sizeof(long));
                }
                owned[n_owned++] = col[j];
            } else {
                col[j] = 0;
            }
        }
    }
    if (n_owned) llm_soa_adopt_cells(instance, owned, n_owned);
    free(owned);

    cJSON_Delete(root);
    free(fields);
    return (long)instance;
}

long json_parse(long str_ptr) {
    char* json_str = (char*)str_ptr;
    if (!json_str) return 0;
    cJSON* root = cJSON_Parse(json_str);
    if (!root) return 0;
    cJSON** cell = llm_rt_alloc(sizeof(cJSON*), RT_TYPE_JSON);
    *cell = root;
    register_json_root(cell);
    return (long)cell;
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
        return (long)item;
    }
    return 0;
}

long json_get_arr(long handle, long key_ptr) {
    cJSON* node = get_node(handle);
    if (!node || !key_ptr) return 0;
    cJSON* item = cJSON_GetObjectItemCaseSensitive(node, (char*)key_ptr);
    if (cJSON_IsArray(item)) {
        return (long)item;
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
    cJSON* item = cJSON_GetArrayItem(node, (int)index);
    return (long)item;
}
