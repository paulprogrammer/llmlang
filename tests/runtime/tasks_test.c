// core-tasks: coroutine runtime tests.
//
// Scenarios mirror what the HTTP server and components do with tasks:
// thousands of short request tasks, socket waits with deadlines, disk work
// pushed to the blocking pool, connection-pool style permits, per-request
// trap and trace isolation, panics that must not take the process down.
#include "common.h"
#include "test_util.h"
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <sys/socket.h>
#include <sys/wait.h>

long llm_try(long (*body)(void*), void* arg, long (*fallback)(void*), void* farg);
void llm_panic(long msg);
// Helpers defined in io.c and common.h (no public declaration needed here).
long llm_otel_enter_span();
void llm_otel_exit_span();

// --- helper: wait (from the main thread) until a counter reaches a value ---
static pthread_mutex_t g_m = PTHREAD_MUTEX_INITIALIZER;
static LlmWaitQueue g_done_q;
static int g_done = 0;

static void mark_done(void) {
    pthread_mutex_lock(&g_m);
    g_done++;
    llm_waitq_broadcast(&g_done_q);
    pthread_mutex_unlock(&g_m);
}

static int wait_done(int target, long timeout_ms) {
    long deadline = llm_monotonic_ns() + timeout_ms * 1000000L;
    pthread_mutex_lock(&g_m);
    while (g_done < target) {
        if (!llm_waitq_wait(&g_done_q, &g_m, deadline)) break;
    }
    int ok = g_done >= target;
    pthread_mutex_unlock(&g_m);
    return ok;
}

static void reset_done(void) {
    pthread_mutex_lock(&g_m);
    g_done = 0;
    pthread_mutex_unlock(&g_m);
}

// --- 1. many concurrent request-like tasks --------------------------------
static _Atomic int g_inflight = 0, g_max_inflight = 0;

static void request_like(void* arg) {
    long ms = (long)arg;
    int now = atomic_fetch_add(&g_inflight, 1) + 1;
    int prev = atomic_load(&g_max_inflight);
    while (now > prev && !atomic_compare_exchange_weak(&g_max_inflight, &prev, now)) {}
    llm_task_sleep_ns(ms * 1000000L);
    atomic_fetch_sub(&g_inflight, 1);
    mark_done();
}

static void test_thousand_concurrent_sleepers(void) {
    reset_done();
    long start = llm_monotonic_ns();
    for (int i = 0; i < 2000; i++) {
        CHECK(llm_task_spawn(request_like, (void*)(long)(50 + i % 50)) != NULL, "spawn %d", i);
    }
    CHECK(wait_done(2000, 10000), "all 2000 tasks finished");
    long elapsed_ms = (llm_monotonic_ns() - start) / 1000000L;
    // Sequential would be ~150 s. Concurrent must be close to the longest sleep.
    CHECK(elapsed_ms < 3000, "2000 x ~75ms sleeps took %ld ms (not concurrent?)", elapsed_ms);
    CHECK(atomic_load(&g_max_inflight) > 500, "max in flight %d, expected > 500", atomic_load(&g_max_inflight));
}

// --- 2. socket readiness wakes a parked task --------------------------------
typedef struct {
    int fd;
    char got[64];
    int rc;
    long waited_ms;
} SockCtx;

static void reader_task(void* arg) {
    SockCtx* ctx = arg;
    long t0 = llm_monotonic_ns();
    int r = llm_wait_fd(ctx->fd, LLM_WAIT_READ, llm_monotonic_ns() + 2000000000L);
    ctx->waited_ms = (llm_monotonic_ns() - t0) / 1000000L;
    ctx->rc = r;
    if (r > 0) {
        ssize_t n = read(ctx->fd, ctx->got, sizeof(ctx->got) - 1);
        if (n > 0) ctx->got[n] = 0;
    }
    mark_done();
}

