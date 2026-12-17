// core-http-server: HTTP/1.1 server on core-tasks.
//
// `rt` programs call http serve_rt: an acceptor task hands each accepted
// connection to its own task (round-robin over carriers), which serves
// keep-alive requests one after another and calls the generated dispatcher
// for each. Request heads, bodies, idle keep-alive gaps and writes each have
// their own deadline, request bodies are read lazily (streamed by
// components, or buffered by `srv 3`), and bodies above max_body are refused
// with 413 before any handler runs. The legacy `( server` accept path uses
// the same parser and limits but serves one request per connection.
#define _GNU_SOURCE
#include "common.h"
#include <sys/socket.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <arpa/inet.h>
#include <fcntl.h>
#include <errno.h>
#include <signal.h>
#include <poll.h>
#include "cJSON.h"
#include "picohttpparser.h"

#ifndef MSG_NOSIGNAL
#define MSG_NOSIGNAL 0
#endif

static void ctx_free_all(HttpRequest* req);

const LlmTlsOps* llm_tls_ops = NULL;
long (*llm_http_client_hook)(long method_ptr, long url_ptr, long body_ptr) = NULL;

void llm_tls_register(const LlmTlsOps* ops) {
    llm_tls_ops = ops;
}

// Target of the `http method url body` expression. The compiler calls it
// directly; the fetch component (linked whenever the source uses `http`)
// provides the implementation.
long llm_http_client(long method_ptr, long url_ptr, long body_ptr) {
    if (!llm_http_client_hook) {
        llm_set_error(501, "http: outbound HTTP needs the fetch component");
        return 0;
    }
    return llm_http_client_hook(method_ptr, url_ptr, body_ptr);
}

struct HttpConn {
    int fd;
    void* tls_ctx;
    char* buf;
    size_t len;
    size_t cap;
    HttpServer* server;
    int close_after;
    int responded;
    long requests;
    HttpRequest* current; // the request being dispatched, for the panic hook
    // Transport / connection metadata exposed lazily via read-only conn.* ctx keys.
    char peer_ip[INET6_ADDRSTRLEN];
    int peer_port;
    int local_port;
    int protocol_major; // 1 for HTTP/1.x (minor on HttpRequest); 2/3 for HTTP/2 & HTTP/3
};

#define MS(x) ((long)(x) * 1000000L)

static long env_ms(const char* name, long dflt) {
    const char* v = getenv(name);
    if (!v || !*v) return dflt;
    char* end;
    long n = strtol(v, &end, 10);
    return (*end || n <= 0) ? dflt : n;
}

static void server_defaults(HttpServer* s) {
    s->max_body = env_ms("LLM_HTTP_MAX_BODY", 10L * 1024 * 1024);
    s->max_header = env_ms("LLM_HTTP_MAX_HEADER", 64L * 1024);
    s->header_timeout_ms = env_ms("LLM_HTTP_HEADER_TIMEOUT_MS", 10000);
    s->body_timeout_ms = env_ms("LLM_HTTP_BODY_TIMEOUT_MS", 30000);
    s->idle_timeout_ms = env_ms("LLM_HTTP_IDLE_TIMEOUT_MS", 5000);
    s->write_timeout_ms = env_ms("LLM_HTTP_WRITE_TIMEOUT_MS", 30000);
    s->max_connections = env_ms("LLM_HTTP_MAX_CONNECTIONS", 1024);
    s->drain_ms = env_ms("LLM_HTTP_DRAIN_MS", 10000);
}

int llm_is_http_request(long v) {
    return llm_rt_is_type(v, RT_TYPE_SOCKET) && ((HttpRequest*)v)->type == 2;
}

static int is_server(long v) {
    return llm_rt_is_type(v, RT_TYPE_SOCKET) && ((HttpServer*)v)->type == 1;
}

// ---------------------------------------------------------------------------
// Connection I/O
// ---------------------------------------------------------------------------
static void conn_set_peer(HttpConn* c, const struct sockaddr_storage* peer, socklen_t peer_len) {
    c->peer_ip[0] = '\0';
    c->peer_port = 0;
    if (!peer || peer_len == 0) return;
    if (peer->ss_family == AF_INET && peer_len >= (socklen_t)sizeof(struct sockaddr_in)) {
        const struct sockaddr_in* in = (const struct sockaddr_in*)peer;
        inet_ntop(AF_INET, &in->sin_addr, c->peer_ip, sizeof(c->peer_ip));
        c->peer_port = (int)ntohs(in->sin_port);
    } else if (peer->ss_family == AF_INET6 && peer_len >= (socklen_t)sizeof(struct sockaddr_in6)) {
        const struct sockaddr_in6* in6 = (const struct sockaddr_in6*)peer;
        inet_ntop(AF_INET6, &in6->sin6_addr, c->peer_ip, sizeof(c->peer_ip));
        c->peer_port = (int)ntohs(in6->sin6_port);
    }
}

static HttpConn* conn_new(int fd, HttpServer* server, const struct sockaddr_storage* peer, socklen_t peer_len) {
    HttpConn* c = calloc(1, sizeof(HttpConn));
    if (!c) return NULL;
    c->fd = fd;
    c->server = server;
    c->local_port = server ? server->local_port : 0;
    c->protocol_major = 1;
    conn_set_peer(c, peer, peer_len);
    c->cap = 8192;
    c->buf = malloc(c->cap);
    if (!c->buf) {
        free(c);
        return NULL;
    }
    int flags = fcntl(fd, F_GETFL, 0);
    fcntl(fd, F_SETFL, flags | O_NONBLOCK);
    int one = 1;
    setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one));
    return c;
}

static void conn_free(HttpConn* c) {
    if (!c) return;
    if (c->tls_ctx) llm_drop((long)c->tls_ctx);
    if (c->fd >= 0) close(c->fd);
    free(c->buf);
    free(c);
}

// Reads more bytes into the connection buffer. Returns bytes read, 0 on EOF,
// -1 on error and -2 on deadline.
static long conn_fill(HttpConn* c, long deadline) {
    if (c->len + 4096 > c->cap) {
        size_t ncap = c->cap * 2;
        while (c->len + 4096 > ncap) ncap *= 2;
        char* nb = realloc(c->buf, ncap);
        if (!nb) return -1;
        c->buf = nb;
        c->cap = ncap;
    }
    for (;;) {
        ssize_t n;
        if (c->tls_ctx) {
            n = llm_tls_ops->read(c->tls_ctx, (unsigned char*)c->buf + c->len, c->cap - c->len);
        } else {
            n = read(c->fd, c->buf + c->len, c->cap - c->len);
        }
        if (n > 0) {
            c->len += (size_t)n;
            return n;
        }
        if (n == 0) return 0;
        if (errno == EINTR) continue;
        if (errno != EAGAIN && errno != EWOULDBLOCK) return -1;
        int r = llm_wait_fd(c->fd, LLM_WAIT_READ, deadline);
        if (r == 0) return -2;
        if (r < 0) return -1;
    }
}

