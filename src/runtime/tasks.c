// core-tasks: stackful coroutines on per-carrier reactors.
//
// Each carrier is an OS thread with its own reactor (epoll on Linux, poll()
// elsewhere), run queue and timer heap. Tasks are pinned to the carrier that
// runs them: no work stealing, so thread-local runtime state stays valid
// across yields and only needs to be swapped per task (trap stack, OTel span
// stack, panic message). Network I/O waits on the reactor; work that cannot
// be made nonblocking (disk, getaddrinfo) goes to a small blocking pool via
// llm_rt_blocking. Outside a task every API degrades to a plain blocking
// call, so components can use them unconditionally.
#define _GNU_SOURCE
#include "common.h"
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <sys/mman.h>
#ifdef __linux__
#include <sys/epoll.h>
#include <sys/eventfd.h>
#endif

// ---------------------------------------------------------------------------
// Context switch. llm_ctx_swap saves the callee-saved register set on the
// current stack, stores the stack pointer to *save and resumes the stack in
// next. A fresh stack is laid out so that the first swap "returns" into
// task_trampoline.
// ---------------------------------------------------------------------------
#if defined(__APPLE__)
#define LLM_SYM(name) "_" #name
#else
#define LLM_SYM(name) #name
#endif

void llm_ctx_swap(void** save, void* next);

#if defined(__x86_64__)
__asm__(
    ".text\n"
    ".globl " LLM_SYM(llm_ctx_swap) "\n"
#if !defined(__APPLE__)
    ".type llm_ctx_swap,@function\n"
#endif
    LLM_SYM(llm_ctx_swap) ":\n"
    "    pushq %rbp\n"
    "    pushq %rbx\n"
    "    pushq %r12\n"
    "    pushq %r13\n"
    "    pushq %r14\n"
    "    pushq %r15\n"
    "    subq $8, %rsp\n"
    "    stmxcsr (%rsp)\n"
    "    fnstcw 4(%rsp)\n"
    "    movq %rsp, (%rdi)\n"
    "    movq %rsi, %rsp\n"
    "    ldmxcsr (%rsp)\n"
    "    fldcw 4(%rsp)\n"
    "    addq $8, %rsp\n"
    "    popq %r15\n"
    "    popq %r14\n"
    "    popq %r13\n"
    "    popq %r12\n"
    "    popq %rbx\n"
    "    popq %rbp\n"
    "    ret\n"
#if !defined(__APPLE__)
    ".size llm_ctx_swap, .-llm_ctx_swap\n"
    ".section .note.GNU-stack,\"\",@progbits\n"
    ".text\n"
#endif
);
#define CTX_FRAME_WORDS 9 // fpu word, r15..rbp (6), trampoline, fake return
#elif defined(__aarch64__)
__asm__(
    ".text\n"
    ".globl " LLM_SYM(llm_ctx_swap) "\n"
    ".p2align 2\n"
    LLM_SYM(llm_ctx_swap) ":\n"
    "    sub sp, sp, #176\n"
    "    stp x19, x20, [sp, #0]\n"
    "    stp x21, x22, [sp, #16]\n"
    "    stp x23, x24, [sp, #32]\n"
    "    stp x25, x26, [sp, #48]\n"
    "    stp x27, x28, [sp, #64]\n"
    "    stp x29, x30, [sp, #80]\n"
    "    stp d8, d9, [sp, #96]\n"
    "    stp d10, d11, [sp, #112]\n"
    "    stp d12, d13, [sp, #128]\n"
    "    stp d14, d15, [sp, #144]\n"
    "    mov x9, sp\n"
    "    str x9, [x0]\n"
    "    mov sp, x1\n"
    "    ldp x19, x20, [sp, #0]\n"
    "    ldp x21, x22, [sp, #16]\n"
    "    ldp x23, x24, [sp, #32]\n"
    "    ldp x25, x26, [sp, #48]\n"
    "    ldp x27, x28, [sp, #64]\n"
    "    ldp x29, x30, [sp, #80]\n"
    "    ldp d8, d9, [sp, #96]\n"
    "    ldp d10, d11, [sp, #112]\n"
    "    ldp d12, d13, [sp, #128]\n"
    "    ldp d14, d15, [sp, #144]\n"
    "    add sp, sp, #176\n"
    "    ret\n"
);
#else
#error "core-tasks: unsupported architecture (x86_64 and aarch64 only)"
#endif

