// pg: PostgreSQL driver (database driver v2) over libpq's asynchronous API.
//
// Every libpq socket wait goes through llm_wait_fd, so a slow query parks
// only its own task. The one blocking step libpq would otherwise take (DNS
// in PQconnectStart) runs on the blocking pool: we resolve the host
// ourselves and pass the address as hostaddr, which keeps TLS certificate
// checks against the original host name.
//
// Pools are process-wide and keyed by connection URL, because llmlang
// handlers connect per request. PG_POOL_SIZE is therefore the database
// concurrency limit for the whole process: request number size+1 waits up
// to PG_ACQUIRE_TIMEOUT_MS for a connection, then fails with 503.
//
// Outside a transaction each statement leases a connection for exactly that
// statement. `I pg begin` pins one connection to a transaction handle;
// dropping the handle without commit rolls back.
#define _GNU_SOURCE
#include "common.h"
#include "db.h"
#include <arpa/inet.h>
#include <libpq-fe.h>
#include <netdb.h>
#include <poll.h>
#include <pthread.h>
#include <stdarg.h>
#include <stdlib.h>
#include <string.h>

#define BYTEAOID 17
#define BOOLOID 16
#define INT8OID 20
#define INT2OID 21
#define INT4OID 23
#define OIDOID 26

typedef struct PgPool PgPool;

typedef struct PgConn {
    PGconn* pg;
    PgPool* pool;
    long idle_since_ns;
    int broken; // mid-protocol after a timeout or COPY: close, never reuse
    struct PgConn* next;
} PgConn;

struct PgPool {
    char* url;
    pthread_mutex_t m;
    LlmWaitQueue waiters;
    PgConn* idle;
    int open;    // connections open or being opened
    int in_use;
    int waiting;
    int max;
    long acquire_timeout_ms;
    long connect_timeout_ms;
    long statement_timeout_ms;
    long idle_timeout_ns;
    long max_rows;
    long created, timeouts;
    PgPool* next;
};

// A db handle: the pool (autocommit) or a pinned transaction.
typedef struct {
    PgPool* pool;
    PgConn* lease;  // set for transactions
    int tx_open;
    int err_code;
    char* err;
} PgHandle;

static pthread_mutex_t g_pools_m = PTHREAD_MUTEX_INITIALIZER;
static PgPool* g_pools;
static DatabaseDriver pg_tx_driver;

static long env_long(const char* name, long dflt, long lo, long hi) {
    const char* v = getenv(name);
    if (!v || !*v) return dflt;
    char* end;
    long n = strtol(v, &end, 10);
    if (*end || n < lo || n > hi) return dflt;
    return n;
}

static void set_err(PgHandle* h, int code, const char* fmt, ...) __attribute__((format(printf, 3, 4)));
static void set_err(PgHandle* h, int code, const char* fmt, ...) {
    char buf[1024];
    va_list ap;
    va_start(ap, fmt);
    vsnprintf(buf, sizeof buf, fmt, ap);
    va_end(ap);
    // libpq messages end in a newline; trim it.
    size_t n = strlen(buf);
    while (n && (buf[n - 1] == '\n' || buf[n - 1] == ' ')) buf[--n] = 0;
    free(h->err);
    h->err = strdup(buf);
    h->err_code = code;
}

// --- SQLSTATE to HTTP-style code --------------------------------------------
static int map_sqlstate(const char* st) {
    if (!st || strlen(st) != 5) return 500;
    if (!strncmp(st, "23", 2)) return 409;                         // integrity constraint
    if (!strcmp(st, "40001") || !strcmp(st, "40P01")) return 503;  // serialization, deadlock: retry
    if (!strcmp(st, "57014")) return 504;                          // statement timeout / canceled
    if (!strcmp(st, "55P03")) return 503;                          // lock not available
    if (!strncmp(st, "08", 2) || !strncmp(st, "53", 2) || !strncmp(st, "57P", 3)) return 503;
    if (!strncmp(st, "28", 2)) return 503;                         // auth failure: config, not caller
    if (!strncmp(st, "42", 2) || !strncmp(st, "22", 2) || !strncmp(st, "2F", 2)) return 400;
    if (!strcmp(st, "25P02")) return 409;                          // in failed transaction
    return 500;
}

