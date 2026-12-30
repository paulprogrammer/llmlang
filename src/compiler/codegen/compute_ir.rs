//! Lowering from [`ComputeKernelIr`] to CUDA PTX 7.0 and Vulkan SPIR-V 1.3.

use crate::compiler::analysis::compute::{CmpKind, ComputeKernelIr, ComputeScalarTy, KernelOp};

/// Emits CUDA PTX 7.0 kernel source for an eligible [`ComputeKernelIr`].
/// Signature:
/// `.visible .entry llm_kernel_<hash:016x>(.param .u64 p_in, .param .u64 p_out, .param .u64 p_count, .param .u64 p_err)`
pub fn emit_ptx(kernel: &ComputeKernelIr) -> String {
    let mut s = String::with_capacity(2048);
    s.push_str(".version 7.0\n");
    s.push_str(".target sm_70\n");
    s.push_str(".address_size 64\n\n");
    s.push_str(&format!(
        ".visible .entry llm_kernel_{:016x}(\n\
         \t.param .u64 p_in,\n\
         \t.param .u64 p_out,\n\
         \t.param .u64 p_count,\n\
         \t.param .u64 p_err\n\
         )\n{{\n",
        kernel.hash
    ));

    let nops = kernel.ops.len();
    let max_reg = nops + 16;
    let max_pred = nops * 4 + 8;
    s.push_str(&format!("\t.reg .b64 %rd<{}>;\n", max_reg));
    s.push_str(&format!("\t.reg .b64 %fd<{}>;\n", max_reg));
    s.push_str("\t.reg .u32 %r<8>;\n");
    s.push_str(&format!("\t.reg .pred %p<{}>;\n\n", max_pred));

    s.push_str("\tld.param.u64 %rd0, [p_in];\n");
    s.push_str("\tld.param.u64 %rd1, [p_out];\n");
    s.push_str("\tld.param.u64 %rd2, [p_count];\n");
    s.push_str("\tld.param.u64 %rd3, [p_err];\n\n");

    // 64-bit global linear index: gid = (u64)ctaid.x * ntid.x + tid.x
    s.push_str("\tmov.u32 %r0, %ctaid.x;\n");
    s.push_str("\tmov.u32 %r1, %ntid.x;\n");
    s.push_str("\tmov.u32 %r2, %tid.x;\n");
    s.push_str("\tcvt.u64.u32 %rd4, %r0;\n");
    s.push_str("\tcvt.u64.u32 %rd5, %r1;\n");
    s.push_str("\tcvt.u64.u32 %rd6, %r2;\n");
    s.push_str("\tmul.lo.u64 %rd7, %rd4, %rd5;\n");
    s.push_str("\tadd.u64 %rd7, %rd7, %rd6;\n");
    s.push_str("\tsetp.ge.u64 %p0, %rd7, %rd2;\n");
    s.push_str("\t@%p0 bra $L_exit;\n\n");

    // Load input[gid] (offset = gid * 8)
    s.push_str("\tmul.lo.u64 %rd8, %rd7, 8;\n");
    s.push_str("\tadd.u64 %rd9, %rd0, %rd8;\n");
    let base = 10usize;
    let mut pred_id = 1usize;
    if kernel.elem_ty == ComputeScalarTy::F64 {
        s.push_str(&format!("\tld.global.f64 %fd{}, [%rd9];\n", base));
    } else {
        s.push_str(&format!("\tld.global.s64 %rd{}, [%rd9];\n", base));
    }

    for (idx, op) in kernel.ops.iter().enumerate() {
        let dst = base + idx;
        if idx == 0 {
            continue; // Param already loaded at base + 0
        }
        match *op {
            KernelOp::Param => {}
            KernelOp::ConstI64(c) => {
                s.push_str(&format!("\tmov.u64 %rd{}, 0x{:016x};\n", dst, c as u64));
            }
            KernelOp::ConstF64(f) => {
                s.push_str(&format!("\tmov.f64 %fd{}, 0d{:016x};\n", dst, f.to_bits()));
            }
            KernelOp::IntToFloat(a) => {
                s.push_str(&format!("\tcvt.rn.f64.s64 %fd{}, %rd{};\n", dst, base + a));
            }
            KernelOp::FloatToInt(a) => {
                s.push_str(&format!("\tcvt.rzi.s64.f64 %rd{}, %fd{};\n", dst, base + a));
            }
            KernelOp::AddI64(a, b) => {
                s.push_str(&format!("\tadd.u64 %rd{}, %rd{}, %rd{};\n", dst, base + a, base + b));
            }
            KernelOp::SubI64(a, b) => {
                s.push_str(&format!("\tsub.u64 %rd{}, %rd{}, %rd{};\n", dst, base + a, base + b));
            }
            KernelOp::MulI64(a, b) => {
                s.push_str(&format!("\tmul.lo.u64 %rd{}, %rd{}, %rd{};\n", dst, base + a, base + b));
            }
            KernelOp::DivI64(a, b) | KernelOp::RemI64(a, b) => {
                let ra = base + a;
                let rb = base + b;
                let safe = matches!(kernel.ops.get(b), Some(KernelOp::ConstI64(c)) if *c != 0 && *c != -1);
                if !safe {
                    let p0 = pred_id;
                    let p1 = pred_id + 1;
                    let p2 = pred_id + 2;
                    let p3 = pred_id + 3;
                    pred_id += 4;
                    s.push_str(&format!("\tsetp.eq.s64 %p{}, %rd{}, 0;\n", p0, rb));
                    s.push_str(&format!("\t@%p{} bra $L_trap;\n", p0));
                    s.push_str(&format!("\tsetp.eq.s64 %p{}, %rd{}, -1;\n", p1, rb));
                    s.push_str(&format!("\tsetp.eq.u64 %p{}, %rd{}, 0x8000000000000000;\n", p2, ra));
                    s.push_str(&format!("\tand.pred %p{}, %p{}, %p{};\n", p3, p1, p2));
                    s.push_str(&format!("\t@%p{} bra $L_trap;\n", p3));
                }
                let inst = if matches!(*op, KernelOp::DivI64(..)) {
                    "div.s64"
                } else {
                    "rem.s64"
                };
                s.push_str(&format!("\t{} %rd{}, %rd{}, %rd{};\n", inst, dst, ra, rb));
            }
            KernelOp::BitAnd(a, b) => {
                s.push_str(&format!("\tand.b64 %rd{}, %rd{}, %rd{};\n", dst, base + a, base + b));
            }
            KernelOp::BitOr(a, b) => {
                s.push_str(&format!("\tor.b64 %rd{}, %rd{}, %rd{};\n", dst, base + a, base + b));
            }
            KernelOp::BitXor(a, b) => {
                s.push_str(&format!("\txor.b64 %rd{}, %rd{}, %rd{};\n", dst, base + a, base + b));
            }
            KernelOp::CmpI64(kind, a, b) => {
                let p = pred_id;
                pred_id += 1;
                let cmp_op = match kind {
                    CmpKind::Eq => "eq",
                    CmpKind::Ne => "ne",
                    CmpKind::Lt => "lt",
                    CmpKind::Le => "le",
                    CmpKind::Gt => "gt",
                    CmpKind::Ge => "ge",
                };
                s.push_str(&format!(
                    "\tsetp.{}.s64 %p{}, %rd{}, %rd{};\n",
                    cmp_op,
                    p,
                    base + a,
                    base + b
                ));
                s.push_str(&format!("\tselp.u64 %rd{}, 1, 0, %p{};\n", dst, p));
            }
            KernelOp::AddF64(a, b) => {
                s.push_str(&format!("\tadd.rn.f64 %fd{}, %fd{}, %fd{};\n", dst, base + a, base + b));
            }
            KernelOp::SubF64(a, b) => {
                s.push_str(&format!("\tsub.rn.f64 %fd{}, %fd{}, %fd{};\n", dst, base + a, base + b));
            }
            KernelOp::MulF64(a, b) => {
                s.push_str(&format!("\tmul.rn.f64 %fd{}, %fd{}, %fd{};\n", dst, base + a, base + b));
            }
            KernelOp::DivF64(a, b) => {
                s.push_str(&format!("\tdiv.rn.f64 %fd{}, %fd{}, %fd{};\n", dst, base + a, base + b));
            }
            KernelOp::CmpF64(kind, a, b) => {
                let p = pred_id;
                pred_id += 1;
                let cmp_op = match kind {
                    CmpKind::Eq => "eq",
                    CmpKind::Ne => "neu",
                    CmpKind::Lt => "lt",
                    CmpKind::Le => "le",
                    CmpKind::Gt => "gt",
                    CmpKind::Ge => "ge",
                };
                s.push_str(&format!(
                    "\tsetp.{}.f64 %p{}, %fd{}, %fd{};\n",
                    cmp_op,
                    p,
                    base + a,
                    base + b
                ));
                s.push_str(&format!("\tselp.u64 %rd{}, 1, 0, %p{};\n", dst, p));
            }
            KernelOp::Select {
                cond,
                then_val,
                else_val,
                is_f64,
            } => {
                let p = pred_id;
                pred_id += 1;
                s.push_str(&format!("\tsetp.ne.u64 %p{}, %rd{}, 0;\n", p, base + cond));
                if is_f64 {
                    s.push_str(&format!(
                        "\tselp.f64 %fd{}, %fd{}, %fd{}, %p{};\n",
                        dst,
                        base + then_val,
                        base + else_val,
                        p
                    ));
                } else {
                    s.push_str(&format!(
                        "\tselp.u64 %rd{}, %rd{}, %rd{}, %p{};\n",
                        dst,
                        base + then_val,
                        base + else_val,
                        p
                    ));
                }
            }
        }
    }

    s.push_str("\tadd.u64 %rd9, %rd1, %rd8;\n");
    let res_reg = base + kernel.result;
    if kernel.elem_ty == ComputeScalarTy::F64 {
        s.push_str(&format!("\tst.global.f64 [%rd9], %fd{};\n", res_reg));
    } else {
        s.push_str(&format!("\tst.global.s64 [%rd9], %rd{};\n", res_reg));
    }
    s.push_str("\tbra $L_exit;\n\n");
    s.push_str("$L_trap:\n");
    s.push_str("\tst.global.u64 [%rd3], 1;\n");
    s.push_str("$L_exit:\n");
    s.push_str("\tret;\n}\n");
    s
}

