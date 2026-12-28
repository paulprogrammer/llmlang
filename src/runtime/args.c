#if !defined(__APPLE__) && !defined(_POSIX_C_SOURCE)
#define _POSIX_C_SOURCE 200809L
#endif
#include "common.h"
#include <ctype.h>
#include <pthread.h>
#include <stdatomic.h>

static int g_argc = 0;
static char** g_argv = NULL;

void llm_args_init(int argc, char** argv) {
    if (argc > 0 && argv) {
        g_argc = argc;
        g_argv = argv;
    } else {
        g_argc = 0;
        g_argv = NULL;
    }
}

long args_count(void) {
    llm_clear_error();
    return (long)g_argc;
}

long args_get(long idx) {
    if (idx < 0 || idx >= (long)g_argc || !g_argv || !g_argv[idx]) {
        llm_set_error(400, "args get: index %ld out of range (argc=%d)", idx, g_argc);
        return (long)llm_rt_strdup("");
    }
    llm_clear_error();
    return (long)llm_rt_strdup(g_argv[idx]);
}

long args_program(void) {
    if (g_argc <= 0 || !g_argv || !g_argv[0]) {
        llm_clear_error();
        return (long)llm_rt_strdup("");
    }
    llm_clear_error();
    return (long)llm_rt_strdup(g_argv[0]);
}

// --- Native getopt / getopt_long parser ----------------------------------

typedef struct {
    char short_name; // '\0' if long-only
    char* long_name; // NULL if short-only
    int has_arg;     // 0 = flag, 1 = required, 2 = optional
    long count;
    int has_val;
    char* last_val;
} LlmOptDef;

typedef struct {
    int lock_init;
    pthread_mutex_t lock;
    char** argv;
    int argc;
    int arg_cap;
    int idx;
    int short_pos;
    int end_of_opts;

    LlmOptDef* opts;
    int opt_count;
    int opt_cap;

    char** positionals;
    int pos_count;
    int pos_cap;

    char* cur_opt;
    char* cur_val;
} LlmArgsParser;

static pthread_once_t g_args_type_once = PTHREAD_ONCE_INIT;
static unsigned int g_args_type = 0;

static void args_parser_drop(long obj) {
    LlmArgsParser* p = (LlmArgsParser*)obj;
    if (!p) return;
    for (int i = 0; i < p->argc; i++) {
        free(p->argv[i]);
    }
    free(p->argv);
    for (int i = 0; i < p->opt_count; i++) {
        free(p->opts[i].long_name);
        free(p->opts[i].last_val);
    }
    free(p->opts);
    for (int i = 0; i < p->pos_count; i++) {
        free(p->positionals[i]);
    }
    free(p->positionals);
    free(p->cur_opt);
    free(p->cur_val);
    if (p->lock_init) {
        pthread_mutex_destroy(&p->lock);
    }
}

static void init_args_type(void) {
    g_args_type = llm_rt_register_type("args_parser", args_parser_drop);
}

static unsigned int args_type_id(void) {
    pthread_once(&g_args_type_once, init_args_type);
    return g_args_type;
}

static LlmArgsParser* unwrap_parser(long handle, const char* op) {
    if (!handle || !llm_rt_is_type(handle, args_type_id())) {
        llm_set_error(400, "args %s: invalid parser handle", op);
        return NULL;
    }
    return (LlmArgsParser*)handle;
}

static int parser_push_pos(LlmArgsParser* p, const char* s) {
    if (p->pos_count >= p->pos_cap) {
        int new_cap = p->pos_cap ? p->pos_cap * 2 : 8;
        char** tmp = (char**)realloc(p->positionals, (size_t)new_cap * sizeof(char*));
        if (!tmp) return 0;
        p->positionals = tmp;
        p->pos_cap = new_cap;
    }
    char* copy = strdup(s ? s : "");
    if (!copy) return 0;
    p->positionals[p->pos_count++] = copy;
    return 1;
}