// --- connecting -------------------------------------------------------------
// Up to four addresses, passed to libpq as parallel host/hostaddr lists so
// it keeps its own fallback (localhost often resolves to ::1 first).
typedef struct {
    const char* host;
    char addrs[4 * (INET6_ADDRSTRLEN + 1)];
    char hosts[4 * 256];
    int rc;
} Resolve;

static long resolve_blocking(void* arg) {
    Resolve* r = arg;
    struct addrinfo hints = {0}, *res = NULL;
    hints.ai_socktype = SOCK_STREAM;
    r->rc = getaddrinfo(r->host, NULL, &hints, &res);
    if (r->rc == 0) {
        int n = 0;
        for (struct addrinfo* ai = res; ai && n < 4; ai = ai->ai_next) {
            char one[INET6_ADDRSTRLEN];
            void* a = ai->ai_family == AF_INET ? (void*)&((struct sockaddr_in*)ai->ai_addr)->sin_addr
                                               : (void*)&((struct sockaddr_in6*)ai->ai_addr)->sin6_addr;
            if (!inet_ntop(ai->ai_family, a, one, sizeof one) || strstr(r->addrs, one)) continue;
            if (n++) {
                strcat(r->addrs, ",");
                strcat(r->hosts, ",");
            }
            strcat(r->addrs, one);
            strncat(r->hosts, r->host, 255);
        }
        freeaddrinfo(res);
    }
    return 0;
}

static int is_ip_literal(const char* h) {
    unsigned char buf[16];
    return inet_pton(AF_INET, h, buf) == 1 || inet_pton(AF_INET6, h, buf) == 1;
}

static PGconn* pg_open(PgPool* pool, PgHandle* h) {
    char* perr = NULL;
    PQconninfoOption* opts = PQconninfoParse(pool->url, &perr);
    if (!opts) {
        set_err(h, 400, "pg: invalid connection URL: %s", perr ? perr : "parse error");
        PQfreemem(perr);
        return NULL;
    }
    const char* kw[64];
    const char* val[64];
    int n = 0;
    const char *host = NULL, *hostaddr = NULL, *options = NULL, *appname = NULL, *gss = NULL;
    for (PQconninfoOption* o = opts; o->keyword && n < 58; o++) {
        if (!o->val) continue;
        if (!strcmp(o->keyword, "host")) host = o->val;
        if (!strcmp(o->keyword, "hostaddr")) hostaddr = o->val;
        if (!strcmp(o->keyword, "options")) options = o->val;
        if (!strcmp(o->keyword, "application_name")) appname = o->val;
        if (!strcmp(o->keyword, "gssencmode")) gss = o->val;
        kw[n] = o->keyword;
        val[n++] = o->val;
    }
    Resolve r = {0};
    if (host && !hostaddr && host[0] != '/' && !strchr(host, ',') && !is_ip_literal(host) && strlen(host) < 256) {
        r.host = host;
        llm_rt_blocking(resolve_blocking, &r);
        if (r.rc != 0) {
            set_err(h, 503, "pg: cannot resolve host '%s': %s", host, gai_strerror(r.rc));
            PQconninfoFree(opts);
            return NULL;
        }
        // Replace host with the repeated list matching hostaddr.
        for (int i = 0; i < n; i++)
            if (!strcmp(kw[i], "host")) val[i] = r.hosts;
        kw[n] = "hostaddr";
        val[n++] = r.addrs;
    }
    char opt_buf[96];
    if (!options && pool->statement_timeout_ms > 0) {
        snprintf(opt_buf, sizeof opt_buf, "-c statement_timeout=%ld", pool->statement_timeout_ms);
        kw[n] = "options";
        val[n++] = opt_buf;
    }
    if (!appname) {
        kw[n] = "application_name";
        val[n++] = "llmlang";
    }
    // GSSAPI negotiation can block in Kerberos library calls; opt in only.
    if (!gss) {
        kw[n] = "gssencmode";
        val[n++] = "disable";
    }
    kw[n] = NULL;
    val[n] = NULL;

    PGconn* c = PQconnectStartParams(kw, val, 0);
    PQconninfoFree(opts);
    if (!c) {
        set_err(h, 503, "pg: out of memory");
        return NULL;
    }
    long deadline = llm_monotonic_ns() + pool->connect_timeout_ms * 1000000L;
    PostgresPollingStatusType st = PGRES_POLLING_WRITING;
    while (PQstatus(c) != CONNECTION_BAD) {
        if (st == PGRES_POLLING_OK) break;
        int ev = st == PGRES_POLLING_READING ? LLM_WAIT_READ : LLM_WAIT_WRITE;
        int w = llm_wait_fd(PQsocket(c), ev, deadline);
        if (w == 0) {
            set_err(h, 503, "pg: connect timed out after %ld ms", pool->connect_timeout_ms);
            PQfinish(c);
            return NULL;
        }
        st = PQconnectPoll(c);
        if (st == PGRES_POLLING_FAILED) break;
    }
    if (PQstatus(c) != CONNECTION_OK) {
        set_err(h, 503, "pg: connection failed: %s", PQerrorMessage(c));
        PQfinish(c);
        return NULL;
    }
    PQsetnonblocking(c, 1);
    return c;
}