static void test_socket_wake(void) {
    reset_done();
    int sv[2];
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0, "socketpair");
    fcntl(sv[0], F_SETFL, O_NONBLOCK);
    SockCtx ctx = {.fd = sv[0]};
    llm_task_spawn(reader_task, &ctx);
    usleep(100 * 1000);
    CHECK(write(sv[1], "INV-2024-0042", 13) == 13, "write");
    CHECK(wait_done(1, 3000), "reader finished");
    CHECK(ctx.rc == LLM_WAIT_READ, "wait result %d", ctx.rc);
    CHECK_STR(ctx.got, "INV-2024-0042", "payload read after wake");
    CHECK(ctx.waited_ms >= 80 && ctx.waited_ms < 1500, "waited %ld ms", ctx.waited_ms);
    close(sv[0]);
    close(sv[1]);
}

// --- 3. deadline expiry on a silent peer (slowloris) ------------------------
static void test_wait_deadline(void) {
    reset_done();
    int sv[2];
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0, "socketpair");
    SockCtx ctx = {.fd = sv[0]};
    // reader_task uses a 2 s deadline; nobody writes.
    llm_task_spawn(reader_task, &ctx);
    CHECK(wait_done(1, 5000), "reader finished");
    CHECK(ctx.rc == 0, "timeout returns 0, got %d", ctx.rc);
    CHECK(ctx.waited_ms >= 1900 && ctx.waited_ms < 3000, "timed out after %ld ms", ctx.waited_ms);
    close(sv[0]);
    close(sv[1]);
}

// --- 4. blocking pool keeps carriers responsive -----------------------------
static _Atomic int g_ticks = 0;
static _Atomic int g_stop_ticker = 0;

static long slow_disk_write(void* arg) {
    usleep(100 * 1000); // stands in for fsync on a busy disk
    return (long)arg * 2;
}

static void blocking_user(void* arg) {
    long r = llm_rt_blocking(slow_disk_write, arg);
    CHECK(r == (long)arg * 2, "blocking result %ld for %ld", r, (long)arg);
    mark_done();
}

static void ticker(void* arg) {
    (void)arg;
    while (!atomic_load(&g_stop_ticker)) {
        atomic_fetch_add(&g_ticks, 1);
        llm_task_sleep_ns(10 * 1000000L);
    }
    mark_done();
}

static void test_blocking_offload(void) {
    reset_done();
    atomic_store(&g_ticks, 0);
    atomic_store(&g_stop_ticker, 0);
    // Put the ticker and all blocking users on the same carrier: if a
    // blocking call ran on the carrier thread, the ticker would starve.
    llm_task_spawn_on(0, ticker, NULL);
    for (long i = 1; i <= 8; i++) llm_task_spawn_on(0, blocking_user, (void*)i);
    long t0 = llm_monotonic_ns();
    CHECK(wait_done(8, 5000), "blocking users done");
    long ms = (llm_monotonic_ns() - t0) / 1000000L;
    atomic_store(&g_stop_ticker, 1);
    CHECK(wait_done(9, 2000), "ticker stopped");
    // 8 jobs x 100 ms on 4 blocking threads: ~200 ms.
    CHECK(ms < 1000, "8 blocking jobs took %ld ms", ms);
    CHECK(atomic_load(&g_ticks) >= 10, "ticker ran %d times while jobs blocked", atomic_load(&g_ticks));
}

// --- 5. connection-pool style permits via wait queue ------------------------
typedef struct {
    pthread_mutex_t m;
    LlmWaitQueue q;
    int permits;
    int in_use;
    int max_in_use;
    int timeouts;
} Pool;

static Pool g_pool = {.m = PTHREAD_MUTEX_INITIALIZER, .permits = 3};