// ---------------------------------------------------------------------------
// AddressSanitizer: every switch between the scheduler stack and a task stack
// is announced, or ASan takes frames on the task stack for an overflow of the
// scheduler's (llm-clang LLM_SANITIZE=1). No-ops in a normal build.
// ---------------------------------------------------------------------------
#if defined(__has_feature)
#if __has_feature(address_sanitizer)
#define LLM_ASAN 1
#endif
#endif
#if defined(__SANITIZE_ADDRESS__) && !defined(LLM_ASAN)
#define LLM_ASAN 1
#endif
#ifdef LLM_ASAN
void __asan_unpoison_memory_region(void const volatile* addr, size_t size);
void __sanitizer_start_switch_fiber(void** fake_stack_save, const void* bottom, size_t size);
void __sanitizer_finish_switch_fiber(void* fake_stack_save, const void** bottom_old, size_t* size_old);
#define SAN_START(save, bottom, size) __sanitizer_start_switch_fiber((save), (bottom), (size))
#define SAN_FINISH(save, bottom_old, size_old) __sanitizer_finish_switch_fiber((save), (bottom_old), (size_old))
#else
#define SAN_START(save, bottom, size) ((void)0)
#define SAN_FINISH(save, bottom_old, size_old) ((void)0)
#endif

// ---------------------------------------------------------------------------
// Data structures
// ---------------------------------------------------------------------------
enum { T_READY = 1, T_RUNNING, T_PARKED, T_DONE };

typedef struct LlmCarrier LlmCarrier;

// A reactor registration: what to resume when an fd becomes ready.
typedef struct {
    LlmTask* task;
    unsigned long token;
    struct pollfd* pfd;
} PollSrc;

struct LlmTask {
    void* sp;
    void* stack_map;   // mmap base (guard page at the bottom)
    size_t stack_map_size;
    llm_task_fn fn;
    void* arg;
    void* data;
    LlmCarrier* carrier;
    int state;
    // Heap entries still naming this task. A task can finish while an entry
    // from an earlier park (woken early by fd readiness) is still queued, so
    // the struct outlives the task until the last entry is popped.
    int timer_refs;
    LlmTask* next;     // run queue link
    unsigned long park_token;
    int wake_reason;   // 1 woken, 0 timeout
    // Saved per-task thread-locals.
    llm_trap_frame_t* trap_stack;
    long trace_id;
    long span_id;
    int otel_depth;
    char* panic_msg;
    LlmError last_error;
    LlmOtelFrame otel_stack[LLM_OTEL_STACK_DEPTH];
    void* san_fake;    // ASan fake-stack handle while switched out
};

typedef struct {
    long deadline;
    LlmTask* task;
    unsigned long token;
} TimerEntry;

typedef struct WakeNode {
    LlmTask* task;
    unsigned long token;
    struct WakeNode* next;
} WakeNode;

struct LlmCarrier {
    int index;
    pthread_t thread;
    void* sched_sp;
    LlmTask* current;
    LlmTask* run_head;
    LlmTask* run_tail;
    // Cross-thread wakeups and spawns.
    pthread_mutex_t inbox_lock;
    WakeNode* inbox;
    LlmTask* spawn_inbox;
#ifdef __linux__
    int epfd;
    int wake_fd;
#else
    int wake_pipe[2];
    PollSrc** psrcs;   // registrations, parallel to pfds
    struct pollfd* pfds;
    int npoll, cap_poll;
#endif
    TimerEntry* timers;
    int ntimers, cap_timers;
    // Stack cache, so short-lived connection tasks do not mmap per request.
    void* stack_cache[32];
    int nstack_cache;
    // Scheduler stack bounds, learned on the first switch into a task (ASan).
    const void* sched_stack_bottom;
    size_t sched_stack_size;
    void* sched_san_fake;
};

static LlmCarrier* g_carriers = NULL;
static int g_ncarriers = 0;
static pthread_once_t g_tasks_once = PTHREAD_ONCE_INIT;
static _Atomic unsigned int g_rr = 0;
static _Atomic long g_live_tasks = 0;
static size_t g_stack_size = 0;
static size_t g_page = 4096;
static llm_task_panic_hook g_panic_hook = NULL;

static __thread LlmCarrier* tl_carrier = NULL;

long llm_monotonic_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (long)ts.tv_sec * 1000000000L + ts.tv_nsec;
}

int llm_in_task(void) {
    return tl_carrier && tl_carrier->current;
}

LlmTask* llm_task_current(void) {
    return tl_carrier ? tl_carrier->current : NULL;
}

int llm_task_carrier_count(void) { return g_ncarriers; }
int llm_task_carrier_index(void) { return tl_carrier ? tl_carrier->index : -1; }
void* llm_task_get_data(LlmTask* t) { return t ? t->data : NULL; }
void llm_task_set_data(LlmTask* t, void* data) { if (t) t->data = data; }
long llm_task_live_count(void) { return atomic_load(&g_live_tasks); }
void llm_task_set_panic_hook(llm_task_panic_hook hook) { g_panic_hook = hook; }

static long env_long(const char* name, long dflt, long lo, long hi) {
    const char* v = getenv(name);
    if (!v || !*v) return dflt;
    char* end;
    long n = strtol(v, &end, 10);
    if (*end || n < lo || n > hi) return dflt;
    return n;
}