// --- pool -------------------------------------------------------------------
// An idle pooled connection should have nothing to read: the pool never
// LISTENs. If the server ended the backend (restart, failover,
// pg_terminate_backend) its FATAL message and EOF are waiting. Checking
// before any statement is sent lets us discard it with no risk of running a
// statement twice. Over TLS libpq would consume that FATAL as a notice and
// still report CONNECTION_OK, so readable means dead.
static int conn_alive(PGconn* pg) {
    if (PQstatus(pg) != CONNECTION_OK) return 0;
    struct pollfd p = {PQsocket(pg), POLLIN, 0};
    return poll(&p, 1, 0) == 0;
}

static PgPool* pool_get(const char* url) {
    pthread_mutex_lock(&g_pools_m);
    PgPool* p = g_pools;
    while (p && strcmp(p->url, url)) p = p->next;
    if (!p) {
        p = calloc(1, sizeof *p);
        p->url = strdup(url);
        pthread_mutex_init(&p->m, NULL);
        p->max = (int)env_long("PG_POOL_SIZE", 10, 1, 10000);
        p->acquire_timeout_ms = env_long("PG_ACQUIRE_TIMEOUT_MS", 5000, 0, 600000);
        p->connect_timeout_ms = env_long("PG_CONNECT_TIMEOUT_MS", 5000, 100, 600000);
        p->statement_timeout_ms = env_long("PG_STATEMENT_TIMEOUT_MS", 30000, 0, 86400000);
        p->idle_timeout_ns = env_long("PG_IDLE_TIMEOUT_S", 300, 1, 86400) * 1000000000L;
        p->max_rows = env_long("PG_MAX_ROWS", 100000, 1, 100000000);
        p->next = g_pools;
        g_pools = p;
    }
    pthread_mutex_unlock(&g_pools_m);
    return p;
}

static PgConn* pool_acquire(PgPool* p, PgHandle* h) {
    long deadline = llm_monotonic_ns() + p->acquire_timeout_ms * 1000000L;
    pthread_mutex_lock(&p->m);
    for (;;) {
        while (p->idle) {
            PgConn* c = p->idle;
            p->idle = c->next;
            // Stale or broken connections are closed here, not handed out.
            if (llm_monotonic_ns() - c->idle_since_ns > p->idle_timeout_ns || !conn_alive(c->pg)) {
                p->open--;
                pthread_mutex_unlock(&p->m);
                PQfinish(c->pg);
                free(c);
                pthread_mutex_lock(&p->m);
                continue;
            }
            p->in_use++;
            pthread_mutex_unlock(&p->m);
            return c;
        }
        if (p->open < p->max) {
            p->open++;
            p->in_use++;
            pthread_mutex_unlock(&p->m);
            PGconn* pg = pg_open(p, h);
            pthread_mutex_lock(&p->m);
            if (!pg) {
                p->open--;
                p->in_use--;
                llm_waitq_signal(&p->waiters); // let a waiter try in our place
                pthread_mutex_unlock(&p->m);
                return NULL;
            }
            p->created++;
            pthread_mutex_unlock(&p->m);
            PgConn* c = calloc(1, sizeof *c);
            c->pg = pg;
            c->pool = p;
            return c;
        }
        p->waiting++;
        int ok = llm_waitq_wait(&p->waiters, &p->m, deadline);
        p->waiting--;
        if (!ok && llm_monotonic_ns() >= deadline) {
            p->timeouts++;
            pthread_mutex_unlock(&p->m);
            set_err(h, 503, "pg: pool exhausted: all %d connections busy for %ld ms (PG_POOL_SIZE)", p->max,
                    p->acquire_timeout_ms);
            return NULL;
        }
    }
}

