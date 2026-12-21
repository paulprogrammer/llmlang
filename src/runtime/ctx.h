// Context switching between a carrier's scheduler stack and task stacks.
//
// llm_ctx_swap(save, next) saves the callee-saved registers on the current
// stack, stores the stack pointer to *save and resumes the context in next.
// llm_ctx_init lays out a fresh stack so that the first swap into it lands
// in llm_task_entry, which calls entry() with a clean stack bottom: no frame
// pointer, no return address, and CFI that marks it as the outermost frame,
// so unwinders and debuggers stop there instead of walking into garbage.
//
// Assembly (ctx_<arch>.S) on x86-64, aarch64 and riscv64. Anywhere else, or
// with -DLLM_CTX_PORTABLE, ctx.c falls back to ucontext on glibc and macOS,
// which is slower: swapcontext saves the signal mask with a system call on
// every switch. Other C libraries (musl) are refused at build time.
//
// This header is shared by C and the .S files, so the frame sizes below
// are the single definition of each architecture's saved-register layout.
#ifndef LLM_CTX_H
#define LLM_CTX_H

#if !defined(LLM_CTX_PORTABLE)
#if defined(__x86_64__) || defined(__aarch64__) || (defined(__riscv) && __riscv_xlen == 64)
#define LLM_CTX_ASM 1
#else
#define LLM_CTX_PORTABLE 1
#endif
#endif

#if defined(LLM_CTX_ASM)
#if defined(__x86_64__)
// MXCSR and x87 control word (one slot), r15 r14 r13 r12 rbx rbp, return
// address. Lowest address first; rbx carries entry() into llm_task_entry.
#define LLM_CTX_FRAME 64
#define LLM_CTX_ENTRY_SLOT 5
#define LLM_CTX_RET_SLOT 7
#elif defined(__aarch64__)
// x19..x28, x29 (fp), x30 (lr), d8..d15, fpcr (slot 20 at offset 160).
// x19 carries entry(). Frame remains 16-byte aligned (176 bytes).
#define LLM_CTX_FRAME 176
#define LLM_CTX_ENTRY_SLOT 0
#define LLM_CTX_RET_SLOT 11
#elif defined(__riscv)
// ra, s0..s11, then fs0..fs11 and fcsr (slot 25 at offset 200) when the ABI
// has double-precision FP registers. s1 carries entry().
#if defined(__riscv_float_abi_double)
#define LLM_CTX_FRAME 208
#else
#define LLM_CTX_FRAME 112
#endif
#define LLM_CTX_ENTRY_SLOT 2
#define LLM_CTX_RET_SLOT 0
#endif
#endif

#if defined(__APPLE__)
#define LLM_CSYM(name) _##name
#else
#define LLM_CSYM(name) name
#endif

#ifndef __ASSEMBLER__
#include <stddef.h>

void llm_ctx_swap(void** save, void* next);

// Prepares the stack [base, base + size) to run entry() on the first swap
// into the returned context. entry must never return: it ends by swapping
// away for good.
void* llm_ctx_init(void* base, size_t size, void (*entry)(void));
#endif

#endif