static int parser_add_opt_locked(LlmArgsParser* p, char short_name, const char* long_name, int has_arg) {
    if (has_arg < 0 || has_arg > 2) {
        llm_set_error(400, "args add_opt: has_arg must be 0, 1, or 2");
        return 0;
    }
    if (short_name != '\0' && !isalnum((unsigned char)short_name)) {
        llm_set_error(400, "args add_opt: short option must be ASCII alphanumeric");
        return 0;
    }
    int has_long = (long_name && long_name[0] != '\0');
    if (short_name == '\0' && !has_long) {
        llm_set_error(400, "args add_opt: short or long option name required");
        return 0;
    }
    if (has_long) {
        for (const char* c = long_name; *c; c++) {
            if (*c == '=' || isspace((unsigned char)*c)) {
                llm_set_error(400, "args add_opt: invalid character in long option '%s'", long_name);
                return 0;
            }
        }
    }
    for (int i = 0; i < p->opt_count; i++) {
        if (short_name != '\0' && p->opts[i].short_name == short_name) {
            llm_set_error(400, "args add_opt: duplicate short option '-%c'", short_name);
            return 0;
        }
        if (has_long && p->opts[i].long_name && strcmp(p->opts[i].long_name, long_name) == 0) {
            llm_set_error(400, "args add_opt: duplicate long option '--%s'", long_name);
            return 0;
        }
    }
    if (p->opt_count >= p->opt_cap) {
        int new_cap = p->opt_cap ? p->opt_cap * 2 : 8;
        LlmOptDef* tmp = (LlmOptDef*)realloc(p->opts, (size_t)new_cap * sizeof(LlmOptDef));
        if (!tmp) {
            llm_set_error(500, "args add_opt: out of memory");
            return 0;
        }
        p->opts = tmp;
        p->opt_cap = new_cap;
    }
    LlmOptDef* def = &p->opts[p->opt_count];
    def->short_name = short_name;
    def->long_name = has_long ? strdup(long_name) : NULL;
    if (has_long && !def->long_name) {
        llm_set_error(500, "args add_opt: out of memory");
        return 0;
    }
    def->has_arg = has_arg;
    def->count = 0;
    def->has_val = 0;
    def->last_val = NULL;
    p->opt_count++;
    return 1;
}

static int parser_load_spec_locked(LlmArgsParser* p, const char* spec) {
    if (!spec || !spec[0]) return 1;
    const char* s = spec;
    if (*s == ':') s++; // POSIX leading ':' silent-error prefix
    while (*s) {
        char c = *s++;
        if (!isalnum((unsigned char)c)) {
            llm_set_error(400, "args parser: invalid character '%c' in optstring", c);
            return 0;
        }
        int has_arg = 0;
        if (*s == ':') {
            has_arg = 1;
            s++;
            if (*s == ':') {
                has_arg = 2;
                s++;
            }
        }
        if (!parser_add_opt_locked(p, c, NULL, has_arg)) {
            return 0;
        }
    }
    return 1;
}

static LlmArgsParser* parser_alloc_common(const char* spec, char** argv_copy, int argc) {
    LlmArgsParser* p = (LlmArgsParser*)llm_rt_alloc(sizeof(LlmArgsParser), (LlmRtType)args_type_id());
    if (!p) {
        for (int i = 0; i < argc; i++) free(argv_copy[i]);
        free(argv_copy);
        llm_set_error(500, "args parser: allocation failed");
        return NULL;
    }
    memset(p, 0, sizeof(*p));
    if (pthread_mutex_init(&p->lock, NULL) != 0) {
        for (int i = 0; i < argc; i++) free(argv_copy[i]);
        free(argv_copy);
        llm_drop((long)p);
        llm_set_error(500, "args parser: mutex init failed");
        return NULL;
    }
    p->lock_init = 1;
    p->argv = argv_copy;
    p->argc = argc;
    p->arg_cap = argc;
    if (!parser_load_spec_locked(p, spec)) {
        llm_drop((long)p);
        return NULL;
    }
    llm_clear_error();
    return p;
}

