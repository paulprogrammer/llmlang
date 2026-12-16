// Outbound HTTP on libcurl's multi-socket interface, driven through the
// core-tasks reactor.
//
// Each request runs its own multi handle: curl reports the sockets and timer
// it needs (CURLMOPT_SOCKETFUNCTION / CURLMOPT_TIMERFUNCTION), the calling
// task parks in llm_wait_fds until one is ready, and curl_multi_socket_action
// advances the transfer. A carrier-local share handle keeps the connection
// cache, DNS cache and TLS sessions, so tasks on the same carrier reuse
// connections (carriers are threads and tasks are pinned, so a thread-local
// share needs no locking). Outside a task the same code simply blocks in
// poll(). Name resolution never blocks the carrier: libcurl must be built
// with an asynchronous resolver (AsynchDNS), which llm_fetch verifies.
#include "common.h"
#include <curl/curl.h>
#include <errno.h>
#include <poll.h>
#include <ctype.h>

static pthread_once_t g_curl_once = PTHREAD_ONCE_INIT;
static int g_async_dns = 0;

static void curl_init_once(void) {
    curl_global_init(CURL_GLOBAL_DEFAULT);
    curl_version_info_data* v = curl_version_info(CURLVERSION_NOW);
    g_async_dns = (v->features & CURL_VERSION_ASYNCHDNS) != 0;
    if (!g_async_dns) {
        fprintf(stderr, "llmlang runtime: libcurl lacks AsynchDNS; outbound HTTP would block carriers. "
                        "Rebuild curl with the threaded resolver or c-ares.\n");
    }
}

static __thread CURLSH* tl_share = NULL;

static CURLSH* carrier_share(void) {
    if (!tl_share) {
        tl_share = curl_share_init();
        curl_share_setopt(tl_share, CURLSHOPT_SHARE, CURL_LOCK_DATA_DNS);
        curl_share_setopt(tl_share, CURLSHOPT_SHARE, CURL_LOCK_DATA_SSL_SESSION);
        curl_share_setopt(tl_share, CURLSHOPT_SHARE, CURL_LOCK_DATA_CONNECT);
    }
    return tl_share;
}

#define MAX_SOCKS 16

typedef struct {
    curl_socket_t fd[MAX_SOCKS];
    int what[MAX_SOCKS];
    int n;
    long timeout_ms; // -1: no timer
} SockSet;

static int sock_cb(CURL* e, curl_socket_t s, int what, void* userp, void* socketp) {
    (void)e;
    (void)socketp;
    SockSet* set = userp;
    for (int i = 0; i < set->n; i++) {
        if (set->fd[i] == s) {
            if (what == CURL_POLL_REMOVE) {
                set->n--;
                set->fd[i] = set->fd[set->n];
                set->what[i] = set->what[set->n];
            } else {
                set->what[i] = what;
            }
            return 0;
        }
    }
    if (what != CURL_POLL_REMOVE && set->n < MAX_SOCKS) {
        set->fd[set->n] = s;
        set->what[set->n] = what;
        set->n++;
    }
    return 0;
}

static int timer_cb(CURLM* m, long timeout_ms, void* userp) {
    (void)m;
    ((SockSet*)userp)->timeout_ms = timeout_ms;
    return 0;
}

typedef struct {
    unsigned char* data;
    size_t len;
    size_t cap;
    size_t max;
    int overflow;
} Sink;

static size_t write_cb(char* ptr, size_t size, size_t nmemb, void* userp) {
    Sink* s = userp;
    size_t n = size * nmemb;
    if (s->len + n > s->max) {
        s->overflow = 1;
        return 0; // aborts the transfer
    }
    if (s->len + n + 1 > s->cap) {
        size_t nc = s->cap ? s->cap * 2 : 4096;
        while (nc < s->len + n + 1) nc *= 2;
        unsigned char* nd = realloc(s->data, nc);
        if (!nd) return 0;
        s->data = nd;
        s->cap = nc;
    }
    memcpy(s->data + s->len, ptr, n);
    s->len += n;
    return n;
}

typedef struct {
    char* data;
    size_t len;
    size_t cap;
} HeaderSink;

static size_t header_cb(char* ptr, size_t size, size_t nmemb, void* userp) {
    HeaderSink* h = userp;
    size_t n = size * nmemb;
    // A new status line (redirects, 100 Continue) starts a fresh block.
    if (n >= 5 && strncmp(ptr, "HTTP/", 5) == 0) h->len = 0;
    if (h->len + n + 1 > h->cap) {
        size_t nc = h->cap ? h->cap * 2 : 1024;
        while (nc < h->len + n + 1) nc *= 2;
        h->data = realloc(h->data, nc);
        h->cap = nc;
    }
    memcpy(h->data + h->len, ptr, n);
    h->len += n;
    h->data[h->len] = 0;
    return n;
}

