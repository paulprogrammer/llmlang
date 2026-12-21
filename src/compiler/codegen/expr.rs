use crate::compiler::codegen::CodeGen;
use crate::compiler::error::CompileError;
use crate::compiler::hir::{HirBlock, HirRvalue, HirStmt, HirType, LocalId, RuntimeOp};
use crate::compiler::lexer::Token;
use inkwell::types::{BasicMetadataTypeEnum, BasicTypeEnum};
use inkwell::values::BasicValueEnum;

impl<'ctx> CodeGen<'ctx> {
    pub fn emit_hir_block(
        &self,
        block: &HirBlock,
        locals: &mut [Option<BasicValueEnum<'ctx>>],
    ) -> Result<BasicValueEnum<'ctx>, CompileError> {
        for stmt in &block.stmts {
            match stmt {
                HirStmt::Let { id, ty: _, rvalue, line } => {
                    self.current_line.set(*line);
                    let val = self.emit_hir_rvalue(rvalue, locals)?;
                    locals[id.0 as usize] = Some(val);
                }
                HirStmt::Drop { local } => {
                    if let Some(val) = locals[local.0 as usize] {
                        self.emit_drop(val);
                    }
                }
            }
        }
        locals[block.result.0 as usize]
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

    fn emit_hir_rvalue(
        &self,
        rvalue: &HirRvalue,
        locals: &mut [Option<BasicValueEnum<'ctx>>],
    ) -> Result<BasicValueEnum<'ctx>, CompileError> {
        let i64_ty = self.context.i64_type();
        let f64_ty = self.context.f64_type();
        match rvalue {
            HirRvalue::IntConst(i) => Ok(i64_ty.const_int(*i as u64, false).into()),
            HirRvalue::FloatConst(f) => Ok(f64_ty.const_float(*f).into()),
            HirRvalue::StrConst(s) => Ok(self.gen_string_constant(s)),
            HirRvalue::FnRef(callee) => {
                let func = self
                    .module
                    .get_function(callee)
                    .ok_or_else(|| self.err(&format!("E013: Unknown identifier {}", callee)))?;
                Ok(self
                    .builder
                    .build_ptr_to_int(func.as_global_value().as_pointer_value(), i64_ty, "fn_ptr")
                    .unwrap()
                    .into())
            }
            HirRvalue::Use(id) => self.local_val(locals, *id),
            HirRvalue::Dup(id) => {
                let v = self.local_val(locals, *id)?;
                let fn_ty = i64_ty.fn_type(&[i64_ty.into()], false);
                let dup_fn = self.get_or_add_external_fn("llm_dup", fn_ty);
                let call = self.builder.build_call(dup_fn, &[v.into()], "dup").unwrap();
                self.get_call_res(call)
            }
            HirRvalue::IntToFloat(id) => {
                let iv = self.as_int(self.local_val(locals, *id)?)?;
                Ok(self
                    .builder
                    .build_signed_int_to_float(iv, f64_ty, "to_f64")
                    .unwrap()
                    .into())
            }
            HirRvalue::ToInt(id) => Ok(self.as_int(self.local_val(locals, *id)?)?.into()),
            HirRvalue::IntBinOp { op, lhs, rhs } => {
                let l = self.as_int(self.local_val(locals, *lhs)?)?;
                let r = self.as_int(self.local_val(locals, *rhs)?)?;
                match op {
                    Token::Add => Ok(self.builder.build_int_add(l, r, "add").unwrap().into()),
                    Token::Sub => Ok(self.builder.build_int_sub(l, r, "sub").unwrap().into()),
                    Token::Mul => Ok(self.builder.build_int_mul(l, r, "mul").unwrap().into()),
                    Token::Div => Ok(self.builder.build_int_signed_div(l, r, "div").unwrap().into()),
                    Token::Eq => {
                        let cmp = self
                            .builder
                            .build_int_compare(inkwell::IntPredicate::EQ, l, r, "eq")
                            .unwrap();
                        Ok(self.builder.build_int_z_extend(cmp, i64_ty, "zext").unwrap().into())
                    }
                    Token::Lt => {
                        let cmp = self
                            .builder
                            .build_int_compare(inkwell::IntPredicate::SLT, l, r, "lt")
                            .unwrap();
                        Ok(self.builder.build_int_z_extend(cmp, i64_ty, "zext").unwrap().into())
                    }
                    Token::Gt => {
                        let cmp = self
                            .builder
                            .build_int_compare(inkwell::IntPredicate::SGT, l, r, "gt")
                            .unwrap();
                        Ok(self.builder.build_int_z_extend(cmp, i64_ty, "zext").unwrap().into())
                    }
                    Token::BitAnd => Ok(self.builder.build_and(l, r, "and").unwrap().into()),
                    Token::BitOr => Ok(self.builder.build_or(l, r, "or").unwrap().into()),
                    Token::BitXor => Ok(self.builder.build_xor(l, r, "xor").unwrap().into()),
                    _ => Err(self.err("E008")),
                }
            }
            HirRvalue::FloatBinOp { op, lhs, rhs } => {
                let l = self.local_val(locals, *lhs)?.into_float_value();
                let r = self.local_val(locals, *rhs)?.into_float_value();
                match op {
                    Token::Add => Ok(self.builder.build_float_add(l, r, "fadd").unwrap().into()),
                    Token::Sub => Ok(self.builder.build_float_sub(l, r, "fsub").unwrap().into()),
                    Token::Mul => Ok(self.builder.build_float_mul(l, r, "fmul").unwrap().into()),
                    Token::Div => Ok(self.builder.build_float_div(l, r, "fdiv").unwrap().into()),
                    Token::Eq => {
                        let cmp = self
                            .builder
                            .build_float_compare(inkwell::FloatPredicate::OEQ, l, r, "feq")
                            .unwrap();
                        Ok(self.builder.build_int_z_extend(cmp, i64_ty, "zext").unwrap().into())
                    }
                    Token::Lt => {
                        let cmp = self
                            .builder
                            .build_float_compare(inkwell::FloatPredicate::OLT, l, r, "flt")
                            .unwrap();
                        Ok(self.builder.build_int_z_extend(cmp, i64_ty, "zext").unwrap().into())
                    }
                    Token::Gt => {
                        let cmp = self
                            .builder
                            .build_float_compare(inkwell::FloatPredicate::OGT, l, r, "fgt")
                            .unwrap();
                        Ok(self.builder.build_int_z_extend(cmp, i64_ty, "zext").unwrap().into())
                    }
                    _ => Err(self.err("E008")),
                }
            }
            HirRvalue::MoneyOp { op, lhs, rhs } => {
                let l = self.as_int(self.local_val(locals, *lhs)?)?;
                let r = self.as_int(self.local_val(locals, *rhs)?)?;
                let scale = i64_ty.const_int(crate::compiler::codegen::MONEY_SCALE, false);
                match op {
                    Token::Add => Ok(self.builder.build_int_add(l, r, "money_add").unwrap().into()),
                    Token::Sub => Ok(self.builder.build_int_sub(l, r, "money_sub").unwrap().into()),
                    Token::Mul => {
                        let mul = self.builder.build_int_mul(l, r, "mul_raw").unwrap();
                        Ok(self
                            .builder
                            .build_int_signed_div(mul, scale, "money_mul")
                            .unwrap()
                            .into())
                    }
                    Token::Div => {
                        let scaled = self.builder.build_int_mul(l, scale, "lhs_scaled").unwrap();
                        Ok(self
                            .builder
                            .build_int_signed_div(scaled, r, "money_div")
                            .unwrap()
                            .into())
                    }
                    _ => Err(self.err("E008")),
                }
            }
            HirRvalue::TimeOp { op, lhs, rhs } => {
                let l = self.as_int(self.local_val(locals, *lhs)?)?;
                let r = self.as_int(self.local_val(locals, *rhs)?)?;
                match op {
                    Token::Add => Ok(self.builder.build_int_add(l, r, "time_add").unwrap().into()),
                    Token::Sub => Ok(self.builder.build_int_sub(l, r, "time_sub").unwrap().into()),
                    _ => Err(self.err("E008")),
                }
            }
            HirRvalue::RuntimeCall { op, args } => self.emit_runtime_call(*op, args, locals),
            HirRvalue::SoaNew { col_types, count } => {
                let cnt = self.as_int(self.local_val(locals, *count)?)?;
                Ok(self.gen_soa_alloc(cnt, col_types)?.1.into())
            }
            HirRvalue::SoaLen { inst } => {
                let ptr_int = self.as_int(self.local_val(locals, *inst)?)?;
                let ptr = self
                    .builder
                    .build_int_to_ptr(
                        ptr_int,
                        self.context.ptr_type(inkwell::AddressSpace::default()),
                        "soa_ptr",
                    )
                    .unwrap();
                Ok(self.builder.build_load(i64_ty, ptr, "count").unwrap())
            }
            HirRvalue::SoaGet {
                inst,
                field_idx,
                is_f64,
                index,
            } => {
                let ptr_int = self.as_int(self.local_val(locals, *inst)?)?;
                let struct_ptr = self
                    .builder
                    .build_int_to_ptr(
                        ptr_int,
                        self.context.ptr_type(inkwell::AddressSpace::default()),
                        "struct_ptr",
                    )
                    .unwrap();
                let idx = self.as_int(self.local_val(locals, *index)?)?;
                let elem_ty: BasicTypeEnum = if *is_f64 { f64_ty.into() } else { i64_ty.into() };
                let (col_ptr, _) = self.gen_soa_col_ptr(struct_ptr, *field_idx)?;
                Ok(self.gen_soa_elem_load(elem_ty, col_ptr, idx))
            }
            HirRvalue::SoaSet {
                inst,
                field_idx,
                is_f64,
                is_ptr,
                index,
                val,
            } => {
                let ptr_int = self.as_int(self.local_val(locals, *inst)?)?;
                let struct_ptr = self
                    .builder
                    .build_int_to_ptr(
                        ptr_int,
                        self.context.ptr_type(inkwell::AddressSpace::default()),
                        "struct_ptr",
                    )
                    .unwrap();
                let idx = self.as_int(self.local_val(locals, *index)?)?;
                let v = self.local_val(locals, *val)?;
                let elem_ty: BasicTypeEnum = if *is_f64 { f64_ty.into() } else { i64_ty.into() };
                let (col_ptr, _) = self.gen_soa_col_ptr(struct_ptr, *field_idx)?;
                if *is_ptr {
                    let old = self.gen_soa_elem_load(i64_ty.into(), col_ptr, idx);
                    self.gen_soa_elem_store(elem_ty, col_ptr, idx, v);
                    self.emit_drop(old);
                } else {
                    self.gen_soa_elem_store(elem_ty, col_ptr, idx, v);
                }
                Ok(v)
            }
            HirRvalue::SoaMap {
                inst,
                col_types,
                field_idx,
                func_name,
                unwind_drops,
            } => self.emit_soa_map(
                *inst,
                col_types,
                *field_idx,
                func_name.as_deref(),
                unwind_drops,
                locals,
            ),
            HirRvalue::SoaFilter {
                inst,
                col_types,
                pred_name,
                unwind_drops,
            } => self.emit_soa_filter(
                *inst,
                col_types,
                pred_name.as_deref(),
                unwind_drops,
                locals,
            ),
            HirRvalue::Call {
                callee,
                args,
                is_ffi,
                unwind_drops,
            } => {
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
                self.get_call_res(call)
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

                self.builder.position_at_end(true_bb);
                let mut true_val = self.emit_hir_block(then_block, locals)?;
                self.builder.build_unconditional_branch(merge_bb).unwrap();
                let true_bb_final = self.builder.get_insert_block().unwrap();

                self.builder.position_at_end(false_bb);
                let mut false_val = self.emit_hir_block(else_block, locals)?;
                self.builder.build_unconditional_branch(merge_bb).unwrap();
                let false_bb_final = self.builder.get_insert_block().unwrap();

                self.builder.position_at_end(merge_bb);
                if then_block.result_ty == HirType::Never && false_val.is_float_value() {
                    true_val = f64_ty.const_float(0.0).into();
                } else if else_block.result_ty == HirType::Never && true_val.is_float_value() {
                    false_val = f64_ty.const_float(0.0).into();
                }
                if true_val.get_type() != false_val.get_type() {
                    if true_val.is_pointer_value() {
                        let term = true_bb_final.get_terminator().unwrap();
                        self.builder.position_before(&term);
                        true_val = self.as_int(true_val)?.into();
                        self.builder.position_at_end(merge_bb);
                    }
                    if false_val.is_pointer_value() {
                        let term = false_bb_final.get_terminator().unwrap();
                        self.builder.position_before(&term);
                        false_val = self.as_int(false_val)?.into();
                        self.builder.position_at_end(merge_bb);
                    }
                }
                let phi = self.builder.build_phi(true_val.get_type(), "iftmp").unwrap();
                phi.add_incoming(&[(&true_val, true_bb_final), (&false_val, false_bb_final)]);
                Ok(phi.as_basic_value())
            }
            HirRvalue::Panic { msg, unwind_drops } => {
                let msg_val = self.local_val(locals, *msg)?;
                let panic_fn = self.get_or_add_external_fn(
                    "llm_panic",
                    self.context.void_type().fn_type(&[i64_ty.into()], false),
                );
                self.build_unwinding_call(panic_fn, &[msg_val], "", unwind_drops, locals, &[]);
                Ok(i64_ty.const_int(0, false).into())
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
                    Ok(self.builder.build_bit_cast(raw, f64_ty, "try_f64").unwrap())
                } else {
                    Ok(raw)
                }
            }
            HirRvalue::ParallelFork {
                captures,
                num_locals,
                body,
                result_is_f64,
            } => {
                let task_id = self.next_synth_id();
                let task_fn = self.emit_hir_sub_fn(
                    &format!("parallel_task_{}", task_id),
                    captures,
                    *num_locals,
                    body,
                    *result_is_f64,
                )?;
                let env_int = self.emit_capture_env(captures, locals)?;
                let fork_fn_type = i64_ty.fn_type(&[i64_ty.into(), i64_ty.into()], false);
                let fork_fn = self.get_or_add_external_fn("llm_fork", fork_fn_type);
                let fn_int = self
                    .builder
                    .build_ptr_to_int(
                        task_fn.as_global_value().as_pointer_value(),
                        i64_ty,
                        "fn_ptr",
                    )
                    .unwrap();
                let call = self
                    .builder
                    .build_call(fork_fn, &[fn_int.into(), env_int.into()], "handle")
                    .unwrap();
                self.get_call_res(call)
            }
            HirRvalue::ParallelJoin {
                handle,
                result_is_f64,
                unwind_drops,
            } => {
                let h = self.local_val(locals, *handle)?;
                let join_fn_type = i64_ty.fn_type(&[i64_ty.into()], false);
                let join_fn = self.get_or_add_external_fn("llm_join", join_fn_type);
                let call = self.build_unwinding_call(
                    join_fn,
                    &[h],
                    "join_res",
                    unwind_drops,
                    locals,
                    &[],
                );
                let raw = self.get_call_res(call)?;
                if *result_is_f64 {
                    Ok(self.builder.build_bit_cast(raw, f64_ty, "join_f64").unwrap())
                } else {
                    Ok(raw)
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
