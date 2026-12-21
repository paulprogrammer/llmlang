use crate::compiler::codegen::CodeGen;
use crate::compiler::error::CompileError;
use crate::compiler::hir::{Capture, HirBlock, HirParTask, LocalId, SOA_COL_BYTES, SOA_COL_F64, SOA_COL_STR};
use inkwell::types::BasicMetadataTypeEnum;
use inkwell::values::{BasicValueEnum, FunctionValue, IntValue, PointerValue};

impl<'ctx> CodeGen<'ctx> {
    pub fn emit_hir_sub_fn(
        &self,
        name: &str,
        captures: &[Capture],
        num_locals: u32,
        body: &HirBlock,
        result_is_f64: bool,
    ) -> Result<FunctionValue<'ctx>, CompileError> {
        let i64_ptr = self.context.ptr_type(inkwell::AddressSpace::default());
        let task_fn_type = self.context.i64_type().fn_type(&[i64_ptr.into()], false);
        let task_fn = self.module.add_function(name, task_fn_type, None);
        let entry = self.context.append_basic_block(task_fn, "entry");

        let current_bb = self.builder.get_insert_block().unwrap();
        self.builder.position_at_end(entry);

        let env_ptr = task_fn.get_nth_param(0).unwrap().into_pointer_value();
        let mut sub_locals: Vec<Option<BasicValueEnum<'ctx>>> = vec![None; num_locals as usize];
        for cap in captures {
            let member_ptr = self.build_gep_i64(env_ptr, cap.outer.0 as u64, "cap");
            let loaded = self
                .builder
                .build_load(self.context.i64_type(), member_ptr, "val")
                .unwrap();
            let loaded = if cap.ty.is_f64() {
                self.builder
                    .build_bit_cast(loaded, self.context.f64_type(), "cap_i2f")
                    .unwrap()
            } else {
                loaded
            };
            sub_locals[cap.inner.0 as usize] = Some(loaded);
        }

