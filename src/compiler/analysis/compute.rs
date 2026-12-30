//! Static compute-hoisting analysis over lowered HIR.
//!
//! Recognizes pure scalar `SoaMap` (`map`) kernels and associative scalar `FanScope`
//! (`fan`) reductions. Eligible `map` callbacks (including inlined pure helper calls
//! and trap-free pure conditionals) are distilled into target-independent
//! [`ComputeKernelIr`] graphs that codegen lowers to LLVM CPU SIMD loops and, when
//! `I compute` is imported, PTX 7.0 + SPIR-V 1.3 descriptors.

use crate::compiler::hir::{
    HirBlock, HirFunction, HirModule, HirRvalue, HirStmt, HirType, LocalId, SOA_COL_F64,
    SOA_COL_INT,
};
use crate::compiler::lexer::Token;
use std::collections::{HashMap, HashSet};

const MAX_INLINE_DEPTH: usize = 8;
const MAX_KERNEL_OPS: usize = 2048;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComputeScalarTy {
    I64,
    F64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmpKind {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Debug, Clone, PartialEq)]
pub enum KernelOp {
    Param,
    ConstI64(i64),
    ConstF64(f64),
    IntToFloat(usize),
    FloatToInt(usize),
    AddI64(usize, usize),
    SubI64(usize, usize),
    MulI64(usize, usize),
    DivI64(usize, usize),
    RemI64(usize, usize),
    BitAnd(usize, usize),
    BitOr(usize, usize),
    BitXor(usize, usize),
    CmpI64(CmpKind, usize, usize),
    AddF64(usize, usize),
    SubF64(usize, usize),
    MulF64(usize, usize),
    DivF64(usize, usize),
    CmpF64(CmpKind, usize, usize),
    Select {
        cond: usize,
        then_val: usize,
        else_val: usize,
        is_f64: bool,
    },
}

#[derive(Debug, Clone)]
pub struct ComputeKernelIr {
    pub hash: u64,
    pub name: String,
    pub elem_ty: ComputeScalarTy,
    pub ops: Vec<KernelOp>,
    pub result: usize,
    pub may_trap: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReduceOp {
    Add,
    Mul,
    Min,
    Max,
    BitAnd,
    BitOr,
    BitXor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ComputeReduction {
    pub op: ReduceOp,
    pub elem_ty: ComputeScalarTy,
}

struct LowerCtx<'a> {
    fn_map: &'a HashMap<String, &'a HirFunction>,
    ops: Vec<KernelOp>,
    may_trap: bool,
}

impl<'a> LowerCtx<'a> {
    fn push(&mut self, op: KernelOp) -> Option<usize> {
        if self.ops.len() >= MAX_KERNEL_OPS {
            return None;
        }
        let idx = self.ops.len();
        self.ops.push(op);
        Some(idx)
    }

    fn is_safe_nonzero_div_const(&self, idx: usize) -> bool {
        matches!(self.ops.get(idx), Some(KernelOp::ConstI64(c)) if *c != 0 && *c != -1)
    }

    fn lower_block(
        &mut self,
        block: &HirBlock,
        env: &mut HashMap<LocalId, usize>,
        active_fns: &mut HashSet<String>,
        depth: usize,
    ) -> Option<(usize, bool)> {
        let mut block_traps = false;
        for stmt in &block.stmts {
            match stmt {
                HirStmt::Drop { .. } => {}
                HirStmt::Return { .. } => return None,
                HirStmt::Let { id, rvalue, .. } => {
                    let (op_idx, tr) =
                        self.lower_rvalue(rvalue, env, active_fns, depth)?;
                    block_traps |= tr;
                    env.insert(*id, op_idx);
                }
            }
        }
        let res = *env.get(&block.result)?;
        Some((res, block_traps))
    }