// ---------------------------------------------------------------------------
// Reactor
// ---------------------------------------------------------------------------
static void carrier_notify(LlmCarrier* c) {
#ifdef __linux__
    uint64_t one = 1;
    ssize_t r = write(c->wake_fd, &one, sizeof(one));
    (void)r;
#else
    char b = 1;
    ssize_t r = write(c->wake_pipe[1], &b, 1);
    (void)r;
#endif
}

static void reactor_add(LlmCarrier* c, PollSrc* src) {
#ifdef __linux__
    struct epoll_event ev;
    memset(&ev, 0, sizeof(ev));
    ev.events = EPOLLONESHOT;
    if (src->pfd->events & POLLIN) ev.events |= EPOLLIN | EPOLLRDHUP;
    if (src->pfd->events & POLLOUT) ev.events |= EPOLLOUT;
    ev.data.ptr = src;
    if (epoll_ctl(c->epfd, EPOLL_CTL_ADD, src->pfd->fd, &ev) != 0 && errno == EEXIST) {
        epoll_ctl(c->epfd, EPOLL_CTL_MOD, src->pfd->fd, &ev);
    }
#else
    if (c->npoll == c->cap_poll) {
        c->cap_poll = c->cap_poll ? c->cap_poll * 2 : 64;
        c->pfds = realloc(c->pfds, sizeof(struct pollfd) * c->cap_poll);
        c->psrcs = realloc(c->psrcs, sizeof(PollSrc*) * c->cap_poll);
    }
    c->pfds[c->npoll].fd = src->pfd->fd;
    c->pfds[c->npoll].events = src->pfd->events;
    c->pfds[c->npoll].revents = 0;
    c->psrcs[c->npoll] = src;
    c->npoll++;
#endif
}

static void reactor_del(LlmCarrier* c, PollSrc* src) {
#ifdef __linux__
    epoll_ctl(c->epfd, EPOLL_CTL_DEL, src->pfd->fd, NULL);
#else
    for (int i = 0; i < c->npoll; i++) {
        if (c->psrcs[i] == src) {
            c->npoll--;
            c->pfds[i] = c->pfds[c->npoll];
            c->psrcs[i] = c->psrcs[c->npoll];
            return;
        }
    }
#endif
}

static void run_enqueue(LlmCarrier* c, LlmTask* t) {
    t->state = T_READY;
    t->next = NULL;
    if (c->run_tail) c->run_tail->next = t; else c->run_head = t;
    c->run_tail = t;
}

static void resume_parked(LlmCarrier* c, LlmTask* t, unsigned long token, int reason) {
    if (t->state != T_PARKED || t->park_token != token) return; // stale
    t->wake_reason = reason;
    run_enqueue(c, t);
}

// --- timer min-heap -------------------------------------------------------
static void timer_release(LlmCarrier* c, LlmTask* t);

static void timer_push(LlmCarrier* c, long deadline, LlmTask* t, unsigned long token) {
    if (c->ntimers == c->cap_timers) {
        c->cap_timers = c->cap_timers ? c->cap_timers * 2 : 64;
        c->timers = realloc(c->timers, sizeof(TimerEntry) * c->cap_timers);
    }
    int i = c->ntimers++;
    c->timers[i] = (TimerEntry){deadline, t, token};
    t->timer_refs++;
    while (i > 0) {
        int p = (i - 1) / 2;
        if (c->timers[p].deadline <= c->timers[i].deadline) break;
        TimerEntry tmp = c->timers[p]; c->timers[p] = c->timers[i]; c->timers[i] = tmp;
        i = p;
    }
}

static TimerEntry timer_pop(LlmCarrier* c) {
    TimerEntry top = c->timers[0];
    c->timers[0] = c->timers[--c->ntimers];
    int i = 0;
    for (;;) {
        int l = 2 * i + 1, r = l + 1, m = i;
        if (l < c->ntimers && c->timers[l].deadline < c->timers[m].deadline) m = l;
        if (r < c->ntimers && c->timers[r].deadline < c->timers[m].deadline) m = r;
        if (m == i) break;
        TimerEntry tmp = c->timers[m]; c->timers[m] = c->timers[i]; c->timers[i] = tmp;
        i = m;
    }
    return top;
}

// Drops heap entries whose park already ended, so the heap does not grow
// with every request that finished before its deadline.
static void timer_prune_top(LlmCarrier* c) {
    while (c->ntimers > 0) {
        TimerEntry* e = &c->timers[0];
        if (e->task->state == T_PARKED && e->task->park_token == e->token) break;
        TimerEntry dead = timer_pop(c);
        timer_release(c, dead.task);
    }
}