static int conn_write_all(HttpConn* c, const void* data, size_t len) {
    const unsigned char* p = data;
    long deadline = llm_monotonic_ns() + MS(c->server ? c->server->write_timeout_ms : 30000);
    while (len > 0) {
        ssize_t n;
        if (c->tls_ctx) {
            n = llm_tls_ops->write(c->tls_ctx, p, len);
        } else {
            n = send(c->fd, p, len, MSG_NOSIGNAL);
        }
        if (n > 0) {
            p += n;
            len -= (size_t)n;
            continue;
        }
        if (n < 0 && errno == EINTR) continue;
        if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
            // TLS may need to read (renegotiation) to make progress.
            int r = llm_wait_fd(c->fd, LLM_WAIT_WRITE | (c->tls_ctx ? LLM_WAIT_READ : 0), deadline);
            if (r <= 0) return 0;
            continue;
        }
        return 0;
    }
    return 1;
}

static void conn_consume(HttpConn* c, size_t n) {
    if (n >= c->len) {
        c->len = 0;
        return;
    }
    memmove(c->buf, c->buf + n, c->len - n);
    c->len -= n;
}

// ---------------------------------------------------------------------------
// Responses
// ---------------------------------------------------------------------------
static const char* reason_phrase(int status) {
    switch (status) {
        case 100: return "Continue";
        case 200: return "OK";
        case 201: return "Created";
        case 202: return "Accepted";
        case 204: return "No Content";
        case 301: return "Moved Permanently";
        case 302: return "Found";
        case 304: return "Not Modified";
        case 400: return "Bad Request";
        case 401: return "Unauthorized";
        case 403: return "Forbidden";
        case 404: return "Not Found";
        case 405: return "Method Not Allowed";
        case 408: return "Request Timeout";
        case 409: return "Conflict";
        case 411: return "Length Required";
        case 413: return "Content Too Large";
        case 415: return "Unsupported Media Type";
        case 417: return "Expectation Failed";
        case 422: return "Unprocessable Content";
        case 429: return "Too Many Requests";
        case 431: return "Request Header Fields Too Large";
        case 500: return "Internal Server Error";
        case 501: return "Not Implemented";
        case 502: return "Bad Gateway";
        case 503: return "Service Unavailable";
        case 504: return "Gateway Timeout";
        default: return "Status";
    }
}

static int has_header_line(const char* headers, const char* name) {
    if (!headers) return 0;
    size_t n = strlen(name);
    const char* p = headers;
    while (*p) {
        if (strncasecmp(p, name, n) == 0 && p[n] == ':') return 1;
        const char* nl = strchr(p, '\n');
        if (!nl) break;
        p = nl + 1;
    }
    return 0;
}

// Low-level response writer shared by every path.
static int conn_reply(HttpConn* c, int status, const char* headers, const unsigned char* body, size_t len, int close_conn) {
    if (c->responded) return 0;
    if (headers && (strchr(headers, '\r'))) return 0; // header injection guard
    c->responded = 1;
    if (close_conn) c->close_after = 1;
    if (status < 100 || status > 999) status = 500;

    size_t hl = headers ? strlen(headers) : 0;
    size_t cap = 256 + hl * 2;
    char* head = malloc(cap);
    if (!head) {
        c->close_after = 1;
        return 0;
    }
    int off = snprintf(head, cap, "HTTP/1.1 %d %s\r\n", status, reason_phrase(status));
    if (!has_header_line(headers, "Content-Type") && status != 204 && status != 304) {
        const char* ctype = "text/plain; charset=utf-8";
        size_t i = 0;
        while (i < len && (body[i] == ' ' || body[i] == '\n' || body[i] == '\r' || body[i] == '\t')) i++;
        if (i < len && (body[i] == '{' || body[i] == '[')) ctype = "application/json; charset=utf-8";
        off += snprintf(head + off, cap - off, "Content-Type: %s\r\n", ctype);
    }
    if (headers) {
        const char* p = headers;
        while (*p) {
            const char* nl = strchr(p, '\n');
            size_t ln = nl ? (size_t)(nl - p) : strlen(p);
            if (ln > 0) {
                memcpy(head + off, p, ln);
                off += (int)ln;
                head[off++] = '\r';
                head[off++] = '\n';
            }
            if (!nl) break;
            p = nl + 1;
        }
    }
    if (c->server && atomic_load(&c->server->shutting_down)) c->close_after = 1;
    off += snprintf(head + off, cap - off, "Content-Length: %zu\r\nConnection: %s\r\n\r\n",
                    len, c->close_after ? "close" : "keep-alive");
    int ok = conn_write_all(c, head, (size_t)off);
    free(head);
    if (ok && len) ok = conn_write_all(c, body, len);
    if (!ok) c->close_after = 1;
    return ok;
}

int llm_http_req_reply(HttpRequest* req, int status, const char* headers, const unsigned char* body, size_t len) {
    if (!req || req->type != 2 || !req->conn) return 0;
    return conn_reply(req->conn, status, headers, body ? body : (const unsigned char*)"", body ? len : 0, 0);
}

// Lingering close: after an error reply the client may still be sending
// (an oversized upload). Closing with unread input makes the kernel send RST,
// which can destroy the reply before the client reads it. Half-close, then
// discard input for a bounded time and volume.
static void conn_linger(HttpConn* c) {
    if (c->fd < 0) return;
    shutdown(c->fd, SHUT_WR);
    long deadline = llm_monotonic_ns() + MS(1000);
    size_t discarded = 0;
    char sink[16384];
    while (discarded < (4u << 20)) {
        ssize_t n = read(c->fd, sink, sizeof(sink));
        if (n > 0) {
            discarded += (size_t)n;
            continue;
        }
        if (n == 0) break;
        if (errno == EINTR) continue;
        if (errno != EAGAIN && errno != EWOULDBLOCK) break;
        if (llm_wait_fd(c->fd, LLM_WAIT_READ, deadline) <= 0) break;
    }
}

static void reply_error(HttpConn* c, int status, const char* msg) {
    conn_reply(c, status, "Content-Type: text/plain; charset=utf-8", (const unsigned char*)msg, strlen(msg), 1);
    if (!c->tls_ctx) conn_linger(c);
}

// `) req "body"`: 200 with a guessed content type, or a raw response when
// the body starts with "HTTP/1." (the connection then closes, since the
// handler controls framing).
long llm_http_server_respond(HttpRequest* req, char* data_str) {
    if (!req || req->type != 2 || !req->conn || req->conn->responded) return 0;
    if (!LLM_MAYBE_PTR(data_str)) data_str = "";
    HttpConn* c = req->conn;
    if (strncmp(data_str, "HTTP/1.", 7) == 0) {
        c->responded = 1;
        c->close_after = 1;
        return conn_write_all(c, data_str, strlen(data_str));
    }
    const unsigned char* body;
    size_t len;
    llm_bytes_view((long)data_str, &body, &len);
    return conn_reply(c, 200, NULL, body, len, req->owns_conn);
}

// ---------------------------------------------------------------------------
// Request parsing
// ---------------------------------------------------------------------------
static char* dup_token(const char* ptr, size_t len) {
    char* res = llm_rt_alloc(len + 1, RT_TYPE_STRING);
    memcpy(res, ptr, len);
    res[len] = '\0';
    return res;
}

const char* llm_http_req_header(HttpRequest* req, const char* name) {
    if (!req || req->type != 2 || !name) return NULL;
    for (int i = req->header_count - 1; i >= 0; i--) {
        if (strcasecmp(req->headers[i].name, name) == 0) return req->headers[i].value;
    }
    return NULL;
}