    fn lower_rvalue(
        &mut self,
        rvalue: &HirRvalue,
        env: &mut HashMap<LocalId, usize>,
        active_fns: &mut HashSet<String>,
        depth: usize,
    ) -> Option<(usize, bool)> {
        match rvalue {
            HirRvalue::IntConst(v) => Some((self.push(KernelOp::ConstI64(*v))?, false)),
            HirRvalue::FloatConst(v) => Some((self.push(KernelOp::ConstF64(*v))?, false)),
            HirRvalue::Use(id) | HirRvalue::Dup(id) => Some((*env.get(id)?, false)),
            HirRvalue::IntToFloat(id) => {
                let x = *env.get(id)?;
                Some((self.push(KernelOp::IntToFloat(x))?, false))
            }
            HirRvalue::ToInt(id) => {
                let x = *env.get(id)?;
                Some((self.push(KernelOp::FloatToInt(x))?, false))
            }
            HirRvalue::IntBinOp { op, lhs, rhs, .. } => {
                let l = *env.get(lhs)?;
                let r = *env.get(rhs)?;
                let mut tr = false;
                let kop = match op {
                    Token::Add => KernelOp::AddI64(l, r),
                    Token::Sub => KernelOp::SubI64(l, r),
                    Token::Mul => KernelOp::MulI64(l, r),
                    Token::Div => {
                        if !self.is_safe_nonzero_div_const(r) {
                            self.may_trap = true;
                            tr = true;
                        }
                        KernelOp::DivI64(l, r)
                    }
                    Token::Rem => {
                        if !self.is_safe_nonzero_div_const(r) {
                            self.may_trap = true;
                            tr = true;
                        }
                        KernelOp::RemI64(l, r)
                    }
                    Token::BitAnd => KernelOp::BitAnd(l, r),
                    Token::BitOr => KernelOp::BitOr(l, r),
                    Token::BitXor => KernelOp::BitXor(l, r),
                    Token::Eq => KernelOp::CmpI64(CmpKind::Eq, l, r),
                    Token::Ne => KernelOp::CmpI64(CmpKind::Ne, l, r),
                    Token::Lt => KernelOp::CmpI64(CmpKind::Lt, l, r),
                    Token::Le => KernelOp::CmpI64(CmpKind::Le, l, r),
                    Token::Gt => KernelOp::CmpI64(CmpKind::Gt, l, r),
                    Token::Ge => KernelOp::CmpI64(CmpKind::Ge, l, r),
                    _ => return None,
                };
                Some((self.push(kop)?, tr))
            }
            HirRvalue::FloatBinOp { op, lhs, rhs } => {
                let l = *env.get(lhs)?;
                let r = *env.get(rhs)?;
                let kop = match op {
                    Token::Add => KernelOp::AddF64(l, r),
                    Token::Sub => KernelOp::SubF64(l, r),
                    Token::Mul => KernelOp::MulF64(l, r),
                    Token::Div => KernelOp::DivF64(l, r),
                    Token::Eq => KernelOp::CmpF64(CmpKind::Eq, l, r),
                    Token::Ne => KernelOp::CmpF64(CmpKind::Ne, l, r),
                    Token::Lt => KernelOp::CmpF64(CmpKind::Lt, l, r),
                    Token::Le => KernelOp::CmpF64(CmpKind::Le, l, r),
                    Token::Gt => KernelOp::CmpF64(CmpKind::Gt, l, r),
                    Token::Ge => KernelOp::CmpF64(CmpKind::Ge, l, r),
                    _ => return None,
                };
                Some((self.push(kop)?, false))
            }
            HirRvalue::If(b) => {
                let cond = *env.get(&b.cond)?;
                if !is_pure_scalar_ty(&b.then_block.result_ty)
                    || !is_pure_scalar_ty(&b.else_block.result_ty)
                {
                    return None;
                }
                let is_f64 = b.then_block.result_ty.is_f64() || b.else_block.result_ty.is_f64();
                let mut then_env = env.clone();
                let (then_val, then_traps) =
                    self.lower_block(&b.then_block, &mut then_env, active_fns, depth)?;
                let mut else_env = env.clone();
                let (else_val, else_traps) =
                    self.lower_block(&b.else_block, &mut else_env, active_fns, depth)?;
                // Speculative `Select` evaluates both arms: disallow dynamic div/rem in branches
                // so untrapped false arms can never trigger spurious div-by-zero traps.
                if then_traps || else_traps {
                    return None;
                }
                Some((
                    self.push(KernelOp::Select {
                        cond,
                        then_val,
                        else_val,
                        is_f64,
                    })?,
                    false,
                ))
            }
            HirRvalue::Match(b) => {
                if !is_pure_scalar_ty(&b.scrut_ty) {
                    return None;
                }
                let scrut = *env.get(&b.scrutinee)?;
                let is_f64 = b.default_block.result_ty.is_f64();
                let mut def_env = env.clone();
                let (mut acc, def_traps) =
                    self.lower_block(&b.default_block, &mut def_env, active_fns, depth)?;
                if def_traps {
                    return None;
                }
                for arm in b.arms.iter().rev() {
                    if arm.pat_is_null {
                        return None;
                    }
                    let mut pat_env = env.clone();
                    let mut pat_traps = false;
                    for stmt in &arm.pat_stmts {
                        match stmt {
                            HirStmt::Drop { .. } => {}
                            HirStmt::Return { .. } => return None,
                            HirStmt::Let { id, rvalue, .. } => {
                                let (op_idx, tr) =
                                    self.lower_rvalue(rvalue, &mut pat_env, active_fns, depth)?;
                                pat_traps |= tr;
                                pat_env.insert(*id, op_idx);
                            }
                        }
                    }
                    let pat_val = *pat_env.get(&arm.pat_val)?;
                    let mut arm_env = env.clone();
                    let (arm_val, arm_traps) =
                        self.lower_block(&arm.body, &mut arm_env, active_fns, depth)?;
                    if pat_traps || arm_traps {
                        return None;
                    }
                    let cmp_op = if b.scrut_ty.is_f64() {
                        KernelOp::CmpF64(CmpKind::Eq, scrut, pat_val)
                    } else {
                        KernelOp::CmpI64(CmpKind::Eq, scrut, pat_val)
                    };
                    let cond = self.push(cmp_op)?;
                    acc = self.push(KernelOp::Select {
                        cond,
                        then_val: arm_val,
                        else_val: acc,
                        is_f64,
                    })?;
                }
                Some((acc, false))
            }
            HirRvalue::Call(b) => {
                if b.is_ffi || depth >= MAX_INLINE_DEPTH || active_fns.contains(&b.callee) {
                    return None;
                }
                let callee = self.fn_map.get(&b.callee)?;
                if callee.otel_span.is_some()
                    || callee.params.len() != b.args.len()
                    || !is_pure_scalar_ty(&callee.hir_return_type)
                {
                    return None;
                }
                let mut callee_env = HashMap::new();
                for (param, arg_id) in callee.params.iter().zip(b.args.iter()) {
                    if !is_pure_scalar_ty(&param.ty) {
                        return None;
                    }
                    callee_env.insert(param.id, *env.get(arg_id)?);
                }
                active_fns.insert(b.callee.clone());
                let res = self.lower_block(&callee.body, &mut callee_env, active_fns, depth + 1);
                active_fns.remove(&b.callee);
                res
            }
            _ => None,
        }
    }
}

fn is_pure_scalar_ty(ty: &HirType) -> bool {
    matches!(ty, HirType::Int | HirType::F64 | HirType::Bool)
}

fn fnv1a_update(h: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *h ^= b as u64;
        *h = h.wrapping_mul(0x100000001b3);
    }
}