// ---------------------------------------------------------------------------
// Stacks
// ---------------------------------------------------------------------------
static void* stack_alloc(LlmCarrier* c, size_t* map_size) {
    *map_size = g_stack_size + g_page;
    if (c && c->nstack_cache > 0) {
        void* m = c->stack_cache[--c->nstack_cache];
#ifdef LLM_ASAN
        // The previous task never unwound: its frames' redzones are still
        // poisoned in the shadow and would read as overflows in the next.
        __asan_unpoison_memory_region((char*)m + g_page, *map_size - g_page);
#endif
        return m;
    }
    int flags = MAP_PRIVATE | MAP_ANON;
#ifdef MAP_NORESERVE
    flags |= MAP_NORESERVE;
#endif
#ifdef MAP_STACK
    flags |= MAP_STACK;
#endif
    void* m = mmap(NULL, *map_size, PROT_READ | PROT_WRITE, flags, -1, 0);
    if (m == MAP_FAILED) return NULL;
    // Guard page: a stack overflow faults instead of corrupting a neighbor.
    if (mprotect(m, g_page, PROT_NONE) != 0) {
        munmap(m, *map_size);
        return NULL;
    }
    return m;
}

static void stack_free(LlmCarrier* c, void* m, size_t map_size) {
    if (c && c->nstack_cache < (int)(sizeof(c->stack_cache) / sizeof(c->stack_cache[0]))) {
        c->stack_cache[c->nstack_cache++] = m;
        return;
    }
    munmap(m, map_size);
}

// ---------------------------------------------------------------------------
// Task lifecycle
// ---------------------------------------------------------------------------
static void task_finish(void) __attribute__((noreturn));

static inline void san_to_scheduler(LlmCarrier* c, LlmTask* t, int dying) {
    (void)c; (void)t; (void)dying;
    SAN_START(dying ? NULL : &t->san_fake, c->sched_stack_bottom, c->sched_stack_size);
}

static inline void san_back_in_task(LlmCarrier* c, LlmTask* t) {
    (void)c; (void)t;
    SAN_FINISH(t->san_fake, &c->sched_stack_bottom, &c->sched_stack_size);
}

static void task_trampoline(void) {
    LlmTask* t = tl_carrier->current;
    san_back_in_task(tl_carrier, t);
    // Root trap frame: an unhandled panic ends this task, not the process.
    llm_trap_frame_t frame;
    frame.next = NULL;
    frame.anchor = (uintptr_t)__builtin_frame_address(0);
    llm_trap_stack = &frame;
    if (setjmp(frame.buf) == 0) {
        t->fn(t->arg);
    } else {
        const char* msg = llm_panic_msg ? llm_panic_msg : "Unknown error";
        fprintf(stderr, "PANIC in task (task ended, process continues): %s\n", msg);
        if (g_panic_hook) g_panic_hook(t, msg);
    }
    llm_trap_stack = NULL;
    task_finish();
}

static void task_finish(void) {
    LlmCarrier* c = tl_carrier;
    LlmTask* t = c->current;
    t->state = T_DONE;
    san_to_scheduler(c, t, 1);
    llm_ctx_swap(&t->sp, c->sched_sp);
    __builtin_unreachable();
}

static LlmTask* task_new(LlmCarrier* c, llm_task_fn fn, void* arg) {
    LlmTask* t = calloc(1, sizeof(LlmTask));
    if (!t) return NULL;
    t->stack_map = stack_alloc(c, &t->stack_map_size);
    if (!t->stack_map) {
        free(t);
        return NULL;
    }
    t->fn = fn;
    t->arg = arg;
    t->carrier = c;
    uintptr_t top = ((uintptr_t)t->stack_map + t->stack_map_size) & ~(uintptr_t)15;
#if defined(__x86_64__)
    uint64_t* sp = (uint64_t*)top;
    *--sp = 0;                              // fake return address for the trampoline frame
    *--sp = (uint64_t)task_trampoline;      // ret target
    for (int i = 0; i < 6; i++) *--sp = 0;  // rbp rbx r12 r13 r14 r15
    *--sp = 0x037F00001F80ull;              // MXCSR (low) and x87 control word (high)
    t->sp = sp;
#elif defined(__aarch64__)
    uint64_t* sp = (uint64_t*)(top - 176);
    memset(sp, 0, 176);
    sp[10] = 0;                             // x29
    sp[11] = (uint64_t)task_trampoline;     // x30
    t->sp = sp;
#endif
    atomic_fetch_add(&g_live_tasks, 1);
    return t;
}

static void task_free(LlmCarrier* c, LlmTask* t) {
    if (t->stack_map) {
        stack_free(c, t->stack_map, t->stack_map_size);
        t->stack_map = NULL;
        free(t->panic_msg);
        t->panic_msg = NULL;
        free(t->last_error.msg);
        t->last_error.msg = NULL;
        atomic_fetch_sub(&g_live_tasks, 1);
    }
    if (t->timer_refs == 0) free(t); // else freed by timer_release
}