static int header_has_token(const char* value, const char* token) {
    if (!value) return 0;
    size_t tl = strlen(token);
    const char* p = value;
    while (*p) {
        while (*p == ' ' || *p == ',' || *p == '\t') p++;
        if (strncasecmp(p, token, tl) == 0 && (p[tl] == 0 || p[tl] == ',' || p[tl] == ' ' || p[tl] == ';')) return 1;
        while (*p && *p != ',') p++;
    }
    return 0;
}

// Reads and parses one request head. idle_deadline applies while nothing is
// buffered; once the first byte arrives the client gets header_timeout to
// finish the head. Returns the request, or NULL with *status set:
//   0  connection closed or failed (close silently)
//  -1  idle deadline passed with nothing buffered (caller decides)
//  >0  HTTP error status to send before closing
static HttpRequest* conn_read_request(HttpConn* c, long idle_deadline, int* status) {
    HttpServer* s = c->server;
    size_t prev = 0;
    long head_deadline = c->len > 0 ? llm_monotonic_ns() + MS(s->header_timeout_ms) : 0;
    *status = 0;
    for (;;) {
        if (c->len > 0) {
            if (!head_deadline) head_deadline = llm_monotonic_ns() + MS(s->header_timeout_ms);
            const char *method, *path;
            size_t method_len, path_len, num_headers = 100;
            int minor;
            struct phr_header hs[100];
            int pret = phr_parse_request(c->buf, c->len, &method, &method_len, &path, &path_len,
                                         &minor, hs, &num_headers, prev);
            if (pret > 0 && (size_t)pret > (size_t)s->max_header) {
                *status = 431;
                return NULL;
            }
            if (pret > 0) {
                HttpRequest* req = llm_rt_alloc(sizeof(HttpRequest), RT_TYPE_SOCKET);
                memset(req, 0, sizeof(*req));
                req->type = 2;
                req->client_fd = c->fd;
                req->conn = c;
                req->minor_version = minor;
                req->content_length = -1;
                req->method = dup_token(method, method_len);
                req->path = dup_token(path, path_len);
                req->header_count = (int)num_headers;
                req->headers = num_headers ? calloc(num_headers, sizeof(HttpHeader)) : NULL;
                if (num_headers && !req->headers) {
                    llm_drop((long)req);
                    *status = 500;
                    return NULL;
                }
                for (size_t i = 0; i < num_headers; i++) {
                    req->headers[i].name = dup_token(hs[i].name, hs[i].name_len);
                    req->headers[i].value = dup_token(hs[i].value, hs[i].value_len);
                }
                conn_consume(c, (size_t)pret);
                return req;
            }
            if (pret == -1) {
                *status = 400;
                return NULL;
            }
            if (c->len > (size_t)s->max_header) {
                *status = 431;
                return NULL;
            }
            prev = c->len;
        }
        long n = conn_fill(c, c->len > 0 ? head_deadline : idle_deadline);
        if (n == -2) {
            *status = c->len > 0 ? 408 : -1;
            return NULL;
        }
        if (n <= 0) {
            *status = 0;
            return NULL;
        }
    }
}

// Validates framing headers. Returns 0 when the request may proceed, else
// the HTTP status to reply with (the connection is then closed).
static int request_prepare(HttpRequest* req) {
    HttpServer* s = req->conn->server;
    const char* te = NULL;
    const char* cl = NULL;
    for (int i = 0; i < req->header_count; i++) {
        const char* n = req->headers[i].name;
        if (strcasecmp(n, "Transfer-Encoding") == 0) {
            if (te) return 400;
            te = req->headers[i].value;
        } else if (strcasecmp(n, "Content-Length") == 0) {
            // Repeated Content-Length must agree (request smuggling defense).
            if (cl && strcmp(cl, req->headers[i].value) != 0) return 400;
            cl = req->headers[i].value;
        }
    }
    if (te && cl) return 400; // RFC 9112 6.1: reject, do not guess
    if (te) {
        if (strcasecmp(te, "chunked") != 0) return 501;
        req->chunked = 1;
    } else if (cl) {
        if (!*cl) return 400;
        for (const char* p = cl; *p; p++) {
            if (*p < '0' || *p > '9') return 400;
        }
        if (strlen(cl) > 18) return 413;
        req->content_length = strtol(cl, NULL, 10);
        if (req->content_length > s->max_body) return 413;
        req->body_remaining = req->content_length;
    }
    if (!req->chunked && req->content_length <= 0) req->body_done = 1;

    const char* conn_hdr = llm_http_req_header(req, "Connection");
    if (req->minor_version == 0) {
        if (!header_has_token(conn_hdr, "keep-alive")) req->conn->close_after = 1;
    } else if (header_has_token(conn_hdr, "close")) {
        req->conn->close_after = 1;
    }
    const char* expect = llm_http_req_header(req, "Expect");
    if (expect) {
        if (strcasecmp(expect, "100-continue") != 0) return 417;
        req->expect_continue = 1;
    }
    req->body_deadline = llm_monotonic_ns() + MS(s->body_timeout_ms);
    return 0;
}

// ---------------------------------------------------------------------------
// Body reading
// ---------------------------------------------------------------------------
static long body_fail(HttpRequest* req, int status) {
    req->body_error = status;
    req->body_done = 1;
    req->conn->close_after = 1; // framing is unknown now
    return -1;
}

// Ensures at least one buffered byte. 1 ok, else -1 with body_error set.
static int body_need(HttpRequest* req) {
    HttpConn* c = req->conn;
    if (c->len > 0) return 1;
    if (req->expect_continue && !req->continue_sent) {
        req->continue_sent = 1;
        static const char cont[] = "HTTP/1.1 100 Continue\r\n\r\n";
        if (!conn_write_all(c, cont, sizeof(cont) - 1)) return body_fail(req, 400);
    }
    long n = conn_fill(c, req->body_deadline);
    if (n == -2) return body_fail(req, 408);
    if (n <= 0) return body_fail(req, 400);
    return 1;
}

