// Panic unwinding (SPEC-panic-unwinding.md): a panic runs the cleanups of
// every frame between it and the nearest trap, then lands in the trap.
// The frames here stand in for generated code; their cleanup attributes
// play the part of the compiler's landing pads. Built with -fexceptions
// (run_c_tests.sh), without which C cleanups do not run during unwinding.
#include "common.h"
#include "test_util.h"
#include <stdatomic.h>
#include <sys/wait.h>

void llm_panic(long msg);
long llm_try(long (*body)(void*), void* arg, long (*fallback)(void*), void* farg);
extern __thread char* llm_panic_msg;

// --- an "owned value": counts allocations and releases ----------------------
static atomic_long g_live;     // owned values not yet released
static atomic_long g_released; // releases performed

static char* own(const char* what) {
    atomic_fetch_add(&g_live, 1);
    return strdup(what);
}
static void release(char** p) {
    if (*p) {
        free(*p);
        *p = NULL;
        atomic_fetch_sub(&g_live, 1);
        atomic_fetch_add(&g_released, 1);
    }
}
#define OWNED __attribute__((cleanup(release))) char*

static void reset_counts(void) {
    atomic_store(&g_live, 0);
    atomic_store(&g_released, 0);
}

// --- invoice posting: three frames, each owning a value ---------------------
typedef struct {
    int bad_line; // line that fails validation, 0 for none
    long posted;
} Invoice;

static __attribute__((noinline)) long validate_lines(Invoice* inv) {
    OWNED line_text = own("line 3: 4 x SKU-1182 @ $12.50");
    if (inv->bad_line) llm_panic((long)"line 3: negative quantity");
    return (long)strlen(line_text);
}

static __attribute__((noinline)) long post_invoice(Invoice* inv) {
    OWNED ledger_entry = own("AP 2000 / Expense 6100");
    long n = validate_lines(inv);
    inv->posted = 1;
    return n + (long)strlen(ledger_entry);
}

static long post_body(void* arg) {
    OWNED batch_id = own("BATCH-2026-12-16");
    return post_invoice(arg);
}
static long post_fallback(void* arg) {
    (void)arg;
    return -1;
}

static void test_cleanups_run_in_every_skipped_frame(void) {
    reset_counts();
    Invoice inv = {.bad_line = 3};
    long r = llm_try(post_body, &inv, post_fallback, &inv);
    CHECK(r == -1, "fallback result %ld", r);
    CHECK(inv.posted == 0, "nothing posted after the panic");
    CHECK(atomic_load(&g_live) == 0, "%ld owned values leaked", atomic_load(&g_live));
    CHECK(atomic_load(&g_released) == 3, "released %ld of 3", atomic_load(&g_released));
    CHECK_STR(llm_panic_msg, "line 3: negative quantity", "panic message");
    CHECK(llm_trap_stack == NULL, "trap stack restored");
}

static void test_no_panic_releases_once(void) {
    reset_counts();
    Invoice inv = {0};
    long r = llm_try(post_body, &inv, post_fallback, &inv);
    CHECK(r > 0 && inv.posted == 1, "posted, result %ld", r);
    CHECK(atomic_load(&g_live) == 0 && atomic_load(&g_released) == 3,
          "live %ld, released %ld", atomic_load(&g_live), atomic_load(&g_released));
}

// --- nested traps: the inner fallback panics into the outer trap ------------
static long inner_fallback(void* arg) {
    (void)arg;
    OWNED retry_note = own("retry with tenant default tax code");
    llm_panic((long)"tenant default tax code missing");
    return 0;
}
static long inner_body(void* arg) {
    return post_body(arg);
}
static long outer_body(void* arg) {
    OWNED tenant = own("tenant-a");
    return llm_try(inner_body, arg, inner_fallback, arg);
}