fn hash_kernel_ir(elem_ty: ComputeScalarTy, ops: &[KernelOp], result: usize, may_trap: bool) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    fnv1a_update(&mut h, &[if elem_ty == ComputeScalarTy::F64 { 1 } else { 0 }]);
    fnv1a_update(&mut h, &[u8::from(may_trap)]);
    fnv1a_update(&mut h, &(ops.len() as u64).to_le_bytes());
    fnv1a_update(&mut h, &(result as u64).to_le_bytes());
    for op in ops {
        match op {
            KernelOp::Param => fnv1a_update(&mut h, &[1]),
            KernelOp::ConstI64(v) => {
                fnv1a_update(&mut h, &[2]);
                fnv1a_update(&mut h, &v.to_le_bytes());
            }
            KernelOp::ConstF64(v) => {
                fnv1a_update(&mut h, &[3]);
                fnv1a_update(&mut h, &v.to_bits().to_le_bytes());
            }
            KernelOp::IntToFloat(a) => {
                fnv1a_update(&mut h, &[4]);
                fnv1a_update(&mut h, &(*a as u64).to_le_bytes());
            }
            KernelOp::FloatToInt(a) => {
                fnv1a_update(&mut h, &[5]);
                fnv1a_update(&mut h, &(*a as u64).to_le_bytes());
            }
            KernelOp::AddI64(a, b) => hash_bin(&mut h, 6, *a, *b),
            KernelOp::SubI64(a, b) => hash_bin(&mut h, 7, *a, *b),
            KernelOp::MulI64(a, b) => hash_bin(&mut h, 8, *a, *b),
            KernelOp::DivI64(a, b) => hash_bin(&mut h, 9, *a, *b),
            KernelOp::RemI64(a, b) => hash_bin(&mut h, 10, *a, *b),
            KernelOp::BitAnd(a, b) => hash_bin(&mut h, 11, *a, *b),
            KernelOp::BitOr(a, b) => hash_bin(&mut h, 12, *a, *b),
            KernelOp::BitXor(a, b) => hash_bin(&mut h, 13, *a, *b),
            KernelOp::CmpI64(k, a, b) => {
                hash_bin(&mut h, 14 + (*k as u8), *a, *b);
            }
            KernelOp::AddF64(a, b) => hash_bin(&mut h, 20, *a, *b),
            KernelOp::SubF64(a, b) => hash_bin(&mut h, 21, *a, *b),
            KernelOp::MulF64(a, b) => hash_bin(&mut h, 22, *a, *b),
            KernelOp::DivF64(a, b) => hash_bin(&mut h, 23, *a, *b),
            KernelOp::CmpF64(k, a, b) => {
                hash_bin(&mut h, 24 + (*k as u8), *a, *b);
            }
            KernelOp::Select {
                cond,
                then_val,
                else_val,
                is_f64,
            } => {
                fnv1a_update(&mut h, &[30, u8::from(*is_f64)]);
                fnv1a_update(&mut h, &(*cond as u64).to_le_bytes());
                fnv1a_update(&mut h, &(*then_val as u64).to_le_bytes());
                fnv1a_update(&mut h, &(*else_val as u64).to_le_bytes());
            }
        }
    }
    h
}