typedef struct {
    int fd;
    long offset;
    long remaining;
} Upload;

// Streams an upload body from a file (spooled uploads to GCS). Reads from a
// local disk on the carrier: bounded, page-cache backed and small per call.
static size_t read_cb(char* buf, size_t size, size_t nitems, void* userp) {
    Upload* u = userp;
    size_t want = size * nitems;
    if ((long)want > u->remaining) want = (size_t)u->remaining;
    if (want == 0) return 0;
    ssize_t n;
    do {
        n = pread(u->fd, buf, want, u->offset);
    } while (n < 0 && errno == EINTR);
    if (n < 0) return CURL_READFUNC_ABORT;
    u->offset += n;
    u->remaining -= n;
    return (size_t)n;
}

int llm_fetch(const LlmFetch* rq, LlmFetchResult* res) {
    pthread_once(&g_curl_once, curl_init_once);
    memset(res, 0, sizeof(*res));
    if (!rq || !rq->url) {
        snprintf(res->error, sizeof(res->error), "no url");
        return -1;
    }
    CURL* e = curl_easy_init();
    CURLM* m = curl_multi_init();
    if (!e || !m) {
        if (e) curl_easy_cleanup(e);
        if (m) curl_multi_cleanup(m);
        snprintf(res->error, sizeof(res->error), "curl init failed");
        return -1;
    }
    Sink sink = {.max = rq->max_response ? rq->max_response : (64u << 20)};
    HeaderSink hs = {0};
    Upload up = {.fd = rq->upload_fd, .offset = rq->upload_offset, .remaining = rq->upload_len};
    struct curl_slist* hdrs = NULL;
    for (int i = 0; i < rq->nheaders; i++) hdrs = curl_slist_append(hdrs, rq->headers[i]);
    // No "Expect: 100-continue" round trip: curl would stall up to 1 s for
    // servers that never send the interim response.
    hdrs = curl_slist_append(hdrs, "Expect:");
    long timeout_ms = rq->timeout_ms > 0 ? rq->timeout_ms : 30000;
    const char* method = rq->method ? rq->method : "GET";

    curl_easy_setopt(e, CURLOPT_URL, rq->url);
    curl_easy_setopt(e, CURLOPT_SHARE, carrier_share());
    curl_easy_setopt(e, CURLOPT_NOSIGNAL, 1L);
    curl_easy_setopt(e, CURLOPT_USERAGENT, "llmlang-http-client/1.1");
    curl_easy_setopt(e, CURLOPT_TIMEOUT_MS, timeout_ms);
    curl_easy_setopt(e, CURLOPT_CONNECTTIMEOUT_MS, timeout_ms < 10000 ? timeout_ms : 10000);
    curl_easy_setopt(e, CURLOPT_WRITEFUNCTION, write_cb);
    curl_easy_setopt(e, CURLOPT_WRITEDATA, &sink);
    curl_easy_setopt(e, CURLOPT_HEADERFUNCTION, header_cb);
    curl_easy_setopt(e, CURLOPT_HEADERDATA, &hs);
    curl_easy_setopt(e, CURLOPT_PROTOCOLS_STR, "http,https");
    if (hdrs) curl_easy_setopt(e, CURLOPT_HTTPHEADER, hdrs);

    int has_body = rq->upload_fd >= 0 ? 1 : (rq->body != NULL);
    if (strcmp(method, "GET") == 0 && !has_body) {
        curl_easy_setopt(e, CURLOPT_HTTPGET, 1L);
    } else if (strcmp(method, "HEAD") == 0) {
        curl_easy_setopt(e, CURLOPT_NOBODY, 1L);
    } else {
        if (strcmp(method, "POST") != 0) curl_easy_setopt(e, CURLOPT_CUSTOMREQUEST, method);
        if (rq->upload_fd >= 0) {
            curl_easy_setopt(e, CURLOPT_POST, 1L);
            curl_easy_setopt(e, CURLOPT_READFUNCTION, read_cb);
            curl_easy_setopt(e, CURLOPT_READDATA, &up);
            curl_easy_setopt(e, CURLOPT_POSTFIELDSIZE_LARGE, (curl_off_t)rq->upload_len);
        } else {
            curl_easy_setopt(e, CURLOPT_POST, 1L);
            curl_easy_setopt(e, CURLOPT_POSTFIELDS, rq->body ? (const char*)rq->body : "");
            curl_easy_setopt(e, CURLOPT_POSTFIELDSIZE_LARGE, (curl_off_t)(rq->body ? rq->body_len : 0));
        }
    }

    SockSet set = {.n = 0, .timeout_ms = -1};
    curl_multi_setopt(m, CURLMOPT_SOCKETFUNCTION, sock_cb);
    curl_multi_setopt(m, CURLMOPT_SOCKETDATA, &set);
    curl_multi_setopt(m, CURLMOPT_TIMERFUNCTION, timer_cb);
    curl_multi_setopt(m, CURLMOPT_TIMERDATA, &set);
    curl_multi_add_handle(m, e);

    int running = 0;
    curl_multi_socket_action(m, CURL_SOCKET_TIMEOUT, 0, &running);
    long hard_deadline = llm_monotonic_ns() + (timeout_ms + 5000) * 1000000L;
    CURLcode result = CURLE_OK;
    int finished = 0;
    while (!finished) {
        CURLMsg* msg;
        int left;
        while ((msg = curl_multi_info_read(m, &left))) {
            if (msg->msg == CURLMSG_DONE) {
                result = msg->data.result;
                finished = 1;
            }
        }
        if (finished || !running) break;
        if (llm_monotonic_ns() > hard_deadline) {
            result = CURLE_OPERATION_TIMEDOUT;
            break;
        }
        struct pollfd pfds[MAX_SOCKS];
        int n = set.n;
        for (int i = 0; i < n; i++) {
            pfds[i].fd = set.fd[i];
            pfds[i].events = (short)(((set.what[i] & CURL_POLL_IN) ? POLLIN : 0) | ((set.what[i] & CURL_POLL_OUT) ? POLLOUT : 0));
            pfds[i].revents = 0;
        }
        long wait_ms = set.timeout_ms >= 0 ? set.timeout_ms : 1000;
        if (wait_ms > 1000) wait_ms = 1000;
        int r = n ? llm_wait_fds(pfds, n, llm_monotonic_ns() + wait_ms * 1000000L)
                  : (llm_task_sleep_ns(wait_ms > 0 ? wait_ms * 1000000L : 100000L), 0);
        if (r > 0) {
            for (int i = 0; i < n; i++) {
                if (!pfds[i].revents) continue;
                int ev = 0;
                if (pfds[i].revents & (POLLIN | POLLHUP)) ev |= CURL_CSELECT_IN;
                if (pfds[i].revents & POLLOUT) ev |= CURL_CSELECT_OUT;
                if (pfds[i].revents & (POLLERR | POLLNVAL)) ev |= CURL_CSELECT_ERR;
                curl_multi_socket_action(m, pfds[i].fd, ev, &running);
            }
        } else {
            set.timeout_ms = -1;
            curl_multi_socket_action(m, CURL_SOCKET_TIMEOUT, 0, &running);
        }
    }
    if (!finished) {
        CURLMsg* msg;
        int left;
        while ((msg = curl_multi_info_read(m, &left))) {
            if (msg->msg == CURLMSG_DONE) {
                result = msg->data.result;
                finished = 1;
            }
        }
    }

    long status = 0;
    curl_easy_getinfo(e, CURLINFO_RESPONSE_CODE, &status);
    curl_multi_remove_handle(m, e);
    curl_easy_cleanup(e);
    curl_multi_cleanup(m);
    curl_slist_free_all(hdrs);

    if (result != CURLE_OK || !finished) {
        if (sink.overflow) {
            snprintf(res->error, sizeof(res->error), "response exceeds %zu bytes", sink.max);
        } else {
            snprintf(res->error, sizeof(res->error), "%s", curl_easy_strerror(result != CURLE_OK ? result : CURLE_OPERATION_TIMEDOUT));
        }
        free(sink.data);
        free(hs.data);
        res->status = 0;
        return -1;
    }
    res->status = status;
    res->body = llm_bytes_from(sink.data ? sink.data : (unsigned char*)"", sink.len);
    res->headers = hs.data ? hs.data : strdup("");
    free(sink.data);
    return 0;
}