// Called for every popped heap entry once nothing else will read it.
static void timer_release(LlmCarrier* c, LlmTask* t) {
    if (--t->timer_refs == 0 && t->state == T_DONE) task_free(c, t);
}

static void run_task(LlmCarrier* c, LlmTask* t) {
    c->current = t;
    t->state = T_RUNNING;
    // Swap in the task's thread-locals.
    llm_trap_stack = t->trap_stack;
    current_trace_id = t->trace_id;
    current_span_id = t->span_id;
    llm_otel_stack = t->otel_stack;
    llm_otel_depth = t->otel_depth;
    char* saved_panic = llm_panic_msg;
    llm_panic_msg = t->panic_msg;
    LlmError saved_error = llm_last_error;
    llm_last_error = t->last_error;

    SAN_START(&c->sched_san_fake, t->stack_map, t->stack_map_size);
    llm_ctx_swap(&c->sched_sp, t->sp);
    SAN_FINISH(c->sched_san_fake, NULL, NULL);

    // Back on the scheduler stack: save the task's thread-locals.
    t->trap_stack = llm_trap_stack;
    t->trace_id = current_trace_id;
    t->span_id = current_span_id;
    t->otel_depth = llm_otel_depth;
    t->panic_msg = llm_panic_msg;
    t->last_error = llm_last_error;
    llm_trap_stack = NULL;
    current_trace_id = 0;
    current_span_id = 0;
    llm_otel_stack = NULL;
    llm_otel_depth = 0;
    llm_panic_msg = saved_panic;
    llm_last_error = saved_error;
    c->current = NULL;

    if (t->state == T_DONE) {
        task_free(c, t);
    } else if (t->state == T_RUNNING) {
        run_enqueue(c, t); // yielded
    }
    // T_PARKED: resumed later by a wake, an fd event or a timer.
}

// ---------------------------------------------------------------------------
// Carrier loop
// ---------------------------------------------------------------------------
static void drain_inbox(LlmCarrier* c) {
    pthread_mutex_lock(&c->inbox_lock);
    WakeNode* w = c->inbox;
    LlmTask* s = c->spawn_inbox;
    c->inbox = NULL;
    c->spawn_inbox = NULL;
    pthread_mutex_unlock(&c->inbox_lock);
    // Spawn inbox is LIFO; reverse to keep spawn order.
    LlmTask* rev = NULL;
    while (s) { LlmTask* n = s->next; s->next = rev; rev = s; s = n; }
    while (rev) { LlmTask* n = rev->next; run_enqueue(c, rev); rev = n; }
    WakeNode* wrev = NULL;
    while (w) { WakeNode* n = w->next; w->next = wrev; wrev = w; w = n; }
    while (wrev) {
        WakeNode* n = wrev->next;
        resume_parked(c, wrev->task, wrev->token, 1);
        free(wrev);
        wrev = n;
    }
}

static void* carrier_main(void* arg) {
    LlmCarrier* c = arg;
    tl_carrier = c;
    // Carrier threads never take process signals; the main thread does.
    sigset_t all;
    sigfillset(&all);
    pthread_sigmask(SIG_BLOCK, &all, NULL);
#ifdef __linux__
    struct epoll_event events[128];
#endif
    for (;;) {
        drain_inbox(c);
        while (c->run_head) {
            LlmTask* t = c->run_head;
            c->run_head = t->next;
            if (!c->run_head) c->run_tail = NULL;
            run_task(c, t);
        }
        timer_prune_top(c);
        int timeout_ms = -1;
        if (c->ntimers > 0) {
            long now = llm_monotonic_ns();
            long d = c->timers[0].deadline - now;
            timeout_ms = d <= 0 ? 0 : (int)((d + 999999) / 1000000);
        }
#ifdef __linux__
        int n = epoll_wait(c->epfd, events, 128, timeout_ms);
        for (int i = 0; i < n; i++) {
            if (events[i].data.ptr == NULL) {
                uint64_t v;
                ssize_t r = read(c->wake_fd, &v, sizeof(v));
                (void)r;
                continue;
            }
            PollSrc* src = events[i].data.ptr;
            short rev = 0;
            if (events[i].events & (EPOLLIN | EPOLLRDHUP)) rev |= POLLIN;
            if (events[i].events & EPOLLOUT) rev |= POLLOUT;
            if (events[i].events & EPOLLERR) rev |= POLLERR;
            if (events[i].events & EPOLLHUP) rev |= POLLHUP;
            if (src->task->state == T_PARKED && src->task->park_token == src->token) {
                src->pfd->revents = rev;
                resume_parked(c, src->task, src->token, 1);
            }
        }
#else
        // Portable fallback: rebuild a pollfd array each turn.
        int total = c->npoll + 1;
        struct pollfd* pf = malloc(sizeof(struct pollfd) * total);
        pf[0].fd = c->wake_pipe[0];
        pf[0].events = POLLIN;
        pf[0].revents = 0;
        memcpy(pf + 1, c->pfds, sizeof(struct pollfd) * c->npoll);
        PollSrc** srcs = malloc(sizeof(PollSrc*) * (c->npoll + 1));
        memcpy(srcs, c->psrcs, sizeof(PollSrc*) * c->npoll);
        int count = c->npoll;
        int n = poll(pf, total, timeout_ms);
        if (n > 0) {
            if (pf[0].revents) {
                char buf[64];
                ssize_t r = read(c->wake_pipe[0], buf, sizeof(buf));
                (void)r;
            }
            for (int i = 0; i < count; i++) {
                if (!pf[i + 1].revents) continue;
                PollSrc* src = srcs[i];
                if (src->task->state == T_PARKED && src->task->park_token == src->token) {
                    src->pfd->revents = pf[i + 1].revents;
                    resume_parked(c, src->task, src->token, 1);
                }
            }
        }
        free(pf);
        free(srcs);
#endif
        long now = llm_monotonic_ns();
        while (c->ntimers > 0 && c->timers[0].deadline <= now) {
            TimerEntry e = timer_pop(c);
            resume_parked(c, e.task, e.token, 0);
            timer_release(c, e.task);
        }
    }
    return NULL;
}