long llm_http_req_body_read(HttpRequest* req, unsigned char* buf, size_t cap) {
    if (!req || req->type != 2 || !req->conn) return -1;
    if (req->body_error) return -1;
    if (req->body_done || cap == 0) return 0;
    HttpConn* c = req->conn;
    long max_body = c->server->max_body;

    if (!req->chunked) {
        if (req->body_remaining <= 0) {
            req->body_done = 1;
            return 0;
        }
        if (body_need(req) < 0) return -1;
        size_t n = c->len;
        if (n > (size_t)req->body_remaining) n = (size_t)req->body_remaining;
        if (n > cap) n = cap;
        memcpy(buf, c->buf, n);
        conn_consume(c, n);
        req->body_remaining -= (long)n;
        req->body_total += (long)n;
        if (req->body_remaining == 0) req->body_done = 1;
        return (long)n;
    }

    // Chunked decoding. chunk_state: 0 = expect size line, 1 = in data,
    // 2 = expect CRLF after data, 3 = trailers.
    for (;;) {
        if (req->chunk_state == 1) {
            if (body_need(req) < 0) return -1;
            size_t n = c->len;
            if (n > (size_t)req->chunk_remaining) n = (size_t)req->chunk_remaining;
            if (n > cap) n = cap;
            if (req->body_total + (long)n > max_body) return body_fail(req, 413);
            memcpy(buf, c->buf, n);
            conn_consume(c, n);
            req->chunk_remaining -= (long)n;
            req->body_total += (long)n;
            if (req->chunk_remaining == 0) req->chunk_state = 2;
            return (long)n;
        }
        // Line-oriented states need a full line in the buffer.
        char* nl = c->len ? memchr(c->buf, '\n', c->len) : NULL;
        if (!nl) {
            if (c->len > 1024) return body_fail(req, 400);
            if (body_need(req) < 0) return -1;
            // body_need only guarantees >0 bytes; fill until a newline shows up.
            if (!memchr(c->buf, '\n', c->len)) {
                long n = conn_fill(c, req->body_deadline);
                if (n == -2) return body_fail(req, 408);
                if (n <= 0) return body_fail(req, 400);
            }
            continue;
        }
        size_t line_len = (size_t)(nl - c->buf) + 1;
        if (req->chunk_state == 2) {
            if (!(line_len == 2 && c->buf[0] == '\r') && !(line_len == 1)) return body_fail(req, 400);
            conn_consume(c, line_len);
            req->chunk_state = 0;
            continue;
        }
        if (req->chunk_state == 3) {
            int empty = line_len <= 2;
            conn_consume(c, line_len);
            if (empty) {
                req->body_done = 1;
                return 0;
            }
            continue; // trailer field: ignored
        }
        // chunk-size [; ext] CRLF
        long size = 0;
        size_t i = 0;
        int digits = 0;
        while (i < line_len) {
            char ch = c->buf[i];
            int v = (ch >= '0' && ch <= '9') ? ch - '0' : (ch >= 'a' && ch <= 'f') ? ch - 'a' + 10 :
                    (ch >= 'A' && ch <= 'F') ? ch - 'A' + 10 : -1;
            if (v < 0) break;
            if (++digits > 15) return body_fail(req, 413);
            size = size * 16 + v;
            i++;
        }
        if (digits == 0) return body_fail(req, 400);
        conn_consume(c, line_len);
        if (size == 0) {
            req->chunk_state = 3;
            continue;
        }
        if (req->body_total + size > max_body) return body_fail(req, 413);
        req->chunk_remaining = size;
        req->chunk_state = 1;
    }
}

long llm_http_req_max_body(HttpRequest* req) {
    return (req && req->conn && req->conn->server) ? req->conn->server->max_body : 0;
}

// Reads the whole body (bounded by max_body) into a Bytes value.
static LlmBytes* read_full_body(HttpRequest* req) {
    size_t cap = req->content_length > 0 ? (size_t)req->content_length : 4096;
    size_t len = 0;
    unsigned char* tmp = malloc(cap + 1);
    if (!tmp) return NULL;
    for (;;) {
        if (len == cap) {
            cap *= 2;
            unsigned char* grown = realloc(tmp, cap + 1);
            if (!grown) {
                free(tmp);
                return NULL;
            }
            tmp = grown;
        }
        long n = llm_http_req_body_read(req, tmp + len, cap - len);
        if (n < 0) {
            free(tmp);
            return NULL;
        }
        if (n == 0) break;
        len += (size_t)n;
    }
    LlmBytes* b = llm_bytes_from(tmp, len);
    free(tmp);
    return b;
}

// Discards whatever the handler left unread so the next keep-alive request
// starts at a message boundary. Large leftovers close the connection instead.
static void drain_body(HttpRequest* req) {
    if (req->body_done || req->body_error) return;
    if (!req->chunked && req->body_remaining > 256 * 1024) {
        req->conn->close_after = 1;
        return;
    }
    if (req->expect_continue && !req->continue_sent) {
        // The client is waiting for permission; skip the body entirely.
        req->conn->close_after = 1;
        return;
    }
    unsigned char sink[8192];
    long drained = 0;
    while (drained < 256 * 1024) {
        long n = llm_http_req_body_read(req, sink, sizeof(sink));
        if (n <= 0) break;
        drained += n;
    }
    if (!req->body_done) req->conn->close_after = 1;
}

// ---------------------------------------------------------------------------
// Server objects and the legacy accept path
// ---------------------------------------------------------------------------
static long listen_server(const char* port_str) {
    int port = port_str ? atoi(port_str) : 0;
    if (port <= 0) port = 8080;

#ifdef SOCK_CLOEXEC
    int fd = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC, 0);
#else
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd >= 0) fcntl(fd, F_SETFD, FD_CLOEXEC);
#endif
    if (fd < 0) {
        perror("socket");
        return 0;
    }
    int opt = 1;
    if (setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &opt, sizeof(opt)) < 0) {
        perror("setsockopt");
        close(fd);
        return 0;
    }
    struct sockaddr_in addr;
    memset(&addr, 0, sizeof(addr));
    addr.sin_family = AF_INET;
    addr.sin_addr.s_addr = INADDR_ANY;
    addr.sin_port = htons(port);
    if (bind(fd, (struct sockaddr*)&addr, sizeof(addr)) < 0) {
        perror("bind");
        close(fd);
        return 0;
    }
    if (listen(fd, 1024) < 0) {
        perror("listen");
        close(fd);
        return 0;
    }
    HttpServer* server = (HttpServer*)llm_rt_alloc(sizeof(HttpServer), RT_TYPE_SOCKET);
    memset(server, 0, sizeof(*server));
    server->type = 1;
    server->fd = fd;
    struct sockaddr_in bound;
    socklen_t blen = sizeof(bound);
    if (getsockname(fd, (struct sockaddr*)&bound, &blen) == 0) {
        server->local_port = (int)ntohs(bound.sin_port);
    } else {
        server->local_port = port;
    }
    server_defaults(server);
    return (long)server;
}

long llm_https_server(long port_ptr, long cert_ptr, long key_ptr, long legacy) {
    if (!llm_tls_ops) {
        // Unreachable through `I http https_serve`, which links tls.
        fprintf(stderr, "http: HTTPS needs the tls component (I http https_serve links it)\n");
        llm_set_error(501, "http: HTTPS needs the tls component");
        return 0;
    }
    long server_ptr = listen_server((char*)port_ptr);
    if (!server_ptr) return 0;
    HttpServer* server = (HttpServer*)server_ptr;
    server->tls_config = llm_tls_ops->config_init((char*)cert_ptr, (char*)key_ptr, (int)legacy);
    if (!server->tls_config) {
        close(server->fd);
        server->fd = -1;
        return 0;
    }
    return server_ptr;
}

static int accept_conn(HttpServer* server, long deadline, struct sockaddr_storage* peer, socklen_t* peer_len) {
    for (;;) {
        if (peer_len) *peer_len = sizeof(*peer);
#ifdef __linux__
        int fd = accept4(server->fd, (struct sockaddr*)peer, peer_len, SOCK_NONBLOCK | SOCK_CLOEXEC);
#else
        int fd = accept(server->fd, (struct sockaddr*)peer, peer_len);
        if (fd >= 0) {
            fcntl(fd, F_SETFD, FD_CLOEXEC);
            int fl = fcntl(fd, F_GETFL, 0);
            if (fl >= 0) fcntl(fd, F_SETFL, fl | O_NONBLOCK);
#ifdef SO_NOSIGPIPE
            int one = 1;
            setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof(one));
#endif
        }
#endif
        if (fd >= 0) return fd;
        if (errno == EINTR || errno == ECONNABORTED) continue;
        if (errno != EAGAIN && errno != EWOULDBLOCK) return -1;
        int r = llm_wait_fd(server->fd, LLM_WAIT_READ, deadline);
        if (r <= 0) return -2;
    }
}