char* llm_fetch_header(const LlmFetchResult* res, const char* name) {
    if (!res || !res->headers || !name) return NULL;
    size_t nl = strlen(name);
    char* found = NULL;
    const char* p = res->headers;
    while (*p) {
        const char* eol = strstr(p, "\r\n");
        size_t ll = eol ? (size_t)(eol - p) : strlen(p);
        if (ll > nl && strncasecmp(p, name, nl) == 0 && p[nl] == ':') {
            const char* v = p + nl + 1;
            while (*v == ' ' || *v == '\t') v++;
            size_t vl = ll - (size_t)(v - p);
            while (vl > 0 && (v[vl - 1] == ' ' || v[vl - 1] == '\t')) vl--;
            free(found);
            found = strndup(v, vl);
        }
        if (!eol) break;
        p = eol + 2;
    }
    return found;
}

void llm_fetch_free(LlmFetchResult* res) {
    if (!res) return;
    if (res->body) llm_drop((long)res->body);
    free(res->headers);
    res->body = NULL;
    res->headers = NULL;
}

// --- llmlang-facing clients (`http method url body`, http get/post) -------

static long fetch_text(const char* method, const char* url, const char* body) {
    if (!url) return (long)llm_rt_strdup("");
    LlmFetch rq = {.method = method, .url = url, .upload_fd = -1};
    if (body) {
        rq.body = (const unsigned char*)body;
        rq.body_len = strlen(body);
    }
    LlmFetchResult res;
    if (llm_fetch(&rq, &res) != 0) return (long)llm_rt_strdup("");
    long out = (long)llm_rt_strdup((const char*)res.body->data);
    llm_fetch_free(&res);
    return out;
}