// --- SPIR-V 1.3 binary emitter & structural validator -----------------------

const SPV_MAGIC: u32 = 0x0723_0203;
const SPV_VERSION_1_3: u32 = 0x0001_0300;
const SPV_GENERATOR_LLM: u32 = 0x004C_4C4D;

const OP_MEMORY_MODEL: u16 = 14;
const OP_ENTRY_POINT: u16 = 15;
const OP_EXECUTION_MODE: u16 = 16;
const OP_CAPABILITY: u16 = 17;
const OP_TYPE_VOID: u16 = 19;
const OP_TYPE_BOOL: u16 = 20;
const OP_TYPE_INT: u16 = 21;
const OP_TYPE_FLOAT: u16 = 22;
const OP_TYPE_VECTOR: u16 = 23;
const OP_TYPE_ARRAY: u16 = 28;
const OP_TYPE_RUNTIME_ARRAY: u16 = 29;
const OP_TYPE_STRUCT: u16 = 30;
const OP_TYPE_POINTER: u16 = 32;
const OP_TYPE_FUNCTION: u16 = 33;
const OP_CONSTANT: u16 = 43;
const OP_FUNCTION: u16 = 54;
const OP_FUNCTION_END: u16 = 56;
const OP_VARIABLE: u16 = 59;
const OP_LOAD: u16 = 61;
const OP_STORE: u16 = 62;
const OP_ACCESS_CHAIN: u16 = 65;
const OP_DECORATE: u16 = 71;
const OP_MEMBER_DECORATE: u16 = 72;
const OP_COMPOSITE_EXTRACT: u16 = 81;
const OP_CONVERT_F_TO_S: u16 = 110;
const OP_CONVERT_S_TO_F: u16 = 111;
const OP_U_CONVERT: u16 = 113;
const OP_BITCAST: u16 = 124;
const OP_I_ADD: u16 = 128;
const OP_F_ADD: u16 = 129;
const OP_I_SUB: u16 = 130;
const OP_F_SUB: u16 = 131;
const OP_I_MUL: u16 = 132;
const OP_F_MUL: u16 = 133;
const OP_S_DIV: u16 = 135;
const OP_F_DIV: u16 = 136;
const OP_S_REM: u16 = 138;
const OP_LOGICAL_OR: u16 = 166;
const OP_LOGICAL_AND: u16 = 167;
const OP_SELECT: u16 = 169;
const OP_I_EQUAL: u16 = 170;
const OP_I_NOT_EQUAL: u16 = 171;
const OP_U_LESS_THAN: u16 = 176;
const OP_S_LESS_THAN: u16 = 177;
const OP_S_GREATER_THAN: u16 = 173;
const OP_S_GREATER_THAN_EQUAL: u16 = 175;
const OP_S_LESS_THAN_EQUAL: u16 = 179;
const OP_F_ORD_EQUAL: u16 = 180;
const OP_F_UNORD_NOT_EQUAL: u16 = 183;
const OP_F_ORD_LESS_THAN: u16 = 184;
const OP_F_ORD_GREATER_THAN: u16 = 186;
const OP_F_ORD_LESS_THAN_EQUAL: u16 = 188;
const OP_F_ORD_GREATER_THAN_EQUAL: u16 = 190;
const OP_BITWISE_OR: u16 = 197;
const OP_BITWISE_XOR: u16 = 198;
const OP_BITWISE_AND: u16 = 199;
const OP_SELECTION_MERGE: u16 = 247;
const OP_LABEL: u16 = 248;
const OP_BRANCH: u16 = 249;
const OP_BRANCH_CONDITIONAL: u16 = 250;
const OP_RETURN: u16 = 253;