fn hash_bin(h: &mut u64, tag: u8, a: usize, b: usize) {
    fnv1a_update(h, &[tag]);
    fnv1a_update(h, &(a as u64).to_le_bytes());
    fnv1a_update(h, &(b as u64).to_le_bytes());
}

fn try_lower_map_kernel(
    col_types: &[u8],
    field_idx: usize,
    func_name: Option<&str>,
    fn_map: &HashMap<String, &HirFunction>,
) -> Option<ComputeKernelIr> {
    let fname = func_name?;
    let ct = *col_types.get(field_idx.checked_sub(1)?)?;
    let elem_ty = match ct {
        SOA_COL_INT => ComputeScalarTy::I64,
        SOA_COL_F64 => ComputeScalarTy::F64,
        _ => return None,
    };
    let func = *fn_map.get(fname)?;
    if func.otel_span.is_some() || func.params.len() != 1 {
        return None;
    }
    let param = &func.params[0];
    let want_f64 = elem_ty == ComputeScalarTy::F64;
    if param.ty.is_f64() != want_f64 || func.hir_return_type.is_f64() != want_f64 {
        return None;
    }
    if !is_pure_scalar_ty(&param.ty) || !is_pure_scalar_ty(&func.hir_return_type) {
        return None;
    }

    let mut ctx = LowerCtx {
        fn_map,
        ops: vec![KernelOp::Param],
        may_trap: false,
    };
    let mut env = HashMap::new();
    env.insert(param.id, 0usize);
    let mut active = HashSet::new();
    active.insert(fname.to_string());
    let (result, _) = ctx.lower_block(&func.body, &mut env, &mut active, 0)?;
    let hash = hash_kernel_ir(elem_ty, &ctx.ops, result, ctx.may_trap);
    Some(ComputeKernelIr {
        hash,
        name: func.name.clone(),
        elem_ty,
        ops: ctx.ops,
        result,
        may_trap: ctx.may_trap,
    })
}