static void pool_user(void* arg) {
    long patience_ms = (long)arg;
    pthread_mutex_lock(&g_pool.m);
    long deadline = patience_ms ? llm_monotonic_ns() + patience_ms * 1000000L : 0;
    int ok = 1;
    while (g_pool.in_use >= g_pool.permits) {
        if (!llm_waitq_wait(&g_pool.q, &g_pool.m, deadline)) { ok = 0; break; }
    }
    if (!ok) {
        g_pool.timeouts++;
        pthread_mutex_unlock(&g_pool.m);
        mark_done();
        return;
    }
    g_pool.in_use++;
    if (g_pool.in_use > g_pool.max_in_use) g_pool.max_in_use = g_pool.in_use;
    pthread_mutex_unlock(&g_pool.m);
    llm_task_sleep_ns(20 * 1000000L); // the "query"
    pthread_mutex_lock(&g_pool.m);
    g_pool.in_use--;
    llm_waitq_signal(&g_pool.q);
    pthread_mutex_unlock(&g_pool.m);
    mark_done();
}

static void test_pool_permits(void) {
    reset_done();
    for (int i = 0; i < 30; i++) llm_task_spawn(pool_user, (void*)0L);
    CHECK(wait_done(30, 5000), "30 pool users done");
    CHECK(g_pool.max_in_use == 3, "max concurrent checkouts %d, limit 3", g_pool.max_in_use);
    CHECK(g_pool.timeouts == 0, "no timeouts without deadline");

    // Negative: impatient callers give up when the pool is saturated.
    reset_done();
    g_pool.max_in_use = 0;
    for (int i = 0; i < 3; i++) llm_task_spawn(pool_user, (void*)0L);  // hold all permits ~20ms
    usleep(2000);
    for (int i = 0; i < 5; i++) llm_task_spawn(pool_user, (void*)1L); // 1 ms patience
    CHECK(wait_done(8, 5000), "mixed pool users done");
    CHECK(g_pool.timeouts >= 1, "expected checkout timeouts, got %d", g_pool.timeouts);
    CHECK(g_pool.in_use == 0, "all permits returned, in use %d", g_pool.in_use);
}

// --- 6. panic containment and per-task trap isolation -----------------------
static _Atomic int g_hook_calls = 0;
static char g_hook_msg[128];

static void panic_hook(LlmTask* t, const char* msg) {
    (void)t;
    atomic_fetch_add(&g_hook_calls, 1);
    snprintf(g_hook_msg, sizeof(g_hook_msg), "%s", msg);
    mark_done();
}

static void panicking_task(void* arg) {
    (void)arg;
    llm_task_yield();
    llm_panic((long)"order total exceeds credit limit");
    CHECK(0, "unreachable after panic");
}

typedef struct {
    const char* name;
    long result;
    char seen_msg[64];
} TrapCtx;

static long trap_body(void* arg) {
    TrapCtx* c = arg;
    llm_task_sleep_ns(5 * 1000000L); // interleave with the other task
    llm_panic((long)c->name);
    return 1;
}

static long trap_fallback(void* arg) {
    TrapCtx* c = arg;
    llm_task_yield();
    snprintf(c->seen_msg, sizeof(c->seen_msg), "%s", llm_panic_msg ? llm_panic_msg : "");
    return 42;
}

static void trapping_task(void* arg) {
    TrapCtx* c = arg;
    c->result = llm_try(trap_body, c, trap_fallback, c);
    mark_done();
}

static void test_panic_containment(void) {
    reset_done();
    llm_task_set_panic_hook(panic_hook);
    llm_task_spawn(panicking_task, NULL);
    CHECK(wait_done(1, 3000), "panic hook ran");
    CHECK(atomic_load(&g_hook_calls) == 1, "hook calls %d", atomic_load(&g_hook_calls));
    CHECK_STR(g_hook_msg, "order total exceeds credit limit", "panic message reaches hook");

    reset_done();
    TrapCtx a = {.name = "tenant-a: invalid tax code"}, b = {.name = "tenant-b: duplicate invoice"};
    llm_task_spawn_on(0, trapping_task, &a);
    llm_task_spawn_on(0, trapping_task, &b);
    CHECK(wait_done(2, 3000), "both trapping tasks finished");
    CHECK(a.result == 42 && b.result == 42, "fallback results %ld %ld", a.result, b.result);
    CHECK_STR(a.seen_msg, "tenant-a: invalid tax code", "task A sees its own panic");
    CHECK_STR(b.seen_msg, "tenant-b: duplicate invoice", "task B sees its own panic");
    llm_task_set_panic_hook(NULL);
}