long args_parser(long spec_ptr) {
    const char* spec = spec_ptr ? (const char*)spec_ptr : "";
    int count = (g_argc > 1 && g_argv) ? (g_argc - 1) : 0;
    char** copy = NULL;
    if (count > 0) {
        copy = (char**)calloc((size_t)count, sizeof(char*));
        if (!copy) {
            llm_set_error(500, "args parser: out of memory");
            return 0;
        }
        for (int i = 0; i < count; i++) {
            copy[i] = strdup(g_argv[i + 1] ? g_argv[i + 1] : "");
            if (!copy[i]) {
                for (int j = 0; j < i; j++) free(copy[j]);
                free(copy);
                llm_set_error(500, "args parser: out of memory");
                return 0;
            }
        }
    }
    LlmArgsParser* p = parser_alloc_common(spec, copy, count);
    return (long)p;
}

long args_parser_from(long spec_ptr, long args_nl_ptr) {
    const char* spec = spec_ptr ? (const char*)spec_ptr : "";
    const char* args_nl = args_nl_ptr ? (const char*)args_nl_ptr : "";
    char** copy = NULL;
    int count = 0;
    if (args_nl[0] != '\0') {
        int cap = 8;
        copy = (char**)malloc((size_t)cap * sizeof(char*));
        if (!copy) {
            llm_set_error(500, "args parser_from: out of memory");
            return 0;
        }
        const char* cur = args_nl;
        for (;;) {
            const char* nl = strchr(cur, '\n');
            size_t len = nl ? (size_t)(nl - cur) : strlen(cur);
            if (count >= cap) {
                cap *= 2;
                char** tmp = (char**)realloc(copy, (size_t)cap * sizeof(char*));
                if (!tmp) {
                    for (int j = 0; j < count; j++) free(copy[j]);
                    free(copy);
                    llm_set_error(500, "args parser_from: out of memory");
                    return 0;
                }
                copy = tmp;
            }
            char* item = (char*)malloc(len + 1);
            if (!item) {
                for (int j = 0; j < count; j++) free(copy[j]);
                free(copy);
                llm_set_error(500, "args parser_from: out of memory");
                return 0;
            }
            if (len > 0) memcpy(item, cur, len);
            item[len] = '\0';
            copy[count++] = item;
            if (!nl) break;
            cur = nl + 1;
        }
    }
    LlmArgsParser* p = parser_alloc_common(spec, copy, count);
    return (long)p;
}

long args_add_arg(long handle, long arg_ptr) {
    LlmArgsParser* p = unwrap_parser(handle, "add_arg");
    if (!p) return 0;
    const char* arg = arg_ptr ? (const char*)arg_ptr : "";
    pthread_mutex_lock(&p->lock);
    if (p->argc >= p->arg_cap) {
        int new_cap = p->arg_cap ? p->arg_cap * 2 : 8;
        char** tmp = (char**)realloc(p->argv, (size_t)new_cap * sizeof(char*));
        if (!tmp) {
            pthread_mutex_unlock(&p->lock);
            llm_set_error(500, "args add_arg: out of memory");
            return 0;
        }
        p->argv = tmp;
        p->arg_cap = new_cap;
    }
    char* copy = strdup(arg);
    if (!copy) {
        pthread_mutex_unlock(&p->lock);
        llm_set_error(500, "args add_arg: out of memory");
        return 0;
    }
    p->argv[p->argc++] = copy;
    pthread_mutex_unlock(&p->lock);
    llm_clear_error();
    return 1;
}

long args_add_opt(long handle, long short_ptr, long long_ptr, long has_arg) {
    LlmArgsParser* p = unwrap_parser(handle, "add_opt");
    if (!p) return 0;
    const char* s_str = short_ptr ? (const char*)short_ptr : "";
    const char* l_str = long_ptr ? (const char*)long_ptr : "";
    if (s_str[0] != '\0' && s_str[1] != '\0') {
        llm_set_error(400, "args add_opt: short option '%s' must be a single character", s_str);
        return 0;
    }
    pthread_mutex_lock(&p->lock);
    int ok = parser_add_opt_locked(p, s_str[0], l_str, (int)has_arg);
    pthread_mutex_unlock(&p->lock);
    if (ok) llm_clear_error();
    return ok ? 1 : 0;
}

