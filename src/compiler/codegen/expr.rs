use crate::compiler::codegen::CodeGen;
use crate::compiler::error::CompileError;
use crate::compiler::hir::{HirBlock, HirRvalue, HirStmt, HirType, LocalId, RuntimeOp};
use crate::compiler::lexer::Token;
use inkwell::types::{BasicMetadataTypeEnum, BasicTypeEnum};
use inkwell::values::BasicValueEnum;

impl<'ctx> CodeGen<'ctx> {
    pub(crate) fn coerce_value_for_type(
        &self,
        val: BasicValueEnum<'ctx>,
        target_ty: BasicTypeEnum<'ctx>,
    ) -> Result<BasicValueEnum<'ctx>, CompileError> {
        match target_ty {
            BasicTypeEnum::FloatType(_) if !val.is_float_value() => {
                let i = self.as_int(val)?;
                Ok(self
                    .builder
                    .build_signed_int_to_float(i, self.context.f64_type(), "ret_f64")
                    .unwrap()
                    .into())
            }
            BasicTypeEnum::IntType(_) if !val.is_int_value() => Ok(self.as_int(val)?.into()),
            _ => Ok(val),
        }
    }

    pub fn emit_hir_stmts(
        &self,
        stmts: &[HirStmt],
        locals: &mut [Option<BasicValueEnum<'ctx>>],
    ) -> Result<bool, CompileError> {
        for stmt in stmts {
            match stmt {
                HirStmt::Let { id, ty: _, rvalue, line } => {
                    self.current_line.set(*line);
                    match self.emit_hir_rvalue(rvalue, locals)? {
                        Some(val) => locals[id.0 as usize] = Some(val),
                        None => return Ok(false),
                    }
                }
                HirStmt::Drop { local } => {
                    if let Some(val) = locals[local.0 as usize] {
                        self.emit_drop(val);
                    }
                }
                HirStmt::Return { val } => {
                    let target = *self.fn_return_target.borrow();
                    let Some((ret_slot, ret_llvm_ty, fn_exit)) = target else {
                        return Err(self.err("E029: early return outside function body"));
                    };
                    let raw = self.local_val(locals, *val)?;
                    let coerced = self.coerce_value_for_type(raw, ret_llvm_ty)?;
                    self.builder.build_store(ret_slot, coerced).unwrap();
                    self.builder.build_unconditional_branch(fn_exit).unwrap();
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    pub fn emit_hir_block(
        &self,
        block: &HirBlock,
        locals: &mut [Option<BasicValueEnum<'ctx>>],
    ) -> Result<Option<BasicValueEnum<'ctx>>, CompileError> {
        if !self.emit_hir_stmts(&block.stmts, locals)? {
            return Ok(None);
        }
        locals[block.result.0 as usize]
            .map(Some)
            .ok_or_else(|| self.err("E999: Missing block result local during codegen"))
    }

    pub(super) fn local_val(
        &self,
        locals: &[Option<BasicValueEnum<'ctx>>],
        id: LocalId,
    ) -> Result<BasicValueEnum<'ctx>, CompileError> {
        locals
            .get(id.0 as usize)
            .and_then(|v| *v)
            .ok_or_else(|| self.err(&format!("E999: Uninitialized HIR local %{}", id.0)))
    }

    fn merge_branch_values(
        &self,
        mut incomings: Vec<(BasicValueEnum<'ctx>, inkwell::basic_block::BasicBlock<'ctx>, bool)>,
        merge_bb: inkwell::basic_block::BasicBlock<'ctx>,
        phi_name: &str,
    ) -> Result<Option<BasicValueEnum<'ctx>>, CompileError> {
        if incomings.is_empty() {
            // Every arm diverged via `R`; no edge reaches `merge_bb`.
            // SAFETY: `merge_bb` has no predecessors or users inside the function.
            unsafe {
                let _ = merge_bb.delete();
            }
            return Ok(None);
        }
        let any_float = incomings
            .iter()
            .any(|(v, _, is_never)| !*is_never && v.is_float_value());
        let f64_ty = self.context.f64_type();
        let all_same_ty = incomings.windows(2).all(|w| w[0].0.get_type() == w[1].0.get_type());
        let need_int_coerce = !any_float && !all_same_ty;
        for (val, bb, is_never) in &mut incomings {
            if any_float && *is_never && !val.is_float_value() {
                *val = f64_ty.const_float(0.0).into();
            } else if need_int_coerce && val.is_pointer_value() {
                let term = bb.get_terminator().unwrap();
                self.builder.position_before(&term);
                *val = self.as_int(*val)?.into();
            }
        }
        self.builder.position_at_end(merge_bb);
        if incomings.len() == 1 {
            return Ok(Some(incomings[0].0));
        }
        let phi = self
            .builder
            .build_phi(incomings[0].0.get_type(), phi_name)
            .unwrap();
        let pairs: Vec<(&dyn inkwell::values::BasicValue<'ctx>, inkwell::basic_block::BasicBlock<'ctx>)> =
            incomings.iter().map(|(v, bb, _)| (v as &dyn inkwell::values::BasicValue<'ctx>, *bb)).collect();
        phi.add_incoming(&pairs);
        Ok(Some(phi.as_basic_value()))
    }

    fn emit_hir_rvalue(
        &self,
        rvalue: &HirRvalue,
        locals: &mut [Option<BasicValueEnum<'ctx>>],
    ) -> Result<Option<BasicValueEnum<'ctx>>, CompileError> {
        let i64_ty = self.context.i64_type();
        let i32_ty = self.context.i32_type();
        let f64_ty = self.context.f64_type();
        match rvalue {
            HirRvalue::IntConst(i) => Ok(Some(i64_ty.const_int(*i as u64, false).into())),
            HirRvalue::FloatConst(f) => Ok(Some(f64_ty.const_float(*f).into())),
            HirRvalue::StrConst(s) => Ok(Some(self.gen_string_constant(s))),
            HirRvalue::FnRef(callee) => {
                let func = self
                    .module
                    .get_function(callee)
                    .ok_or_else(|| self.err_msg("E013", format!("unknown identifier '{}'", callee)))?;
                Ok(Some(self
                    .builder
                    .build_ptr_to_int(func.as_global_value().as_pointer_value(), i64_ty, "fn_ptr")
                    .unwrap()
                    .into()))
            }
            HirRvalue::Use(id) => Ok(Some(self.local_val(locals, *id)?)),
            HirRvalue::Dup(id) => {
                let v = self.local_val(locals, *id)?;
                let fn_ty = i64_ty.fn_type(&[i64_ty.into()], false);
                let dup_fn = self.get_or_add_external_fn("llm_dup", fn_ty);
                let call = self.builder.build_call(dup_fn, &[v.into()], "dup").unwrap();
                Ok(Some(self.get_call_res(call)?))
            }
            HirRvalue::IntToFloat(id) => {
                let iv = self.as_int(self.local_val(locals, *id)?)?;
                Ok(Some(self
                    .builder
                    .build_signed_int_to_float(iv, f64_ty, "to_f64")
                    .unwrap()
                    .into()))
            }
            HirRvalue::ToInt(id) => Ok(Some(self.as_int(self.local_val(locals, *id)?)?.into())),
            HirRvalue::IntBinOp { op, lhs, rhs, unwind_drops } => {
                let l = self.as_int(self.local_val(locals, *lhs)?)?;
                let r = self.as_int(self.local_val(locals, *rhs)?)?;
                match op {
                    Token::Add => Ok(Some(self.builder.build_int_add(l, r, "add").unwrap().into())),
                    Token::Sub => Ok(Some(self.builder.build_int_sub(l, r, "sub").unwrap().into())),
                    Token::Mul => Ok(Some(self.builder.build_int_mul(l, r, "mul").unwrap().into())),
                    Token::Div | Token::Rem => {
                        let const_safe = r.get_sign_extended_constant().is_some_and(|rv| {
                            rv != 0 && (rv != -1 || l.get_sign_extended_constant().is_some_and(|lv| lv != i64::MIN))
                        });
                        if !const_safe {
                            let is_zero = self
                                .builder
                                .build_int_compare(
                                    inkwell::IntPredicate::EQ,
                                    r,
                                    i64_ty.const_int(0, false),
                                    "div_zero",
                                )
                                .unwrap();
                            let is_min = self
                                .builder
                                .build_int_compare(
                                    inkwell::IntPredicate::EQ,
                                    l,
                                    i64_ty.const_int(i64::MIN as u64, true),
                                    "div_min",
                                )
                                .unwrap();
                            let is_neg1 = self
                                .builder
                                .build_int_compare(
                                    inkwell::IntPredicate::EQ,
                                    r,
                                    i64_ty.const_int((-1i64) as u64, true),
                                    "div_neg1",
                                )
                                .unwrap();
                            let is_min_div = self.builder.build_and(is_min, is_neg1, "min_div_neg1").unwrap();
                            let bad = self.builder.build_or(is_zero, is_min_div, "div_bad").unwrap();
                            self.emit_panic_if(
                                bad,
                                "integer division by zero or overflow",
                                unwind_drops,
                                locals,
                                &[],
                            );
                        }
                        let res = if *op == Token::Div {
                            self.builder.build_int_signed_div(l, r, "div").unwrap()
                        } else {
                            self.builder.build_int_signed_rem(l, r, "rem").unwrap()
                        };
                        Ok(Some(res.into()))
                    }
                    Token::Eq => {
                        let cmp = self
                            .builder
                            .build_int_compare(inkwell::IntPredicate::EQ, l, r, "eq")
                            .unwrap();
                        Ok(Some(self.builder.build_int_z_extend(cmp, i64_ty, "zext").unwrap().into()))
                    }
                    Token::Lt => {
                        let cmp = self
                            .builder
                            .build_int_compare(inkwell::IntPredicate::SLT, l, r, "lt")
                            .unwrap();
                        Ok(Some(self.builder.build_int_z_extend(cmp, i64_ty, "zext").unwrap().into()))
                    }
                    Token::Gt => {
                        let cmp = self
                            .builder
                            .build_int_compare(inkwell::IntPredicate::SGT, l, r, "gt")
                            .unwrap();
                        Ok(Some(self.builder.build_int_z_extend(cmp, i64_ty, "zext").unwrap().into()))
                    }
                    Token::Ge => {
                        let cmp = self
                            .builder
                            .build_int_compare(inkwell::IntPredicate::SGE, l, r, "ge")
                            .unwrap();
                        Ok(Some(self.builder.build_int_z_extend(cmp, i64_ty, "zext").unwrap().into()))
                    }
                    Token::Le => {
                        let cmp = self
                            .builder
                            .build_int_compare(inkwell::IntPredicate::SLE, l, r, "le")
                            .unwrap();
                        Ok(Some(self.builder.build_int_z_extend(cmp, i64_ty, "zext").unwrap().into()))
                    }
                    Token::Ne => {
                        let cmp = self
                            .builder
                            .build_int_compare(inkwell::IntPredicate::NE, l, r, "ne")
                            .unwrap();
                        Ok(Some(self.builder.build_int_z_extend(cmp, i64_ty, "zext").unwrap().into()))
                    }
                    Token::BitAnd => Ok(Some(self.builder.build_and(l, r, "and").unwrap().into())),
                    Token::BitOr => Ok(Some(self.builder.build_or(l, r, "or").unwrap().into())),
                    Token::BitXor => Ok(Some(self.builder.build_xor(l, r, "xor").unwrap().into())),
                    _ => Err(self.err("E008")),
                }
            }
            HirRvalue::FloatBinOp { op, lhs, rhs } => {
                let l = self.local_val(locals, *lhs)?.into_float_value();
                let r = self.local_val(locals, *rhs)?.into_float_value();
                match op {
                    Token::Add => Ok(Some(self.builder.build_float_add(l, r, "fadd").unwrap().into())),
                    Token::Sub => Ok(Some(self.builder.build_float_sub(l, r, "fsub").unwrap().into())),
                    Token::Mul => Ok(Some(self.builder.build_float_mul(l, r, "fmul").unwrap().into())),
                    Token::Div => Ok(Some(self.builder.build_float_div(l, r, "fdiv").unwrap().into())),
                    Token::Eq => {
                        let cmp = self
                            .builder
                            .build_float_compare(inkwell::FloatPredicate::OEQ, l, r, "feq")
                            .unwrap();
                        Ok(Some(self.builder.build_int_z_extend(cmp, i64_ty, "zext").unwrap().into()))
                    }
                    Token::Lt => {
                        let cmp = self
                            .builder
                            .build_float_compare(inkwell::FloatPredicate::OLT, l, r, "flt")
                            .unwrap();
                        Ok(Some(self.builder.build_int_z_extend(cmp, i64_ty, "zext").unwrap().into()))
                    }
                    Token::Gt => {
                        let cmp = self
                            .builder
                            .build_float_compare(inkwell::FloatPredicate::OGT, l, r, "fgt")
                            .unwrap();
                        Ok(Some(self.builder.build_int_z_extend(cmp, i64_ty, "zext").unwrap().into()))
                    }
                    Token::Ge => {
                        let cmp = self
                            .builder
                            .build_float_compare(inkwell::FloatPredicate::OGE, l, r, "fge")
                            .unwrap();
                        Ok(Some(self.builder.build_int_z_extend(cmp, i64_ty, "zext").unwrap().into()))
                    }
                    Token::Le => {
                        let cmp = self
                            .builder
                            .build_float_compare(inkwell::FloatPredicate::OLE, l, r, "fle")
                            .unwrap();
                        Ok(Some(self.builder.build_int_z_extend(cmp, i64_ty, "zext").unwrap().into()))
                    }
                    Token::Ne => {
                        let cmp = self
                            .builder
                            .build_float_compare(inkwell::FloatPredicate::UNE, l, r, "fne")
                            .unwrap();
                        Ok(Some(self.builder.build_int_z_extend(cmp, i64_ty, "zext").unwrap().into()))
                    }
                    _ => Err(self.err("E008")),
                }
            }
            HirRvalue::MoneyOp { op, lhs, rhs, unwind_drops } => {
                let l = self.as_int(self.local_val(locals, *lhs)?)?;
                let r = self.as_int(self.local_val(locals, *rhs)?)?;
                let i128_ty = self.context.i128_type();
                let scale128 = i128_ty.const_int(crate::compiler::codegen::MONEY_SCALE, false);
                match op {
                    Token::Add | Token::Sub => {
                        let res = if *op == Token::Add {
                            self.builder.build_int_add(l, r, "money_add").unwrap()
                        } else {
                            self.builder.build_int_sub(l, r, "money_sub").unwrap()
                        };
                        let zero = i64_ty.const_int(0, false);
                        let ovf_bits = if *op == Token::Add {
                            let lx = self.builder.build_xor(l, res, "lxs").unwrap();
                            let rx = self.builder.build_xor(r, res, "rxs").unwrap();
                            self.builder.build_and(lx, rx, "ovf_bits").unwrap()
                        } else {
                            let lr = self.builder.build_xor(l, r, "lxr").unwrap();
                            let ls = self.builder.build_xor(l, res, "lxs").unwrap();
                            self.builder.build_and(lr, ls, "ovf_bits").unwrap()
                        };
                        let ovf = self
                            .builder
                            .build_int_compare(inkwell::IntPredicate::SLT, ovf_bits, zero, "m_ovf")
                            .unwrap();
                        let msg = if *op == Token::Add {
                            "money addition overflow"
                        } else {
                            "money subtraction overflow"
                        };
                        self.emit_panic_if(ovf, msg, unwind_drops, locals, &[]);
                        Ok(Some(res.into()))
                    }
                    Token::Mul | Token::Div => {
                        if *op == Token::Div {
                            let is_zero = self
                                .builder
                                .build_int_compare(
                                    inkwell::IntPredicate::EQ,
                                    r,
                                    i64_ty.const_int(0, false),
                                    "mdiv_zero",
                                )
                                .unwrap();
                            self.emit_panic_if(
                                is_zero,
                                "money division by zero",
                                unwind_drops,
                                locals,
                                &[],
                            );
                        }
                        let l128 = self.builder.build_int_s_extend(l, i128_ty, "ml128").unwrap();
                        let r128 = self.builder.build_int_s_extend(r, i128_ty, "mr128").unwrap();
                        let q128 = if *op == Token::Mul {
                            let prod = self.builder.build_int_mul(l128, r128, "mprod128").unwrap();
                            self.builder
                                .build_int_signed_div(prod, scale128, "mmul128")
                                .unwrap()
                        } else {
                            let scaled = self
                                .builder
                                .build_int_mul(l128, scale128, "mscaled128")
                                .unwrap();
                            self.builder
                                .build_int_signed_div(scaled, r128, "mdiv128")
                                .unwrap()
                        };
                        let min128 = self
                            .builder
                            .build_int_s_extend(
                                i64_ty.const_int(i64::MIN as u64, true),
                                i128_ty,
                                "i64_min128",
                            )
                            .unwrap();
                        let max128 = self
                            .builder
                            .build_int_s_extend(
                                i64_ty.const_int(i64::MAX as u64, true),
                                i128_ty,
                                "i64_max128",
                            )
                            .unwrap();
                        let under = self
                            .builder
                            .build_int_compare(inkwell::IntPredicate::SLT, q128, min128, "munder")
                            .unwrap();
                        let over = self
                            .builder
                            .build_int_compare(inkwell::IntPredicate::SGT, q128, max128, "mover")
                            .unwrap();
                        let ovf = self.builder.build_or(under, over, "movf").unwrap();
                        let msg = if *op == Token::Mul {
                            "money multiplication overflow"
                        } else {
                            "money division overflow"
                        };
                        self.emit_panic_if(ovf, msg, unwind_drops, locals, &[]);
                        Ok(Some(
                            self.builder
                                .build_int_truncate(q128, i64_ty, "money_res")
                                .unwrap()
                                .into(),
                        ))
                    }
                    _ => Err(self.err("E008")),
                }
            }
            HirRvalue::TimeOp { op, lhs, rhs } => {
                let l = self.as_int(self.local_val(locals, *lhs)?)?;
                let r = self.as_int(self.local_val(locals, *rhs)?)?;
                match op {
                    Token::Add => Ok(Some(self.builder.build_int_add(l, r, "time_add").unwrap().into())),
                    Token::Sub => Ok(Some(self.builder.build_int_sub(l, r, "time_sub").unwrap().into())),
                    _ => Err(self.err("E008")),
                }
            }
            HirRvalue::RuntimeCall { op, args } => Ok(Some(self.emit_runtime_call(*op, args, locals)?)),
            HirRvalue::SoaNew { col_types, count, unwind_drops } => {
                let cnt = self.as_int(self.local_val(locals, *count)?)?;
                Ok(Some(self.gen_soa_alloc(cnt, col_types, unwind_drops, locals)?.1.into()))
            }
            HirRvalue::SoaLen { inst } => {
                let ptr_int = self.as_int(self.local_val(locals, *inst)?)?;
                let is_null = self
                    .builder
                    .build_int_compare(
                        inkwell::IntPredicate::EQ,
                        ptr_int,
                        i64_ty.const_int(0, false),
                        "sl_null",
                    )
                    .unwrap();
                let parent = self.builder.get_insert_block().unwrap().get_parent().unwrap();
                let nonnull_bb = self.context.append_basic_block(parent, "sl_nonnull");
                let merge_bb = self.context.append_basic_block(parent, "sl_merge");
                let entry_bb = self.builder.get_insert_block().unwrap();
                self.builder
                    .build_conditional_branch(is_null, merge_bb, nonnull_bb)
                    .unwrap();

                self.builder.position_at_end(nonnull_bb);
                let ptr = self
                    .builder
                    .build_int_to_ptr(
                        ptr_int,
                        self.context.ptr_type(inkwell::AddressSpace::default()),
                        "soa_ptr",
                    )
                    .unwrap();
                let loaded_count = self.builder.build_load(i64_ty, ptr, "count").unwrap();
                let loaded_bb = self.builder.get_insert_block().unwrap();
                self.builder.build_unconditional_branch(merge_bb).unwrap();

                self.builder.position_at_end(merge_bb);
                let phi = self.builder.build_phi(i64_ty, "sl_len").unwrap();
                let zero = i64_ty.const_int(0, false);
                phi.add_incoming(&[(&zero, entry_bb), (&loaded_count, loaded_bb)]);
                Ok(Some(phi.as_basic_value()))
            }
            HirRvalue::SoaGet {
                inst,
                field_idx,
                is_f64,
                index,
                unwind_drops,
            } => {
                let ptr_int = self.as_int(self.local_val(locals, *inst)?)?;
                let idx = self.as_int(self.local_val(locals, *index)?)?;
                let is_null = self
                    .builder
                    .build_int_compare(
                        inkwell::IntPredicate::EQ,
                        ptr_int,
                        i64_ty.const_int(0, false),
                        "g_null",
                    )
                    .unwrap();
                self.emit_panic_if(is_null, "SoA null shape dereference", unwind_drops, locals, &[]);
                let struct_ptr = self
                    .builder
                    .build_int_to_ptr(
                        ptr_int,
                        self.context.ptr_type(inkwell::AddressSpace::default()),
                        "struct_ptr",
                    )
                    .unwrap();
                let count = self.as_int(self.builder.build_load(i64_ty, struct_ptr, "count").unwrap())?;
                let oob = self
                    .builder
                    .build_int_compare(inkwell::IntPredicate::UGE, idx, count, "g_oob")
                    .unwrap();
                self.emit_panic_if(oob, "SoA index out of bounds", unwind_drops, locals, &[]);
                let elem_ty: BasicTypeEnum = if *is_f64 { f64_ty.into() } else { i64_ty.into() };
                let (col_ptr, _) = self.gen_soa_col_ptr(struct_ptr, *field_idx)?;
                Ok(Some(self.gen_soa_elem_load(elem_ty, col_ptr, idx)))
            }
            HirRvalue::SoaSet {
                inst,
                field_idx,
                is_f64,
                is_ptr,
                index,
                val,
                unwind_drops,
            } => {
                let ptr_int = self.as_int(self.local_val(locals, *inst)?)?;
                let idx = self.as_int(self.local_val(locals, *index)?)?;
                let v = self.local_val(locals, *val)?;
                let is_null = self
                    .builder
                    .build_int_compare(
                        inkwell::IntPredicate::EQ,
                        ptr_int,
                        i64_ty.const_int(0, false),
                        "s_null",
                    )
                    .unwrap();
                self.emit_panic_if(is_null, "SoA null shape dereference", unwind_drops, locals, &[]);
                let struct_ptr = self
                    .builder
                    .build_int_to_ptr(
                        ptr_int,
                        self.context.ptr_type(inkwell::AddressSpace::default()),
                        "struct_ptr",
                    )
                    .unwrap();
                let count = self.as_int(self.builder.build_load(i64_ty, struct_ptr, "count").unwrap())?;
                let oob = self
                    .builder
                    .build_int_compare(inkwell::IntPredicate::UGE, idx, count, "s_oob")
                    .unwrap();
                self.emit_panic_if(oob, "SoA index out of bounds", unwind_drops, locals, &[]);
                let elem_ty: BasicTypeEnum = if *is_f64 { f64_ty.into() } else { i64_ty.into() };
                let (col_ptr, _) = self.gen_soa_col_ptr(struct_ptr, *field_idx)?;
                if *is_ptr {
                    let old = self.gen_soa_elem_load(i64_ty.into(), col_ptr, idx);
                    self.gen_soa_elem_store(elem_ty, col_ptr, idx, v);
                    self.emit_drop(old);
                } else {
                    self.gen_soa_elem_store(elem_ty, col_ptr, idx, v);
                }
                Ok(Some(v))
            }
            HirRvalue::SoaAppend { inst, unwind_drops } => {
                let ptr_int = self.as_int(self.local_val(locals, *inst)?)?;
                let is_null = self
                    .builder
                    .build_int_compare(
                        inkwell::IntPredicate::EQ,
                        ptr_int,
                        i64_ty.const_int(0, false),
                        "a_null",
                    )
                    .unwrap();
                self.emit_panic_if(is_null, "SoA null shape dereference", unwind_drops, locals, &[]);
                let ptr_ty = self.context.ptr_type(inkwell::AddressSpace::default());
                let struct_ptr = self
                    .builder
                    .build_int_to_ptr(ptr_int, ptr_ty, "struct_ptr")
                    .unwrap();
                let append_fn = self.get_or_add_external_fn(
                    "llm_soa_append",
                    i64_ty.fn_type(&[ptr_ty.into()], false),
                );
                let call = self
                    .builder
                    .build_call(append_fn, &[struct_ptr.into()], "append_idx")
                    .unwrap();
                let res = self.as_int(self.get_call_res(call)?)?;
                let failed = self
                    .builder
                    .build_int_compare(
                        inkwell::IntPredicate::SLT,
                        res,
                        i64_ty.const_int(0, false),
                        "a_fail",
                    )
                    .unwrap();
                self.emit_panic_if(
                    failed,
                    "SoA append failed (invalid shape or out of memory)",
                    unwind_drops,
                    locals,
                    &[],
                );
                Ok(Some(res.into()))
            }
            HirRvalue::SoaMap {
                inst,
                col_types,
                field_idx,
                func_name,
                unwind_drops,
            } => Ok(Some(self.emit_soa_map(
                *inst,
                col_types,
                *field_idx,
                func_name.as_deref(),
                unwind_drops,
                locals,
            )?)),
            HirRvalue::SoaFilter {
                inst,
                col_types,
                pred_name,
                unwind_drops,
            } => Ok(Some(self.emit_soa_filter(
                *inst,
                col_types,
                pred_name.as_deref(),
                unwind_drops,
                locals,
            )?)),
            HirRvalue::Call {
                callee,
                args,
                is_ffi,
                unwind_drops,
            } => {
                // Inline `I bytes at` (#77): LlmBytes layout is `[len: i64][data: u8[]]`.
                // Statically typed `bytes` operand becomes a bounds check + single byte load.
                if *is_ffi && callee == "bytes_at" && args.len() == 2 {
                    let b_val = self.as_int(self.local_val(locals, args[0])?)?;
                    let idx_val = self.as_int(self.local_val(locals, args[1])?)?;
                    let zero = i64_ty.const_int(0, false);
                    let neg_one = i64_ty.const_int((-1i64) as u64, true);
                    let parent_func = self.builder.get_insert_block().unwrap().get_parent().unwrap();
                    let check_bb = self.context.append_basic_block(parent_func, "bytes_at_check");
                    let load_bb = self.context.append_basic_block(parent_func, "bytes_at_load");
                    let oob_bb = self.context.append_basic_block(parent_func, "bytes_at_oob");
                    let done_bb = self.context.append_basic_block(parent_func, "bytes_at_done");

                    let non_null = self
                        .builder
                        .build_int_compare(inkwell::IntPredicate::NE, b_val, zero, "b_nn")
                        .unwrap();
                    let non_neg = self
                        .builder
                        .build_int_compare(inkwell::IntPredicate::SGE, idx_val, zero, "idx_ge0")
                        .unwrap();
                    let pre_ok = self.builder.build_and(non_null, non_neg, "pre_ok").unwrap();
                    self.builder
                        .build_conditional_branch(pre_ok, check_bb, oob_bb)
                        .unwrap();

                    self.builder.position_at_end(check_bb);
                    let ptr_ty = self.context.ptr_type(inkwell::AddressSpace::default());
                    let b_ptr = self
                        .builder
                        .build_int_to_ptr(b_val, ptr_ty, "b_ptr")
                        .unwrap();
                    let len_val = self
                        .builder
                        .build_load(i64_ty, b_ptr, "b_len")
                        .unwrap()
                        .into_int_value();
                    let in_bounds = self
                        .builder
                        .build_int_compare(inkwell::IntPredicate::ULT, idx_val, len_val, "in_b")
                        .unwrap();
                    self.builder
                        .build_conditional_branch(in_bounds, load_bb, oob_bb)
                        .unwrap();

                    self.builder.position_at_end(load_bb);
                    let data_off = self
                        .builder
                        .build_int_add(idx_val, i64_ty.const_int(8, false), "data_off")
                        .unwrap();
                    let byte_ptr = self.build_gep_elem(
                        self.context.i8_type().into(),
                        b_ptr,
                        data_off,
                        "byte_ptr",
                    );
                    let byte_u8 = self
                        .builder
                        .build_load(self.context.i8_type(), byte_ptr, "byte_u8")
                        .unwrap()
                        .into_int_value();
                    let byte_i64 = self
                        .builder
                        .build_int_z_extend(byte_u8, i64_ty, "byte_i64")
                        .unwrap();
                    self.builder.build_unconditional_branch(done_bb).unwrap();

                    self.builder.position_at_end(oob_bb);
                    self.builder.build_unconditional_branch(done_bb).unwrap();

                    self.builder.position_at_end(done_bb);
                    let phi = self.builder.build_phi(i64_ty, "bytes_at_res").unwrap();
                    phi.add_incoming(&[(&byte_i64, load_bb), (&neg_one, oob_bb)]);
                    return Ok(Some(phi.as_basic_value()));
                }

                let function = if let Some(f) = self.module.get_function(callee) {
                    f
                } else {
                    let fn_type = self.llvm_fn_type(callee, callee, args.len());
                    self.module.add_function(callee, fn_type, None)
                };
                let mut arg_vals: Vec<BasicValueEnum<'ctx>> = Vec::with_capacity(args.len());
                for id in args {
                    arg_vals.push(self.local_val(locals, *id)?);
                }
                let call = if *is_ffi {
                    let meta: Vec<inkwell::values::BasicMetadataValueEnum<'ctx>> =
                        arg_vals.iter().map(|a| (*a).into()).collect();
                    let c = self.builder.build_call(function, &meta, "calltmp").unwrap();
                    c.set_tail_call(true);
                    c
                } else {
                    self.build_unwinding_call(
                        function,
                        &arg_vals,
                        "calltmp",
                        unwind_drops,
                        locals,
                        &[],
                    )
                };
                Ok(Some(self.get_call_res(call)?))
            }
            HirRvalue::If {
                cond,
                then_block,
                else_block,
            } => {
                let cond_val = self.as_int(self.local_val(locals, *cond)?)?;
                let cond_bool = self
                    .builder
                    .build_int_compare(
                        inkwell::IntPredicate::NE,
                        cond_val,
                        i64_ty.const_int(0, false),
                        "ifcond",
                    )
                    .unwrap();
                let parent_func = self.builder.get_insert_block().unwrap().get_parent().unwrap();
                let true_bb = self.context.append_basic_block(parent_func, "then");
                let false_bb = self.context.append_basic_block(parent_func, "else");
                let merge_bb = self.context.append_basic_block(parent_func, "ifcont");
                self.builder
                    .build_conditional_branch(cond_bool, true_bb, false_bb)
                    .unwrap();

                let mut incomings = Vec::with_capacity(2);
                self.builder.position_at_end(true_bb);
                if let Some(true_val) = self.emit_hir_block(then_block, locals)? {
                    self.builder.build_unconditional_branch(merge_bb).unwrap();
                    let final_bb = self.builder.get_insert_block().unwrap();
                    incomings.push((true_val, final_bb, then_block.result_ty == HirType::Never));
                }

                self.builder.position_at_end(false_bb);
                if let Some(false_val) = self.emit_hir_block(else_block, locals)? {
                    self.builder.build_unconditional_branch(merge_bb).unwrap();
                    let final_bb = self.builder.get_insert_block().unwrap();
                    incomings.push((false_val, final_bb, else_block.result_ty == HirType::Never));
                }

                self.merge_branch_values(incomings, merge_bb, "iftmp")
            }
            HirRvalue::Match {
                scrutinee,
                scrut_ty,
                drop_scrutinee,
                arms,
                default_block,
            } => {
                let scrut_val = self.local_val(locals, *scrutinee)?;
                let parent_func = self.builder.get_insert_block().unwrap().get_parent().unwrap();
                let merge_bb = self.context.append_basic_block(parent_func, "match_cont");
                let mut reachable_arms = Vec::with_capacity(arms.len());
                let mut default_reachable = true;

                for (arm_idx, arm) in arms.iter().enumerate() {
                    if !self.emit_hir_stmts(&arm.pat_stmts, locals)? {
                        default_reachable = false;
                        break;
                    }
                    let pat_val = self.local_val(locals, arm.pat_val)?;
                    let cond_bool = if arm.pat_is_null {
                        let s_int = self.as_int(scrut_val)?;
                        self.builder
                            .build_int_compare(
                                inkwell::IntPredicate::EQ,
                                s_int,
                                i64_ty.const_int(0, false),
                                "match_null",
                            )
                            .unwrap()
                    } else if matches!(scrut_ty, HirType::Str | HirType::Json | HirType::DynRef) {
                        let eq_fn = self.get_or_add_external_fn(
                            "llm_str_eq",
                            i64_ty.fn_type(&[i64_ty.into(), i64_ty.into()], false),
                        );
                        let s_int = self.as_int(scrut_val)?;
                        let p_int = self.as_int(pat_val)?;
                        let call = self
                            .builder
                            .build_call(eq_fn, &[s_int.into(), p_int.into()], "str_eq")
                            .unwrap();
                        let res = self.as_int(self.get_call_res(call)?)?;
                        self.builder
                            .build_int_compare(
                                inkwell::IntPredicate::NE,
                                res,
                                i64_ty.const_int(0, false),
                                "str_eq_b",
                            )
                            .unwrap()
                    } else if *scrut_ty == HirType::Bytes {
                        let eq_fn = self.get_or_add_external_fn(
                            "llm_bytes_eq",
                            i64_ty.fn_type(&[i64_ty.into(), i64_ty.into()], false),
                        );
                        let s_int = self.as_int(scrut_val)?;
                        let p_int = self.as_int(pat_val)?;
                        let call = self
                            .builder
                            .build_call(eq_fn, &[s_int.into(), p_int.into()], "bytes_eq")
                            .unwrap();
                        let res = self.as_int(self.get_call_res(call)?)?;
                        self.builder
                            .build_int_compare(
                                inkwell::IntPredicate::NE,
                                res,
                                i64_ty.const_int(0, false),
                                "bytes_eq_b",
                            )
                            .unwrap()
                    } else if scrut_ty.is_f64() || pat_val.is_float_value() {
                        let sf = if scrut_val.is_float_value() {
                            scrut_val.into_float_value()
                        } else {
                            self.builder
                                .build_signed_int_to_float(self.as_int(scrut_val)?, f64_ty, "sf")
                                .unwrap()
                        };
                        let pf = if pat_val.is_float_value() {
                            pat_val.into_float_value()
                        } else {
                            self.builder
                                .build_signed_int_to_float(self.as_int(pat_val)?, f64_ty, "pf")
                                .unwrap()
                        };
                        self.builder
                            .build_float_compare(inkwell::FloatPredicate::OEQ, sf, pf, "feq")
                            .unwrap()
                    } else {
                        let s_int = self.as_int(scrut_val)?;
                        let p_int = self.as_int(pat_val)?;
                        self.builder
                            .build_int_compare(inkwell::IntPredicate::EQ, s_int, p_int, "match_eq")
                            .unwrap()
                    };
                    if let Some(drop_id) = arm.pat_drop {
                        if let Some(pv) = locals[drop_id.0 as usize] {
                            self.emit_drop(pv);
                        }
                    }
                    let arm_bb = self
                        .context
                        .append_basic_block(parent_func, &format!("match_arm_{}", arm_idx));
                    let next_bb = self
                        .context
                        .append_basic_block(parent_func, &format!("match_next_{}", arm_idx));
                    self.builder
                        .build_conditional_branch(cond_bool, arm_bb, next_bb)
                        .unwrap();
                    reachable_arms.push((arm_bb, &arm.body));
                    self.builder.position_at_end(next_bb);
                }

                let mut incomings = Vec::with_capacity(reachable_arms.len() + 1);
                if default_reachable {
                    if *drop_scrutinee {
                        self.emit_drop(scrut_val);
                    }
                    if let Some(def_val) = self.emit_hir_block(default_block, locals)? {
                        self.builder.build_unconditional_branch(merge_bb).unwrap();
                        let final_bb = self.builder.get_insert_block().unwrap();
                        incomings.push((
                            def_val,
                            final_bb,
                            default_block.result_ty == HirType::Never,
                        ));
                    }
                }

                for (arm_bb, body) in reachable_arms {
                    self.builder.position_at_end(arm_bb);
                    if *drop_scrutinee {
                        self.emit_drop(scrut_val);
                    }
                    if let Some(arm_val) = self.emit_hir_block(body, locals)? {
                        self.builder.build_unconditional_branch(merge_bb).unwrap();
                        let final_bb = self.builder.get_insert_block().unwrap();
                        incomings.push((arm_val, final_bb, body.result_ty == HirType::Never));
                    }
                }

                self.merge_branch_values(incomings, merge_bb, "matchtmp")
            }
            HirRvalue::Panic { msg, unwind_drops } => {
                let msg_val = self.local_val(locals, *msg)?;
                let panic_fn = self.get_or_add_external_fn(
                    "llm_panic",
                    self.context.void_type().fn_type(&[i64_ty.into()], false),
                );
                self.build_unwinding_call(panic_fn, &[msg_val], "", unwind_drops, locals, &[]);
                Ok(Some(i64_ty.const_int(0, false).into()))
            }
            HirRvalue::Trap {
                captures,
                try_num_locals,
                try_block,
                fallback_num_locals,
                fallback_block,
                result_is_f64,
                unwind_drops,
            } => {
                let trap_id = self.next_synth_id();
                let try_fn = self.emit_hir_sub_fn(
                    &format!("trap_try_{}", trap_id),
                    captures,
                    *try_num_locals,
                    try_block,
                    *result_is_f64,
                )?;
                let fallback_fn = self.emit_hir_sub_fn(
                    &format!("trap_fallback_{}", trap_id),
                    captures,
                    *fallback_num_locals,
                    fallback_block,
                    *result_is_f64,
                )?;
                let env_int = self.emit_capture_env(captures, locals)?;
                let try_fn_type = i64_ty.fn_type(
                    &[i64_ty.into(), i64_ty.into(), i64_ty.into(), i64_ty.into()],
                    false,
                );
                let try_func = self.get_or_add_external_fn("llm_try", try_fn_type);
                let try_fn_int = self
                    .builder
                    .build_ptr_to_int(
                        try_fn.as_global_value().as_pointer_value(),
                        i64_ty,
                        "try_ptr",
                    )
                    .unwrap();
                let fb_fn_int = self
                    .builder
                    .build_ptr_to_int(
                        fallback_fn.as_global_value().as_pointer_value(),
                        i64_ty,
                        "fallback_ptr",
                    )
                    .unwrap();
                let call = self.build_unwinding_call(
                    try_func,
                    &[
                        try_fn_int.into(),
                        env_int.into(),
                        fb_fn_int.into(),
                        env_int.into(),
                    ],
                    "try_res",
                    unwind_drops,
                    locals,
                    &[],
                );
                let raw = self.get_call_res(call)?;
                if *result_is_f64 {
                    Ok(Some(self.builder.build_bit_cast(raw, f64_ty, "try_f64").unwrap()))
                } else {
                    Ok(Some(raw))
                }
            }
            HirRvalue::ParScope {
                limit,
                max_fork_depth,
                captures,
                tasks,
                result_locals,
                unwind_drops,
            } => self.emit_par_scope(
                *limit,
                *max_fork_depth,
                captures,
                tasks,
                result_locals,
                unwind_drops,
                locals,
            ),
            HirRvalue::FanScope {
                limit,
                count,
                init,
                max_fork_depth,
                captures,
                task_num_locals,
                task_body,
                val_is_f64,
                val_is_ref,
                reduce_num_locals,
                reduce_body,
                acc_is_f64,
                acc_is_ref,
                unwind_drops,
            } => self.emit_fan_scope(
                *limit,
                *count,
                *init,
                *max_fork_depth,
                captures,
                *task_num_locals,
                task_body,
                *val_is_f64,
                *val_is_ref,
                *reduce_num_locals,
                reduce_body,
                *acc_is_f64,
                *acc_is_ref,
                unwind_drops,
                locals,
            ),
            HirRvalue::ParMap {
                limit,
                max_fork_depth,
                inst,
                col_types,
                field_idx,
                func_name,
                unwind_drops,
            } => self.emit_par_map(
                *limit,
                *max_fork_depth,
                *inst,
                col_types,
                *field_idx,
                func_name,
                unwind_drops,
                locals,
            ),
            HirRvalue::ChanNew {
                cap,
                elem_is_ref,
                unwind_drops,
            } => {
                let cap_val = self.as_int(self.local_val(locals, *cap)?)?;
                let is_ref = i32_ty.const_int(u64::from(*elem_is_ref), false);
                let fn_ty = i64_ty.fn_type(&[i64_ty.into(), i32_ty.into()], false);
                let f = self.get_or_add_external_fn("llm_chan_new", fn_ty);
                let call = self.build_unwinding_call(
                    f,
                    &[cap_val.into(), is_ref.into()],
                    "chan_new",
                    unwind_drops,
                    locals,
                    &[],
                );
                Ok(Some(self.get_call_res(call)?))
            }
            HirRvalue::ChanSend {
                ch,
                val,
                val_is_f64,
                timeout_ms,
            } => {
                let ch_val = self.as_int(self.local_val(locals, *ch)?)?;
                let v = self.local_val(locals, *val)?;
                let val_i64 = if *val_is_f64 && v.is_float_value() {
                    self.builder.build_bit_cast(v, i64_ty, "send_f2i").unwrap()
                } else {
                    self.as_int(v)?.into()
                };
                let ms_val = match timeout_ms {
                    Some(id) => self.as_int(self.local_val(locals, *id)?)?,
                    None => i64_ty.const_int((-1i64) as u64, true),
                };
                let fn_ty = i64_ty.fn_type(&[i64_ty.into(), i64_ty.into(), i64_ty.into()], false);
                let f = self.get_or_add_external_fn("llm_chan_send", fn_ty);
                let call = self
                    .builder
                    .build_call(f, &[ch_val.into(), val_i64.into(), ms_val.into()], "csend")
                    .unwrap();
                Ok(Some(self.get_call_res(call)?))
            }
            HirRvalue::ChanRecv {
                ch,
                result_is_f64,
                timeout_ms,
            } => {
                let ch_val = self.as_int(self.local_val(locals, *ch)?)?;
                let ms_val = match timeout_ms {
                    Some(id) => self.as_int(self.local_val(locals, *id)?)?,
                    None => i64_ty.const_int((-1i64) as u64, true),
                };
                let fn_ty = i64_ty.fn_type(&[i64_ty.into(), i64_ty.into()], false);
                let f = self.get_or_add_external_fn("llm_chan_recv", fn_ty);
                let call = self
                    .builder
                    .build_call(f, &[ch_val.into(), ms_val.into()], "crecv")
                    .unwrap();
                let raw = self.get_call_res(call)?;
                if *result_is_f64 {
                    Ok(Some(self.builder.build_bit_cast(raw, f64_ty, "recv_f64").unwrap()))
                } else {
                    Ok(Some(raw))
                }
            }
        }
    }

    fn emit_runtime_call(
        &self,
        op: RuntimeOp,
        args: &[LocalId],
        locals: &[Option<BasicValueEnum<'ctx>>],
    ) -> Result<BasicValueEnum<'ctx>, CompileError> {
        let i64_ty = self.context.i64_type();
        let f64_ty = self.context.f64_type();

        let (fn_name, call_args, param_tys): (&str, Vec<BasicValueEnum<'ctx>>, Vec<BasicMetadataTypeEnum<'ctx>>) = match op {
            RuntimeOp::FloatToStr => {
                let v = self.local_val(locals, args[0])?;
                ("llm_ftoa", vec![v], vec![f64_ty.into()])
            }
            RuntimeOp::AsyncHttp => {
                let mut vs = Vec::with_capacity(4);
                vs.push(i64_ty.const_int(1, false).into());
                for &id in args {
                    vs.push(self.as_int(self.local_val(locals, id)?)?.into());
                }
                ("llm_emit_async", vs, vec![i64_ty.into(); 4])
            }
            RuntimeOp::OtelEmit => {
                let mut vs = Vec::with_capacity(args.len());
                for &id in args {
                    vs.push(self.as_int(self.local_val(locals, id)?)?.into());
                }
                ("llm_emit_async", vs, vec![i64_ty.into(); 4])
            }
            other => {
                let (name, n): (&str, usize) = match other {
                    RuntimeOp::StrLen => ("llm_len", 1),
                    RuntimeOp::StrCat => ("llm_cat", 2),
                    RuntimeOp::StrSub => ("llm_sub", 3),
                    RuntimeOp::StrLoc => ("llm_loc", 2),
                    RuntimeOp::StrReg => ("llm_reg", 2),
                    RuntimeOp::StrEq => ("llm_str_eq", 2),
                    RuntimeOp::BytesEq => ("llm_bytes_eq", 2),
                    RuntimeOp::StrSplit => ("llm_split", 3),
                    RuntimeOp::IntToStr => ("llm_itoa", 1),
                    RuntimeOp::MoneyToStr => ("llm_money_format", 1),
                    RuntimeOp::IoRead => ("llm_read", 1),
                    RuntimeOp::IoWrite => ("llm_write", 2),
                    RuntimeOp::FileOpen => ("llm_file_open", 2),
                    RuntimeOp::EnvGet => ("llm_getenv", 1),
                    RuntimeOp::TimeNow => ("llm_tai_now", 0),
                    RuntimeOp::TimeNano => ("llm_tai_nano", 0),
                    RuntimeOp::TimeGet => ("llm_tai_get", 2),
                    RuntimeOp::TimeSet => ("llm_tai_set", 6),
                    RuntimeOp::TimeZone => ("llm_timezone", 0),
                    RuntimeOp::HttpClient => ("llm_http_client", 3),
                    RuntimeOp::HttpServer => ("llm_http_server", 2),
                    RuntimeOp::HttpHeader => ("llm_http_get_header", 2),
                    RuntimeOp::JsonPack => ("llm_pack", 2),
                    RuntimeOp::JsonPackRow => ("llm_pack_row", 3),
                    RuntimeOp::JsonPackRows => ("llm_pack_rows", 2),
                    RuntimeOp::JsonUnpack => ("llm_unpack", 2),
                    RuntimeOp::ShapeJoin => ("llm_shape_join", 5),
                    RuntimeOp::ChanClose => ("llm_chan_close", 1),
                    RuntimeOp::ChanLen => ("llm_chan_len", 1),
                    RuntimeOp::FloatToStr | RuntimeOp::AsyncHttp | RuntimeOp::OtelEmit => unreachable!(),
                };
                let mut vs = Vec::with_capacity(args.len());
                for &id in args {
                    vs.push(self.as_int(self.local_val(locals, id)?)?.into());
                }
                (name, vs, vec![i64_ty.into(); n])
            }
        };

        let fn_ty = i64_ty.fn_type(&param_tys, false);
        let func = self.get_or_add_external_fn(fn_name, fn_ty);
        let meta: Vec<inkwell::values::BasicMetadataValueEnum<'ctx>> =
            call_args.into_iter().map(Into::into).collect();
        let call = self.builder.build_call(func, &meta, "rt").unwrap();
        self.get_call_res(call)
    }
}