static void test_nested_traps(void) {
    reset_counts();
    Invoice inv = {.bad_line = 3};
    long r = llm_try(outer_body, &inv, post_fallback, &inv);
    CHECK(r == -1, "outer fallback result %ld", r);
    // inner body: 3 values; inner fallback: 1; outer body: 1.
    CHECK(atomic_load(&g_live) == 0 && atomic_load(&g_released) == 5,
          "live %ld, released %ld of 5", atomic_load(&g_live), atomic_load(&g_released));
    CHECK_STR(llm_panic_msg, "tenant default tax code missing", "outer sees the second panic");
    CHECK(llm_trap_stack == NULL, "trap stack restored");
}

// --- many panics: nothing accumulates ---------------------------------------
static void test_ten_thousand_panics(void) {
    reset_counts();
    long fallbacks = 0;
    for (int i = 0; i < 10000; i++) {
        Invoice inv = {.bad_line = (i % 2) ? 3 : 0};
        if (llm_try(post_body, &inv, post_fallback, &inv) == -1) fallbacks++;
    }
    CHECK(fallbacks == 5000, "fallbacks %ld", fallbacks);
    CHECK(atomic_load(&g_live) == 0 && atomic_load(&g_released) == 30000,
          "live %ld, released %ld of 30000", atomic_load(&g_live), atomic_load(&g_released));
}

// --- a frame without unwind information: the trap is still reached ----------
// The walk ends at that frame: cleanups below it run, the ones between it
// and the trap are lost (the pre-unwinding behavior, never worse).
static __attribute__((noinline, nouwtable, nothrow)) long legacy_adapter(Invoice* inv) {
    long r = validate_lines(inv);
    __asm__ volatile("" ::: "memory"); // keep the call out of tail position
    return r + 1;
}
static long legacy_body(void* arg) {
    OWNED batch_id = own("BATCH-LEGACY");
    return legacy_adapter(arg);
}

static void test_frame_without_unwind_info(void) {
    reset_counts();
    Invoice inv = {.bad_line = 3};
    long r = llm_try(legacy_body, &inv, post_fallback, &inv);
    CHECK(r == -1, "trap reached, result %ld", r);
    // validate_lines (below the gap) releases its line; legacy_body (above
    // it) cannot. Exactly 1 also proves the gap is real: with unwind
    // information everywhere it would be 2.
    CHECK(atomic_load(&g_released) == 1, "released %ld, want 1 (below the gap only)", atomic_load(&g_released));
    CHECK(llm_trap_stack == NULL, "trap stack restored");
    // Release what the skipped frame owned so the count stays honest.
    reset_counts();
}

// --- tasks: unwinding to the task root and after parking --------------------
static pthread_mutex_t g_m = PTHREAD_MUTEX_INITIALIZER;
static LlmWaitQueue g_done_q;
static int g_done = 0;
static atomic_int g_hook_calls;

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
static void panic_hook(LlmTask* t, const char* msg) {
    (void)t;
    (void)msg;
    atomic_fetch_add(&g_hook_calls, 1);
    mark_done();
}

static void request_task(void* arg) {
    {
        OWNED request = own("POST /invoices/INV-7781");
        llm_task_sleep_ns(20 * 1000000L); // parked, as on a database call
        Invoice inv = {.bad_line = (int)(long)arg};
        post_invoice(&inv);
    }
    mark_done();
}

static void test_task_root_unwinds(void) {
    reset_counts();
    llm_task_set_panic_hook(panic_hook);
    for (long i = 0; i < 200; i++) llm_task_spawn(request_task, (void*)(i % 2 ? 3L : 0L));
    CHECK(wait_done(200, 5000), "200 requests finished (%d)", g_done);
    CHECK(atomic_load(&g_hook_calls) == 100, "panic hook calls %d", atomic_load(&g_hook_calls));
    // 200 requests x (request + ledger entry + line) = 600 values.
    CHECK(atomic_load(&g_live) == 0 && atomic_load(&g_released) == 600,
          "live %ld, released %ld of 600", atomic_load(&g_live), atomic_load(&g_released));
    llm_task_set_panic_hook(NULL);
}

// --- a work item that panics on a joiner's stack -----------------------------
// llm_join helps the pool while it waits, so a joiner can run someone
// else's queued item. If that item panics, the unwind passes through the
// pool code on the joiner's stack; the item's handle must still complete
// (result 0), or whoever joins it waits forever.
long llm_fork(long fn_ptr, long arg_ptr);
long llm_join(long handle_ptr);