// The `http method url body` expression (through the core trampoline).
static long fetch_http_client(long method_ptr, long url_ptr, long body_ptr) {
    const char* method = LLM_MAYBE_PTR(method_ptr) ? (const char*)method_ptr : "GET";
    const char* url = LLM_MAYBE_PTR(url_ptr) ? (const char*)url_ptr : NULL;
    const char* body = LLM_MAYBE_PTR(body_ptr) ? (const char*)body_ptr : NULL;
    if (strcasecmp(method, "GET") == 0 && body && !*body) body = NULL;
    char upper[16];
    size_t i = 0;
    for (; method[i] && i < sizeof(upper) - 1; i++) upper[i] = (char)toupper((unsigned char)method[i]);
    upper[i] = 0;
    return fetch_text(upper, url, body);
}

long http_get(long url_ptr) {
    return fetch_text("GET", LLM_MAYBE_PTR(url_ptr) ? (const char*)url_ptr : NULL, NULL);
}

long http_post(long url_ptr, long body_ptr) {
    return fetch_text("POST", LLM_MAYBE_PTR(url_ptr) ? (const char*)url_ptr : NULL,
                      LLM_MAYBE_PTR(body_ptr) ? (const char*)body_ptr : "");
}

// http fetch method url headers body -> status (response body via fetch_body)
// Kept small for llmlang: returns "<status>\n<body>" as a string, or "" on a
// transport failure. headers: "Name: value" lines separated by \n.
long http_fetch(long method_ptr, long url_ptr, long headers_ptr, long body_ptr) {
    const char* method = LLM_MAYBE_PTR(method_ptr) ? (const char*)method_ptr : "GET";
    const char* url = LLM_MAYBE_PTR(url_ptr) ? (const char*)url_ptr : NULL;
    if (!url) return (long)llm_rt_strdup("");
    const char* hdr_list[32];
    int nh = 0;
    char* hcopy = NULL;
    if (LLM_MAYBE_PTR(headers_ptr) && *(const char*)headers_ptr) {
        hcopy = strdup((const char*)headers_ptr);
        char* save = NULL;
        for (char* t = strtok_r(hcopy, "\n", &save); t && nh < 32; t = strtok_r(NULL, "\n", &save)) {
            if (strchr(t, '\r')) continue;
            hdr_list[nh++] = t;
        }
    }
    LlmFetch rq = {.method = method, .url = url, .headers = hdr_list, .nheaders = nh, .upload_fd = -1};
    const unsigned char* bd;
    size_t bl;
    if (LLM_MAYBE_PTR(body_ptr) && llm_bytes_view(body_ptr, &bd, &bl) && (bl > 0 || strcmp(method, "GET") != 0)) {
        rq.body = bd;
        rq.body_len = bl;
    }
    LlmFetchResult res;
    int rc = llm_fetch(&rq, &res);
    free(hcopy);
    if (rc != 0) return (long)llm_rt_strdup("");
    size_t blen = strlen((const char*)res.body->data);
    char* out = llm_rt_alloc(blen + 16, RT_TYPE_STRING);
    snprintf(out, blen + 16, "%ld\n%s", res.status, (const char*)res.body->data);
    llm_fetch_free(&res);
    return (long)out;
}

// Component init (lib/fetch/component.toml): the core's otel export sends
// through this hook.
void llm_fetch_component_init(void) {
    llm_http_client_hook = fetch_http_client;
}