fn is_pure_block(
    block: &HirBlock,
    fn_map: &HashMap<String, &HirFunction>,
    active: &mut HashSet<String>,
    depth: usize,
) -> bool {
    for stmt in &block.stmts {
        match stmt {
            HirStmt::Drop { .. } => {}
            HirStmt::Return { .. } => return false,
            HirStmt::Let { rvalue, .. } => {
                let ok = match rvalue {
                    HirRvalue::IntConst(_)
                    | HirRvalue::FloatConst(_)
                    | HirRvalue::Use(_)
                    | HirRvalue::Dup(_)
                    | HirRvalue::IntToFloat(_)
                    | HirRvalue::ToInt(_)
                    | HirRvalue::IntBinOp { .. }
                    | HirRvalue::FloatBinOp { .. } => true,
                    HirRvalue::If(b) => {
                        is_pure_block(&b.then_block, fn_map, active, depth)
                            && is_pure_block(&b.else_block, fn_map, active, depth)
                    }
                    HirRvalue::Call(b) => {
                        if b.is_ffi || depth >= MAX_INLINE_DEPTH || active.contains(&b.callee) {
                            false
                        } else if let Some(callee) = fn_map.get(&b.callee) {
                            active.insert(b.callee.clone());
                            let pure = callee.otel_span.is_none()
                                && is_pure_block(&callee.body, fn_map, active, depth + 1);
                            active.remove(&b.callee);
                            pure
                        } else {
                            false
                        }
                    }
                    _ => false,
                };
                if !ok {
                    return false;
                }
            }
        }
    }
    is_pure_scalar_ty(&block.result_ty)
}