struct SpvBuilder {
    words: Vec<u32>,
    next_id: u32,
}

impl SpvBuilder {
    fn new() -> Self {
        Self {
            words: vec![SPV_MAGIC, SPV_VERSION_1_3, SPV_GENERATOR_LLM, 0, 0],
            next_id: 1,
        }
    }

    fn id(&mut self) -> u32 {
        let i = self.next_id;
        self.next_id += 1;
        i
    }

    fn inst(&mut self, opcode: u16, operands: &[u32]) {
        let wc = (operands.len() + 1) as u32;
        self.words.push((wc << 16) | (opcode as u32));
        self.words.extend_from_slice(operands);
    }

    fn string_words(s: &str) -> Vec<u32> {
        let mut bytes = s.as_bytes().to_vec();
        bytes.push(0);
        while bytes.len() % 4 != 0 {
            bytes.push(0);
        }
        bytes
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect()
    }

    fn finish(mut self) -> Vec<u32> {
        self.words[3] = self.next_id;
        self.words
    }
}

fn kernel_needs_f64(kernel: &ComputeKernelIr) -> bool {
    if kernel.elem_ty == ComputeScalarTy::F64 {
        return true;
    }
    kernel.ops.iter().any(|op| {
        matches!(
            op,
            KernelOp::ConstF64(_)
                | KernelOp::IntToFloat(_)
                | KernelOp::FloatToInt(_)
                | KernelOp::AddF64(..)
                | KernelOp::SubF64(..)
                | KernelOp::MulF64(..)
                | KernelOp::DivF64(..)
                | KernelOp::CmpF64(..)
                | KernelOp::Select { is_f64: true, .. }
        )
    })
}