static void set_str_field(char** dst, const char* src) {
    free(*dst);
    *dst = src ? strdup(src) : NULL;
}

static LlmOptDef* find_opt_by_short(LlmArgsParser* p, char c) {
    for (int i = 0; i < p->opt_count; i++) {
        if (p->opts[i].short_name == c) return &p->opts[i];
    }
    return NULL;
}

static LlmOptDef* find_opt_by_long(LlmArgsParser* p, const char* name, size_t len) {
    for (int i = 0; i < p->opt_count; i++) {
        if (p->opts[i].long_name && strlen(p->opts[i].long_name) == len &&
            memcmp(p->opts[i].long_name, name, len) == 0) {
            return &p->opts[i];
        }
    }
    return NULL;
}

static LlmOptDef* find_opt_by_any(LlmArgsParser* p, const char* name) {
    if (!name || !name[0]) return NULL;
    if (name[1] == '\0') {
        LlmOptDef* d = find_opt_by_short(p, name[0]);
        if (d) return d;
    }
    return find_opt_by_long(p, name, strlen(name));
}

static void record_match(LlmOptDef* def, const char* val, int has_val) {
    def->count++;
    if (has_val) {
        def->has_val = 1;
        set_str_field(&def->last_val, val ? val : "");
    }
}

static char* canonical_name(const LlmOptDef* def) {
    if (def->short_name != '\0') {
        char buf[2] = {def->short_name, '\0'};
        return llm_rt_strdup(buf);
    }
    return llm_rt_strdup(def->long_name ? def->long_name : "");
}

