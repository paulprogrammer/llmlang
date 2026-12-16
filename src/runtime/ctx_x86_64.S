// Context switch and task entry for x86-64 (System V and macOS). See ctx.h.
#include "ctx.h"
#if defined(LLM_CTX_ASM) && defined(__x86_64__)

#if defined(__APPLE__)
#define FUNC(name) .globl LLM_CSYM(name); .p2align 4; LLM_CSYM(name):
#define END(name)
#else
#define FUNC(name) .globl name; .type name,@function; .p2align 4; name:
#define END(name) .size name, .-name
#endif

    .text

// void llm_ctx_swap(void** save, void* next)
FUNC(llm_ctx_swap)
    .cfi_startproc
    pushq %rbp
    .cfi_adjust_cfa_offset 8
    .cfi_rel_offset rbp, 0
    pushq %rbx
    .cfi_adjust_cfa_offset 8
    .cfi_rel_offset rbx, 0
    pushq %r12
    .cfi_adjust_cfa_offset 8
    .cfi_rel_offset r12, 0
    pushq %r13
    .cfi_adjust_cfa_offset 8
    .cfi_rel_offset r13, 0
    pushq %r14
    .cfi_adjust_cfa_offset 8
    .cfi_rel_offset r14, 0
    pushq %r15
    .cfi_adjust_cfa_offset 8
    .cfi_rel_offset r15, 0
    subq $8, %rsp
    .cfi_adjust_cfa_offset 8
    stmxcsr (%rsp)
    fnstcw 4(%rsp)
    movq %rsp, (%rdi)
    // Past this point the stack is the next context's; its own frame (or
    // llm_ctx_init's layout) holds the same seven slots.
    movq %rsi, %rsp
    ldmxcsr (%rsp)
    fldcw 4(%rsp)
    addq $8, %rsp
    .cfi_adjust_cfa_offset -8
    popq %r15
    .cfi_adjust_cfa_offset -8
    popq %r14
    .cfi_adjust_cfa_offset -8
    popq %r13
    .cfi_adjust_cfa_offset -8
    popq %r12
    .cfi_adjust_cfa_offset -8
    popq %rbx
    .cfi_adjust_cfa_offset -8
    popq %rbp
    .cfi_adjust_cfa_offset -8
    ret
    .cfi_endproc
END(llm_ctx_swap)

// First instruction of every fresh context: llm_ctx_swap's ret lands here
// with rbx = entry. The return address is undefined, so this is the
// outermost frame for the unwinder and for debuggers.
FUNC(llm_task_entry)
    .cfi_startproc
    .cfi_undefined rip
    xorl %ebp, %ebp
    andq $-16, %rsp
    callq *%rbx
    ud2
    .cfi_endproc
END(llm_task_entry)

#endif

#if defined(__linux__) && defined(__ELF__)
    .section .note.GNU-stack,"",@progbits
#endif