fn detect_fan_reduction(
    fan: &crate::compiler::hir::HirFanScope,
    fn_map: &HashMap<String, &HirFunction>,
) -> Option<ComputeReduction> {
    if fan.val_is_ref || fan.acc_is_ref {
        return None;
    }
    if fan.task_body.result_ty.is_f64() != fan.reduce_body.result_ty.is_f64() {
        return None;
    }
    if !is_pure_scalar_ty(&fan.reduce_body.result_ty) {
        return None;
    }
    let mut active = HashSet::new();
    if !is_pure_block(&fan.task_body, fn_map, &mut active, 0) {
        return None;
    }

    // Only pure associative reducers without side-effects qualify.
    let mut r_active = HashSet::new();
    if !is_pure_block(&fan.reduce_body, fn_map, &mut r_active, 0) {
        return None;
    }

    // Look for a direct reduction step producing `reduce_body.result` over two locals.
    let last_stmt = fan.reduce_body.stmts.last()?;
    let HirStmt::Let { id, rvalue, .. } = last_stmt else {
        return None;
    };
    if *id != fan.reduce_body.result {
        return None;
    }
    match rvalue {
        HirRvalue::IntBinOp { op, lhs, rhs, .. } if lhs != rhs => {
            let rop = match op {
                Token::Add => ReduceOp::Add,
                Token::Mul => ReduceOp::Mul,
                Token::BitAnd => ReduceOp::BitAnd,
                Token::BitOr => ReduceOp::BitOr,
                Token::BitXor => ReduceOp::BitXor,
                _ => return None,
            };
            Some(ComputeReduction {
                op: rop,
                elem_ty: ComputeScalarTy::I64,
            })
        }
        HirRvalue::FloatBinOp { op, lhs, rhs } if lhs != rhs => {
            let rop = match op {
                Token::Add => ReduceOp::Add,
                Token::Mul => ReduceOp::Mul,
                _ => return None,
            };
            Some(ComputeReduction {
                op: rop,
                elem_ty: ComputeScalarTy::F64,
            })
        }
        HirRvalue::If(b) => {
            // Pattern: `? lt a b a b` (Min) or `? gt a b a b` (Max)
            let cond_stmt = fan.reduce_body.stmts.iter().rev().nth(1)?;
            let HirStmt::Let { id: cid, rvalue: HirRvalue::IntBinOp { op, lhs, rhs, .. }, .. } = cond_stmt else {
                return None;
            };
            if *cid != b.cond || lhs == rhs {
                return None;
            }
            if !b.then_block.stmts.is_empty() || !b.else_block.stmts.is_empty() {
                return None;
            }
            if b.then_block.result == *lhs && b.else_block.result == *rhs {
                let rop = match op {
                    Token::Lt | Token::Le => ReduceOp::Min,
                    Token::Gt | Token::Ge => ReduceOp::Max,
                    _ => return None,
                };
                Some(ComputeReduction {
                    op: rop,
                    elem_ty: ComputeScalarTy::I64,
                })
            } else {
                None
            }
        }
        _ => None,
    }
}

fn analyze_block(block: &mut HirBlock, fn_map: &HashMap<String, &HirFunction>) {
    for stmt in &mut block.stmts {
        if let HirStmt::Let { rvalue, .. } = stmt {
            analyze_rvalue(rvalue, fn_map);
        }
    }
}

fn analyze_rvalue(rvalue: &mut HirRvalue, fn_map: &HashMap<String, &HirFunction>) {
    match rvalue {
        HirRvalue::SoaMap(b) => {
            b.kernel = try_lower_map_kernel(&b.col_types, b.field_idx, b.func_name.as_deref(), fn_map);
        }
        HirRvalue::If(b) => {
            analyze_block(&mut b.then_block, fn_map);
            analyze_block(&mut b.else_block, fn_map);
        }
        HirRvalue::Match(b) => {
            for arm in &mut b.arms {
                for stmt in &mut arm.pat_stmts {
                    if let HirStmt::Let { rvalue, .. } = stmt {
                        analyze_rvalue(rvalue, fn_map);
                    }
                }
                analyze_block(&mut arm.body, fn_map);
            }
            analyze_block(&mut b.default_block, fn_map);
        }
        HirRvalue::Trap(b) => {
            analyze_block(&mut b.try_block, fn_map);
            analyze_block(&mut b.fallback_block, fn_map);
        }
        HirRvalue::ParScope(b) => {
            for task in &mut b.tasks {
                analyze_block(&mut task.body, fn_map);
            }
        }
        HirRvalue::FanScope(b) => {
            b.pure_reduction = detect_fan_reduction(b, fn_map);
            analyze_block(&mut b.task_body, fn_map);
            analyze_block(&mut b.reduce_body, fn_map);
        }
        _ => {}
    }
}

/// Populates compute-hoisting metadata (`SoaMap::kernel`, `FanScope::pure_reduction`)
/// across all functions in `module`.
pub fn analyze_module(module: &mut HirModule) {
    let snapshot = module.functions.clone();
    let fn_map: HashMap<String, &HirFunction> = snapshot
        .iter()
        .map(|f| (f.final_name.clone(), f))
        .collect();
    for func in &mut module.functions {
        analyze_block(&mut func.body, &fn_map);
    }
}