static void* busy_work(void* arg) {
    usleep((useconds_t)(long)arg);
    return (void*)1;
}
static void* revalue_work(void* arg) {
    (void)arg;
    OWNED note = own("FX revaluation EUR/USD");
    llm_panic((long)"exchange rate feed unavailable");
    return NULL;
}
static void* totals_work(void* arg) {
    (void)arg;
    return (void*)7;
}
static long join_body(void* arg) {
    return llm_join((long)arg);
}

typedef struct {
    long handle;
    long result;
    atomic_int finished;
} JoinCtx;
static void* join_thread(void* arg) {
    JoinCtx* j = arg;
    j->result = llm_join(j->handle);
    atomic_store(&j->finished, 1);
    return NULL;
}

static void test_joiner_panic_completes_handle(void) {
    reset_counts();
    long busy[16];
    int nbusy = (int)llm_max_threads;
    for (int i = 0; i < nbusy; i++) busy[i] = llm_fork((long)busy_work, 400000);
    usleep(100000); // every worker is asleep in a busy item
    long revalue = llm_fork((long)revalue_work, 0); // head of the queue
    long totals = llm_fork((long)totals_work, 0);
    // Joining totals from inside a trap: the main thread helps, takes the
    // revaluation item and runs it on its own stack, where it panics.
    long r = llm_try(join_body, (void*)totals, post_fallback, NULL);
    CHECK(r == -1, "the panic reached the joiner's trap, result %ld", r);
    CHECK_STR(llm_panic_msg, "exchange rate feed unavailable", "panic message");
    CHECK(atomic_load(&g_live) == 0 && atomic_load(&g_released) == 1,
          "live %ld, released %ld of 1", atomic_load(&g_live), atomic_load(&g_released));
    // The panicked item's handle completed: joining it returns 0.
    JoinCtx j = {.handle = revalue};
    pthread_t th;
    pthread_create(&th, NULL, join_thread, &j);
    long deadline = llm_monotonic_ns() + 2000L * 1000000L;
    while (!atomic_load(&j.finished) && llm_monotonic_ns() < deadline) usleep(1000);
    CHECK(atomic_load(&j.finished), "joining the panicked item hung");
    if (!atomic_load(&j.finished)) {
        fprintf(stderr, "  joiner hung; aborting the test binary\n");
        _exit(1);
    }
    pthread_join(th, NULL);
    CHECK(j.result == 0, "panicked item result %ld, want 0", j.result);
    CHECK(llm_join(totals) == 7, "the other item still completes");
    for (int i = 0; i < nbusy; i++) llm_join(busy[i]);
}

// --- a panic with no trap still ends the process ----------------------------
static void test_untrapped_panic_exits_1(void) {
    int pipefd[2];
    CHECK(pipe(pipefd) == 0, "pipe");
    pid_t pid = fork();
    if (pid == 0) {
        dup2(pipefd[1], 2);
        llm_panic((long)"ledger is out of balance");
        _exit(0); // unreachable
    }
    close(pipefd[1]);
    char buf[256] = {0};
    ssize_t n = read(pipefd[0], buf, sizeof(buf) - 1);
    close(pipefd[0]);
    int status = 0;
    waitpid(pid, &status, 0);
    CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 1, "exit status %d", WEXITSTATUS(status));
    CHECK(n > 0 && strstr(buf, "PANIC: ledger is out of balance"), "stderr: %s", buf);
}

int main(void) {
    setenv("LLM_CARRIERS", "4", 1);
    RUN(test_cleanups_run_in_every_skipped_frame);
    RUN(test_no_panic_releases_once);
    RUN(test_nested_traps);
    RUN(test_ten_thousand_panics);
    RUN(test_frame_without_unwind_info);
    RUN(test_task_root_unwinds);
    RUN(test_joiner_panic_completes_handle);
    RUN(test_untrapped_panic_exits_1);
    TEST_EXIT();
}