// Advances one option under p->lock. Returns owned rt string ("" on done,
// "?" on unknown/unexpected, ":" on missing arg, or canonical opt name).
static char* parser_next_locked(LlmArgsParser* p) {
    set_str_field(&p->cur_opt, NULL);
    set_str_field(&p->cur_val, NULL);

    while (p->idx < p->argc) {
        const char* tok = p->argv[p->idx];

        // Continuing inside a bundled short-option token (e.g. "-vf").
        if (p->short_pos > 0) {
            char c = tok[p->short_pos];
            if (c == '\0') {
                p->short_pos = 0;
                p->idx++;
                continue;
            }
            char raw[3] = {'-', c, '\0'};
            set_str_field(&p->cur_opt, raw);
            LlmOptDef* def = find_opt_by_short(p, c);
            if (!def) {
                p->short_pos++;
                if (tok[p->short_pos] == '\0') {
                    p->short_pos = 0;
                    p->idx++;
                }
                llm_set_error(400, "unknown option: -%c", c);
                return llm_rt_strdup("?");
            }
            if (def->has_arg == 0) {
                p->short_pos++;
                if (tok[p->short_pos] == '\0') {
                    p->short_pos = 0;
                    p->idx++;
                }
                record_match(def, NULL, 0);
                llm_clear_error();
                return canonical_name(def);
            }
            if (def->has_arg == 2) {
                // Optional arg: attached remainder only, never consumes next argv.
                const char* rem = tok + p->short_pos + 1;
                p->short_pos = 0;
                p->idx++;
                if (*rem != '\0') {
                    set_str_field(&p->cur_val, rem);
                    record_match(def, rem, 1);
                } else {
                    record_match(def, NULL, 0);
                }
                llm_clear_error();
                return canonical_name(def);
            }
            // Required arg (has_arg == 1)
            const char* rem = tok + p->short_pos + 1;
            p->short_pos = 0;
            p->idx++;
            if (*rem != '\0') {
                set_str_field(&p->cur_val, rem);
                record_match(def, rem, 1);
                llm_clear_error();
                return canonical_name(def);
            }
            if (p->idx < p->argc) {
                const char* val = p->argv[p->idx++];
                set_str_field(&p->cur_val, val);
                record_match(def, val, 1);
                llm_clear_error();
                return canonical_name(def);
            }
            llm_set_error(400, "option '-%c' requires an argument", c);
            return llm_rt_strdup(":");
        }

        // After "--", everything is positional.
        if (p->end_of_opts) {
            if (!parser_push_pos(p, tok)) {
                llm_set_error(500, "args next: out of memory");
                return llm_rt_strdup("?");
            }
            p->idx++;
            continue;
        }

        // End-of-options marker "--"
        if (strcmp(tok, "--") == 0) {
            p->end_of_opts = 1;
            p->idx++;
            continue;
        }

        // Long option "--name" or "--name=value"
        if (tok[0] == '-' && tok[1] == '-' && tok[2] != '\0') {
            p->idx++;
            const char* name = tok + 2;
            const char* eq = strchr(name, '=');
            size_t name_len = eq ? (size_t)(eq - name) : strlen(name);
            char* raw = (char*)malloc(name_len + 3);
            if (raw) {
                raw[0] = '-';
                raw[1] = '-';
                memcpy(raw + 2, name, name_len);
                raw[name_len + 2] = '\0';
                set_str_field(&p->cur_opt, raw);
                free(raw);
            }
            LlmOptDef* def = find_opt_by_long(p, name, name_len);
            if (!def) {
                llm_set_error(400, "unknown option: --%.*s", (int)name_len, name);
                return llm_rt_strdup("?");
            }
            if (def->has_arg == 0) {
                if (eq) {
                    llm_set_error(400, "option '--%.*s' does not take an argument", (int)name_len, name);
                    return llm_rt_strdup("?");
                }
                record_match(def, NULL, 0);
                llm_clear_error();
                return canonical_name(def);
            }
            if (def->has_arg == 2) {
                if (eq) {
                    const char* val = eq + 1;
                    set_str_field(&p->cur_val, val);
                    record_match(def, val, 1);
                } else {
                    record_match(def, NULL, 0);
                }
                llm_clear_error();
                return canonical_name(def);
            }
            // Required arg (has_arg == 1)
            if (eq) {
                const char* val = eq + 1;
                set_str_field(&p->cur_val, val);
                record_match(def, val, 1);
                llm_clear_error();
                return canonical_name(def);
            }
            if (p->idx < p->argc) {
                const char* val = p->argv[p->idx++];
                set_str_field(&p->cur_val, val);
                record_match(def, val, 1);
                llm_clear_error();
                return canonical_name(def);
            }
            llm_set_error(400, "option '--%.*s' requires an argument", (int)name_len, name);
            return llm_rt_strdup(":");
        }

        // Short option(s) "-x..." (note: single "-" is positional)
        if (tok[0] == '-' && tok[1] != '\0') {
            p->short_pos = 1;
            continue;
        }

        // Positional argument
        if (!parser_push_pos(p, tok)) {
            llm_set_error(500, "args next: out of memory");
            return llm_rt_strdup("?");
        }
        p->idx++;
    }

    llm_clear_error();
    return llm_rt_strdup("");
}

long args_next(long handle) {
    LlmArgsParser* p = unwrap_parser(handle, "next");
    if (!p) return (long)llm_rt_strdup("");
    pthread_mutex_lock(&p->lock);
    char* res = parser_next_locked(p);
    pthread_mutex_unlock(&p->lock);
    return (long)res;
}

long args_value(long handle) {
    LlmArgsParser* p = unwrap_parser(handle, "value");
    if (!p) return (long)llm_rt_strdup("");
    pthread_mutex_lock(&p->lock);
    char* res = llm_rt_strdup(p->cur_val ? p->cur_val : "");
    pthread_mutex_unlock(&p->lock);
    return (long)res;
}

long args_opt(long handle) {
    LlmArgsParser* p = unwrap_parser(handle, "opt");
    if (!p) return (long)llm_rt_strdup("");
    pthread_mutex_lock(&p->lock);
    char* res = llm_rt_strdup(p->cur_opt ? p->cur_opt : "");
    pthread_mutex_unlock(&p->lock);
    return (long)res;
}