/// Bit-exact reference CPU evaluator matching llmlang LLVM codegen semantics
/// (`i64` two's complement wrapping arithmetic, `O*` ordered / `UNE` float compares).
pub fn eval_kernel_cpu(k: &ComputeKernelIr, input_bits: u64) -> Result<u64, ()> {
    let mut vals: Vec<u64> = Vec::with_capacity(k.ops.len());
    for op in &k.ops {
        let v: u64 = match *op {
            KernelOp::Param => input_bits,
            KernelOp::ConstI64(c) => c as u64,
            KernelOp::ConstF64(f) => f.to_bits(),
            KernelOp::IntToFloat(a) => ((vals[a] as i64) as f64).to_bits(),
            KernelOp::FloatToInt(a) => (f64::from_bits(vals[a]) as i64) as u64,
            KernelOp::AddI64(a, b) => (vals[a] as i64).wrapping_add(vals[b] as i64) as u64,
            KernelOp::SubI64(a, b) => (vals[a] as i64).wrapping_sub(vals[b] as i64) as u64,
            KernelOp::MulI64(a, b) => (vals[a] as i64).wrapping_mul(vals[b] as i64) as u64,
            KernelOp::DivI64(a, b) => {
                let l = vals[a] as i64;
                let r = vals[b] as i64;
                if r == 0 || (l == i64::MIN && r == -1) {
                    return Err(());
                }
                l.wrapping_div(r) as u64
            }
            KernelOp::RemI64(a, b) => {
                let l = vals[a] as i64;
                let r = vals[b] as i64;
                if r == 0 || (l == i64::MIN && r == -1) {
                    return Err(());
                }
                l.wrapping_rem(r) as u64
            }
            KernelOp::BitAnd(a, b) => vals[a] & vals[b],
            KernelOp::BitOr(a, b) => vals[a] | vals[b],
            KernelOp::BitXor(a, b) => vals[a] ^ vals[b],
            KernelOp::CmpI64(kind, a, b) => {
                let l = vals[a] as i64;
                let r = vals[b] as i64;
                let res = match kind {
                    CmpKind::Eq => l == r,
                    CmpKind::Ne => l != r,
                    CmpKind::Lt => l < r,
                    CmpKind::Le => l <= r,
                    CmpKind::Gt => l > r,
                    CmpKind::Ge => l >= r,
                };
                u64::from(res)
            }
            KernelOp::AddF64(a, b) => (f64::from_bits(vals[a]) + f64::from_bits(vals[b])).to_bits(),
            KernelOp::SubF64(a, b) => (f64::from_bits(vals[a]) - f64::from_bits(vals[b])).to_bits(),
            KernelOp::MulF64(a, b) => (f64::from_bits(vals[a]) * f64::from_bits(vals[b])).to_bits(),
            KernelOp::DivF64(a, b) => (f64::from_bits(vals[a]) / f64::from_bits(vals[b])).to_bits(),
            KernelOp::CmpF64(kind, a, b) => {
                let l = f64::from_bits(vals[a]);
                let r = f64::from_bits(vals[b]);
                // Matches codegen/expr.rs: OEQ/OLT/OLE/OGT/OGE vs UNE for Ne.
                let res = match kind {
                    CmpKind::Eq => l == r,
                    CmpKind::Ne => l != r,
                    CmpKind::Lt => l < r,
                    CmpKind::Le => l <= r,
                    CmpKind::Gt => l > r,
                    CmpKind::Ge => l >= r,
                };
                u64::from(res)
            }
            KernelOp::Select {
                cond,
                then_val,
                else_val,
                ..
            } => {
                if vals[cond] != 0 {
                    vals[then_val]
                } else {
                    vals[else_val]
                }
            }
        };
        vals.push(v);
    }
    Ok(vals[k.result])
}
