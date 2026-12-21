// Context switch and task entry for AArch64 (AAPCS64 and macOS). See ctx.h.
#include "ctx.h"
#if defined(LLM_CTX_ASM) && defined(__aarch64__)

#if defined(__APPLE__)
// On Darwin AArch64, ';' starts a comment, so multi-directive macros cannot
// use ';' as a separator; use assembler macros with newlines instead.
.macro FUNC name
    .globl _\name
    .p2align 2
_\name:
.endm
.macro END name
.endm
#else
.macro FUNC name
    .globl \name
    .type \name,%function
    .p2align 2
\name:
.endm
.macro END name
    .size \name, .-\name
.endm
#endif

    .text

// void llm_ctx_swap(void** save, void* next)
FUNC llm_ctx_swap
    .cfi_startproc
    hint #34
    sub sp, sp, #176
    .cfi_adjust_cfa_offset 176
    stp x19, x20, [sp, #0]
    stp x21, x22, [sp, #16]
    stp x23, x24, [sp, #32]
    stp x25, x26, [sp, #48]
    stp x27, x28, [sp, #64]
    stp x29, x30, [sp, #80]
    .cfi_rel_offset x29, 80
    .cfi_rel_offset x30, 88
    stp d8, d9, [sp, #96]
    stp d10, d11, [sp, #112]
    stp d12, d13, [sp, #128]
    stp d14, d15, [sp, #144]
    mrs x10, fpcr
    str x10, [sp, #160]
    mov x9, sp
    str x9, [x0]
    mov sp, x1
    ldr x10, [sp, #160]
    msr fpcr, x10
    ldp x19, x20, [sp, #0]
    ldp x21, x22, [sp, #16]
    ldp x23, x24, [sp, #32]
    ldp x25, x26, [sp, #48]
    ldp x27, x28, [sp, #64]
    ldp x29, x30, [sp, #80]
    ldp d8, d9, [sp, #96]
    ldp d10, d11, [sp, #112]
    ldp d12, d13, [sp, #128]
    ldp d14, d15, [sp, #144]
    add sp, sp, #176
    .cfi_adjust_cfa_offset -176
    ret
    .cfi_endproc
END llm_ctx_swap

// First instruction of every fresh context, with x19 = entry. x29 and x30
// are cleared and the return address is undefined, so the unwinder stops
// here. (Previously x30 held the trampoline's own address, which could
// send an unwinder that walked past the root around in a loop.)
FUNC llm_task_entry
    .cfi_startproc
    hint #34
    .cfi_undefined x30
    mov x29, #0
    mov x30, #0
    blr x19
    brk #0x1
    .cfi_endproc
END llm_task_entry

#endif

#if defined(__linux__) && defined(__ELF__)
    .section .note.GNU-stack,"",%progbits
    .section .note.gnu.property,"a",%note
    .p2align 3
    .word 4
    .word 16
    .word 5
    .asciz "GNU"
    .word 0xc0000000
    .word 4
    .word 3
    .word 0
#endif