static int conn_start_tls(HttpConn* c) {
    if (!c->server->tls_config) return 1;
    c->tls_ctx = llm_tls_ops->ctx_init(c->server->tls_config, &c->fd);
    if (!c->tls_ctx) return 0;
    return llm_tls_ops->handshake_until(c->tls_ctx, c->fd, llm_monotonic_ns() + MS(c->server->header_timeout_ms)) == 0;
}

// `( server`: serial accept, one request per connection (Connection: close).
long llm_http_server_accept(HttpServer* server) {
    if (!server || server->type != 1 || server->fd < 0) return 0;
    for (;;) {
        struct sockaddr_storage peer;
        socklen_t peer_len = sizeof(peer);
        int fd = accept_conn(server, 0, &peer, &peer_len);
        if (fd < 0) return 0;
        HttpConn* c = conn_new(fd, server, &peer, peer_len);
        if (!c) {
            close(fd);
            continue;
        }
        c->close_after = 1;
        if (!conn_start_tls(c)) {
            conn_free(c);
            continue;
        }
        int status = 0;
        HttpRequest* req = conn_read_request(c, llm_monotonic_ns() + MS(server->header_timeout_ms), &status);
        if (!req) {
            if (status > 0) reply_error(c, status, reason_phrase(status));
            conn_free(c);
            continue;
        }
        req->owns_conn = 1;
        int bad = request_prepare(req);
        if (bad) {
            reply_error(c, bad, reason_phrase(bad));
            llm_drop((long)req);
            continue;
        }
        return (long)req;
    }
}

void llm_drop_socket(long s) {
    int* sub_type = (int*)s;
    if (*sub_type == 1) {
        HttpServer* server = (HttpServer*)s;
        if (server->fd >= 0) {
            close(server->fd);
            server->fd = -1;
        }
        if (server->tls_config) {
            llm_drop((long)server->tls_config);
            server->tls_config = NULL;
        }
    } else if (*sub_type == 2) {
        HttpRequest* req = (HttpRequest*)s;
        if (req->owns_conn && req->conn) {
            conn_free(req->conn);
        }
        req->conn = NULL;
        ctx_free_all(req);
        if (req->method) llm_drop((long)req->method);
        if (req->path) llm_drop((long)req->path);
        if (req->body) llm_drop((long)req->body);
        if (req->headers) {
            for (int i = 0; i < req->header_count; i++) {
                llm_drop((long)req->headers[i].name);
                llm_drop((long)req->headers[i].value);
            }
            free(req->headers);
        }
        req->method = req->path = req->body = NULL;
        req->headers = NULL;
        req->header_count = 0;
    }
}

// srv op arg: 0 listen(port) 1 method 2 path 3 body 4 close(server)
long llm_http_server(long op, long arg) {
    if (op == 0) {
        return listen_server(LLM_MAYBE_PTR(arg) ? (char*)arg : NULL);
    }
    if (op == 4) {
        // Closes the listener. The compiler drops the (moved) server value
        // itself; dropping it here as well was a double free.
        if (is_server(arg)) {
            HttpServer* server = (HttpServer*)arg;
            if (server->fd >= 0) {
                close(server->fd);
                server->fd = -1;
            }
        }
        return 0;
    }
    if (!llm_is_http_request(arg)) return (long)llm_rt_strdup("");
    HttpRequest* req = (HttpRequest*)arg;
    if (op == 1) return (long)llm_rt_strdup(req->method ? req->method : "");
    if (op == 2) return (long)llm_rt_strdup(req->path ? req->path : "");
    if (op == 3) {
        if (!req->body) {
            LlmBytes* b = read_full_body(req);
            if (!b) return (long)llm_rt_strdup("");
            req->body = llm_rt_strdup((const char*)b->data); // text view, stops at a NUL
            llm_drop((long)b);
        }
        return (long)llm_rt_strdup(req->body);
    }
    return 0;
}

// ---------------------------------------------------------------------------
// Task-per-connection serving (http serve_rt)
// ---------------------------------------------------------------------------
static LlmWaitQueue g_capacity_q;
static pthread_mutex_t g_capacity_lock = PTHREAD_MUTEX_INITIALIZER;
static volatile sig_atomic_t g_stop_signal = 0;

static void connection_closed(HttpServer* s) {
    pthread_mutex_lock(&g_capacity_lock);
    atomic_fetch_sub(&s->active, 1);
    llm_waitq_signal(&g_capacity_q);
    pthread_mutex_unlock(&g_capacity_lock);
}

static void connection_panic_hook(LlmTask* t, const char* msg) {
    (void)msg;
    HttpConn* c = llm_task_get_data(t);
    if (!c) return;
    HttpServer* s = c->server;
    if (!c->responded) reply_error(c, 500, "Internal Server Error");
    if (c->current) {
        // The unwind released the dispatcher's and handler's references
        // to the request (SPEC-panic-unwinding.md); this connection's own
        // reference, taken before dispatch, is the one left.
        llm_drop((long)c->current);
        c->current = NULL;
    }
    conn_free(c);
    connection_closed(s);
}

static void connection_task(void* arg) {
    HttpConn* c = arg;
    HttpServer* s = c->server;
    llm_task_set_data(llm_task_current(), c);
    if (conn_start_tls(c)) {
        for (;;) {
            long wait_ms = c->requests ? s->idle_timeout_ms : s->header_timeout_ms;
            long deadline = llm_monotonic_ns() + MS(wait_ms);
            int status = 0;
            HttpRequest* req = NULL;
            // Waiting for the next request wakes every 250 ms so a shutdown
            // closes idle keep-alive connections promptly.
            for (;;) {
                long step = llm_monotonic_ns() + MS(250);
                req = conn_read_request(c, step < deadline ? step : deadline, &status);
                if (req || status != -1) break;
                if (atomic_load(&s->shutting_down) || llm_monotonic_ns() >= deadline) {
                    status = 0;
                    break;
                }
            }
            if (!req) {
                if (status > 0) reply_error(c, status, reason_phrase(status));
                break;
            }
            c->requests++;
            c->responded = 0;
            int bad = request_prepare(req);
            if (bad) {
                reply_error(c, bad, reason_phrase(bad));
                llm_drop((long)req);
                break;
            }
            llm_dup((long)req); // keep the request alive until dispatch returns
            c->current = req;
            long rv = s->dispatch((long)req);
            c->current = NULL;
            (void)rv;
            if (!c->responded) {
                fprintf(stderr, "http: handler for %s %s returned without responding\n", req->method, req->path);
                reply_error(c, 500, "Internal Server Error");
            }
            drain_body(req);
            llm_drop((long)req);
            atomic_fetch_add(&s->served, 1);
            if (c->close_after || atomic_load(&s->shutting_down)) break;
        }
    }
    llm_task_set_data(llm_task_current(), NULL);
    conn_free(c);
    connection_closed(s);
}

