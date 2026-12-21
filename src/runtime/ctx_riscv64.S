// Context switch and task entry for RV64 (LP64 and LP64D). See ctx.h.
#include "ctx.h"
#if defined(LLM_CTX_ASM) && defined(__riscv) && __riscv_xlen == 64

#define FUNC(name) .globl name; .type name,@function; .p2align 2; name:
#define END(name) .size name, .-name

    .text

// void llm_ctx_swap(void** save, void* next)
FUNC(llm_ctx_swap)
    .cfi_startproc
    addi sp, sp, -LLM_CTX_FRAME
    .cfi_adjust_cfa_offset LLM_CTX_FRAME
    sd ra, 0(sp)
    .cfi_rel_offset ra, 0
    sd s0, 8(sp)
    .cfi_rel_offset s0, 8
    sd s1, 16(sp)
    sd s2, 24(sp)
    sd s3, 32(sp)
    sd s4, 40(sp)
    sd s5, 48(sp)
    sd s6, 56(sp)
    sd s7, 64(sp)
    sd s8, 72(sp)
    sd s9, 80(sp)
    sd s10, 88(sp)
    sd s11, 96(sp)
#if defined(__riscv_float_abi_double)
    fsd fs0, 104(sp)
    fsd fs1, 112(sp)
    fsd fs2, 120(sp)
    fsd fs3, 128(sp)
    fsd fs4, 136(sp)
    fsd fs5, 144(sp)
    fsd fs6, 152(sp)
    fsd fs7, 160(sp)
    fsd fs8, 168(sp)
    fsd fs9, 176(sp)
    fsd fs10, 184(sp)
    fsd fs11, 192(sp)
    frcsr t0
    sd t0, 200(sp)
#endif
    sd sp, 0(a0)
    mv sp, a1
    ld ra, 0(sp)
    ld s0, 8(sp)
    ld s1, 16(sp)
    ld s2, 24(sp)
    ld s3, 32(sp)
    ld s4, 40(sp)
    ld s5, 48(sp)
    ld s6, 56(sp)
    ld s7, 64(sp)
    ld s8, 72(sp)
    ld s9, 80(sp)
    ld s10, 88(sp)
    ld s11, 96(sp)
#if defined(__riscv_float_abi_double)
    fld fs0, 104(sp)
    fld fs1, 112(sp)
    fld fs2, 120(sp)
    fld fs3, 128(sp)
    fld fs4, 136(sp)
    fld fs5, 144(sp)
    fld fs6, 152(sp)
    fld fs7, 160(sp)
    fld fs8, 168(sp)
    fld fs9, 176(sp)
    fld fs10, 184(sp)
    fld fs11, 192(sp)
    ld t0, 200(sp)
    fscsr t0
#endif
    addi sp, sp, LLM_CTX_FRAME
    .cfi_adjust_cfa_offset -LLM_CTX_FRAME
    ret
    .cfi_endproc
END(llm_ctx_swap)

// First instruction of every fresh context, with s1 = entry. The frame
// pointer and ra are cleared and the return address is undefined, so the
// unwinder stops here.
FUNC(llm_task_entry)
    .cfi_startproc
    .cfi_undefined ra
    li s0, 0
    li ra, 0
    jalr s1
    unimp
    .cfi_endproc
END(llm_task_entry)

#endif

#if defined(__linux__) && defined(__ELF__)
    .section .note.GNU-stack,"",@progbits
#endif