// --- 7. OTel span context is per task ---------------------------------------
typedef struct {
    long trace_in_span;
    long trace_after_yield;
    long trace_after_exit;
} OtelCtx;

static void otel_task(void* arg) {
    OtelCtx* c = arg;
    llm_otel_enter_span();
    c->trace_in_span = current_trace_id;
    llm_task_sleep_ns(10 * 1000000L);
    c->trace_after_yield = current_trace_id;
    llm_otel_exit_span();
    c->trace_after_exit = current_trace_id;
    mark_done();
}

static void test_otel_isolation(void) {
    reset_done();
    OtelCtx a = {0}, b = {0};
    llm_task_spawn_on(0, otel_task, &a);
    llm_task_spawn_on(0, otel_task, &b);
    CHECK(wait_done(2, 3000), "otel tasks done");
    CHECK(a.trace_in_span != 0 && b.trace_in_span != 0, "traces started");
    CHECK(a.trace_in_span != b.trace_in_span, "distinct traces per request");
    CHECK(a.trace_after_yield == a.trace_in_span, "task A trace survives yield");
    CHECK(b.trace_after_yield == b.trace_in_span, "task B trace survives yield");
    CHECK(a.trace_after_exit == 0 && b.trace_after_exit == 0, "span exit restores empty context");
}

// --- 8. structured scope wait from a task parks instead of blocking carrier --
static long slow_compute(const long* env) {
    usleep(200 * 1000);
    return env[0] + 1;
}

static long quick_compute(const long* env) {
    return env[0] + 2;
}

static void joining_task(void* arg) {
    (void)arg;
    long cap = 41;
    unsigned char cap_ref = 0;
    long fns[2] = {(long)slow_compute, (long)quick_compute};
    unsigned char ret_refs[2] = {0, 0};
    long out[2] = {0, 0};
    llm_scope_run_par(2, 0, 2, fns, ret_refs, &cap, &cap_ref, 1, out);
    CHECK(out[0] == 42 && out[1] == 43, "par results %ld, %ld", out[0], out[1]);
    mark_done();
}

static void test_join_parks(void) {
    reset_done();
    atomic_store(&g_ticks, 0);
    atomic_store(&g_stop_ticker, 0);
    llm_task_spawn_on(0, ticker, NULL);
    llm_task_spawn_on(0, joining_task, NULL);
    CHECK(wait_done(1, 3000), "join finished");
    atomic_store(&g_stop_ticker, 1);
    CHECK(wait_done(2, 2000), "ticker stopped");
    CHECK(atomic_load(&g_ticks) >= 10, "ticker kept running during join (%d ticks)", atomic_load(&g_ticks));
}

static const char* g_self;

// --- 9. deep recursion fits; overflow hits the guard page -------------------
static long recurse(long n) {
    volatile char pad[64];
    pad[0] = (char)n;
    if (n == 0) return pad[0];
    return recurse(n - 1) + 1 + pad[0] * 0;
}

static void deep_task(void* arg) {
    long depth = (long)arg;
    CHECK(recurse(depth) == depth, "recursion depth %ld", depth);
    mark_done();
}

static void infinite_task(void* arg) {
    (void)arg;
    recurse(1L << 40);
}