// Returns a connection. Anything not idle and healthy is closed, so a
// connection left mid-transaction never reaches the next request.
static void pool_release(PgConn* c) {
    PgPool* p = c->pool;
    int healthy = !c->broken && PQstatus(c->pg) == CONNECTION_OK && PQtransactionStatus(c->pg) == PQTRANS_IDLE;
    pthread_mutex_lock(&p->m);
    p->in_use--;
    if (healthy) {
        c->idle_since_ns = llm_monotonic_ns();
        c->next = p->idle;
        p->idle = c;
    } else {
        p->open--;
    }
    llm_waitq_signal(&p->waiters);
    pthread_mutex_unlock(&p->m);
    if (!healthy) {
        PQfinish(c->pg);
        free(c);
    }
}

// --- placeholders and parameters ---------------------------------------------
// Rewrites SQLite-style ? placeholders to $n (outside literals, quoted
// identifiers, comments and dollar quotes) so the same SQL runs on both
// drivers. Numbered ?N (from named :name parameters) becomes $N. SQL that
// already uses $n is left alone; that is also the escape hatch for jsonb's ?
// operators. Returns the parameter count.
// `used` (when not NULL) marks which numbered parameters ($N or ?N) appear,
// for N up to used_cap; sequential ? parameters are all used.
#define PG_USED_CAP 256
static int scan_sql(const char* sql, char** out, unsigned char* used) {
    size_t n = strlen(sql);
    int has_dollar_param = 0, maxn = 0, q = 0, q_numbered = 0;
    // First pass: detect $n parameters outside quoted regions.
    for (int pass = 0; pass < 2; pass++) {
        char* o = pass ? malloc(n * 4 + 1) : NULL;
        size_t j = 0;
        if (pass) *out = o;
        for (size_t i = 0; i < n;) {
            char ch = sql[i];
            size_t start = i;
            if (ch == '\'' || ch == '"') {
                i++;
                while (i < n && !(sql[i] == ch && (i + 1 >= n || sql[i + 1] != ch))) i += (sql[i] == ch) ? 2 : 1;
                i++;
            } else if (ch == '-' && i + 1 < n && sql[i + 1] == '-') {
                while (i < n && sql[i] != '\n') i++;
            } else if (ch == '/' && i + 1 < n && sql[i + 1] == '*') {
                i += 2;
                while (i + 1 < n && !(sql[i] == '*' && sql[i + 1] == '/')) i++;
                i += 2;
            } else if (ch == '$' && i + 1 < n && sql[i + 1] >= '0' && sql[i + 1] <= '9') {
                int k = 0;
                i++;
                while (i < n && sql[i] >= '0' && sql[i] <= '9') k = k * 10 + (sql[i++] - '0');
                has_dollar_param = 1;
                if (k > maxn) maxn = k;
                if (used && k >= 1 && k <= PG_USED_CAP) used[k - 1] = 1;
            } else if (ch == '$') {
                // Dollar quote: $tag$ ... $tag$
                size_t t = i + 1;
                while (t < n && (sql[t] == '_' || ((sql[t] | 32) >= 'a' && (sql[t] | 32) <= 'z') || (sql[t] >= '0' && sql[t] <= '9'))) t++;
                if (t < n && sql[t] == '$') {
                    size_t taglen = t - i + 1;
                    i = t + 1;
                    while (i < n && strncmp(sql + i, sql + start, taglen)) i++;
                    i += taglen;
                } else {
                    i++;
                }
            } else if (ch == '?' && i + 1 < n && sql[i + 1] >= '0' && sql[i + 1] <= '9') {
                int k = 0;
                i++;
                while (i < n && sql[i] >= '0' && sql[i] <= '9') k = k * 10 + (sql[i++] - '0');
                if (pass == 0 && k > q_numbered) q_numbered = k;
                if (pass == 0 && used && k >= 1 && k <= PG_USED_CAP) used[k - 1] = 1;
                if (pass == 1 && !has_dollar_param) {
                    j += (size_t)sprintf(o + j, "$%d", k);
                    continue;
                }
            } else if (ch == '?' && pass == 1 && !has_dollar_param) {
                j += (size_t)sprintf(o + j, "$%d", ++q);
                i++;
                continue;
            } else if (ch == '?' && pass == 0) {
                q++;
                i++;
            } else {
                i++;
            }
            if (i > n) i = n;
            if (pass) {
                memcpy(o + j, sql + start, i - start);
                j += i - start;
            }
        }
        if (pass) o[j] = 0;
        if (pass == 0 && has_dollar_param) {
            *out = strdup(sql);
            return maxn;
        }
        if (pass == 0) q = 0;
    }
    return q_numbered > q ? q_numbered : q;
}

