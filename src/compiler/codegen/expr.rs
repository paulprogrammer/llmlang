use crate::compiler::codegen::CodeGen;
use crate::compiler::hir::{
    HirBlock, HirRvalue, HirStmt, HirType, LocalId, RuntimeOp, SOA_COL_BYTES, SOA_COL_F64,
    SOA_COL_STR,
};
use crate::compiler::lexer::Token;
use inkwell::types::{BasicMetadataTypeEnum, BasicTypeEnum};
use inkwell::values::BasicValueEnum;

impl<'ctx> CodeGen<'ctx> {
    pub fn emit_hir_block(
        &self,
        block: &HirBlock,
        locals: &mut [Option<BasicValueEnum<'ctx>>],
    ) -> BasicValueEnum<'ctx> {
        for stmt in &block.stmts {
            match stmt {
                HirStmt::Let { id, ty: _, rvalue } => {
                    let val = self.emit_hir_rvalue(rvalue, locals);
                    locals[id.0 as usize] = Some(val);
                }
                HirStmt::Drop { local } => {
                    if let Some(val) = locals[local.0 as usize] {
                        self.emit_drop(val);
                    }
                }
            }
        }
        locals[block.result.0 as usize].expect("missing block result local")
    }

    fn local_val(&self, locals: &[Option<BasicValueEnum<'ctx>>], id: LocalId) -> BasicValueEnum<'ctx> {
        locals[id.0 as usize].expect("uninitialized HIR local")
    }

    fn emit_hir_rvalue(
        &self,
        rvalue: &HirRvalue,
        locals: &mut [Option<BasicValueEnum<'ctx>>],
    ) -> BasicValueEnum<'ctx> {
        let i64_ty = self.context.i64_type();
        let f64_ty = self.context.f64_type();
        match rvalue {
            HirRvalue::IntConst(i) => i64_ty.const_int(*i as u64, false).into(),
            HirRvalue::FloatConst(f) => f64_ty.const_float(*f).into(),
            HirRvalue::StrConst(s) => self.gen_string_constant(s),
            HirRvalue::FnRef(callee) => {
                let func = self
                    .module
                    .get_function(callee)
                    .unwrap_or_else(|| panic!("E013: Unknown identifier {}", callee));
                self.builder
                    .build_ptr_to_int(func.as_global_value().as_pointer_value(), i64_ty, "fn_ptr")
                    .unwrap()
                    .into()
            }
            HirRvalue::Use(id) => self.local_val(locals, *id),
            HirRvalue::Dup(id) => {
                let v = self.local_val(locals, *id);
                let fn_ty = i64_ty.fn_type(&[i64_ty.into()], false);
                let dup_fn = self.get_or_add_external_fn("llm_dup", fn_ty);
                let call = self.builder.build_call(dup_fn, &[v.into()], "dup").unwrap();
                self.get_call_res(call)
            }
            HirRvalue::IntToFloat(id) => {
                let iv = self.as_int(self.local_val(locals, *id));
                self.builder
                    .build_signed_int_to_float(iv, f64_ty, "to_f64")
                    .unwrap()
                    .into()
            }
            HirRvalue::ToInt(id) => self.as_int(self.local_val(locals, *id)).into(),
            HirRvalue::IntBinOp { op, lhs, rhs } => {
                let l = self.as_int(self.local_val(locals, *lhs));
                let r = self.as_int(self.local_val(locals, *rhs));
                match op {
                    Token::Add => self.builder.build_int_add(l, r, "add").unwrap().into(),
                    Token::Sub => self.builder.build_int_sub(l, r, "sub").unwrap().into(),
                    Token::Mul => self.builder.build_int_mul(l, r, "mul").unwrap().into(),
                    Token::Div => self.builder.build_int_signed_div(l, r, "div").unwrap().into(),
                    Token::Eq => {
                        let cmp = self
                            .builder
                            .build_int_compare(inkwell::IntPredicate::EQ, l, r, "eq")
                            .unwrap();
                        self.builder.build_int_z_extend(cmp, i64_ty, "zext").unwrap().into()
                    }
                    Token::Lt => {
                        let cmp = self
                            .builder
                            .build_int_compare(inkwell::IntPredicate::SLT, l, r, "lt")
                            .unwrap();
                        self.builder.build_int_z_extend(cmp, i64_ty, "zext").unwrap().into()
                    }
                    Token::Gt => {
                        let cmp = self
                            .builder
                            .build_int_compare(inkwell::IntPredicate::SGT, l, r, "gt")
                            .unwrap();
                        self.builder.build_int_z_extend(cmp, i64_ty, "zext").unwrap().into()
                    }
                    Token::BitAnd => self.builder.build_and(l, r, "and").unwrap().into(),
                    Token::BitOr => self.builder.build_or(l, r, "or").unwrap().into(),
                    Token::BitXor => self.builder.build_xor(l, r, "xor").unwrap().into(),
                    _ => panic!("E008"),
                }
            }
            HirRvalue::FloatBinOp { op, lhs, rhs } => {
                let l = self.local_val(locals, *lhs).into_float_value();
                let r = self.local_val(locals, *rhs).into_float_value();
                match op {
                    Token::Add => self.builder.build_float_add(l, r, "fadd").unwrap().into(),
                    Token::Sub => self.builder.build_float_sub(l, r, "fsub").unwrap().into(),
                    Token::Mul => self.builder.build_float_mul(l, r, "fmul").unwrap().into(),
                    Token::Div => self.builder.build_float_div(l, r, "fdiv").unwrap().into(),
                    Token::Eq => {
                        let cmp = self
                            .builder
                            .build_float_compare(inkwell::FloatPredicate::OEQ, l, r, "feq")
                            .unwrap();
                        self.builder.build_int_z_extend(cmp, i64_ty, "zext").unwrap().into()
                    }
                    Token::Lt => {
                        let cmp = self
                            .builder
                            .build_float_compare(inkwell::FloatPredicate::OLT, l, r, "flt")
                            .unwrap();
                        self.builder.build_int_z_extend(cmp, i64_ty, "zext").unwrap().into()
                    }
                    Token::Gt => {
                        let cmp = self
                            .builder
                            .build_float_compare(inkwell::FloatPredicate::OGT, l, r, "fgt")
                            .unwrap();
                        self.builder.build_int_z_extend(cmp, i64_ty, "zext").unwrap().into()
                    }
                    _ => panic!("E008"),
                }
            }
            HirRvalue::MoneyOp { op, lhs, rhs } => {
                let l = self.as_int(self.local_val(locals, *lhs));
                let r = self.as_int(self.local_val(locals, *rhs));
                let scale = i64_ty.const_int(crate::compiler::codegen::MONEY_SCALE, false);
                match op {
                    Token::Add => self.builder.build_int_add(l, r, "money_add").unwrap().into(),
                    Token::Sub => self.builder.build_int_sub(l, r, "money_sub").unwrap().into(),
                    Token::Mul => {
                        let mul = self.builder.build_int_mul(l, r, "mul_raw").unwrap();
                        self.builder
                            .build_int_signed_div(mul, scale, "money_mul")
                            .unwrap()
                            .into()
                    }
                    Token::Div => {
                        let scaled = self.builder.build_int_mul(l, scale, "lhs_scaled").unwrap();
                        self.builder
                            .build_int_signed_div(scaled, r, "money_div")
                            .unwrap()
                            .into()
                    }
                    _ => panic!("E008"),
                }
            }
            HirRvalue::TimeOp { op, lhs, rhs } => {
                let l = self.as_int(self.local_val(locals, *lhs));
                let r = self.as_int(self.local_val(locals, *rhs));
                match op {
                    Token::Add => self.builder.build_int_add(l, r, "time_add").unwrap().into(),
                    Token::Sub => self.builder.build_int_sub(l, r, "time_sub").unwrap().into(),
                    _ => panic!("E008"),
                }
            }
            HirRvalue::RuntimeCall { op, args } => self.emit_runtime_call(*op, args, locals),
            HirRvalue::SoaNew { col_types, count } => {
                let cnt = self.as_int(self.local_val(locals, *count));
                self.gen_soa_alloc(cnt, col_types).1.into()
            }
            HirRvalue::SoaLen { inst } => {
                let ptr_int = self.as_int(self.local_val(locals, *inst));
                let ptr = self
                    .builder
                    .build_int_to_ptr(
                        ptr_int,
                        self.context.ptr_type(inkwell::AddressSpace::default()),
                        "soa_ptr",
                    )
                    .unwrap();
                self.builder.build_load(i64_ty, ptr, "count").unwrap()
            }
            HirRvalue::SoaGet {
                inst,
                field_idx,
                is_f64,
                index,
            } => {
                let ptr_int = self.as_int(self.local_val(locals, *inst));
                let struct_ptr = self
                    .builder
                    .build_int_to_ptr(
                        ptr_int,
                        self.context.ptr_type(inkwell::AddressSpace::default()),
                        "struct_ptr",
                    )
                    .unwrap();
                let idx = self.as_int(self.local_val(locals, *index));
                let elem_ty: BasicTypeEnum = if *is_f64 { f64_ty.into() } else { i64_ty.into() };
                let (col_ptr, _) = self.gen_soa_col_ptr(struct_ptr, *field_idx);
                self.gen_soa_elem_load(elem_ty, col_ptr, idx)
            }
            HirRvalue::SoaSet {
                inst,
                field_idx,
                is_f64,
                is_ptr,
                index,
                val,
            } => {
                let ptr_int = self.as_int(self.local_val(locals, *inst));
                let struct_ptr = self
                    .builder
                    .build_int_to_ptr(
                        ptr_int,
                        self.context.ptr_type(inkwell::AddressSpace::default()),
                        "struct_ptr",
                    )
                    .unwrap();
                let idx = self.as_int(self.local_val(locals, *index));
                let v = self.local_val(locals, *val);
                let elem_ty: BasicTypeEnum = if *is_f64 { f64_ty.into() } else { i64_ty.into() };
                let (col_ptr, _) = self.gen_soa_col_ptr(struct_ptr, *field_idx);
                if *is_ptr {
                    let old = self.gen_soa_elem_load(i64_ty.into(), col_ptr, idx);
                    self.gen_soa_elem_store(elem_ty, col_ptr, idx, v);
                    self.emit_drop(old);
                } else {
                    self.gen_soa_elem_store(elem_ty, col_ptr, idx, v);
                }
                v
            }
            HirRvalue::SoaMap {
                inst,
                col_types,
                field_idx,
                func_name,
                ocl_kernel,
                unwind_drops,
            } => self.emit_soa_map(
                *inst,
                col_types,
                *field_idx,
                func_name.as_deref(),
                ocl_kernel.as_deref(),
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
                let arg_vals: Vec<BasicValueEnum<'ctx>> =
                    args.iter().map(|id| self.local_val(locals, *id)).collect();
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
                let cond_val = self.as_int(self.local_val(locals, *cond));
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
                let mut true_val = self.emit_hir_block(then_block, locals);
                self.builder.build_unconditional_branch(merge_bb).unwrap();
                let true_bb_final = self.builder.get_insert_block().unwrap();

                self.builder.position_at_end(false_bb);
                let mut false_val = self.emit_hir_block(else_block, locals);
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
                        true_val = self.as_int(true_val).into();
                        self.builder.position_at_end(merge_bb);
                    }
                    if false_val.is_pointer_value() {
                        let term = false_bb_final.get_terminator().unwrap();
                        self.builder.position_before(&term);
                        false_val = self.as_int(false_val).into();
                        self.builder.position_at_end(merge_bb);
                    }
                }
                let phi = self.builder.build_phi(true_val.get_type(), "iftmp").unwrap();
                phi.add_incoming(&[(&true_val, true_bb_final), (&false_val, false_bb_final)]);
                phi.as_basic_value()
            }
            HirRvalue::Panic { msg, unwind_drops } => {
                let msg_val = self.local_val(locals, *msg);
                let panic_fn = self.get_or_add_external_fn(
                    "llm_panic",
                    self.context.void_type().fn_type(&[i64_ty.into()], false),
                );
                self.build_unwinding_call(panic_fn, &[msg_val], "", unwind_drops, locals, &[]);
                i64_ty.const_int(0, false).into()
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
                );
                let fallback_fn = self.emit_hir_sub_fn(
                    &format!("trap_fallback_{}", trap_id),
                    captures,
                    *fallback_num_locals,
                    fallback_block,
                    *result_is_f64,
                );
                let env_int = self.emit_capture_env(captures, locals);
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
                let raw = self.get_call_res(call);
                if *result_is_f64 {
                    self.builder.build_bit_cast(raw, f64_ty, "try_f64").unwrap()
                } else {
                    raw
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
                );
                let env_int = self.emit_capture_env(captures, locals);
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
                let h = self.local_val(locals, *handle);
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
                let raw = self.get_call_res(call);
                if *result_is_f64 {
                    self.builder.build_bit_cast(raw, f64_ty, "join_f64").unwrap()
                } else {
                    raw
                }
            }
        }
    }

    fn emit_runtime_call(
        &self,
        op: RuntimeOp,
        args: &[LocalId],
        locals: &[Option<BasicValueEnum<'ctx>>],
    ) -> BasicValueEnum<'ctx> {
        let i64_ty = self.context.i64_type();
        let f64_ty = self.context.f64_type();

        let (fn_name, call_args, param_tys): (&str, Vec<BasicValueEnum<'ctx>>, Vec<BasicMetadataTypeEnum<'ctx>>) = match op {
            RuntimeOp::FloatToStr => {
                let v = self.local_val(locals, args[0]);
                ("llm_ftoa", vec![v], vec![f64_ty.into()])
            }
            RuntimeOp::AsyncHttp => {
                let mut vs = Vec::with_capacity(4);
                vs.push(i64_ty.const_int(1, false).into());
                for &id in args {
                    vs.push(self.as_int(self.local_val(locals, id)).into());
                }
                ("llm_emit_async", vs, vec![i64_ty.into(); 4])
            }
            RuntimeOp::OtelEmit => {
                let vs = args.iter().map(|&id| self.as_int(self.local_val(locals, id)).into()).collect();
                ("llm_emit_async", vs, vec![i64_ty.into(); 4])
            }
            other => {
                let (name, n): (&str, usize) = match other {
                    RuntimeOp::StrLen => ("llm_len", 1),
                    RuntimeOp::StrCat => ("llm_cat", 2),
                    RuntimeOp::StrSub => ("llm_sub", 3),
                    RuntimeOp::StrLoc => ("llm_loc", 2),
                    RuntimeOp::StrReg => ("llm_reg", 2),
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
                let vs = args.iter().map(|&id| self.as_int(self.local_val(locals, id)).into()).collect();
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

    #[allow(clippy::too_many_arguments)]
    fn emit_soa_map(
        &self,
        inst: LocalId,
        col_types: &[u8],
        field_idx: usize,
        func_name: Option<&str>,
        ocl_kernel: Option<&str>,
        unwind_drops: &[LocalId],
        locals: &[Option<BasicValueEnum<'ctx>>],
    ) -> BasicValueEnum<'ctx> {
        let field_count = col_types.len();
        let is_f64_col = col_types[field_idx - 1] == SOA_COL_F64;
        let mapped_is_ptr = matches!(col_types[field_idx - 1], SOA_COL_STR | SOA_COL_BYTES);
        let i64_ty = self.context.i64_type();
        let ptr_ty = self.context.ptr_type(inkwell::AddressSpace::default());
        let inst_ptr_int = self.as_int(self.local_val(locals, inst));
        let inst_ptr = self
            .builder
            .build_int_to_ptr(inst_ptr_int, ptr_ty, "inst_ptr")
            .unwrap();
        let count_val = self.builder.build_load(i64_ty, inst_ptr, "count").unwrap();
        let count = self.as_int(count_val);
        let (struct_ptr_raw, new_inst_ptr_int) = self.gen_soa_alloc(count, col_types);

        let (col_ptr, col_ptr_int) = self.gen_soa_col_ptr(inst_ptr, field_idx as u64);
        let (new_col_ptr, new_col_ptr_int) =
            self.gen_soa_col_ptr(struct_ptr_raw, field_idx as u64);
        let col_elem_ty: BasicTypeEnum = if is_f64_col {
            self.context.f64_type().into()
        } else {
            i64_ty.into()
        };

        let parent_func = self.builder.get_insert_block().unwrap().get_parent().unwrap();
        let cpu_map_bb = self.context.append_basic_block(parent_func, "cpu_map");
        let after_map_bb = self.context.append_basic_block(parent_func, "after_map");

        if let Some(kernel_src) = ocl_kernel {
            let ocl_fn_type = i64_ty.fn_type(
                &[i64_ty.into(), i64_ty.into(), i64_ty.into(), ptr_ty.into()],
                false,
            );
            let ocl_func = self.get_or_add_external_fn("llm_opencl_map", ocl_fn_type);
            let kernel_src_val = self.gen_string_constant(kernel_src);
            let call = self
                .builder
                .build_call(
                    ocl_func,
                    &[
                        col_ptr_int.into(),
                        new_col_ptr_int.into(),
                        count.into(),
                        kernel_src_val.into(),
                    ],
                    "ocl_res",
                )
                .unwrap();
            let ocl_res = self.get_call_res(call);
            let is_success = self
                .builder
                .build_int_compare(
                    inkwell::IntPredicate::EQ,
                    self.as_int(ocl_res),
                    i64_ty.const_int(1, false),
                    "ocl_ok",
                )
                .unwrap();
            self.builder
                .build_conditional_branch(is_success, after_map_bb, cpu_map_bb)
                .unwrap();
        } else {
            self.builder.build_unconditional_branch(cpu_map_bb).unwrap();
        }

        self.builder.position_at_end(cpu_map_bb);
        let loop_bb = self.context.append_basic_block(parent_func, "map_loop");
        let loop_body_bb = self.context.append_basic_block(parent_func, "map_body");
        let cpu_map_end_bb = self.context.append_basic_block(parent_func, "cpu_map_end");
        let i_ptr = self.builder.build_alloca(i64_ty, "i").unwrap();
        self.builder
            .build_store(i_ptr, i64_ty.const_int(0, false))
            .unwrap();
        self.builder.build_unconditional_branch(loop_bb).unwrap();

        self.builder.position_at_end(loop_bb);
        let i = self.as_int(self.builder.build_load(i64_ty, i_ptr, "i_val").unwrap());
        let cond = self
            .builder
            .build_int_compare(inkwell::IntPredicate::SLT, i, count, "loopcond")
            .unwrap();
        self.builder
            .build_conditional_branch(cond, loop_body_bb, cpu_map_end_bb)
            .unwrap();

        self.builder.position_at_end(loop_body_bb);
        let old_val = self.gen_soa_elem_load(col_elem_ty, col_ptr, i);
        let dup_fn =
            self.get_or_add_external_fn("llm_dup", i64_ty.fn_type(&[i64_ty.into()], false));
        let res_val = if let Some(resolved) = func_name {
            let function = self.module.get_function(resolved).expect("E010");
            let coerced_arg = match function.get_type().get_param_types().first() {
                Some(BasicMetadataTypeEnum::FloatType(_)) if !old_val.is_float_value() => self
                    .builder
                    .build_signed_int_to_float(
                        self.as_int(old_val),
                        self.context.f64_type(),
                        "map_f64",
                    )
                    .unwrap()
                    .into(),
                Some(BasicMetadataTypeEnum::IntType(_)) if !old_val.is_int_value() => {
                    self.as_int(old_val).into()
                }
                _ => old_val,
            };
            let arg_val = if mapped_is_ptr {
                let c = self
                    .builder
                    .build_call(dup_fn, &[coerced_arg.into()], "map_dup")
                    .unwrap();
                self.get_call_res(c)
            } else {
                coerced_arg
            };
            let extra = [new_inst_ptr_int.into()];
            let mut out = self.get_call_res(self.build_unwinding_call(
                function,
                &[arg_val],
                "mapped",
                unwind_drops,
                locals,
                &extra,
            ));
            if is_f64_col && !out.is_float_value() {
                out = self
                    .builder
                    .build_signed_int_to_float(
                        self.as_int(out),
                        self.context.f64_type(),
                        "map_out_f64",
                    )
                    .unwrap()
                    .into();
            } else if !is_f64_col && out.is_float_value() {
                out = self.as_int(out).into();
            }
            out
        } else if mapped_is_ptr {
            let c = self
                .builder
                .build_call(dup_fn, &[old_val.into()], "map_copy_dup")
                .unwrap();
            self.get_call_res(c)
        } else {
            old_val
        };
        self.gen_soa_elem_store(col_elem_ty, new_col_ptr, i, res_val);
        let next_i = self
            .builder
            .build_int_add(i, i64_ty.const_int(1, false), "next_i")
            .unwrap();
        self.builder.build_store(i_ptr, next_i).unwrap();
        self.builder.build_unconditional_branch(loop_bb).unwrap();

        self.builder.position_at_end(cpu_map_end_bb);
        self.builder.build_unconditional_branch(after_map_bb).unwrap();

        self.builder.position_at_end(after_map_bb);
        if field_count > 1 {
            let copy_loop_bb = self.context.append_basic_block(parent_func, "copy_loop");
            let copy_body_bb = self.context.append_basic_block(parent_func, "copy_body");
            let copy_after_bb = self.context.append_basic_block(parent_func, "after_copy");
            let i_ptr_copy = self.builder.build_alloca(i64_ty, "i_copy").unwrap();
            self.builder
                .build_store(i_ptr_copy, i64_ty.const_int(0, false))
                .unwrap();
            self.builder.build_unconditional_branch(copy_loop_bb).unwrap();

            self.builder.position_at_end(copy_loop_bb);
            let ic = self.as_int(self.builder.build_load(i64_ty, i_ptr_copy, "ic_val").unwrap());
            let condc = self
                .builder
                .build_int_compare(inkwell::IntPredicate::SLT, ic, count, "loopcond_c")
                .unwrap();
            self.builder
                .build_conditional_branch(condc, copy_body_bb, copy_after_bb)
                .unwrap();

            self.builder.position_at_end(copy_body_bb);
            for current_idx in 1..=field_count {
                if current_idx != field_idx {
                    let (src_col, _) = self.gen_soa_col_ptr(inst_ptr, current_idx as u64);
                    let mut val = self.gen_soa_elem_load(i64_ty.into(), src_col, ic);
                    if matches!(col_types[current_idx - 1], SOA_COL_STR | SOA_COL_BYTES) {
                        let c = self
                            .builder
                            .build_call(dup_fn, &[val.into()], "copy_dup")
                            .unwrap();
                        val = self.get_call_res(c);
                    }
                    let (dst_col, _) = self.gen_soa_col_ptr(struct_ptr_raw, current_idx as u64);
                    self.gen_soa_elem_store(i64_ty.into(), dst_col, ic, val);
                }
            }
            let next_ic = self
                .builder
                .build_int_add(ic, i64_ty.const_int(1, false), "next_ic")
                .unwrap();
            self.builder.build_store(i_ptr_copy, next_ic).unwrap();
            self.builder.build_unconditional_branch(copy_loop_bb).unwrap();

            self.builder.position_at_end(copy_after_bb);
        }

        new_inst_ptr_int.into()
    }

    fn emit_soa_filter(
        &self,
        inst: LocalId,
        col_types: &[u8],
        pred_name: Option<&str>,
        unwind_drops: &[LocalId],
        locals: &[Option<BasicValueEnum<'ctx>>],
    ) -> BasicValueEnum<'ctx> {
        let field_is_f64: Vec<bool> = col_types.iter().map(|&t| t == SOA_COL_F64).collect();
        let i64_ty = self.context.i64_type();
        let ptr_ty = self.context.ptr_type(inkwell::AddressSpace::default());
        let inst_ptr_int = self.as_int(self.local_val(locals, inst));
        let inst_ptr = self
            .builder
            .build_int_to_ptr(inst_ptr_int, ptr_ty, "inst_ptr")
            .unwrap();
        let count_val = self.builder.build_load(i64_ty, inst_ptr, "count").unwrap();
        let count = self.as_int(count_val);

        let parent_func = self.builder.get_insert_block().unwrap().get_parent().unwrap();
        let count_loop_bb = self
            .context
            .append_basic_block(parent_func, "filter_count_loop");
        let count_after_bb = self
            .context
            .append_basic_block(parent_func, "after_filter_count");
        let matching_count_ptr = self
            .builder
            .build_alloca(i64_ty, "matching_count")
            .unwrap();
        self.builder
            .build_store(matching_count_ptr, i64_ty.const_int(0, false))
            .unwrap();
        let i_ptr = self.builder.build_alloca(i64_ty, "i").unwrap();
        self.builder
            .build_store(i_ptr, i64_ty.const_int(0, false))
            .unwrap();
        self.builder.build_unconditional_branch(count_loop_bb).unwrap();

        self.builder.position_at_end(count_loop_bb);
        let i = self.as_int(self.builder.build_load(i64_ty, i_ptr, "i_val").unwrap());
        let cond = self
            .builder
            .build_int_compare(inkwell::IntPredicate::SLT, i, count, "loopcond")
            .unwrap();
        let count_body_bb = self
            .context
            .append_basic_block(parent_func, "filter_count_body");
        self.builder
            .build_conditional_branch(cond, count_body_bb, count_after_bb)
            .unwrap();

        self.builder.position_at_end(count_body_bb);
        let row_vals = self.gen_soa_row_load(inst_ptr, &field_is_f64, i);
        let matched =
            self.gen_soa_predicate(pred_name, col_types, &row_vals, unwind_drops, locals, &[]);
        let cur_matching = self.as_int(
            self.builder
                .build_load(i64_ty, matching_count_ptr, "c")
                .unwrap(),
        );
        let inc = self
            .builder
            .build_int_z_extend(matched, i64_ty, "inc")
            .unwrap();
        self.builder
            .build_store(
                matching_count_ptr,
                self.builder.build_int_add(cur_matching, inc, "new_c").unwrap(),
            )
            .unwrap();
        self.builder
            .build_store(
                i_ptr,
                self.builder
                    .build_int_add(i, i64_ty.const_int(1, false), "next_i")
                    .unwrap(),
            )
            .unwrap();
        self.builder.build_unconditional_branch(count_loop_bb).unwrap();

        self.builder.position_at_end(count_after_bb);
        let final_matching_count = self.as_int(
            self.builder
                .build_load(i64_ty, matching_count_ptr, "final_c")
                .unwrap(),
        );
        let (struct_ptr_raw, new_inst_ptr_int) =
            self.gen_soa_alloc(final_matching_count, col_types);

        let copy_loop_bb = self
            .context
            .append_basic_block(parent_func, "filter_copy_loop");
        let copy_after_bb = self
            .context
            .append_basic_block(parent_func, "after_filter_copy");
        let next_dst_idx_ptr = self.builder.build_alloca(i64_ty, "dst_idx").unwrap();
        self.builder
            .build_store(next_dst_idx_ptr, i64_ty.const_int(0, false))
            .unwrap();
        self.builder
            .build_store(i_ptr, i64_ty.const_int(0, false))
            .unwrap();
        self.builder.build_unconditional_branch(copy_loop_bb).unwrap();

        self.builder.position_at_end(copy_loop_bb);
        let i2 = self.as_int(self.builder.build_load(i64_ty, i_ptr, "i_val").unwrap());
        let cond2 = self
            .builder
            .build_int_compare(inkwell::IntPredicate::SLT, i2, count, "loopcond")
            .unwrap();
        let copy_body_bb = self
            .context
            .append_basic_block(parent_func, "filter_copy_body");
        self.builder
            .build_conditional_branch(cond2, copy_body_bb, copy_after_bb)
            .unwrap();

        self.builder.position_at_end(copy_body_bb);
        let row_vals2 = self.gen_soa_row_load(inst_ptr, &field_is_f64, i2);
        let extra = [new_inst_ptr_int.into()];
        let matched2 =
            self.gen_soa_predicate(pred_name, col_types, &row_vals2, unwind_drops, locals, &extra);
        let then_copy_bb = self.context.append_basic_block(parent_func, "then_copy");
        let end_copy_bb = self.context.append_basic_block(parent_func, "end_copy");
        self.builder
            .build_conditional_branch(matched2, then_copy_bb, end_copy_bb)
            .unwrap();

        self.builder.position_at_end(then_copy_bb);
        let dst_idx = self.as_int(
            self.builder
                .build_load(i64_ty, next_dst_idx_ptr, "d")
                .unwrap(),
        );
        let dup_fn =
            self.get_or_add_external_fn("llm_dup", i64_ty.fn_type(&[i64_ty.into()], false));
        for (idx, &ct) in col_types.iter().enumerate() {
            let (dst_col, _) = self.gen_soa_col_ptr(struct_ptr_raw, (idx + 1) as u64);
            let elem_ty: BasicTypeEnum = if ct == SOA_COL_F64 {
                self.context.f64_type().into()
            } else {
                i64_ty.into()
            };
            let cell_val = if matches!(ct, SOA_COL_STR | SOA_COL_BYTES) {
                let c = self
                    .builder
                    .build_call(dup_fn, &[row_vals2[idx].into()], "flt_dup")
                    .unwrap();
                self.get_call_res(c)
            } else {
                row_vals2[idx]
            };
            self.gen_soa_elem_store(elem_ty, dst_col, dst_idx, cell_val);
        }
        self.builder
            .build_store(
                next_dst_idx_ptr,
                self.builder
                    .build_int_add(dst_idx, i64_ty.const_int(1, false), "next_d")
                    .unwrap(),
            )
            .unwrap();
        self.builder.build_unconditional_branch(end_copy_bb).unwrap();

        self.builder.position_at_end(end_copy_bb);
        self.builder
            .build_store(
                i_ptr,
                self.builder
                    .build_int_add(i2, i64_ty.const_int(1, false), "next_i")
                    .unwrap(),
            )
            .unwrap();
        self.builder.build_unconditional_branch(copy_loop_bb).unwrap();

        self.builder.position_at_end(copy_after_bb);
        new_inst_ptr_int.into()
    }
}