/// Emits a Vulkan-compatible binary SPIR-V 1.3 compute shader module for `kernel`.
pub fn emit_spirv(kernel: &ComputeKernelIr) -> Vec<u32> {
    let mut spv = SpvBuilder::new();
    let uses_f64 = kernel_needs_f64(kernel);

    // 1. Capabilities
    spv.inst(OP_CAPABILITY, &[1]); // Shader
    spv.inst(OP_CAPABILITY, &[11]); // Int64
    if uses_f64 {
        spv.inst(OP_CAPABILITY, &[10]); // Float64
    }

    // 2. Memory model
    spv.inst(OP_MEMORY_MODEL, &[0, 1]); // Logical, GLSL450

    // Reserve interface IDs
    let fn_main = spv.id();
    let gl_gid = spv.id();
    let var_in = spv.id();
    let var_out = spv.id();
    let var_meta = spv.id();

    // 3. Entry point & ExecutionMode
    let mut ep_ops = vec![5, fn_main]; // GLCompute
    ep_ops.extend(SpvBuilder::string_words("main"));
    ep_ops.push(gl_gid);
    spv.inst(OP_ENTRY_POINT, &ep_ops);
    spv.inst(OP_EXECUTION_MODE, &[fn_main, 17, 64, 1, 1]); // LocalSize 64 1 1

    // 4. Decorations
    let rt_arr_i64 = spv.id();
    let buf_struct = spv.id();
    let meta_arr = spv.id();
    let meta_struct = spv.id();

    spv.inst(OP_DECORATE, &[gl_gid, 11, 28]); // BuiltIn GlobalInvocationId
    spv.inst(OP_DECORATE, &[rt_arr_i64, 6, 8]); // ArrayStride 8
    spv.inst(OP_DECORATE, &[buf_struct, 2]); // Block
    spv.inst(OP_MEMBER_DECORATE, &[buf_struct, 0, 35, 0]); // Offset 0

    spv.inst(OP_DECORATE, &[meta_arr, 6, 8]); // ArrayStride 8
    spv.inst(OP_DECORATE, &[meta_struct, 2]); // Block
    spv.inst(OP_MEMBER_DECORATE, &[meta_struct, 0, 35, 0]); // Offset 0

    spv.inst(OP_DECORATE, &[var_in, 24]); // NonWritable
    spv.inst(OP_DECORATE, &[var_in, 34, 0]); // DescriptorSet 0
    spv.inst(OP_DECORATE, &[var_in, 33, 0]); // Binding 0
    spv.inst(OP_DECORATE, &[var_out, 34, 0]); // DescriptorSet 0
    spv.inst(OP_DECORATE, &[var_out, 33, 1]); // Binding 1
    spv.inst(OP_DECORATE, &[var_meta, 34, 0]); // DescriptorSet 0
    spv.inst(OP_DECORATE, &[var_meta, 33, 2]); // Binding 2

    // 5. Types & Constants
    let ty_void = spv.id();
    let ty_bool = spv.id();
    let ty_u32 = spv.id();
    let ty_i64 = spv.id();
    let ty_f64 = if uses_f64 { Some(spv.id()) } else { None };
    let ty_v3u32 = spv.id();
    let ptr_in_v3u32 = spv.id();
    let ptr_sb_i64 = spv.id();
    let ptr_sb_buf = spv.id();
    let ptr_sb_meta = spv.id();
    let ty_fn_void = spv.id();

    spv.inst(OP_TYPE_VOID, &[ty_void]);
    spv.inst(OP_TYPE_BOOL, &[ty_bool]);
    spv.inst(OP_TYPE_INT, &[ty_u32, 32, 0]);
    spv.inst(OP_TYPE_INT, &[ty_i64, 64, 0]);
    if let Some(f64_id) = ty_f64 {
        spv.inst(OP_TYPE_FLOAT, &[f64_id, 64]);
    }
    spv.inst(OP_TYPE_VECTOR, &[ty_v3u32, ty_u32, 3]);
    spv.inst(OP_TYPE_POINTER, &[ptr_in_v3u32, 1, ty_v3u32]); // Input
    spv.inst(OP_TYPE_POINTER, &[ptr_sb_i64, 12, ty_i64]); // StorageBuffer

    spv.inst(OP_TYPE_RUNTIME_ARRAY, &[rt_arr_i64, ty_i64]);
    spv.inst(OP_TYPE_STRUCT, &[buf_struct, rt_arr_i64]);
    spv.inst(OP_TYPE_POINTER, &[ptr_sb_buf, 12, buf_struct]);

    let c_u32_2 = spv.id();
    spv.inst(OP_CONSTANT, &[ty_u32, c_u32_2, 2]);
    spv.inst(OP_TYPE_ARRAY, &[meta_arr, ty_i64, c_u32_2]);
    spv.inst(OP_TYPE_STRUCT, &[meta_struct, meta_arr]);
    spv.inst(OP_TYPE_POINTER, &[ptr_sb_meta, 12, meta_struct]);
    spv.inst(OP_TYPE_FUNCTION, &[ty_fn_void, ty_void]);

    let c_u32_0 = spv.id();
    let c_u32_1 = spv.id();
    let c_i64_0 = spv.id();
    let c_i64_1 = spv.id();
    let c_i64_neg1 = spv.id();
    let c_i64_min = spv.id();
    spv.inst(OP_CONSTANT, &[ty_u32, c_u32_0, 0]);
    spv.inst(OP_CONSTANT, &[ty_u32, c_u32_1, 1]);
    spv.inst(OP_CONSTANT, &[ty_i64, c_i64_0, 0, 0]);
    spv.inst(OP_CONSTANT, &[ty_i64, c_i64_1, 1, 0]);
    spv.inst(OP_CONSTANT, &[ty_i64, c_i64_neg1, 0xFFFF_FFFF, 0xFFFF_FFFF]);
    spv.inst(OP_CONSTANT, &[ty_i64, c_i64_min, 0, 0x8000_0000]);

    // Constant nodes for kernel literals MUST live in global section before Function definitions.
    let mut op_ids = vec![0u32; kernel.ops.len()];
    for (idx, op) in kernel.ops.iter().enumerate() {
        match *op {
            KernelOp::ConstI64(c) => {
                let id = spv.id();
                let u = c as u64;
                spv.inst(OP_CONSTANT, &[ty_i64, id, u as u32, (u >> 32) as u32]);
                op_ids[idx] = id;
            }
            KernelOp::ConstF64(f) => {
                let id = spv.id();
                let u = f.to_bits();
                spv.inst(OP_CONSTANT, &[ty_f64.unwrap(), id, u as u32, (u >> 32) as u32]);
                op_ids[idx] = id;
            }
            _ => {}
        }
    }

    // 6. Global Variables
    spv.inst(OP_VARIABLE, &[ptr_in_v3u32, gl_gid, 1]);
    spv.inst(OP_VARIABLE, &[ptr_sb_buf, var_in, 12]);
    spv.inst(OP_VARIABLE, &[ptr_sb_buf, var_out, 12]);
    spv.inst(OP_VARIABLE, &[ptr_sb_meta, var_meta, 12]);

    // 7. Main function body
    spv.inst(OP_FUNCTION, &[ty_void, fn_main, 0, ty_fn_void]);
    let entry_lbl = spv.id();
    let body_lbl = spv.id();
    let oob_lbl = spv.id();
    let merge_oob_lbl = spv.id();

    spv.inst(OP_LABEL, &[entry_lbl]);
    let gid_vec = spv.id();
    let gid_u32 = spv.id();
    let gid = spv.id();
    spv.inst(OP_LOAD, &[ty_v3u32, gid_vec, gl_gid]);
    spv.inst(OP_COMPOSITE_EXTRACT, &[ty_u32, gid_u32, gid_vec, 0]);
    spv.inst(OP_U_CONVERT, &[ty_i64, gid, gid_u32]);

    let count_ptr = spv.id();
    let count = spv.id();
    let in_bounds = spv.id();
    spv.inst(OP_ACCESS_CHAIN, &[ptr_sb_i64, count_ptr, var_meta, c_u32_0, c_u32_0]);
    spv.inst(OP_LOAD, &[ty_i64, count, count_ptr]);
    spv.inst(OP_U_LESS_THAN, &[ty_bool, in_bounds, gid, count]);
    spv.inst(OP_SELECTION_MERGE, &[merge_oob_lbl, 0]);
    spv.inst(OP_BRANCH_CONDITIONAL, &[in_bounds, body_lbl, oob_lbl]);

    spv.inst(OP_LABEL, &[oob_lbl]);
    spv.inst(OP_RETURN, &[]);

    spv.inst(OP_LABEL, &[body_lbl]);
    let in_ptr = spv.id();
    let raw_in = spv.id();
    spv.inst(OP_ACCESS_CHAIN, &[ptr_sb_i64, in_ptr, var_in, c_u32_0, gid]);
    spv.inst(OP_LOAD, &[ty_i64, raw_in, in_ptr]);
    if kernel.elem_ty == ComputeScalarTy::F64 {
        let fp = spv.id();
        spv.inst(OP_BITCAST, &[ty_f64.unwrap(), fp, raw_in]);
        op_ids[0] = fp;
    } else {
        op_ids[0] = raw_in;
    }

    for (idx, op) in kernel.ops.iter().enumerate() {
        if idx == 0 || matches!(op, KernelOp::ConstI64(_) | KernelOp::ConstF64(_)) {
            continue;
        }
        let dst = spv.id();
        match *op {
            KernelOp::Param | KernelOp::ConstI64(_) | KernelOp::ConstF64(_) => unreachable!(),
            KernelOp::IntToFloat(a) => {
                spv.inst(OP_CONVERT_S_TO_F, &[ty_f64.unwrap(), dst, op_ids[a]]);
            }
            KernelOp::FloatToInt(a) => {
                spv.inst(OP_CONVERT_F_TO_S, &[ty_i64, dst, op_ids[a]]);
            }
            KernelOp::AddI64(a, b) => spv.inst(OP_I_ADD, &[ty_i64, dst, op_ids[a], op_ids[b]]),
            KernelOp::SubI64(a, b) => spv.inst(OP_I_SUB, &[ty_i64, dst, op_ids[a], op_ids[b]]),
            KernelOp::MulI64(a, b) => spv.inst(OP_I_MUL, &[ty_i64, dst, op_ids[a], op_ids[b]]),
            KernelOp::DivI64(a, b) | KernelOp::RemI64(a, b) => {
                let la = op_ids[a];
                let lb = op_ids[b];
                let safe = matches!(kernel.ops.get(b), Some(KernelOp::ConstI64(c)) if *c != 0 && *c != -1);
                if !safe {
                    let is_z = spv.id();
                    let is_n1 = spv.id();
                    let is_mn = spv.id();
                    let ovf = spv.id();
                    let trp = spv.id();
                    let trap_lbl = spv.id();
                    let ok_lbl = spv.id();
                    let cont_lbl = spv.id();
                    spv.inst(OP_I_EQUAL, &[ty_bool, is_z, lb, c_i64_0]);
                    spv.inst(OP_I_EQUAL, &[ty_bool, is_n1, lb, c_i64_neg1]);
                    spv.inst(OP_I_EQUAL, &[ty_bool, is_mn, la, c_i64_min]);
                    spv.inst(OP_LOGICAL_AND, &[ty_bool, ovf, is_n1, is_mn]);
                    spv.inst(OP_LOGICAL_OR, &[ty_bool, trp, is_z, ovf]);
                    spv.inst(OP_SELECTION_MERGE, &[cont_lbl, 0]);
                    spv.inst(OP_BRANCH_CONDITIONAL, &[trp, trap_lbl, ok_lbl]);
                    spv.inst(OP_LABEL, &[trap_lbl]);
                    let err_ptr = spv.id();
                    spv.inst(OP_ACCESS_CHAIN, &[ptr_sb_i64, err_ptr, var_meta, c_u32_0, c_u32_1]);
                    spv.inst(OP_STORE, &[err_ptr, c_i64_1]);
                    spv.inst(OP_RETURN, &[]);
                    spv.inst(OP_LABEL, &[ok_lbl]);
                    spv.inst(OP_BRANCH, &[cont_lbl]);
                    spv.inst(OP_LABEL, &[cont_lbl]);
                }
                let sop = if matches!(*op, KernelOp::DivI64(..)) {
                    OP_S_DIV
                } else {
                    OP_S_REM
                };
                spv.inst(sop, &[ty_i64, dst, la, lb]);
            }
            KernelOp::BitAnd(a, b) => {
                spv.inst(OP_BITWISE_AND, &[ty_i64, dst, op_ids[a], op_ids[b]])
            }
            KernelOp::BitOr(a, b) => {
                spv.inst(OP_BITWISE_OR, &[ty_i64, dst, op_ids[a], op_ids[b]])
            }
            KernelOp::BitXor(a, b) => {
                spv.inst(OP_BITWISE_XOR, &[ty_i64, dst, op_ids[a], op_ids[b]])
            }
            KernelOp::CmpI64(kind, a, b) => {
                let cmp_b = spv.id();
                let sop = match kind {
                    CmpKind::Eq => OP_I_EQUAL,
                    CmpKind::Ne => OP_I_NOT_EQUAL,
                    CmpKind::Lt => OP_S_LESS_THAN,
                    CmpKind::Le => OP_S_LESS_THAN_EQUAL,
                    CmpKind::Gt => OP_S_GREATER_THAN,
                    CmpKind::Ge => OP_S_GREATER_THAN_EQUAL,
                };
                spv.inst(sop, &[ty_bool, cmp_b, op_ids[a], op_ids[b]]);
                spv.inst(OP_SELECT, &[ty_i64, dst, cmp_b, c_i64_1, c_i64_0]);
            }
            KernelOp::AddF64(a, b) => {
                spv.inst(OP_F_ADD, &[ty_f64.unwrap(), dst, op_ids[a], op_ids[b]])
            }
            KernelOp::SubF64(a, b) => {
                spv.inst(OP_F_SUB, &[ty_f64.unwrap(), dst, op_ids[a], op_ids[b]])
            }
            KernelOp::MulF64(a, b) => {
                spv.inst(OP_F_MUL, &[ty_f64.unwrap(), dst, op_ids[a], op_ids[b]])
            }
            KernelOp::DivF64(a, b) => {
                spv.inst(OP_F_DIV, &[ty_f64.unwrap(), dst, op_ids[a], op_ids[b]])
            }
            KernelOp::CmpF64(kind, a, b) => {
                let cmp_b = spv.id();
                let sop = match kind {
                    CmpKind::Eq => OP_F_ORD_EQUAL,
                    CmpKind::Ne => OP_F_UNORD_NOT_EQUAL,
                    CmpKind::Lt => OP_F_ORD_LESS_THAN,
                    CmpKind::Le => OP_F_ORD_LESS_THAN_EQUAL,
                    CmpKind::Gt => OP_F_ORD_GREATER_THAN,
                    CmpKind::Ge => OP_F_ORD_GREATER_THAN_EQUAL,
                };
                spv.inst(sop, &[ty_bool, cmp_b, op_ids[a], op_ids[b]]);
                spv.inst(OP_SELECT, &[ty_i64, dst, cmp_b, c_i64_1, c_i64_0]);
            }
            KernelOp::Select {
                cond,
                then_val,
                else_val,
                is_f64,
            } => {
                let cond_b = spv.id();
                spv.inst(OP_I_NOT_EQUAL, &[ty_bool, cond_b, op_ids[cond], c_i64_0]);
                let sel_ty = if is_f64 { ty_f64.unwrap() } else { ty_i64 };
                spv.inst(
                    OP_SELECT,
                    &[sel_ty, dst, cond_b, op_ids[then_val], op_ids[else_val]],
                );
            }
        }
        op_ids[idx] = dst;
    }

    let raw_out = if kernel.elem_ty == ComputeScalarTy::F64 {
        let bits = spv.id();
        spv.inst(OP_BITCAST, &[ty_i64, bits, op_ids[kernel.result]]);
        bits
    } else {
        op_ids[kernel.result]
    };
    let out_ptr = spv.id();
    spv.inst(OP_ACCESS_CHAIN, &[ptr_sb_i64, out_ptr, var_out, c_u32_0, gid]);
    spv.inst(OP_STORE, &[out_ptr, raw_out]);
    spv.inst(OP_BRANCH, &[merge_oob_lbl]);

    spv.inst(OP_LABEL, &[merge_oob_lbl]);
    spv.inst(OP_RETURN, &[]);
    spv.inst(OP_FUNCTION_END, &[]);
    spv.finish()
}