static void test_stack_depth_and_guard(void) {
    reset_done();
    llm_task_spawn(deep_task, (void*)50000L); // ~5 MB of frames in an 8 MB stack
    CHECK(wait_done(1, 5000), "deep recursion task finished");

    // Negative: overflow must fault on the guard page, not corrupt memory.
    // Run in a fresh process (re-exec) so the small stack setting applies.
    fflush(NULL);
    pid_t pid = fork();
    if (pid == 0) {
        execl(g_self, g_self, "--overflow", (char*)NULL);
        _exit(127);
    }
    int status = 0;
    waitpid(pid, &status, 0);
    CHECK(WIFSIGNALED(status) && (WTERMSIG(status) == SIGSEGV || WTERMSIG(status) == SIGBUS),
          "stack overflow terminates with SIGSEGV/SIGBUS (status 0x%x)", status);
}

// --- 10. tasks that finish before their wait deadline -----------------------
// The common request shape: wait on a socket with a long deadline, data
// arrives early, the task finishes. Its timer heap entry stays queued; later
// timer activity on the carrier must not read the freed task (found by
// valgrind in the pg suite as an invalid read in timer_prune_top).
static void early_reader(void* arg) {
    SockCtx* ctx = arg;
    ctx->rc = llm_wait_fd(ctx->fd, LLM_WAIT_READ, llm_monotonic_ns() + 30000000000L);
    if (ctx->rc > 0) {
        ssize_t n = read(ctx->fd, ctx->got, sizeof(ctx->got) - 1);
        if (n > 0) ctx->got[n] = 0;
    }
    mark_done();
}

static void short_sleeper(void* arg) {
    (void)arg;
    for (int i = 0; i < 5; i++) llm_task_sleep_ns(2 * 1000000L);
    mark_done();
}

static void test_finished_before_deadline(void) {
    enum { N = 64 };
    static SockCtx ctx[N];
    static int sv[N][2];
    reset_done();
    for (int i = 0; i < N; i++) {
        CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sv[i]) == 0, "socketpair");
        fcntl(sv[i][0], F_SETFL, O_NONBLOCK);
        memset(&ctx[i], 0, sizeof ctx[i]);
        ctx[i].fd = sv[i][0];
        llm_task_spawn(early_reader, &ctx[i]);
    }
    usleep(50 * 1000);
    for (int i = 0; i < N; i++) CHECK(write(sv[i][1], "PO-7731", 7) == 7, "write");
    CHECK(wait_done(N, 5000), "early readers finished");
    // Now drive the timer heap on every carrier past the stale entries.
    reset_done();
    for (int i = 0; i < 32; i++) llm_task_spawn(short_sleeper, NULL);
    CHECK(wait_done(32, 5000), "sleepers finished");
    int ok = 0;
    for (int i = 0; i < N; i++) {
        ok += ctx[i].rc == LLM_WAIT_READ && strcmp(ctx[i].got, "PO-7731") == 0;
        close(sv[i][0]);
        close(sv[i][1]);
    }
    CHECK(ok == N, "%d of %d readers got their data", ok, N);
}

int main(int argc, char** argv) {
    g_self = argv[0];
    if (argc > 1 && strcmp(argv[1], "--overflow") == 0) {
        setenv("LLM_TASK_STACK_KB", "256", 1);
        llm_task_spawn(infinite_task, NULL);
        sleep(5);
        return 0; // reaching here means the overflow went undetected
    }
    // Tests run with a fixed carrier count so carrier-0 pinning is meaningful.
    setenv("LLM_CARRIERS", "4", 1);
    RUN(test_thousand_concurrent_sleepers);
    RUN(test_socket_wake);
    RUN(test_wait_deadline);
    RUN(test_blocking_offload);
    RUN(test_pool_permits);
    RUN(test_panic_containment);
    RUN(test_otel_isolation);
    RUN(test_join_parks);
    RUN(test_stack_depth_and_guard);
    RUN(test_finished_before_deadline);
    CHECK(llm_task_live_count() <= 1, "live tasks leaked: %ld", llm_task_live_count());
    TEST_EXIT();
}