long args_parse(long handle) {
    LlmArgsParser* p = unwrap_parser(handle, "parse");
    if (!p) return 0;
    pthread_mutex_lock(&p->lock);
    for (;;) {
        char* res = parser_next_locked(p);
        if (!res) {
            pthread_mutex_unlock(&p->lock);
            llm_set_error(500, "args parse: out of memory");
            return 0;
        }
        if (res[0] == '\0') {
            llm_drop((long)res);
            pthread_mutex_unlock(&p->lock);
            llm_clear_error();
            return 1;
        }
        if ((res[0] == '?' || res[0] == ':') && res[1] == '\0') {
            llm_drop((long)res);
            pthread_mutex_unlock(&p->lock);
            return 0;
        }
        llm_drop((long)res);
    }
}

long args_has(long handle, long name_ptr) {
    LlmArgsParser* p = unwrap_parser(handle, "has");
    if (!p) return 0;
    const char* name = name_ptr ? (const char*)name_ptr : "";
    pthread_mutex_lock(&p->lock);
    LlmOptDef* def = find_opt_by_any(p, name);
    long res = (def && def->count > 0) ? 1 : 0;
    pthread_mutex_unlock(&p->lock);
    llm_clear_error();
    return res;
}

long args_opt_count(long handle, long name_ptr) {
    LlmArgsParser* p = unwrap_parser(handle, "opt_count");
    if (!p) return 0;
    const char* name = name_ptr ? (const char*)name_ptr : "";
    pthread_mutex_lock(&p->lock);
    LlmOptDef* def = find_opt_by_any(p, name);
    long res = def ? def->count : 0;
    pthread_mutex_unlock(&p->lock);
    llm_clear_error();
    return res;
}

long args_get_opt(long handle, long name_ptr) {
    LlmArgsParser* p = unwrap_parser(handle, "get_opt");
    if (!p) return (long)llm_rt_strdup("");
    const char* name = name_ptr ? (const char*)name_ptr : "";
    pthread_mutex_lock(&p->lock);
    LlmOptDef* def = find_opt_by_any(p, name);
    char* res = llm_rt_strdup((def && def->has_val && def->last_val) ? def->last_val : "");
    pthread_mutex_unlock(&p->lock);
    llm_clear_error();
    return (long)res;
}

long args_get_opt_or(long handle, long name_ptr, long fallback_ptr) {
    LlmArgsParser* p = unwrap_parser(handle, "get_opt_or");
    const char* fb = fallback_ptr ? (const char*)fallback_ptr : "";
    if (!p) return (long)llm_rt_strdup(fb);
    const char* name = name_ptr ? (const char*)name_ptr : "";
    pthread_mutex_lock(&p->lock);
    LlmOptDef* def = find_opt_by_any(p, name);
    char* res = llm_rt_strdup((def && def->has_val && def->last_val) ? def->last_val : fb);
    pthread_mutex_unlock(&p->lock);
    llm_clear_error();
    return (long)res;
}

long args_pos_count(long handle) {
    LlmArgsParser* p = unwrap_parser(handle, "pos_count");
    if (!p) return 0;
    pthread_mutex_lock(&p->lock);
    long res = (long)p->pos_count;
    pthread_mutex_unlock(&p->lock);
    llm_clear_error();
    return res;
}

long args_pos(long handle, long idx) {
    LlmArgsParser* p = unwrap_parser(handle, "pos");
    if (!p) return (long)llm_rt_strdup("");
    pthread_mutex_lock(&p->lock);
    if (idx < 0 || idx >= (long)p->pos_count) {
        int cnt = p->pos_count;
        pthread_mutex_unlock(&p->lock);
        llm_set_error(400, "args pos: index %ld out of range (count=%d)", idx, cnt);
        return (long)llm_rt_strdup("");
    }
    char* res = llm_rt_strdup(p->positionals[idx]);
    pthread_mutex_unlock(&p->lock);
    llm_clear_error();
    return (long)res;
}