static void tasks_init(void) {
    long ncpu = sysconf(_SC_NPROCESSORS_ONLN);
    if (ncpu < 1) ncpu = 1;
    g_ncarriers = (int)env_long("LLM_CARRIERS", ncpu > 64 ? 64 : ncpu, 1, 256);
    g_page = (size_t)sysconf(_SC_PAGESIZE);
    // Default stack reservation: 8 MiB, matching the pthread default the
    // llm_fork pool and the main thread run with. Only touched pages are
    // committed. Under vm.overcommit_memory=2 lower it with LLM_TASK_STACK_KB.
    size_t kb = (size_t)env_long("LLM_TASK_STACK_KB", 8192, 64, 1 << 20);
    g_stack_size = (kb * 1024 + g_page - 1) & ~(g_page - 1);
    g_carriers = calloc((size_t)g_ncarriers, sizeof(LlmCarrier));
    for (int i = 0; i < g_ncarriers; i++) {
        LlmCarrier* c = &g_carriers[i];
        c->index = i;
        pthread_mutex_init(&c->inbox_lock, NULL);
#ifdef __linux__
        c->epfd = epoll_create1(EPOLL_CLOEXEC);
        c->wake_fd = eventfd(0, EFD_NONBLOCK | EFD_CLOEXEC);
        struct epoll_event ev;
        memset(&ev, 0, sizeof(ev));
        ev.events = EPOLLIN;
        ev.data.ptr = NULL;
        epoll_ctl(c->epfd, EPOLL_CTL_ADD, c->wake_fd, &ev);
#else
        if (pipe(c->wake_pipe) == 0) {
            fcntl(c->wake_pipe[0], F_SETFL, O_NONBLOCK);
            fcntl(c->wake_pipe[1], F_SETFL, O_NONBLOCK);
            fcntl(c->wake_pipe[0], F_SETFD, FD_CLOEXEC);
            fcntl(c->wake_pipe[1], F_SETFD, FD_CLOEXEC);
        }
#endif
        pthread_attr_t attr;
        pthread_attr_init(&attr);
        pthread_attr_setstacksize(&attr, 256 * 1024);
        pthread_create(&c->thread, &attr, carrier_main, c);
        pthread_attr_destroy(&attr);
    }
}

static void ensure_tasks(void) {
    pthread_once(&g_tasks_once, tasks_init);
}

LlmTask* llm_task_spawn_on(int carrier, llm_task_fn fn, void* arg) {
    ensure_tasks();
    LlmCarrier* c = &g_carriers[((unsigned)carrier) % (unsigned)g_ncarriers];
    LlmTask* t = task_new(tl_carrier == c ? c : NULL, fn, arg);
    if (!t) return NULL;
    t->carrier = c;
    if (tl_carrier == c) {
        run_enqueue(c, t);
    } else {
        pthread_mutex_lock(&c->inbox_lock);
        t->next = c->spawn_inbox;
        c->spawn_inbox = t;
        pthread_mutex_unlock(&c->inbox_lock);
        carrier_notify(c);
    }
    return t;
}

LlmTask* llm_task_spawn(llm_task_fn fn, void* arg) {
    ensure_tasks();
    if (tl_carrier) return llm_task_spawn_on(tl_carrier->index, fn, arg);
    unsigned idx = atomic_fetch_add(&g_rr, 1);
    return llm_task_spawn_on((int)(idx % (unsigned)g_ncarriers), fn, arg);
}

// ---------------------------------------------------------------------------
// Park / wake / yield / sleep
// ---------------------------------------------------------------------------
unsigned long llm_task_prepare_park(void) {
    LlmTask* t = llm_task_current();
    if (!t) return 0;
    return ++t->park_token;
}