static void acceptor_task(void* arg) {
    HttpServer* s = arg;
    unsigned next = 0;
    int ncar = llm_task_carrier_count();
    while (!atomic_load(&s->shutting_down)) {
        pthread_mutex_lock(&g_capacity_lock);
        while (atomic_load(&s->active) >= s->max_connections && !atomic_load(&s->shutting_down)) {
            llm_waitq_wait(&g_capacity_q, &g_capacity_lock, llm_monotonic_ns() + MS(250));
        }
        pthread_mutex_unlock(&g_capacity_lock);
        if (atomic_load(&s->shutting_down)) break;
        struct sockaddr_storage peer;
        socklen_t peer_len = sizeof(peer);
        int fd = accept_conn(s, llm_monotonic_ns() + MS(250), &peer, &peer_len);
        if (fd == -2) continue;
        if (fd < 0) {
            llm_task_sleep_ns(MS(10)); // EMFILE and friends: back off
            continue;
        }
        HttpConn* c = conn_new(fd, s, &peer, peer_len);
        if (!c) {
            close(fd); // out of memory: refuse this connection, keep serving
            continue;
        }
        atomic_fetch_add(&s->active, 1);
        if (!llm_task_spawn_on((int)(next++ % (unsigned)ncar), connection_task, c)) {
            reply_error(c, 503, "Service Unavailable");
            conn_free(c);
            connection_closed(s);
        }
    }
    // Taken by http_serve_rt before spawning this task; it waits for the
    // flag so the listener is not left referenced at exit.
    atomic_store(&s->acceptor_done, 1);
    llm_drop((long)s);
}

static void on_stop_signal(int sig) {
    (void)sig;
    g_stop_signal = 1;
}

// http serve_rt server dispatcher: serves until SIGTERM/SIGINT, then stops
// accepting, lets in-flight requests finish (up to drain_ms) and returns 0.
long http_serve_rt(long server_ptr, long dispatch_ptr) {
    if (!is_server(server_ptr) || !dispatch_ptr) return -1;
    HttpServer* s = (HttpServer*)server_ptr;
    if (s->fd < 0) return -1;
    s->dispatch = (long (*)(long))dispatch_ptr;
    int flags = fcntl(s->fd, F_GETFL, 0);
    fcntl(s->fd, F_SETFL, flags | O_NONBLOCK);
    signal(SIGPIPE, SIG_IGN);
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = on_stop_signal;
    sigemptyset(&sa.sa_mask);
    sigaction(SIGTERM, &sa, NULL);
    sigaction(SIGINT, &sa, NULL);
    llm_task_set_panic_hook(connection_panic_hook);

    llm_dup(server_ptr); // the acceptor holds a reference until shutdown
    if (!llm_task_spawn_on(0, acceptor_task, s)) {
        llm_drop(server_ptr);
        return -1;
    }
    while (!g_stop_signal) {
        struct timespec ts = {0, 50 * 1000000L};
        nanosleep(&ts, NULL);
    }
    atomic_store(&s->shutting_down, 1);
    pthread_mutex_lock(&g_capacity_lock);
    llm_waitq_broadcast(&g_capacity_q);
    pthread_mutex_unlock(&g_capacity_lock);
    long deadline = llm_monotonic_ns() + MS(s->drain_ms);
    while (atomic_load(&s->active) > 0 && llm_monotonic_ns() < deadline) {
        struct timespec ts = {0, 20 * 1000000L};
        nanosleep(&ts, NULL);
    }
    long left = atomic_load(&s->active);
    // The acceptor wakes at least every 250 ms; let it release the listener.
    long acc_deadline = llm_monotonic_ns() + MS(1000);
    while (!atomic_load(&s->acceptor_done) && llm_monotonic_ns() < acc_deadline) {
        struct timespec ts = {0, 10 * 1000000L};
        nanosleep(&ts, NULL);
    }
    fprintf(stderr, "http: shutdown complete (%ld requests served, %ld connections abandoned)\n",
            (long)atomic_load(&s->served), left);
    fflush(stdout);
    return 0;
}

// http set_limit server name value
long http_set_limit(long server_ptr, long name_ptr, long value) {
    if (!is_server(server_ptr) || !LLM_MAYBE_PTR(name_ptr) || value <= 0) return 0;
    HttpServer* s = (HttpServer*)server_ptr;
    const char* n = (const char*)name_ptr;
    if (strcmp(n, "max_body") == 0) s->max_body = value;
    else if (strcmp(n, "max_header") == 0) s->max_header = value;
    else if (strcmp(n, "header_timeout_ms") == 0) s->header_timeout_ms = value;
    else if (strcmp(n, "body_timeout_ms") == 0) s->body_timeout_ms = value;
    else if (strcmp(n, "idle_timeout_ms") == 0) s->idle_timeout_ms = value;
    else if (strcmp(n, "write_timeout_ms") == 0) s->write_timeout_ms = value;
    else if (strcmp(n, "max_connections") == 0) s->max_connections = value;
    else if (strcmp(n, "drain_ms") == 0) s->drain_ms = value;
    else return 0;
    return 1;
}

// --- request context and guards (SPEC-guards.md) ------------------------------
// A request carries a small keyed list. Values the runtime manages (strings,
// Bytes, JSON handles...) are reference-counted: set_ctx takes its own
// reference and the request drops it; integers are stored as they are.
typedef struct LlmCtxEntry {
    char* key;
    long value;
    int managed;
    struct LlmCtxEntry* next;
} LlmCtxEntry;

static void ctx_release(LlmCtxEntry* e) {
    if (e->managed) llm_drop(e->value);
    free(e->key);
    free(e);
}

static void ctx_free_all(HttpRequest* req) {
    LlmCtxEntry* e = req->ctx;
    while (e) {
        LlmCtxEntry* next = e->next;
        ctx_release(e);
        e = next;
    }
    req->ctx = NULL;
}

// http set_ctx req key value -> 1 (0 for a bad request, reserved conn.* key, or OOM)
long http_set_ctx(long req_ptr, long key_ptr, long value) {
    if (!llm_is_http_request(req_ptr) || !LLM_MAYBE_PTR(key_ptr)) return 0;
    HttpRequest* req = (HttpRequest*)req_ptr;
    const char* key = (const char*)key_ptr;
    if (strncmp(key, "conn.", 5) == 0) return 0; // reserved read-only transport metadata
    int managed = llm_rt_probe(value) >= 0;
    if (managed) llm_dup(value);
    for (LlmCtxEntry* e = req->ctx; e; e = e->next) {
        if (strcmp(e->key, key) == 0) {
            if (e->managed) llm_drop(e->value);
            e->value = value;
            e->managed = managed;
            return 1;
        }
    }
    LlmCtxEntry* e = malloc(sizeof *e);
    if (!e) return 0;
    e->key = strdup(key);
    if (!e->key) {
        free(e);
        return 0;
    }
    e->value = value;
    e->managed = managed;
    e->next = req->ctx;
    req->ctx = e;
    return 1;
}