typedef struct {
    int n;
    const char** values;
    int* lengths;
    int* formats;
    Oid* types;
    char** owned;
} PgParams;

static void params_build(PgParams* pp, long params_soa, int n) {
    pp->n = n;
    pp->values = calloc((size_t)n + 1, sizeof(char*));
    pp->lengths = calloc((size_t)n + 1, sizeof(int));
    pp->formats = calloc((size_t)n + 1, sizeof(int));
    pp->types = calloc((size_t)n + 1, sizeof(Oid));
    pp->owned = calloc((size_t)n + 1, sizeof(char*));
    for (int i = 0; i < n; i++) {
        long v = db_param(params_soa, i);
        switch (db_param_kind(v)) {
            case DB_PARAM_NULL:
                break;
            case DB_PARAM_BYTES: {
                const unsigned char* p;
                size_t len;
                llm_bytes_view(v, &p, &len);
                pp->values[i] = (const char*)p;
                pp->lengths[i] = (int)len;
                pp->formats[i] = 1;
                pp->types[i] = BYTEAOID;
                break;
            }
            case DB_PARAM_TEXT:
                pp->values[i] = (const char*)v;
                break;
            default:
                pp->owned[i] = malloc(24);
                snprintf(pp->owned[i], 24, "%ld", v);
                pp->values[i] = pp->owned[i];
        }
    }
}

static void params_free(PgParams* pp) {
    for (int i = 0; i < pp->n; i++) free(pp->owned[i]);
    free(pp->values);
    free(pp->lengths);
    free(pp->formats);
    free(pp->types);
    free(pp->owned);
}