        let prev_ret_target = self.fn_return_target.borrow_mut().take();
        let res_opt = self.emit_hir_block(body, &mut sub_locals);
        *self.fn_return_target.borrow_mut() = prev_ret_target;
        match res_opt? {
            Some(res) => {
                let ret_i64: BasicValueEnum<'ctx> = if result_is_f64 && res.is_float_value() {
                    self.builder
                        .build_bit_cast(res, self.context.i64_type(), "sub_f2i")
                        .unwrap()
                } else {
                    self.as_int(res)?.into()
                };
                self.builder.build_return(Some(&ret_i64)).unwrap();
            }
            None => {
                self.builder.build_unreachable().unwrap();
            }
        }
        self.builder.position_at_end(current_bb);
        Ok(task_fn)
    }

    pub fn emit_capture_env(
        &self,
        captures: &[Capture],
        outer_locals: &[Option<BasicValueEnum<'ctx>>],
    ) -> Result<IntValue<'ctx>, CompileError> {
        let i64_type = self.context.i64_type();
        let slot_count = captures.iter().map(|c| c.outer.0 as u64 + 1).max().unwrap_or(0);
        let env_alloc = self
            .builder
            .build_array_alloca(i64_type, i64_type.const_int(slot_count, false), "env")
            .unwrap();
        for cap in captures {
            if let Some(val) = outer_locals.get(cap.outer.0 as usize).copied().flatten() {
                let member_ptr = self.build_gep_i64(env_alloc, cap.outer.0 as u64, "cap_store");
                let stored: BasicValueEnum<'ctx> = if val.is_float_value() {
                    self.builder
                        .build_bit_cast(val, i64_type, "cap_f2i")
                        .unwrap()
                } else {
                    self.as_int(val)?.into()
                };
                self.builder.build_store(member_ptr, stored).unwrap();
            }
        }
        Ok(self
            .builder
            .build_ptr_to_int(env_alloc, i64_type, "env_ptr")
            .unwrap())
    }

    fn gen_u8_array_global(&self, prefix: &str, bytes: &[u8]) -> PointerValue<'ctx> {
        let ptr_type = self.context.ptr_type(inkwell::AddressSpace::default());
        if bytes.is_empty() {
            return ptr_type.const_null();
        }
        let hex: String = bytes.iter().map(|b| format!("{:02x}", b)).collect();
        let name = format!("{}{}", prefix, hex);
        let global = if let Some(g) = self.module.get_global(&name) {
            g
        } else {
            let i8_ty = self.context.i8_type();
            let elems: Vec<_> = bytes
                .iter()
                .map(|&b| i8_ty.const_int(b as u64, false))
                .collect();
            let arr_val = i8_ty.const_array(&elems);
            let g = self.module.add_global(arr_val.get_type(), None, &name);
            g.set_initializer(&arr_val);
            g.set_constant(true);
            g.set_linkage(inkwell::module::Linkage::LinkOnceODR);
            g
        };
        global.as_pointer_value()
    }

    pub fn emit_hir_sub_fn_dense(
        &self,
        name: &str,
        captures: &[Capture],
        extra_params: &[(LocalId, bool)],
        num_locals: u32,
        body: &HirBlock,
        result_is_f64: bool,
    ) -> Result<FunctionValue<'ctx>, CompileError> {
        let ptr_ty = self.context.ptr_type(inkwell::AddressSpace::default());
        let i64_ty = self.context.i64_type();
        let f64_ty = self.context.f64_type();
        let mut param_tys: Vec<BasicMetadataTypeEnum<'ctx>> = Vec::with_capacity(1 + extra_params.len());
        param_tys.push(ptr_ty.into());
        for _ in extra_params {
            param_tys.push(i64_ty.into());
        }
        let fn_type = i64_ty.fn_type(&param_tys, false);
        let task_fn = self.module.add_function(name, fn_type, None);
        let entry = self.context.append_basic_block(task_fn, "entry");

        let current_bb = self.builder.get_insert_block().unwrap();
        self.builder.position_at_end(entry);

        let env_ptr = task_fn.get_nth_param(0).unwrap().into_pointer_value();
        let mut sub_locals: Vec<Option<BasicValueEnum<'ctx>>> = vec![None; num_locals as usize];
        for (i, cap) in captures.iter().enumerate() {
            if !cap.live {
                continue;
            }
            let member_ptr = self.build_gep_i64(env_ptr, i as u64, "dcap");
            let loaded = self.builder.build_load(i64_ty, member_ptr, "dval").unwrap();
            let loaded = if cap.ty.is_f64() {
                self.builder.build_bit_cast(loaded, f64_ty, "dcap_i2f").unwrap()
            } else {
                loaded
            };
            sub_locals[cap.inner.0 as usize] = Some(loaded);
        }

        for (j, &(local_id, is_f64)) in extra_params.iter().enumerate() {
            let raw = task_fn.get_nth_param((1 + j) as u32).unwrap();
            let val = if is_f64 {
                self.builder.build_bit_cast(raw, f64_ty, "ext_i2f").unwrap()
            } else {
                raw
            };
            sub_locals[local_id.0 as usize] = Some(val);
        }

        let prev_ret_target = self.fn_return_target.borrow_mut().take();
        let res_opt = self.emit_hir_block(body, &mut sub_locals);
        *self.fn_return_target.borrow_mut() = prev_ret_target;
        match res_opt? {
            Some(res) => {
                let ret_i64: BasicValueEnum<'ctx> = if result_is_f64 && res.is_float_value() {
                    self.builder.build_bit_cast(res, i64_ty, "sub_f2i").unwrap()
                } else {
                    self.as_int(res)?.into()
                };
                self.builder.build_return(Some(&ret_i64)).unwrap();
            }
            None => {
                self.builder.build_unreachable().unwrap();
            }
        }
        self.builder.position_at_end(current_bb);
        Ok(task_fn)
    }

    fn emit_dense_capture_args(
        &self,
        captures: &[Capture],
        outer_locals: &[Option<BasicValueEnum<'ctx>>],
    ) -> Result<(PointerValue<'ctx>, PointerValue<'ctx>, IntValue<'ctx>), CompileError> {
        let i64_ty = self.context.i64_type();
        let ptr_ty = self.context.ptr_type(inkwell::AddressSpace::default());
        if captures.is_empty() {
            return Ok((
                ptr_ty.const_null(),
                ptr_ty.const_null(),
                i64_ty.const_int(0, false),
            ));
        }
        let n = captures.len();
        let cap_vals = self
            .builder
            .build_array_alloca(i64_ty, i64_ty.const_int(n as u64, false), "cap_vals")
            .unwrap();
        let mut is_ref_bytes = Vec::with_capacity(n);
        for (i, cap) in captures.iter().enumerate() {
            is_ref_bytes.push(u8::from(cap.live && cap.ty.is_refcounted()));
            let slot_ptr = self.build_gep_i64(cap_vals, i as u64, "cap_slot");
            let val_to_store = if cap.live {
                match outer_locals.get(cap.outer.0 as usize).copied().flatten() {
                    Some(val) if val.is_float_value() => {
                        self.builder.build_bit_cast(val, i64_ty, "cap_f2i").unwrap()
                    }
                    Some(val) => self.as_int(val)?.into(),
                    None => i64_ty.const_int(0, false).into(),
                }
            } else {
                i64_ty.const_int(0, false).into()
            };
            self.builder.build_store(slot_ptr, val_to_store).unwrap();
        }
        let ref_ptr = self.gen_u8_array_global("__llm_cap_refs_", &is_ref_bytes);
        Ok((cap_vals, ref_ptr, i64_ty.const_int(n as u64, false)))
    }

    pub(super) fn emit_par_scope(
        &self,
        limit: LocalId,
        max_fork_depth: usize,
        captures: &[Capture],
        tasks: &[HirParTask],
        result_locals: &[LocalId],
        unwind_drops: &[LocalId],
        locals: &mut [Option<BasicValueEnum<'ctx>>],
    ) -> Result<Option<BasicValueEnum<'ctx>>, CompileError> {
        let i64_ty = self.context.i64_type();
        let f64_ty = self.context.f64_type();
        let ptr_ty = self.context.ptr_type(inkwell::AddressSpace::default());
        let n = tasks.len();

        let fn_ptrs = self
            .builder
            .build_array_alloca(i64_ty, i64_ty.const_int(n as u64, false), "par_fns")
            .unwrap();
        let out_vals = self
            .builder
            .build_array_alloca(i64_ty, i64_ty.const_int(n as u64, false), "par_out")
            .unwrap();
        let mut ret_ref_bytes = Vec::with_capacity(n);

        for (i, task) in tasks.iter().enumerate() {
            let sid = self.next_synth_id();
            let sub_fn = self.emit_hir_sub_fn_dense(
                &format!("par_task_{}", sid),
                captures,
                &[],
                task.num_locals,
                &task.body,
                task.result_is_f64,
            )?;
            let fn_int = self
                .builder
                .build_ptr_to_int(sub_fn.as_global_value().as_pointer_value(), i64_ty, "par_fp")
                .unwrap();
            let slot = self.build_gep_i64(fn_ptrs, i as u64, "par_fn_slot");
            self.builder.build_store(slot, fn_int).unwrap();
            ret_ref_bytes.push(u8::from(task.result_is_ref));
        }

        let ret_refs_ptr = self.gen_u8_array_global("__llm_par_ret_", &ret_ref_bytes);
        let (cap_vals, cap_refs, num_caps) = self.emit_dense_capture_args(captures, locals)?;
        let limit_val = self.as_int(self.local_val(locals, limit)?)?;

        let run_fn_ty = i64_ty.fn_type(
            &[
                i64_ty.into(),
                i64_ty.into(),
                i64_ty.into(),
                ptr_ty.into(),
                ptr_ty.into(),
                ptr_ty.into(),
                ptr_ty.into(),
                i64_ty.into(),
                ptr_ty.into(),
            ],
            false,
        );
        let run_fn = self.get_or_add_external_fn("llm_scope_run_par", run_fn_ty);
        self.build_unwinding_call(
            run_fn,
            &[
                limit_val.into(),
                i64_ty.const_int(max_fork_depth as u64, false).into(),
                i64_ty.const_int(n as u64, false).into(),
                fn_ptrs.into(),
                ret_refs_ptr.into(),
                cap_vals.into(),
                cap_refs.into(),
                num_caps.into(),
                out_vals.into(),
            ],
            "par_rc",
            unwind_drops,
            locals,
            &[],
        );

        for (i, (&res_local, task)) in result_locals.iter().zip(tasks.iter()).enumerate() {
            let slot = self.build_gep_i64(out_vals, i as u64, "par_res_ptr");
            let loaded = self.builder.build_load(i64_ty, slot, "par_res").unwrap();
            let final_val = if task.result_is_f64 {
                self.builder.build_bit_cast(loaded, f64_ty, "par_f64").unwrap()
            } else {
                loaded
            };
            locals[res_local.0 as usize] = Some(final_val);
        }

        Ok(Some(i64_ty.const_int(0, false).into()))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn emit_fan_scope(
        &self,
        limit: LocalId,
        count: LocalId,
        init: LocalId,
        max_fork_depth: usize,
        captures: &[Capture],
        task_num_locals: u32,
        task_body: &HirBlock,
        val_is_f64: bool,
        val_is_ref: bool,
        reduce_num_locals: u32,
        reduce_body: &HirBlock,
        acc_is_f64: bool,
        acc_is_ref: bool,
        unwind_drops: &[LocalId],
        locals: &[Option<BasicValueEnum<'ctx>>],
    ) -> Result<Option<BasicValueEnum<'ctx>>, CompileError> {
        let i64_ty = self.context.i64_type();
        let i32_ty = self.context.i32_type();
        let f64_ty = self.context.f64_type();
        let ptr_ty = self.context.ptr_type(inkwell::AddressSpace::default());

        let k = captures.len() as u32;
        let sid_t = self.next_synth_id();
        let task_fn = self.emit_hir_sub_fn_dense(
            &format!("fan_task_{}", sid_t),
            captures,
            &[(LocalId(k), false)],
            task_num_locals,
            task_body,
            val_is_f64,
        )?;

        let sid_r = self.next_synth_id();
        let reduce_fn = self.emit_hir_sub_fn_dense(
            &format!("fan_reduce_{}", sid_r),
            captures,
            &[
                (LocalId(k), false),
                (LocalId(k + 1), acc_is_f64),
                (LocalId(k + 2), val_is_f64),
            ],
            reduce_num_locals,
            reduce_body,
            acc_is_f64,
        )?;

        let (cap_vals, cap_refs, num_caps) = self.emit_dense_capture_args(captures, locals)?;
        let limit_val = self.as_int(self.local_val(locals, limit)?)?;
        let count_val = self.as_int(self.local_val(locals, count)?)?;
        let init_raw_val = self.local_val(locals, init)?;
        let init_i64 = if init_raw_val.is_float_value() {
            self.builder
                .build_bit_cast(init_raw_val, i64_ty, "init_f2i")
                .unwrap()
                .into_int_value()
        } else {
            self.as_int(init_raw_val)?
        };
        let task_fn_int = self
            .builder
            .build_ptr_to_int(task_fn.as_global_value().as_pointer_value(), i64_ty, "ftask_fp")
            .unwrap();
        let reduce_fn_int = self
            .builder
            .build_ptr_to_int(reduce_fn.as_global_value().as_pointer_value(), i64_ty, "fred_fp")
            .unwrap();

        let run_fn_ty = i64_ty.fn_type(
            &[
                i64_ty.into(),
                i64_ty.into(),
                i64_ty.into(),
                ptr_ty.into(),
                ptr_ty.into(),
                i64_ty.into(),
                i64_ty.into(),
                i32_ty.into(),
                i64_ty.into(),
                i32_ty.into(),
                i64_ty.into(),
            ],
            false,
        );
        let run_fn = self.get_or_add_external_fn("llm_scope_run_fan", run_fn_ty);
        let call = self.build_unwinding_call(
            run_fn,
            &[
                limit_val.into(),
                count_val.into(),
                i64_ty.const_int(max_fork_depth as u64, false).into(),
                cap_vals.into(),
                cap_refs.into(),
                num_caps.into(),
                task_fn_int.into(),
                i32_ty.const_int(u64::from(val_is_ref), false).into(),
                init_i64.into(),
                i32_ty.const_int(u64::from(acc_is_ref), false).into(),
                reduce_fn_int.into(),
            ],
            "fan_res",
            unwind_drops,
            locals,
            &[],
        );
        let raw = self.get_call_res(call)?;
        if acc_is_f64 {
            Ok(Some(self.builder.build_bit_cast(raw, f64_ty, "fan_f64").unwrap()))
        } else {
            Ok(Some(raw))
        }
    }

    pub(super) fn emit_par_map(
        &self,
        limit: LocalId,
        max_fork_depth: usize,
        inst: LocalId,
        col_types: &[u8],
        field_idx: usize,
        func_name: &str,
        unwind_drops: &[LocalId],
        locals: &[Option<BasicValueEnum<'ctx>>],
    ) -> Result<Option<BasicValueEnum<'ctx>>, CompileError> {
        let i64_ty = self.context.i64_type();
        let f64_ty = self.context.f64_type();
        let ptr_ty = self.context.ptr_type(inkwell::AddressSpace::default());

        let target_fn = self
            .module
            .get_function(func_name)
            .ok_or_else(|| self.err_msg("E010", format!("unknown function '{}' in pmap", func_name)))?;

        let col_ty = col_types[field_idx - 1];
        let is_f64_col = col_ty == SOA_COL_F64;
        let col_is_ptr = matches!(col_ty, SOA_COL_STR | SOA_COL_BYTES);
        let callee_is_ffi = {
            let ffi = self.ffi_modules.borrow();
            self.imports
                .borrow()
                .iter()
                .any(|(sym, m)| ffi.contains(m) && (func_name == sym || func_name == &format!("{}_{}", m, sym)))
        };

        let sid = self.next_synth_id();
        let thunk_ty = i64_ty.fn_type(&[i64_ty.into()], false);
        let thunk_fn = self.module.add_function(&format!("pmap_thunk_{}", sid), thunk_ty, None);
        let current_bb = self.builder.get_insert_block().unwrap();
        let entry = self.context.append_basic_block(thunk_fn, "entry");
        self.builder.position_at_end(entry);

        let raw_arg = thunk_fn.get_nth_param(0).unwrap().into_int_value();
        let param_ty = target_fn.get_type().get_param_types().first().copied();
        let target_arg: BasicValueEnum<'ctx> = match param_ty {
            Some(BasicMetadataTypeEnum::FloatType(_)) if is_f64_col => {
                self.builder.build_bit_cast(raw_arg, f64_ty, "arg_f64").unwrap()
            }
            Some(BasicMetadataTypeEnum::FloatType(_)) => self
                .builder
                .build_signed_int_to_float(raw_arg, f64_ty, "arg_sitofp")
                .unwrap()
                .into(),
            _ => raw_arg.into(),
        };
        let call = self
            .builder
            .build_call(target_fn, &[target_arg.into()], "pmap_call")
            .unwrap();
        let out = self.get_call_res(call)?;
        if col_is_ptr && callee_is_ffi {
            self.emit_drop(raw_arg.into());
        }
        let ret_i64: BasicValueEnum<'ctx> = if is_f64_col {
            let as_f64 = if out.is_float_value() {
                out.into_float_value()
            } else {
                self.builder
                    .build_signed_int_to_float(self.as_int(out)?, f64_ty, "out_sitofp")
                    .unwrap()
            };
            self.builder.build_bit_cast(as_f64, i64_ty, "pmap_f2i").unwrap()
        } else {
            self.as_int(out)?.into()
        };
        self.builder.build_return(Some(&ret_i64)).unwrap();
        self.builder.position_at_end(current_bb);

        let limit_val = self.as_int(self.local_val(locals, limit)?)?;
        let inst_val = self.as_int(self.local_val(locals, inst)?)?;
        let col_types_ptr = self.gen_soa_col_types_global(col_types);
        let thunk_ptr_int = self
            .builder
            .build_ptr_to_int(thunk_fn.as_global_value().as_pointer_value(), i64_ty, "thunk_fp")
            .unwrap();

        let run_fn_ty = i64_ty.fn_type(
            &[
                i64_ty.into(),
                i64_ty.into(),
                i64_ty.into(),
                i64_ty.into(),
                ptr_ty.into(),
                i64_ty.into(),
                i64_ty.into(),
            ],
            false,
        );
        let run_fn = self.get_or_add_external_fn("llm_scope_run_pmap", run_fn_ty);
        let call = self.build_unwinding_call(
            run_fn,
            &[
                limit_val.into(),
                i64_ty.const_int(max_fork_depth as u64, false).into(),
                inst_val.into(),
                i64_ty.const_int(field_idx as u64, false).into(),
                col_types_ptr.into(),
                i64_ty.const_int(col_types.len() as u64, false).into(),
                thunk_ptr_int.into(),
            ],
            "pmap_res",
            unwind_drops,
            locals,
            &[],
        );
        Ok(Some(self.get_call_res(call)?))
    }
}
