// Fresh-stack layout for the assembly context switch, and the portable
// ucontext fallback. See ctx.h.
#if defined(__APPLE__) && !defined(_XOPEN_SOURCE)
#define _XOPEN_SOURCE 600 // ucontext is behind this on macOS
#endif
#include "ctx.h"
#include <stdint.h>
#include <string.h>

#if defined(LLM_CTX_ASM)

void llm_task_entry(void);

void* llm_ctx_init(void* base, size_t size, void (*entry)(void)) {
    uintptr_t top = ((uintptr_t)base + size) & ~(uintptr_t)15;
    uint64_t* frame = (uint64_t*)(top - LLM_CTX_FRAME);
    memset(frame, 0, LLM_CTX_FRAME);
#if defined(__x86_64__)
    // Default MXCSR (all exceptions masked, round to nearest) in the low
    // half, default x87 control word in the high half.
    frame[0] = 0x037F00001F80ull;
#endif
    // On aarch64 and riscv64 LP64D, default FPCR / fcsr (round-to-nearest,
    // all exceptions masked) is 0, already cleared by memset above.
    frame[LLM_CTX_ENTRY_SLOT] = (uint64_t)(uintptr_t)entry;
    frame[LLM_CTX_RET_SLOT] = (uint64_t)(uintptr_t)llm_task_entry;
    return frame;
}

#else // LLM_CTX_PORTABLE

// Only a C library whose own swapcontext saves the full callee-saved set
// and ends the stack cleanly. musl has no swapcontext; libucontext, its
// usual stand-in, does neither on every architecture (tested: on riscv64 it
// does not save the floating-point registers, so doubles are corrupted
// across a switch; on aarch64 a backtrace from a task never ends).
#if !defined(__GLIBC__) && !defined(__APPLE__)
#error "llmlang tasks: no context switch for this platform. Assembly covers x86-64, aarch64 and riscv64; the portable fallback needs glibc or macOS (libucontext on musl is not safe: see ctx.c)."
#endif

#if defined(__APPLE__)
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
#endif
#include <ucontext.h>

// The saving context's ucontext lives in this frame, on the stack being
// suspended, exactly as the assembly version keeps its registers there.
void llm_ctx_swap(void** save, void* next) {
    ucontext_t here;
    *save = &here;
    swapcontext(&here, (ucontext_t*)next);
}

void* llm_ctx_init(void* base, size_t size, void (*entry)(void)) {
    uintptr_t top = ((uintptr_t)base + size - sizeof(ucontext_t)) & ~(uintptr_t)63;
    ucontext_t* uc = (ucontext_t*)top;
    memset(uc, 0, sizeof(*uc));
    getcontext(uc);
#if defined(__APPLE__) && defined(__aarch64__)
    // macOS arm64 makecontext() bzeros [ss_sp, ss_sp + ss_size) and only uses
    // ss_sp + ss_size as the initial top-of-stack. Handing it the full 8 MiB
    // reservation would commit every page up front; pass just the top 64 bytes
    // while the stack grows freely down to the guard page.
    size_t init_slice = top - (uintptr_t)base < 64 ? top - (uintptr_t)base : 64;
    uc->uc_stack.ss_sp = (void*)(top - init_slice);
    uc->uc_stack.ss_size = init_slice;
#else
    uc->uc_stack.ss_sp = base;
    uc->uc_stack.ss_size = top - (uintptr_t)base;
#endif
    uc->uc_link = NULL; // entry never returns
    makecontext(uc, entry, 0);
    return uc;
}

#endif

// AddressSanitizer fiber-switching hooks compiled alongside the C runtime so
// LLM_SANITIZE=1 builds announce task stack switches even though Rust
// components (libllm_components.a) are linked uninstrumented.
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
#endif

void llm_san_start_switch_fiber(void** fake_stack_save, const void* bottom, size_t size) {
#ifdef LLM_ASAN
    __sanitizer_start_switch_fiber(fake_stack_save, bottom, size);
#else
    (void)fake_stack_save; (void)bottom; (void)size;
#endif
}

void llm_san_finish_switch_fiber(void* fake_stack_save, const void** bottom_old, size_t* size_old) {
#ifdef LLM_ASAN
    __sanitizer_finish_switch_fiber(fake_stack_save, bottom_old, size_old);
#else
    (void)fake_stack_save; (void)bottom_old; (void)size_old;
#endif
}

void llm_san_unpoison_region(const void* addr, size_t size) {
#ifdef LLM_ASAN
    __asan_unpoison_memory_region(addr, size);
#else
    (void)addr; (void)size;
#endif
}