// --- running a statement ----------------------------------------------------
// Sends one statement and collects its result without blocking the carrier.
// On a transport failure the connection is marked broken (closed on release).
static PGresult* run(PgHandle* h, PgConn* c, const char* sql, long params_soa) {
    char* text = NULL;
    unsigned char used[PG_USED_CAP] = {0};
    int n = scan_sql(sql, &text, used);
    if (n > 0 && !params_soa) {
        free(text);
        set_err(h, 400, "pg: statement has %d parameters but no parameter shape was passed", n);
        return NULL;
    }
    PgParams pp;
    params_build(&pp, params_soa, n);
    // Named parameters number by field position, so a statement may skip
    // some ($2 without $1). The server cannot infer a type for a parameter
    // it never sees: send those as NULL text.
    int numbered = 0;
    for (int i = 0; i < n && i < PG_USED_CAP; i++) numbered |= used[i];
    for (int i = 0; numbered && i < n && i < PG_USED_CAP; i++) {
        if (!used[i]) {
            pp.values[i] = NULL;
            pp.lengths[i] = 0;
            pp.formats[i] = 0;
            pp.types[i] = 25; // text
        }
    }
    PGconn* pg = c->pg;
    int sent = PQsendQueryParams(pg, text, n, pp.types, pp.values, pp.lengths, pp.formats, 0);
    params_free(&pp);
    free(text);
    long st = c->pool->statement_timeout_ms;
    // Client-side backstop: the server's statement_timeout fires first.
    long deadline = st > 0 ? llm_monotonic_ns() + (st + 10000) * 1000000L : 0;
    if (!sent) goto transport;
    for (;;) {
        int f = PQflush(pg);
        if (f == 0) break;
        if (f < 0) goto transport;
        int w = llm_wait_fd(PQsocket(pg), LLM_WAIT_READ | LLM_WAIT_WRITE, deadline);
        if (w == 0) goto timeout;
        if ((w & LLM_WAIT_READ) && !PQconsumeInput(pg)) goto transport;
    }
    PGresult* keep = NULL;
    for (;;) {
        while (PQisBusy(pg)) {
            int w = llm_wait_fd(PQsocket(pg), LLM_WAIT_READ, deadline);
            if (w == 0) {
                PQclear(keep);
                goto timeout;
            }
            if (!PQconsumeInput(pg)) {
                PQclear(keep);
                goto transport;
            }
        }
        PGresult* r = PQgetResult(pg);
        if (!r) break;
        ExecStatusType s = PQresultStatus(r);
        int is_err = s == PGRES_FATAL_ERROR || s == PGRES_BAD_RESPONSE;
        if (!keep || is_err) {
            if (keep && PQresultStatus(keep) == PGRES_FATAL_ERROR) {
                PQclear(r); // keep the first error
            } else {
                PQclear(keep);
                keep = r;
            }
        } else {
            PQclear(r);
        }
    }
    if (!keep) {
        set_err(h, 500, "pg: no result");
        return NULL;
    }
    ExecStatusType s = PQresultStatus(keep);
    if (s == PGRES_FATAL_ERROR || s == PGRES_BAD_RESPONSE || s == PGRES_NONFATAL_ERROR) {
        const char* state = PQresultErrorField(keep, PG_DIAG_SQLSTATE);
        set_err(h, map_sqlstate(state), "pg: %s: %s", state ? state : "?????", PQresultErrorMessage(keep));
        PQclear(keep);
        return NULL;
    }
    if (s == PGRES_COPY_IN || s == PGRES_COPY_OUT || s == PGRES_COPY_BOTH) {
        set_err(h, 400, "pg: COPY is not supported");
        PQclear(keep);
        c->broken = 1; // the protocol is mid-COPY
        return NULL;
    }
    return keep;
timeout:
    set_err(h, 504, "pg: no response from the server within %ld ms", st + 10000);
    // The connection is mid-statement: close it rather than resynchronize.
    c->broken = 1;
    return NULL;
transport:
    set_err(h, 503, "pg: connection lost: %s", PQerrorMessage(pg));
    return NULL;
}

// Autocommit statements run alone on a leased connection. A program that
// sends BEGIN this way would leave the connection mid-transaction for the
// next request: reject and roll back instead.
static PGresult* run_leased(PgHandle* h, const char* sql, long params_soa, PgConn** used) {
    if (!h->pool) return NULL; // bad URL: keep the error set at connect
    PgConn* c = h->lease;
    if (h->lease && !h->tx_open) {
        set_err(h, 409, "pg: transaction already committed or rolled back");
        return NULL;
    }
    if (!c) {
        c = pool_acquire(h->pool, h);
        if (!c) return NULL;
    }
    PGresult* r = run(h, c, sql, params_soa);
    if (!h->lease && !c->broken) {
        PGTransactionStatusType ts = PQtransactionStatus(c->pg);
        if (ts == PQTRANS_INTRANS || ts == PQTRANS_INERROR) {
            PQclear(r);
            r = NULL;
            PGresult* rb = run(h, c, "ROLLBACK", 0);
            PQclear(rb);
            set_err(h, 400, "pg: transaction control outside a transaction handle; use I pg begin");
        }
    }
    if (!h->lease) {
        pool_release(c);
        c = NULL;
    }
    if (used) *used = c;
    return r;
}

// Columns cell_value returns as plain integers (never allocated).
static int cell_is_int(PGresult* r, int col) {
    switch (PQftype(r, col)) {
        case INT2OID:
        case INT4OID:
        case INT8OID:
        case OIDOID:
        case BOOLOID:
            return 1;
        default:
            return 0;
    }
}