int llm_task_park(long deadline_ns) {
    LlmCarrier* c = tl_carrier;
    LlmTask* t = c->current;
    if (deadline_ns > 0) timer_push(c, deadline_ns, t, t->park_token);
    t->state = T_PARKED;
    t->wake_reason = 0;
    san_to_scheduler(c, t, 0);
    llm_ctx_swap(&t->sp, c->sched_sp);
    san_back_in_task(c, t);
    // Resumed on the same carrier (tasks are pinned).
    return t->wake_reason;
}

void llm_task_wake(LlmTask* t, unsigned long token) {
    LlmCarrier* c = t->carrier;
    if (tl_carrier == c && !c->current) {
        resume_parked(c, t, token, 1);
        return;
    }
    if (tl_carrier == c) {
        // Woken from another task on the same carrier: the target is parked
        // (only one task runs at a time), so resume it directly.
        resume_parked(c, t, token, 1);
        return;
    }
    WakeNode* w = malloc(sizeof(WakeNode));
    w->task = t;
    w->token = token;
    pthread_mutex_lock(&c->inbox_lock);
    w->next = c->inbox;
    c->inbox = w;
    pthread_mutex_unlock(&c->inbox_lock);
    carrier_notify(c);
}

void llm_task_yield(void) {
    LlmCarrier* c = tl_carrier;
    if (!c || !c->current) {
        sched_yield();
        return;
    }
    LlmTask* t = c->current;
    san_to_scheduler(c, t, 0);
    llm_ctx_swap(&t->sp, c->sched_sp); // state stays RUNNING -> re-enqueued
    san_back_in_task(c, t);
}

void llm_task_sleep_ns(long ns) {
    if (!llm_in_task()) {
        struct timespec ts = {ns / 1000000000L, ns % 1000000000L};
        while (nanosleep(&ts, &ts) != 0 && errno == EINTR) {}
        return;
    }
    llm_task_prepare_park();
    while (llm_task_park(llm_monotonic_ns() + ns) != 0) {
        // Spurious wake (none are expected); re-park until the deadline.
        llm_task_prepare_park();
    }
}

// ---------------------------------------------------------------------------
// fd waits
// ---------------------------------------------------------------------------
int llm_wait_fds(struct pollfd* fds, int n, long deadline_ns) {
    for (int i = 0; i < n; i++) fds[i].revents = 0;
    if (!llm_in_task()) {
        for (;;) {
            int timeout = -1;
            if (deadline_ns > 0) {
                long d = deadline_ns - llm_monotonic_ns();
                if (d <= 0) return 0;
                timeout = (int)((d + 999999) / 1000000);
            }
            int r = poll(fds, (nfds_t)n, timeout);
            if (r < 0 && errno == EINTR) continue;
            return r;
        }
    }
    // Fast path: already ready? Avoids a reactor round trip for sockets that
    // have buffered data.
    int ready = poll(fds, (nfds_t)n, 0);
    if (ready != 0) return ready;
    if (deadline_ns > 0 && deadline_ns <= llm_monotonic_ns()) return 0;

    LlmCarrier* c = tl_carrier;
    LlmTask* t = c->current;
    unsigned long token = llm_task_prepare_park();
    PollSrc stack_srcs[8];
    PollSrc* srcs = n <= 8 ? stack_srcs : malloc(sizeof(PollSrc) * (size_t)n);
    for (int i = 0; i < n; i++) {
        srcs[i].task = t;
        srcs[i].token = token;
        srcs[i].pfd = &fds[i];
        reactor_add(c, &srcs[i]);
    }
    int woke = llm_task_park(deadline_ns);
    for (int i = 0; i < n; i++) reactor_del(c, &srcs[i]);
    if (srcs != stack_srcs) free(srcs);
    if (!woke) return 0;
    int count = 0;
    for (int i = 0; i < n; i++) if (fds[i].revents) count++;
    if (count == 0) {
        // Woken by an event whose revents landed on a sibling registration
        // that has since been removed; re-check readiness directly.
        count = poll(fds, (nfds_t)n, 0);
    }
    return count;
}

int llm_wait_fd(int fd, int events, long deadline_ns) {
    struct pollfd p;
    p.fd = fd;
    p.events = (short)(((events & LLM_WAIT_READ) ? POLLIN : 0) | ((events & LLM_WAIT_WRITE) ? POLLOUT : 0));
    p.revents = 0;
    int r = llm_wait_fds(&p, 1, deadline_ns);
    if (r <= 0) return r;
    int mask = 0;
    if (p.revents & (POLLIN | POLLHUP | POLLERR)) mask |= LLM_WAIT_READ;
    if (p.revents & (POLLOUT | POLLHUP | POLLERR)) mask |= LLM_WAIT_WRITE;
    return mask ? mask : LLM_WAIT_READ;
}