static long ctx_cache_str(HttpRequest* req, const char* key, const char* val) {
    if (!val || !*val) return 0;
    char* dup = llm_rt_strdup(val);
    if (!dup) return 0;
    LlmCtxEntry* e = malloc(sizeof *e);
    if (!e) {
        llm_drop((long)dup);
        return 0;
    }
    e->key = strdup(key);
    if (!e->key) {
        free(e);
        llm_drop((long)dup);
        return 0;
    }
    e->value = (long)dup;
    e->managed = 1;
    e->next = req->ctx;
    req->ctx = e;
    return (long)dup;
}

static long conn_ctx_get(HttpRequest* req, const char* key) {
    HttpConn* c = req->conn;
    if (!c) return 0;
    const char* sub = key + 5;
    if (strcmp(sub, "peer_ip") == 0) return ctx_cache_str(req, key, c->peer_ip);
    if (strcmp(sub, "peer_port") == 0) return (long)c->peer_port;
    if (strcmp(sub, "local_port") == 0) return (long)c->local_port;
    if (strcmp(sub, "tls") == 0) return c->tls_ctx ? 1 : 0;
    if (strcmp(sub, "scheme") == 0) return ctx_cache_str(req, key, c->tls_ctx ? "https" : "http");
    if (strcmp(sub, "protocol") == 0) {
        const char* proto = c->protocol_major == 3 ? "HTTP/3"
                          : c->protocol_major == 2 ? "HTTP/2"
                          : (req->minor_version == 0 ? "HTTP/1.0" : "HTTP/1.1");
        return ctx_cache_str(req, key, proto);
    }
    return 0;
}

// http ctx req key -> the stored value (borrowed) or 0
long http_ctx(long req_ptr, long key_ptr) {
    if (!llm_is_http_request(req_ptr) || !LLM_MAYBE_PTR(key_ptr)) return 0;
    HttpRequest* req = (HttpRequest*)req_ptr;
    const char* key = (const char*)key_ptr;
    for (LlmCtxEntry* e = req->ctx; e; e = e->next) {
        if (strcmp(e->key, key) == 0) return e->value;
    }
    if (strncmp(key, "conn.", 5) == 0) return conn_ctx_get(req, key);
    return 0;
}

// Generated before each guard: a guard starts with no per-task error.
long http_guard_reset(void) {
    llm_clear_error();
    return 0;
}

typedef long (*LlmGuardDenyFn)(long req_ptr);
static _Atomic(uintptr_t) g_guard_deny_fn = 0;

// http set_guard_deny fn -> 1 (pass 0 to restore built-in problem+json responder)
long http_set_guard_deny(long fn_ptr) {
    atomic_store(&g_guard_deny_fn, (uintptr_t)fn_ptr);
    return 1;
}

static long guard_deny_problem_json(HttpRequest* req) {
    int code = llm_error_code();
    const char* msg = llm_error_msg();
    if (code < 400 || code > 599) {
        code = 403;
        msg = "forbidden";
    } else if (!msg || !*msg) {
        msg = code == 401 ? "unauthorized" : "forbidden";
    }
    cJSON* obj = cJSON_CreateObject();
    char* body = NULL;
    if (obj) {
        cJSON_AddStringToObject(obj, "type", "about:blank");
        cJSON_AddStringToObject(obj, "title", reason_phrase(code));
        cJSON_AddNumberToObject(obj, "status", code);
        cJSON_AddStringToObject(obj, "detail", msg);
        if (req->path && *req->path) {
            const char* q = strchr(req->path, '?');
            if (q) {
                size_t n = (size_t)(q - req->path);
                char* inst = malloc(n + 1);
                if (inst) {
                    memcpy(inst, req->path, n);
                    inst[n] = '\0';
                    cJSON_AddStringToObject(obj, "instance", inst);
                    free(inst);
                }
            } else {
                cJSON_AddStringToObject(obj, "instance", req->path);
            }
        }
        body = cJSON_PrintUnformatted(obj);
        cJSON_Delete(obj);
    }
    if (!body) {
        const char* fallback = "{\"type\":\"about:blank\",\"title\":\"Forbidden\",\"status\":403,\"detail\":\"forbidden\"}";
        return llm_http_req_reply(req, code, "Content-Type: application/problem+json",
                                  (const unsigned char*)fallback, strlen(fallback));
    }
    long r = llm_http_req_reply(req, code, "Content-Type: application/problem+json",
                                (const unsigned char*)body, strlen(body));
    free(body);
    return r;
}

// Generated for a denial: calls the process-wide deny hook if installed,
// otherwise replies with RFC 9457 application/problem+json (status 400-599
// from per-task error, else 403). Re-entering from inside the hook falls back
// to the built-in responder.
long http_guard_deny(long req_ptr) {
    if (!llm_is_http_request(req_ptr)) return 0;
    HttpRequest* req = (HttpRequest*)req_ptr;
    uintptr_t hook_addr = atomic_load(&g_guard_deny_fn);
    if (hook_addr && !req->in_guard_deny) {
        LlmGuardDenyFn hook = (LlmGuardDenyFn)hook_addr;
        req->in_guard_deny = 1;
        llm_dup(req_ptr); // the llmlang deny function takes ownership of req
        long r = hook(req_ptr);
        req->in_guard_deny = 0;
        return r;
    }
    return guard_deny_problem_json(req);
}

// http reply req status headers body (body: string or Bytes)
long http_reply(long req_ptr, long status, long headers_ptr, long body_ptr) {
    if (!llm_is_http_request(req_ptr)) return 0;
    const unsigned char* body = (const unsigned char*)"";
    size_t len = 0;
    if (LLM_MAYBE_PTR(body_ptr)) llm_bytes_view(body_ptr, &body, &len);
    const char* headers = LLM_MAYBE_PTR(headers_ptr) ? (const char*)headers_ptr : NULL;
    return llm_http_req_reply((HttpRequest*)req_ptr, (int)status, headers, body, len);
}

// http body req: the whole request body as Bytes (0 if it exceeds max_body,
// times out or is malformed).
long http_body(long req_ptr) {
    if (!llm_is_http_request(req_ptr)) return 0;
    return (long)read_full_body((HttpRequest*)req_ptr);
}

// http read_body req max: the next chunk of the body as Bytes (empty at the
// end), or 0 on error.
long http_read_body(long req_ptr, long max) {
    if (!llm_is_http_request(req_ptr)) return 0;
    if (max <= 0 || max > (16L << 20)) max = 64 * 1024;
    LlmBytes* b = llm_bytes_new((size_t)max);
    long n = llm_http_req_body_read((HttpRequest*)req_ptr, b->data, (size_t)max);
    if (n < 0) {
        llm_drop((long)b);
        return 0;
    }
    b->len = (size_t)n;
    b->data[n] = 0;
    return (long)b;
}

// http body_error req: the HTTP status describing why reading the body
// failed (400, 408, 413), or 0.
long http_body_error(long req_ptr) {
    if (!llm_is_http_request(req_ptr)) return 0;
    return ((HttpRequest*)req_ptr)->body_error;
}

long http_serve(long port_ptr) {
    return llm_http_server(0, port_ptr);
}

long http_https_serve(long port_ptr, long cert_ptr, long key_ptr, long legacy) {
    return llm_https_server(port_ptr, cert_ptr, key_ptr, legacy);
}

long http_accept(long server_ptr) {
    return llm_http_server_accept((HttpServer*)server_ptr);
}