/// Validates structural invariants of an emitted SPIR-V binary module.
pub fn validate_spirv(words: &[u32]) -> Result<(), String> {
    if words.len() < 5 {
        return Err("SPIR-V stream shorter than 5-word header".to_string());
    }
    if words[0] != SPV_MAGIC {
        return Err(format!("bad SPIR-V magic 0x{:08x}", words[0]));
    }
    if words[1] != SPV_VERSION_1_3 {
        return Err(format!("bad SPIR-V version 0x{:08x}", words[1]));
    }
    let bound = words[3];
    if bound < 2 {
        return Err(format!("invalid SPIR-V ID bound {}", bound));
    }
    let mut idx = 5usize;
    let mut seen_entry = false;
    let mut seen_exec_mode = false;
    let mut in_func = false;
    let mut section_stage = 0u8;

    while idx < words.len() {
        let w = words[idx];
        let wc = (w >> 16) as usize;
        let op = (w & 0xffff) as u16;
        if wc == 0 || idx + wc > words.len() {
            return Err(format!(
                "invalid instruction word count {} at word {} (len={})",
                wc,
                idx,
                words.len()
            ));
        }
        let stage = match op {
            OP_CAPABILITY => 1,
            OP_MEMORY_MODEL => 2,
            OP_ENTRY_POINT => {
                seen_entry = true;
                3
            }
            OP_EXECUTION_MODE => {
                seen_exec_mode = true;
                4
            }
            OP_DECORATE | OP_MEMBER_DECORATE => 5,
            OP_TYPE_VOID..=OP_TYPE_FUNCTION | OP_CONSTANT => 6,
            OP_VARIABLE if !in_func => 6,
            OP_FUNCTION => {
                if in_func {
                    return Err("nested OpFunction".to_string());
                }
                in_func = true;
                7
            }
            OP_FUNCTION_END => {
                if !in_func {
                    return Err("OpFunctionEnd outside function".to_string());
                }
                in_func = false;
                7
            }
            _ => 7,
        };
        if stage < section_stage {
            return Err(format!(
                "SPIR-V section ordering violation at op {} (stage {} < {})",
                op, stage, section_stage
            ));
        }
        section_stage = stage;
        idx += wc;
    }

    if !seen_entry || !seen_exec_mode {
        return Err("SPIR-V missing OpEntryPoint or OpExecutionMode".to_string());
    }
    if in_func {
        return Err("SPIR-V missing OpFunctionEnd".to_string());
    }
    Ok(())
}
