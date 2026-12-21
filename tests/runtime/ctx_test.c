// Context switch (src/runtime/ctx.h, ctx_<arch>.S, ctx.c), tested on its
// own, without the scheduler: raw contexts on mmap'd stacks, driven from
// main. Runs against the assembly version and, built with
// -DLLM_CTX_PORTABLE, against the ucontext fallback.
#include "ctx.h"
#include "test_util.h"

#include <fenv.h>
#include <setjmp.h>
#include <stdint.h>
#include <sys/mman.h>
#include <unwind.h>

#define STACK_SIZE (256 * 1024)

static void* stack_new(void) {
    void* p = mmap(NULL, STACK_SIZE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    return p == MAP_FAILED ? NULL : p;
}

// The context running now, and where to go when it yields.
static void* g_main_sp;
static void* g_ctx_sp;
static void yield_to_main(void) { llm_ctx_swap(&g_ctx_sp, g_main_sp); }
static void resume_ctx(void) { llm_ctx_swap(&g_main_sp, g_ctx_sp); }

// --- ping-pong ----------------------------------------------------------------
static volatile long g_counter;
static void counting_entry(void) {
    for (;;) {
        g_counter++;
        yield_to_main();
    }
}

static void test_ping_pong_million_switches(void) {
    void* stack = stack_new();
    g_ctx_sp = llm_ctx_init(stack, STACK_SIZE, counting_entry);
    g_counter = 0;
    for (long i = 0; i < 1000000; i++) resume_ctx();
    CHECK(g_counter == 1000000, "counter %ld after 1,000,000 round trips", g_counter);
    munmap(stack, STACK_SIZE);
}

// --- callee-saved registers survive a switch ------------------------------------
// Twelve integers and eight doubles stay live across each swap, so the
// compiler keeps them in callee-saved registers (rbx r12-r15 rbp; x19-x28
// and d8-d15; s1-s11 and fs0-fs11) or in the frame. The other side runs code
// that uses every register it can between swaps. Any register the switch
// fails to restore corrupts a sum.
static volatile long g_seed = 7;
static volatile double g_fseed = 1.25;
static long g_ctx_sum, g_ctx_want;
static double g_ctx_fsum, g_ctx_fwant;

__attribute__((noinline)) static long churn(long x) {
    long a = x * 3, b = x ^ 0x5a5a, c = x + 11, d = x * x, e = x - 99, f = x << 3;
    long g = a * b, h = c * d, i = e * f, j = a + c + e, k = b + d + f, l = g ^ h ^ i;
    double p = (double)x * 0.5, q = p * 1.5, r = q - p, s = r * r;
    return a + b + c + d + e + f + g + h + i + j + k + l + (long)(p + q + r + s);
}

static void register_entry(void) {
    long base = g_seed;
    double fbase = g_fseed;
    long r0 = base * 1, r1 = base * 2, r2 = base * 3, r3 = base * 5, r4 = base * 7, r5 = base * 11;
    long r6 = base * 13, r7 = base * 17, r8 = base * 19, r9 = base * 23, r10 = base * 29, r11 = base * 31;
    double f0 = fbase * 1, f1 = fbase * 2, f2 = fbase * 3, f3 = fbase * 5;
    double f4 = fbase * 7, f5 = fbase * 11, f6 = fbase * 13, f7 = fbase * 17;
    for (int round = 0; round < 1000; round++) {
        yield_to_main();
        r0 += 1; r1 += 2; r2 += 3; r3 += 4; r4 += 5; r5 += 6;
        r6 += 7; r7 += 8; r8 += 9; r9 += 10; r10 += 11; r11 += 12;
        f0 += 0.5; f1 += 0.5; f2 += 0.5; f3 += 0.5; f4 += 0.5; f5 += 0.5; f6 += 0.5; f7 += 0.5;
    }
    g_ctx_sum = r0 + r1 + r2 + r3 + r4 + r5 + r6 + r7 + r8 + r9 + r10 + r11;
    g_ctx_want = base * (1 + 2 + 3 + 5 + 7 + 11 + 13 + 17 + 19 + 23 + 29 + 31) + 1000L * 78;
    g_ctx_fsum = f0 + f1 + f2 + f3 + f4 + f5 + f6 + f7;
    g_ctx_fwant = fbase * (1 + 2 + 3 + 5 + 7 + 11 + 13 + 17) + 1000 * 0.5 * 8;
    for (;;) yield_to_main();
}

static void test_callee_saved_registers_survive(void) {
    void* stack = stack_new();
    g_ctx_sp = llm_ctx_init(stack, STACK_SIZE, register_entry);
    long base = g_seed + 100;
    double fbase = g_fseed + 3;
    long m0 = base, m1 = base * 3, m2 = base * 9, m3 = base * 27, m4 = base * 81, m5 = base * 243;
    double h0 = fbase, h1 = fbase * 2, h2 = fbase * 4, h3 = fbase * 8;
    long noise = 0;
    for (int round = 0; round < 1001; round++) {
        resume_ctx();
        noise += churn(round);
        m0 -= 1; m1 -= 1; m2 -= 1; m3 -= 1; m4 -= 1; m5 -= 1;
        h0 -= 0.25; h1 -= 0.25; h2 -= 0.25; h3 -= 0.25;
    }
    CHECK(g_ctx_sum == g_ctx_want, "context integers: %ld, want %ld", g_ctx_sum, g_ctx_want);
    CHECK(g_ctx_fsum == g_ctx_fwant, "context doubles: %f, want %f", g_ctx_fsum, g_ctx_fwant);
    long msum = m0 + m1 + m2 + m3 + m4 + m5;
    long mwant = base * (1 + 3 + 9 + 27 + 81 + 243) - 1001L * 6;
    CHECK(msum == mwant, "main integers: %ld, want %ld", msum, mwant);
    double hsum = h0 + h1 + h2 + h3;
    double hwant = fbase * 15 - 1001 * 0.25 * 4;
    CHECK(hsum == hwant, "main doubles: %f, want %f", hsum, hwant);
    CHECK(noise != 0, "churn ran");
    munmap(stack, STACK_SIZE);
}

// --- each context keeps its own floating-point control state ----------------
#if (defined(__x86_64__) || defined(__aarch64__) || (defined(__riscv) && __riscv_xlen == 64 && defined(__riscv_float_abi_double))) && defined(LLM_CTX_ASM)
static int g_seen_mode;
static void rounding_entry(void) {
    fesetround(FE_UPWARD);
    yield_to_main();
    g_seen_mode = fegetround();
    for (;;) yield_to_main();
}

static void test_rounding_mode_is_per_context(void) {
    void* stack = stack_new();
    g_ctx_sp = llm_ctx_init(stack, STACK_SIZE, rounding_entry);
    CHECK(fegetround() == FE_TONEAREST, "main starts rounding to nearest");
    resume_ctx(); // context switches to round-upward, then yields
    CHECK(fegetround() == FE_TONEAREST, "main still rounds to nearest after the context changed its mode");
    resume_ctx();
    CHECK(g_seen_mode == FE_UPWARD, "the context kept its own mode (%d)", g_seen_mode);
    munmap(stack, STACK_SIZE);
}
#endif

// --- the stack bottom: alignment and a clean end for unwinders ----------------
static uintptr_t g_frame_addr;
static int g_bt_frames;
static _Unwind_Reason_Code g_bt_result;
static uintptr_t g_bt_last_ip;

static _Unwind_Reason_Code count_frame(struct _Unwind_Context* ctx, void* arg) {
    (void)arg;
    // libgcc reports the end of the stack as one last frame with IP 0.
    uintptr_t ip = _Unwind_GetIP(ctx);
    if (ip) g_bt_last_ip = ip;
    if (++g_bt_frames >= 64) return _URC_NORMAL_STOP; // a loop or garbage
    return _URC_NO_REASON;
}

__attribute__((noinline)) static void backtrace_here(void) {
    g_bt_frames = 0;
    g_bt_result = _Unwind_Backtrace(count_frame, NULL);
}

static void bottom_entry(void) {
    g_frame_addr = (uintptr_t)__builtin_frame_address(0);
    backtrace_here();
    for (;;) yield_to_main();
}

static void test_fresh_context_has_clean_stack_bottom(void) {
    void* stack = stack_new();
    g_ctx_sp = llm_ctx_init(stack, STACK_SIZE, bottom_entry);
    resume_ctx();
    CHECK(g_frame_addr % 16 == 0, "entry frame is 16-byte aligned (%#lx)", (unsigned long)g_frame_addr);
    CHECK(g_frame_addr > (uintptr_t)stack && g_frame_addr <= (uintptr_t)stack + STACK_SIZE,
          "entry runs on the context's own stack");
    CHECK(g_bt_result == _URC_END_OF_STACK, "backtrace ends cleanly (reason %d after %d frames)",
          (int)g_bt_result, g_bt_frames);
    CHECK(g_bt_frames <= 8, "backtrace is short: %d frames", g_bt_frames);
#if defined(LLM_CTX_ASM)
    extern void llm_task_entry(void);
    uintptr_t entry = (uintptr_t)llm_task_entry;
    CHECK(g_bt_last_ip > entry && g_bt_last_ip < entry + 64,
          "the outermost frame is llm_task_entry (ip %#lx, entry %#lx)",
          (unsigned long)g_bt_last_ip, (unsigned long)entry);
#endif
    munmap(stack, STACK_SIZE);
}

// A forced unwind (the mechanism llm_panic uses) that finds no trap walks to
// the stack bottom and must be told so, rather than running off the end.
static int g_fu_end_seen;
static int g_fu_frames;
static jmp_buf g_fu_jmp;
static struct _Unwind_Exception g_fu_exc;

static _Unwind_Reason_Code fu_stop(int version, _Unwind_Action actions, _Unwind_Exception_Class cls,
                                   struct _Unwind_Exception* exc, struct _Unwind_Context* ctx, void* arg) {
    (void)version; (void)cls; (void)exc; (void)ctx; (void)arg;
    if (actions & _UA_END_OF_STACK) {
        g_fu_end_seen = 1;
        longjmp(g_fu_jmp, 1);
    }
    if (++g_fu_frames >= 64) longjmp(g_fu_jmp, 2);
    return _URC_NO_REASON;
}

__attribute__((noinline)) static void forced_unwind_here(void) {
    memset(&g_fu_exc, 0, sizeof(g_fu_exc));
    g_fu_exc.exception_class = 0x4C4C4D0054455354ull;
    _Unwind_ForcedUnwind(&g_fu_exc, fu_stop, NULL);
}

static int g_fu_jump;
static void forced_unwind_entry(void) {
    g_fu_end_seen = 0;
    g_fu_frames = 0;
    g_fu_jump = setjmp(g_fu_jmp);
    if (g_fu_jump == 0) forced_unwind_here();
    for (;;) yield_to_main();
}

static void test_forced_unwind_stops_at_stack_bottom(void) {
    void* stack = stack_new();
    g_ctx_sp = llm_ctx_init(stack, STACK_SIZE, forced_unwind_entry);
    resume_ctx();
    CHECK(g_fu_jump == 1 && g_fu_end_seen, "unwind reported the end of the stack (jump %d, %d frames)",
          g_fu_jump, g_fu_frames);
    CHECK(g_fu_frames <= 8, "unwind walked %d frames", g_fu_frames);
    munmap(stack, STACK_SIZE);
}

// --- many contexts, round robin -------------------------------------------------
#define NCTX 500
static void* g_sps[NCTX];
static long g_totals[NCTX];
static int g_cur;
static void ledger_entry(void) {
    int me = g_cur;
    long total = 0;
    for (long posting = 1;; posting++) {
        total += posting * (me + 1);
        g_totals[me] = total;
        llm_ctx_swap(&g_sps[me], g_main_sp);
    }
}

static void test_five_hundred_contexts_round_robin(void) {
    void* stacks[NCTX];
    for (int i = 0; i < NCTX; i++) {
        stacks[i] = stack_new();
        g_sps[i] = llm_ctx_init(stacks[i], STACK_SIZE, ledger_entry);
    }
    for (int round = 0; round < 40; round++) {
        for (int i = 0; i < NCTX; i++) {
            g_cur = i;
            llm_ctx_swap(&g_main_sp, g_sps[i]);
        }
    }
    int bad = 0;
    for (int i = 0; i < NCTX; i++) {
        if (g_totals[i] != (long)(i + 1) * (40 * 41 / 2)) bad++;
    }
    CHECK(bad == 0, "%d of %d contexts have the wrong total", bad, NCTX);
    for (int i = 0; i < NCTX; i++) munmap(stacks[i], STACK_SIZE);
}

int main(void) {
#if defined(LLM_CTX_ASM)
    fprintf(stderr, "context switch: assembly\n");
#else
    fprintf(stderr, "context switch: portable (ucontext)\n");
#endif
    RUN(test_ping_pong_million_switches);
    RUN(test_callee_saved_registers_survive);
#if (defined(__x86_64__) || defined(__aarch64__) || (defined(__riscv) && __riscv_xlen == 64 && defined(__riscv_float_abi_double))) && defined(LLM_CTX_ASM)
    RUN(test_rounding_mode_is_per_context);
#endif
    RUN(test_fresh_context_has_clean_stack_bottom);
    RUN(test_forced_unwind_stops_at_stack_bottom);
    RUN(test_five_hundred_contexts_round_robin);
    TEST_EXIT();
}