long http_respond(long req_ptr, long data_ptr) {
    return llm_http_server_respond((HttpRequest*)req_ptr, (char*)data_ptr);
}

// --- OTEL Thread-Local Context ---
__thread long current_trace_id = 0;
__thread long current_span_id = 0;

typedef LlmOtelFrame OtelContextState;

// Each thread has a default span stack; a task brings its own and core-tasks
// swaps llm_otel_stack/llm_otel_depth on every context switch so spans from
// interleaved requests never mix.
static __thread OtelContextState llm_otel_thread_stack[LLM_OTEL_STACK_DEPTH];
__thread LlmOtelFrame* llm_otel_stack = NULL;
__thread int llm_otel_depth = 0;
#define context_stack (llm_otel_stack ? llm_otel_stack : (llm_otel_stack = llm_otel_thread_stack))
#define context_stack_depth llm_otel_depth

// Monotonic sequence mixed into span IDs so two spans entered back-to-back
// on the same thread can't collide even where clock_gettime's resolution
// is coarser than the time between the two calls.
static _Atomic long g_otel_span_seq = 0;

long llm_otel_enter_span() {
    if (context_stack_depth < LLM_OTEL_STACK_DEPTH) {
        context_stack[context_stack_depth].trace_id = current_trace_id;
        context_stack[context_stack_depth].span_id = current_span_id;
        context_stack_depth++;
    }

    // Generate new trace ID if none exists (using clock nanoseconds for simple uniqueness)
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    long r = (long)ts.tv_sec * 1000000000LL + ts.tv_nsec;

    if (current_trace_id == 0) {
        current_trace_id = r;
    }

    // Mix with thread id and a global sequence counter to ensure uniqueness for span
    long seq = atomic_fetch_add_explicit(&g_otel_span_seq, 1, memory_order_relaxed);
    current_span_id = (r ^ (long)pthread_self()) + seq;

    return current_span_id;
}

void llm_otel_exit_span() {
    if (context_stack_depth > 0) {
        context_stack_depth--;
        current_trace_id = context_stack[context_stack_depth].trace_id;
        current_span_id = context_stack[context_stack_depth].span_id;
    } else {
        current_trace_id = 0;
        current_span_id = 0;
    }
}

long llm_otel_get_context() {
    char buf[128];
    snprintf(buf, sizeof(buf), "%ld:%ld", current_trace_id, current_span_id);
    return (long)llm_rt_strdup(buf);
}

// --- Asynchronous Serialization MPSC Queue ---
typedef struct EmissionTask {
    long type; // 1 = DISCARDED_HTTP, 2 = OTEL_STDOUT, 3 = OTEL_HTTP, 4 = OTEL_FILE
    long arg1;
    long arg2;
    long arg3;
    struct EmissionTask* next;
} EmissionTask;

static pthread_mutex_t emission_mutex = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t emission_cond = PTHREAD_COND_INITIALIZER;
static EmissionTask* emission_queue_head = NULL;
static EmissionTask* emission_queue_tail = NULL;
static int emission_shutdown = 0;
static pthread_t emission_thread_id;
static int emission_thread_started = 0;

static void* emission_flusher_thread(void* arg) {
    while (1) {
        pthread_mutex_lock(&emission_mutex);
        while (!emission_queue_head && !emission_shutdown) {
            pthread_cond_wait(&emission_cond, &emission_mutex);
        }
        
        EmissionTask* task = emission_queue_head;
        if (task) {
            emission_queue_head = task->next;
            if (!emission_queue_head) emission_queue_tail = NULL;
        }
        pthread_mutex_unlock(&emission_mutex);
        
        if (!task && emission_shutdown) break;
        
        if (task) {
            if (task->type == 1 || task->type == 3) {
                // HTTP (Discarded or OTEL HTTP)
                long res;
                if (llm_http_client_hook) {
                    res = llm_http_client(task->arg1, task->arg2, task->arg3);
                } else {
                    // fetch is not linked: keep the span on stdout instead
                    // of dropping it.
                    static int warned;
                    if (!warned) {
                        warned = 1;
                        fprintf(stderr, "otel: HTTP export needs the fetch component (I otel or oe links it); printing spans\n");
                    }
                    fprintf(stdout, "%s\n", (char*)task->arg3);
                    res = 0;
                }
                llm_drop(res); 
                
                llm_drop(task->arg1);
                llm_drop(task->arg2);
                if (task->arg3) llm_drop(task->arg3);
            } else if (task->type == 2) {
                // OTEL STDOUT
                char* msg = (char*)task->arg1;
                if (msg) {
                    fprintf(stdout, "%s\n", msg);
                    fflush(stdout);
                    llm_drop((long)msg);
                }
            } else if (task->type == 4) {
                // OTEL FILE
                char* path = (char*)task->arg1;
                char* msg = (char*)task->arg2;
                if (path && msg) {
                    FILE* f = fopen(path, "a");
                    if (f) {
                        fprintf(f, "%s\n", msg);
                        fclose(f);
                    }
                    llm_drop((long)path);
                    llm_drop((long)msg);
                }
            }
            free(task);
        }
    }
    return NULL;
}

long llm_emit_async(long type, long arg1, long arg2, long arg3) {
    EmissionTask* task = malloc(sizeof(EmissionTask));
    if (!task) return 0; // telemetry is best effort: drop this emission
    task->type = type;
    task->arg1 = arg1;
    task->arg2 = arg2;
    task->arg3 = arg3;
    task->next = NULL;
    
    pthread_mutex_lock(&emission_mutex);
    if (!emission_thread_started) {
        pthread_create(&emission_thread_id, NULL, emission_flusher_thread, NULL);
        emission_thread_started = 1;
    }
    if (emission_queue_tail) {
        emission_queue_tail->next = task;
        emission_queue_tail = task;
    } else {
        emission_queue_head = emission_queue_tail = task;
    }
    pthread_cond_signal(&emission_cond);
    pthread_mutex_unlock(&emission_mutex);
    return 0;
}

void llm_emit_wait_all() {
    pthread_mutex_lock(&emission_mutex);
    if (!emission_thread_started) {
        pthread_mutex_unlock(&emission_mutex);
        return;
    }
    emission_shutdown = 1;
    pthread_cond_signal(&emission_cond);
    pthread_mutex_unlock(&emission_mutex);
    
    pthread_join(emission_thread_id, NULL);
}

long llm_get_time_ns() {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (long)ts.tv_sec * 1000000000LL + ts.tv_nsec;
}

void llm_otel_emit_span(long name_ptr, long start, long end) {
    char* name = (char*)name_ptr;
    char buf[1024];
    snprintf(buf, sizeof(buf), "{\"trace_id\":\"%ld\",\"span_id\":\"%ld\",\"name\":\"%s\",\"start_time\":%ld,\"end_time\":%ld}", 
             current_trace_id, current_span_id, name ? name : "", start, end);
             
    char* payload = llm_rt_strdup(buf);
    
    char* endpoint = getenv("OTEL_EXPORTER_OTLP_ENDPOINT");
    if (endpoint && strlen(endpoint) > 0) {
        llm_emit_async(3, (long)llm_rt_strdup("POST"), (long)llm_rt_strdup(endpoint), (long)payload);
    } else {
        llm_emit_async(2, (long)payload, 0, 0);
    }
    llm_drop(name_ptr);
}