// ---------------------------------------------------------------------------
// Wait queues
// ---------------------------------------------------------------------------
struct LlmWaiter {
    LlmTask* task;
    unsigned long token;
    pthread_cond_t cond;
    int is_thread;
    int signaled;
    LlmWaiter* next;
};

static void waitq_remove(LlmWaitQueue* q, LlmWaiter* w) {
    LlmWaiter* prev = NULL;
    for (LlmWaiter* it = q->head; it; prev = it, it = it->next) {
        if (it == w) {
            if (prev) prev->next = it->next; else q->head = it->next;
            if (q->tail == it) q->tail = prev;
            return;
        }
    }
}

int llm_waitq_wait(LlmWaitQueue* q, pthread_mutex_t* m, long deadline_ns) {
    LlmWaiter w;
    memset(&w, 0, sizeof(w));
    if (q->tail) q->tail->next = &w; else q->head = &w;
    q->tail = &w;
    if (llm_in_task()) {
        w.task = llm_task_current();
        w.token = llm_task_prepare_park();
        pthread_mutex_unlock(m);
        llm_task_park(deadline_ns);
        pthread_mutex_lock(m);
    } else {
        w.is_thread = 1;
        pthread_cond_init(&w.cond, NULL);
        while (!w.signaled) {
            if (deadline_ns > 0) {
                long d = deadline_ns - llm_monotonic_ns();
                if (d <= 0) break;
                struct timespec ts;
                clock_gettime(CLOCK_REALTIME, &ts);
                long ns = ts.tv_nsec + d % 1000000000L;
                ts.tv_sec += d / 1000000000L + ns / 1000000000L;
                ts.tv_nsec = ns % 1000000000L;
                pthread_cond_timedwait(&w.cond, m, &ts);
            } else {
                pthread_cond_wait(&w.cond, m);
            }
        }
        pthread_cond_destroy(&w.cond);
    }
    if (!w.signaled) waitq_remove(q, &w);
    return w.signaled;
}

int llm_waitq_signal(LlmWaitQueue* q) {
    LlmWaiter* w = q->head;
    if (!w) return 0;
    q->head = w->next;
    if (!q->head) q->tail = NULL;
    w->signaled = 1;
    if (w->is_thread) {
        pthread_cond_signal(&w->cond);
    } else {
        llm_task_wake(w->task, w->token);
    }
    return 1;
}

void llm_waitq_broadcast(LlmWaitQueue* q) {
    while (llm_waitq_signal(q)) {}
}

// ---------------------------------------------------------------------------
// Blocking pool
// ---------------------------------------------------------------------------
typedef struct BlockingJob {
    llm_blocking_fn fn;
    void* arg;
    long result;
    LlmTask* task;
    unsigned long token;
    struct BlockingJob* next;
} BlockingJob;

static pthread_mutex_t g_blk_lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t g_blk_cond = PTHREAD_COND_INITIALIZER;
static BlockingJob* g_blk_head = NULL;
static BlockingJob* g_blk_tail = NULL;
static pthread_once_t g_blk_once = PTHREAD_ONCE_INIT;

static void* blocking_worker(void* unused) {
    (void)unused;
    sigset_t all;
    sigfillset(&all);
    pthread_sigmask(SIG_BLOCK, &all, NULL);
    for (;;) {
        pthread_mutex_lock(&g_blk_lock);
        while (!g_blk_head) pthread_cond_wait(&g_blk_cond, &g_blk_lock);
        BlockingJob* j = g_blk_head;
        g_blk_head = j->next;
        if (!g_blk_head) g_blk_tail = NULL;
        pthread_mutex_unlock(&g_blk_lock);
        j->result = j->fn(j->arg);
        llm_task_wake(j->task, j->token);
    }
    return NULL;
}

static void blocking_init(void) {
    int n = (int)env_long("LLM_BLOCKING_THREADS", 4, 1, 256);
    for (int i = 0; i < n; i++) {
        pthread_t th;
        pthread_create(&th, NULL, blocking_worker, NULL);
        pthread_detach(th);
    }
}

long llm_rt_blocking(llm_blocking_fn fn, void* arg) {
    if (!llm_in_task()) return fn(arg);
    pthread_once(&g_blk_once, blocking_init);
    BlockingJob j;
    memset(&j, 0, sizeof(j));
    j.fn = fn;
    j.arg = arg;
    j.task = llm_task_current();
    j.token = llm_task_prepare_park();
    pthread_mutex_lock(&g_blk_lock);
    if (g_blk_tail) g_blk_tail->next = &j; else g_blk_head = &j;
    g_blk_tail = &j;
    pthread_cond_signal(&g_blk_cond);
    pthread_mutex_unlock(&g_blk_lock);
    while (!llm_task_park(0)) {}
    return j.result;
}