static long cell_value(PGresult* r, int row, int col) {
    if (PQgetisnull(r, row, col)) return llm_db_null();
    const char* v = PQgetvalue(r, row, col);
    switch (PQftype(r, col)) {
        case INT2OID:
        case INT4OID:
        case INT8OID:
        case OIDOID:
            return strtol(v, NULL, 10);
        case BOOLOID:
            return v[0] == 't';
        case BYTEAOID: {
            size_t len = 0;
            unsigned char* raw = PQunescapeBytea((const unsigned char*)v, &len);
            long b = (long)llm_bytes_from(raw, len);
            PQfreemem(raw);
            return b;
        }
        default:
            // text, numeric, float, timestamp, uuid, json...: server text form.
            return (long)llm_rt_strdup(v);
    }
}

// --- driver entry points --------------------------------------------------
static long pg_connect_impl(const char* url) {
    // Connecting is lazy (the pool opens connections on first use), so
    // configuration errors also surface at first use, where the program
    // checks for them, carrying their own message.
    PgHandle* h = calloc(1, sizeof *h);
    if (strncmp(url, "postgresql://", 13) && strncmp(url, "postgres://", 11)) {
        set_err(h, 400, "pg: URL must start with postgresql:// or postgres://");
        return (long)h;
    }
    h->pool = pool_get(url);
    return (long)h;
}

static long pg_query_impl(long hv, const char* sql, const char* fields_csv, long params_soa) {
    PgHandle* h = (PgHandle*)hv;
    PGresult* r = run_leased(h, sql, params_soa, NULL);
    if (!r) return 0;
    int nfields = 0;
    for (const char* p = fields_csv; *p; p++) nfields += *p == ',';
    nfields += *fields_csv ? 1 : 0;
    long rows = PQntuples(r);
    if (rows > h->pool->max_rows) {
        set_err(h, 413, "pg: %ld rows exceed PG_MAX_ROWS=%ld; add LIMIT/OFFSET", rows, h->pool->max_rows);
        PQclear(r);
        return 0;
    }
    int ncols = PQnfields(r);
    DbRows out;
    db_rows_init(&out, nfields);
    long* row = calloc((size_t)nfields + 1, sizeof(long));
    unsigned char* owned = calloc((size_t)nfields + 1, 1);
    for (int i = 0; i < rows; i++) {
        for (int c = 0; c < nfields; c++) {
            row[c] = c < ncols ? cell_value(r, i, c) : llm_db_null();
            owned[c] = !(c < ncols && !PQgetisnull(r, i, c) && cell_is_int(r, c));
        }
        db_rows_add(&out, row, owned);
    }
    free(owned);
    free(row);
    PQclear(r);
    return db_rows_finish(&out);
}

static long pg_exec_impl(long hv, const char* sql, long params_soa) {
    PgHandle* h = (PgHandle*)hv;
    PGresult* r = run_leased(h, sql, params_soa, NULL);
    if (!r) return -1;
    const char* n = PQcmdTuples(r);
    long affected = n && *n ? strtol(n, NULL, 10) : 0;
    PQclear(r);
    return affected;
}

static void pg_close_impl(long hv) {
    PgHandle* h = (PgHandle*)hv;
    if (!h) return;
    if (h->lease) {
        if (h->tx_open && !h->lease->broken) {
            PGresult* r = run(h, h->lease, "ROLLBACK", 0);
            PQclear(r);
        }
        pool_release(h->lease);
    }
    free(h->err);
    free(h);
}

static const char* pg_error_impl(long hv) {
    PgHandle* h = (PgHandle*)hv;
    return h && h->err ? h->err : "";
}

static int pg_error_code_impl(long hv) {
    PgHandle* h = (PgHandle*)hv;
    return h && h->err_code ? h->err_code : 500;
}

static DatabaseDriver pg_driver = {
    .name = "postgresql",
    .connect = pg_connect_impl,
    .query = pg_query_impl,
    .exec = pg_exec_impl,
    .close = pg_close_impl,
    .get_error = pg_error_impl,
    .error_code = pg_error_code_impl,
};

static DatabaseDriver pg_alias_driver = {
    .name = "postgres",
    .connect = pg_connect_impl,
    .query = pg_query_impl,
    .exec = pg_exec_impl,
    .close = pg_close_impl,
    .get_error = pg_error_impl,
    .error_code = pg_error_code_impl,
};

// Transactions use the same functions; only the handle differs (lease set).
static DatabaseDriver pg_tx_driver = {
    .name = "postgresql-tx",
    .connect = NULL,
    .query = pg_query_impl,
    .exec = pg_exec_impl,
    .close = pg_close_impl,
    .get_error = pg_error_impl,
    .error_code = pg_error_code_impl,
};

void pg_register(void) {
    db_register_driver(&pg_driver);
    db_register_driver(&pg_alias_driver);
}

// --- llmlang interface (pg.llmi) -----------------------------------------
long pg_enabled(void) {
    return 1;
}

// The raw driver handle inside an llmlang db handle (first fields of
// LlmDbConn in db.c: int type, DatabaseDriver* driver, long conn).
typedef struct {
    int type;
    DatabaseDriver* driver;
    long conn;
} DbView;

static PgHandle* handle_of(long db, int want_tx) {
    if (!llm_rt_is_type(db, RT_TYPE_DB)) return NULL;
    DbView* v = (DbView*)db;
    if (want_tx ? v->driver != &pg_tx_driver : (v->driver != &pg_driver && v->driver != &pg_alias_driver)) return NULL;
    return (PgHandle*)v->conn;
}

long pg_begin(long db) {
    if (db == 0 && llm_error_code()) return 0; // keep connect's error
    PgHandle* pool_h = handle_of(db, 0);
    if (pool_h && !pool_h->pool) {
        llm_set_error(pool_h->err_code, "%s", pool_h->err);
        return 0;
    }
    if (!pool_h) {
        llm_set_error(400, "pg begin: expected a postgresql connection from db connect");
        return 0;
    }
    PgHandle* h = calloc(1, sizeof *h);
    h->pool = pool_h->pool;
    h->lease = pool_acquire(h->pool, h);
    if (!h->lease) {
        llm_set_error(h->err_code, "%s", h->err);
        pg_close_impl((long)h);
        return 0;
    }
    h->tx_open = 1;
    PGresult* r = run(h, h->lease, "BEGIN", 0);
    if (!r) {
        llm_set_error(h->err_code, "%s", h->err);
        h->tx_open = 0;
        pg_close_impl((long)h);
        return 0;
    }
    PQclear(r);
    llm_clear_error();
    return llm_db_wrap(&pg_tx_driver, (long)h);
}

static long finish_tx(long tx, const char* verb) {
    PgHandle* h = handle_of(tx, 1);
    if (!h) {
        llm_set_error(400, "pg %s: expected a transaction from pg begin", verb);
        return 0;
    }
    if (!h->tx_open) {
        llm_set_error(409, "pg %s: transaction already finished", verb);
        return 0;
    }
    h->tx_open = 0;
    PGresult* r = run(h, h->lease, verb[0] == 'c' ? "COMMIT" : "ROLLBACK", 0);
    if (!r) {
        llm_set_error(h->err_code, "%s", h->err);
        return 0;
    }
    // COMMIT of a transaction that hit an error reports ROLLBACK.
    int rolled_back = verb[0] == 'c' && !strcmp(PQcmdStatus(r), "ROLLBACK");
    PQclear(r);
    if (rolled_back) {
        llm_set_error(409, "pg commit: transaction had failed and was rolled back");
        return 0;
    }
    llm_clear_error();
    return 1;
}

long pg_commit(long tx) {
    return finish_tx(tx, "commit");
}

long pg_rollback(long tx) {
    return finish_tx(tx, "rollback");
}

long pg_stats(long db) {
    PgHandle* h = handle_of(db, 0);
    if (!h) h = handle_of(db, 1);
    if (!h) {
        llm_set_error(400, "pg stats: expected a postgresql connection");
        return 0;
    }
    PgPool* p = h->pool;
    if (!p) {
        llm_set_error(h->err_code, "%s", h->err);
        return 0;
    }
    char buf[256];
    pthread_mutex_lock(&p->m);
    int idle = 0;
    for (PgConn* c = p->idle; c; c = c->next) idle++;
    snprintf(buf, sizeof buf,
             "{\"max\":%d,\"open\":%d,\"idle\":%d,\"in_use\":%d,\"waiting\":%d,\"created\":%ld,\"timeouts\":%ld}", p->max,
             p->open, idle, p->in_use, p->waiting, p->created, p->timeouts);
    pthread_mutex_unlock(&p->m);
    return (long)llm_rt_strdup(buf);
}
