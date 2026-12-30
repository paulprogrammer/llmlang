use crate::compiler::analysis::compute::{ComputeKernelIr, ComputeScalarTy};
use crate::compiler::codegen::compute_ir::{emit_ptx, emit_spirv};
use crate::compiler::codegen::CodeGen;
use crate::compiler::error::CompileError;
use crate::compiler::hir::{LocalId, SOA_COL_BYTES, SOA_COL_F64, SOA_COL_STR};
use inkwell::attributes::{Attribute, AttributeLoc};
use inkwell::types::{BasicMetadataTypeEnum, BasicTypeEnum};
use inkwell::values::{BasicValue, BasicValueEnum, FunctionValue, PointerValue};

impl<'ctx> CodeGen<'ctx> {
    fn emit_compute_kernel_desc(&self, kernel: &ComputeKernelIr) -> PointerValue<'ctx> {
        let i8_ty = self.context.i8_type();
        let i32_ty = self.context.i32_type();
        let i64_ty = self.context.i64_type();
        let ptr_ty = self.context.ptr_type(inkwell::AddressSpace::default());
        let id = self.synth_id.get();
        self.synth_id.set(id + 1);

        // Emit PTX NUL-terminated bytes
        let ptx_str = emit_ptx(kernel);
        let mut ptx_bytes = ptx_str.into_bytes();
        ptx_bytes.push(0);
        let ptx_len = ptx_bytes.len() - 1;
        let ptx_vals: Vec<_> = ptx_bytes.iter().map(|&b| i8_ty.const_int(b as u64, false)).collect();
        let ptx_arr = i8_ty.const_array(&ptx_vals);
        let ptx_g = self.module.add_global(ptx_arr.get_type(), None, &format!("__llm_ptx_{}", id));
        ptx_g.set_initializer(&ptx_arr);
        ptx_g.set_constant(true);
        ptx_g.set_linkage(inkwell::module::Linkage::Internal);

        // Emit SPIR-V u32 word array
        let spv_words = emit_spirv(kernel);
        let spv_len = spv_words.len();
        let spv_vals: Vec<_> = spv_words.iter().map(|&w| i32_ty.const_int(w as u64, false)).collect();
        let spv_arr = i32_ty.const_array(&spv_vals);
        let spv_g = self.module.add_global(spv_arr.get_type(), None, &format!("__llm_spv_{}", id));
        spv_g.set_initializer(&spv_arr);
        spv_g.set_constant(true);
        spv_g.set_alignment(4);
        spv_g.set_linkage(inkwell::module::Linkage::Internal);

        // Emit kernel entry symbol name (`llm_kernel_<hash:016x>`)
        let entry_name = format!("llm_kernel_{:016x}", kernel.hash);
        let name_len = entry_name.len();
        let mut name_bytes = entry_name.into_bytes();
        name_bytes.push(0);
        let name_vals: Vec<_> = name_bytes.iter().map(|&b| i8_ty.const_int(b as u64, false)).collect();
        let name_arr = i8_ty.const_array(&name_vals);
        let name_g = self.module.add_global(name_arr.get_type(), None, &format!("__llm_kname_{}", id));
        name_g.set_initializer(&name_arr);
        name_g.set_constant(true);
        name_g.set_linkage(inkwell::module::Linkage::Internal);

        // Matches #[repr(C)] ComputeKernelDesc in lib/tasks/src/lib.rs:
        // { hash: u64, elem_ty: u32, may_trap: u32, ptx_ptr: ptr, ptx_len: usize, spirv_ptr: ptr, spirv_words: usize, name_ptr: ptr, name_len: usize }
        let desc_ty = self.context.struct_type(
            &[
                i64_ty.into(),
                i32_ty.into(),
                i32_ty.into(),
                ptr_ty.into(),
                i64_ty.into(),
                ptr_ty.into(),
                i64_ty.into(),
                ptr_ty.into(),
                i64_ty.into(),
            ],
            false,
        );
        let elem_ty_num = if kernel.elem_ty == ComputeScalarTy::F64 { 1 } else { 0 };
        let desc_val = desc_ty.const_named_struct(&[
            i64_ty.const_int(kernel.hash, false).into(),
            i32_ty.const_int(elem_ty_num, false).into(),
            i32_ty.const_int(u64::from(kernel.may_trap), false).into(),
            ptx_g.as_pointer_value().into(),
            i64_ty.const_int(ptx_len as u64, false).into(),
            spv_g.as_pointer_value().into(),
            i64_ty.const_int(spv_len as u64, false).into(),
            name_g.as_pointer_value().into(),
            i64_ty.const_int(name_len as u64, false).into(),
        ]);
        let desc_g = self.module.add_global(desc_ty, None, &format!("__llm_kdesc_{}", id));
        desc_g.set_initializer(&desc_val);
        desc_g.set_constant(true);
        desc_g.set_alignment(8);
        desc_g.set_linkage(inkwell::module::Linkage::Internal);
        desc_g.as_pointer_value()
    }

    fn emit_simd_map_helper(
        &self,
        target_fn: FunctionValue<'ctx>,
        is_f64: bool,
    ) -> FunctionValue<'ctx> {
        let i64_ty = self.context.i64_type();
        let f64_ty = self.context.f64_type();
        let ptr_ty = self.context.ptr_type(inkwell::AddressSpace::default());
        let elem_ty: BasicTypeEnum = if is_f64 { f64_ty.into() } else { i64_ty.into() };

        // Encourage LLVM `-O3` to inline the pure scalar callback inside our noalias vector loop.
        let alwaysinline_id = Attribute::get_named_enum_kind_id("alwaysinline");
        let nounwind_id = Attribute::get_named_enum_kind_id("nounwind");
        if target_fn.count_basic_blocks() > 0 && target_fn.get_name().to_str() != Ok("main") {
            target_fn.add_attribute(
                AttributeLoc::Function,
                self.context.create_enum_attribute(alwaysinline_id, 0),
            );
            target_fn.add_attribute(
                AttributeLoc::Function,
                self.context.create_enum_attribute(nounwind_id, 0),
            );
        }

        let helper_id = self.synth_id.get();
        self.synth_id.set(helper_id + 1);
        let helper_name = format!("__llm_simd_map_{}", helper_id);
        let fn_ty = self.context.void_type().fn_type(
            &[ptr_ty.into(), ptr_ty.into(), i64_ty.into()],
            false,
        );
        let helper = self
            .module
            .add_function(&helper_name, fn_ty, Some(inkwell::module::Linkage::Internal));

        let noalias_id = Attribute::get_named_enum_kind_id("noalias");
        helper.add_attribute(
            AttributeLoc::Param(0),
            self.context.create_enum_attribute(noalias_id, 0),
        );
        helper.add_attribute(
            AttributeLoc::Param(1),
            self.context.create_enum_attribute(noalias_id, 0),
        );
        helper.add_attribute(
            AttributeLoc::Function,
            self.context.create_enum_attribute(nounwind_id, 0),
        );

        let saved_bb = self.builder.get_insert_block();
        let entry_bb = self.context.append_basic_block(helper, "entry");
        let loop_bb = self.context.append_basic_block(helper, "vec_loop");
        let exit_bb = self.context.append_basic_block(helper, "exit");

        let in_p = helper.get_nth_param(0).unwrap().into_pointer_value();
        let out_p = helper.get_nth_param(1).unwrap().into_pointer_value();
        let n_val = helper.get_nth_param(2).unwrap().into_int_value();

        self.builder.position_at_end(entry_bb);
        let zero = i64_ty.const_int(0, false);
        let has_work = self
            .builder
            .build_int_compare(inkwell::IntPredicate::SGT, n_val, zero, "has_work")
            .unwrap();
        self.builder
            .build_conditional_branch(has_work, loop_bb, exit_bb)
            .unwrap();

        self.builder.position_at_end(loop_bb);
        let idx_phi = self.builder.build_phi(i64_ty, "idx").unwrap();
        idx_phi.add_incoming(&[(&zero, entry_bb)]);
        let idx = idx_phi.as_basic_value().into_int_value();

        // SAFETY (codegen): `in_p` and `out_p` are disjoint 8-byte-aligned SoA buffers of length >= n_val.
        let src_gep = unsafe { self.builder.build_gep(elem_ty, in_p, &[idx], "src_p").unwrap() };
        let val = self.builder.build_load(elem_ty, src_gep, "val").unwrap();
        if let Some(inst) = val.as_instruction_value() {
            inst.set_alignment(8).unwrap();
        }
        let call = self
            .builder
            .build_call(target_fn, &[val.into()], "res")
            .unwrap();
        let out_val = call.try_as_basic_value().unwrap_basic();
        let dst_gep = unsafe { self.builder.build_gep(elem_ty, out_p, &[idx], "dst_p").unwrap() };
        let st = self.builder.build_store(dst_gep, out_val).unwrap();
        st.set_alignment(8).unwrap();

        let next_idx = self
            .builder
            .build_int_add(idx, i64_ty.const_int(1, false), "next_idx")
            .unwrap();
        idx_phi.add_incoming(&[(&next_idx, loop_bb)]);
        let cont = self
            .builder
            .build_int_compare(inkwell::IntPredicate::SLT, next_idx, n_val, "cont")
            .unwrap();
        let br = self
            .builder
            .build_conditional_branch(cont, loop_bb, exit_bb)
            .unwrap();

        // Attach `!llvm.loop` (`llvm.loop.vectorize.enable = true`).
        let vec_key = self.context.metadata_string("llvm.loop.vectorize.enable");
        let true_val = self.context.bool_type().const_int(1, false);
        let vec_prop = self.context.metadata_node(&[vec_key.into(), true_val.into()]);
        let self_ref = self.context.metadata_node(&[]);
        let loop_md = self.context.metadata_node(&[self_ref.into(), vec_prop.into()]);
        let kind_id = self.context.get_kind_id("llvm.loop");
        let _ = br.set_metadata(loop_md, kind_id);

        self.builder.position_at_end(exit_bb);
        self.builder.build_return(None).unwrap();

        if let Some(bb) = saved_bb {
            self.builder.position_at_end(bb);
        }
        helper
    }

    pub(super) fn emit_soa_map(
        &self,
        inst: LocalId,
        col_types: &[u8],
        field_idx: usize,
        func_name: Option<&str>,
        kernel: Option<&ComputeKernelIr>,
        unwind_drops: &[LocalId],
        locals: &[Option<BasicValueEnum<'ctx>>],
    ) -> Result<BasicValueEnum<'ctx>, CompileError> {
        let field_count = col_types.len();
        let is_f64_col = col_types[field_idx - 1] == SOA_COL_F64;
        let mapped_is_ptr = matches!(col_types[field_idx - 1], SOA_COL_STR | SOA_COL_BYTES);
        let i64_ty = self.context.i64_type();
        let i32_ty = self.context.i32_type();
        let ptr_ty = self.context.ptr_type(inkwell::AddressSpace::default());
        let inst_ptr_int = self.as_int(self.local_val(locals, inst)?)?;
        let parent_func = self.builder.get_insert_block().unwrap().get_parent().unwrap();
        let is_null = self
            .builder
            .build_int_compare(
                inkwell::IntPredicate::EQ,
                inst_ptr_int,
                i64_ty.const_int(0, false),
                "map_null",
            )
            .unwrap();
        let empty_bb = self.context.append_basic_block(parent_func, "map_empty");
        let body_start_bb = self.context.append_basic_block(parent_func, "map_nonnull");
        let map_done_bb = self.context.append_basic_block(parent_func, "map_done");
        self.builder
            .build_conditional_branch(is_null, empty_bb, body_start_bb)
            .unwrap();

        self.builder.position_at_end(empty_bb);
        let (_, empty_inst_int) =
            self.gen_soa_alloc(i64_ty.const_int(0, false), col_types, unwind_drops, locals)?;
        let empty_exit_bb = self.builder.get_insert_block().unwrap();
        self.builder.build_unconditional_branch(map_done_bb).unwrap();

        self.builder.position_at_end(body_start_bb);
        let inst_ptr = self
            .builder
            .build_int_to_ptr(inst_ptr_int, ptr_ty, "inst_ptr")
            .unwrap();
        let count_val = self.builder.build_load(i64_ty, inst_ptr, "count").unwrap();
        let count = self.as_int(count_val)?;
        let (struct_ptr_raw, new_inst_ptr_int) =
            self.gen_soa_alloc(count, col_types, unwind_drops, locals)?;

        let (col_ptr, _) = self.gen_soa_col_ptr(inst_ptr, field_idx as u64)?;
        let (new_col_ptr, _) =
            self.gen_soa_col_ptr(struct_ptr_raw, field_idx as u64)?;
        let col_elem_ty: BasicTypeEnum = if is_f64_col {
            self.context.f64_type().into()
        } else {
            i64_ty.into()
        };

        let after_map_bb = self.context.append_basic_block(parent_func, "after_map");
        let compute_imported = self.imports.borrow().values().any(|m| m == "compute");

        // Optional GPU offload hook (only when `I compute` is imported and map is pure)
        if compute_imported {
            if let Some(k) = kernel {
                let desc_ptr = self.emit_compute_kernel_desc(k);
                let try_fn_ty = i32_ty.fn_type(
                    &[ptr_ty.into(), ptr_ty.into(), ptr_ty.into(), i64_ty.into()],
                    false,
                );
                let try_fn = self.get_or_add_external_fn("llm_compute_try_map", try_fn_ty);
                let call = self
                    .builder
                    .build_call(
                        try_fn,
                        &[desc_ptr.into(), col_ptr.into(), new_col_ptr.into(), count.into()],
                        "gpu_ok",
                    )
                    .unwrap();
                let ok_i32 = self.get_call_res(call)?.into_int_value();
                let handled = self
                    .builder
                    .build_int_compare(
                        inkwell::IntPredicate::NE,
                        ok_i32,
                        i32_ty.const_int(0, false),
                        "gpu_handled",
                    )
                    .unwrap();
                let cpu_fallback_bb = self.context.append_basic_block(parent_func, "map_cpu_fallback");
                self.builder
                    .build_conditional_branch(handled, after_map_bb, cpu_fallback_bb)
                    .unwrap();
                self.builder.position_at_end(cpu_fallback_bb);
            }
        }

        // Fast SIMD-vectorizable path when mapped callback is pure & non-trapping
        let mut emitted_simd = false;
        if let (Some(k), Some(resolved)) = (kernel, func_name) {
            if !k.may_trap {
                if let Some(function) = self.module.get_function(resolved) {
                    let helper = self.emit_simd_map_helper(function, is_f64_col);
                    self.builder
                        .build_call(
                            helper,
                            &[col_ptr.into(), new_col_ptr.into(), count.into()],
                            "",
                        )
                        .unwrap();
                    self.builder.build_unconditional_branch(after_map_bb).unwrap();
                    emitted_simd = true;
                }
            }
        }

        if !emitted_simd {
            let loop_bb = self.context.append_basic_block(parent_func, "map_loop");
            let loop_body_bb = self.context.append_basic_block(parent_func, "map_body");
            let i_ptr = self.builder.build_alloca(i64_ty, "i").unwrap();
            self.builder
                .build_store(i_ptr, i64_ty.const_int(0, false))
                .unwrap();
            self.builder.build_unconditional_branch(loop_bb).unwrap();

            self.builder.position_at_end(loop_bb);
            let i = self.as_int(self.builder.build_load(i64_ty, i_ptr, "i_val").unwrap())?;
            let cond = self
                .builder
                .build_int_compare(inkwell::IntPredicate::SLT, i, count, "loopcond")
                .unwrap();
            self.builder
                .build_conditional_branch(cond, loop_body_bb, after_map_bb)
                .unwrap();

            self.builder.position_at_end(loop_body_bb);
            let old_val = self.gen_soa_elem_load(col_elem_ty, col_ptr, i);
            let dup_fn =
                self.get_or_add_external_fn("llm_dup", i64_ty.fn_type(&[i64_ty.into()], false));
            let res_val = if let Some(resolved) = func_name {
                let function = self
                    .module
                    .get_function(resolved)
                    .ok_or_else(|| self.err(&format!("E010: Unknown function '{}'", resolved)))?;
                let coerced_arg = match function.get_type().get_param_types().first() {
                    Some(BasicMetadataTypeEnum::FloatType(_)) if !old_val.is_float_value() => self
                        .builder
                        .build_signed_int_to_float(
                            self.as_int(old_val)?,
                            self.context.f64_type(),
                            "map_f64",
                        )
                        .unwrap()
                        .into(),
                    Some(BasicMetadataTypeEnum::IntType(_)) if !old_val.is_int_value() => {
                        self.as_int(old_val)?.into()
                    }
                    _ => old_val,
                };
                let arg_val = if mapped_is_ptr && !self.is_ffi_symbol(resolved) {
                    let c = self
                        .builder
                        .build_call(dup_fn, &[coerced_arg.into()], "map_dup")
                        .unwrap();
                    self.get_call_res(c)?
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
                ))?;
                if is_f64_col && !out.is_float_value() {
                    out = self
                        .builder
                        .build_signed_int_to_float(
                            self.as_int(out)?,
                            self.context.f64_type(),
                            "map_out_f64",
                        )
                        .unwrap()
                        .into();
                } else if !is_f64_col && out.is_float_value() {
                    out = self.as_int(out)?.into();
                }
                out
            } else if mapped_is_ptr {
                let c = self
                    .builder
                    .build_call(dup_fn, &[old_val.into()], "map_copy_dup")
                    .unwrap();
                self.get_call_res(c)?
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
        }

        self.builder.position_at_end(after_map_bb);
        if field_count > 1 {
            let mut ptr_cols: Vec<usize> = Vec::new();
            let byte_len = self
                .builder
                .build_int_mul(count, i64_ty.const_int(8, false), "col_bytes")
                .unwrap();
            for current_idx in 1..=field_count {
                if current_idx == field_idx {
                    continue;
                }
                if matches!(col_types[current_idx - 1], SOA_COL_STR | SOA_COL_BYTES) {
                    ptr_cols.push(current_idx);
                } else {
                    let (src_col, _) = self.gen_soa_col_ptr(inst_ptr, current_idx as u64)?;
                    let (dst_col, _) = self.gen_soa_col_ptr(struct_ptr_raw, current_idx as u64)?;
                    self.builder
                        .build_memcpy(dst_col, 8, src_col, 8, byte_len)
                        .unwrap();
                }
            }
            if !ptr_cols.is_empty() {
                let dup_fn =
                    self.get_or_add_external_fn("llm_dup", i64_ty.fn_type(&[i64_ty.into()], false));
                let mut cached_ptrs: Vec<(PointerValue<'ctx>, PointerValue<'ctx>)> =
                    Vec::with_capacity(ptr_cols.len());
                for &idx in &ptr_cols {
                    let (src_col, _) = self.gen_soa_col_ptr(inst_ptr, idx as u64)?;
                    let (dst_col, _) = self.gen_soa_col_ptr(struct_ptr_raw, idx as u64)?;
                    cached_ptrs.push((src_col, dst_col));
                }

                let copy_loop_bb = self.context.append_basic_block(parent_func, "copy_loop");
                let copy_body_bb = self.context.append_basic_block(parent_func, "copy_body");
                let copy_after_bb = self.context.append_basic_block(parent_func, "after_copy");
                let i_ptr_copy = self.builder.build_alloca(i64_ty, "i_copy").unwrap();
                self.builder
                    .build_store(i_ptr_copy, i64_ty.const_int(0, false))
                    .unwrap();
                self.builder.build_unconditional_branch(copy_loop_bb).unwrap();

                self.builder.position_at_end(copy_loop_bb);
                let ic = self.as_int(self.builder.build_load(i64_ty, i_ptr_copy, "ic_val").unwrap())?;
                let condc = self
                    .builder
                    .build_int_compare(inkwell::IntPredicate::SLT, ic, count, "loopcond_c")
                    .unwrap();
                self.builder
                    .build_conditional_branch(condc, copy_body_bb, copy_after_bb)
                    .unwrap();

                self.builder.position_at_end(copy_body_bb);
                for &(src_col, dst_col) in &cached_ptrs {
                    let val = self.gen_soa_elem_load(i64_ty.into(), src_col, ic);
                    let c = self
                        .builder
                        .build_call(dup_fn, &[val.into()], "copy_dup")
                        .unwrap();
                    let duped = self.get_call_res(c)?;
                    self.gen_soa_elem_store(i64_ty.into(), dst_col, ic, duped);
                }
                let next_ic = self
                    .builder
                    .build_int_add(ic, i64_ty.const_int(1, false), "next_ic")
                    .unwrap();
                self.builder.build_store(i_ptr_copy, next_ic).unwrap();
                self.builder.build_unconditional_branch(copy_loop_bb).unwrap();
                self.builder.position_at_end(copy_after_bb);
            }
        }

        let mapped_exit_bb = self.builder.get_insert_block().unwrap();
        self.builder.build_unconditional_branch(map_done_bb).unwrap();

        self.builder.position_at_end(map_done_bb);
        let phi = self.builder.build_phi(i64_ty, "map_res").unwrap();
        phi.add_incoming(&[(&empty_inst_int, empty_exit_bb), (&new_inst_ptr_int, mapped_exit_bb)]);
        Ok(phi.as_basic_value())
    }

    pub(super) fn emit_soa_filter(
        &self,
        inst: LocalId,
        col_types: &[u8],
        pred_name: Option<&str>,
        unwind_drops: &[LocalId],
        locals: &[Option<BasicValueEnum<'ctx>>],
    ) -> Result<BasicValueEnum<'ctx>, CompileError> {
        let field_is_f64: Vec<bool> = col_types.iter().map(|&t| t == SOA_COL_F64).collect();
        let i64_ty = self.context.i64_type();
        let ptr_ty = self.context.ptr_type(inkwell::AddressSpace::default());
        let inst_ptr_int = self.as_int(self.local_val(locals, inst)?)?;
        let parent_func = self.builder.get_insert_block().unwrap().get_parent().unwrap();
        let is_null = self
            .builder
            .build_int_compare(
                inkwell::IntPredicate::EQ,
                inst_ptr_int,
                i64_ty.const_int(0, false),
                "flt_null",
            )
            .unwrap();
        let empty_bb = self.context.append_basic_block(parent_func, "flt_empty");
        let nonnull_bb = self.context.append_basic_block(parent_func, "flt_nonnull");
        let flt_done_bb = self.context.append_basic_block(parent_func, "flt_done");
        self.builder
            .build_conditional_branch(is_null, empty_bb, nonnull_bb)
            .unwrap();

        self.builder.position_at_end(empty_bb);
        let (_, empty_inst_int) =
            self.gen_soa_alloc(i64_ty.const_int(0, false), col_types, unwind_drops, locals)?;
        let empty_exit_bb = self.builder.get_insert_block().unwrap();
        self.builder.build_unconditional_branch(flt_done_bb).unwrap();

        self.builder.position_at_end(nonnull_bb);
        let inst_ptr = self
            .builder
            .build_int_to_ptr(inst_ptr_int, ptr_ty, "inst_ptr")
            .unwrap();
        let count_val = self.builder.build_load(i64_ty, inst_ptr, "count").unwrap();
        let count = self.as_int(count_val)?;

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
        let i = self.as_int(self.builder.build_load(i64_ty, i_ptr, "i_val").unwrap())?;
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
        let row_vals = self.gen_soa_row_load(inst_ptr, &field_is_f64, i)?;
        let matched =
            self.gen_soa_predicate(pred_name, col_types, &row_vals, unwind_drops, locals, &[])?;
        let cur_matching = self.as_int(
            self.builder
                .build_load(i64_ty, matching_count_ptr, "c")
                .unwrap(),
        )?;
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
        )?;
        let (struct_ptr_raw, new_inst_ptr_int) =
            self.gen_soa_alloc(final_matching_count, col_types, unwind_drops, locals)?;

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
        let i2 = self.as_int(self.builder.build_load(i64_ty, i_ptr, "i_val").unwrap())?;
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
        let row_vals2 = self.gen_soa_row_load(inst_ptr, &field_is_f64, i2)?;
        let extra = [new_inst_ptr_int.into()];
        let matched2 =
            self.gen_soa_predicate(pred_name, col_types, &row_vals2, unwind_drops, locals, &extra)?;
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
        )?;
        let dst_oob = self
            .builder
            .build_int_compare(
                inkwell::IntPredicate::UGE,
                dst_idx,
                final_matching_count,
                "flt_dst_oob",
            )
            .unwrap();
        let extra = [new_inst_ptr_int.into()];
        self.emit_panic_if(
            dst_oob,
            "SoA filter predicate returned inconsistent results across passes",
            unwind_drops,
            locals,
            &extra,
        );
        let dup_fn =
            self.get_or_add_external_fn("llm_dup", i64_ty.fn_type(&[i64_ty.into()], false));
        for (idx, &ct) in col_types.iter().enumerate() {
            let (dst_col, _) = self.gen_soa_col_ptr(struct_ptr_raw, (idx + 1) as u64)?;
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
                self.get_call_res(c)?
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
        let final_dst_idx = self.as_int(
            self.builder
                .build_load(i64_ty, next_dst_idx_ptr, "final_d")
                .unwrap(),
        )?;
        let dst_underflow = self
            .builder
            .build_int_compare(
                inkwell::IntPredicate::NE,
                final_dst_idx,
                final_matching_count,
                "flt_dst_underflow",
            )
            .unwrap();
        let extra = [new_inst_ptr_int.into()];
        self.emit_panic_if(
            dst_underflow,
            "SoA filter predicate returned inconsistent results across passes",
            unwind_drops,
            locals,
            &extra,
        );
        let flt_exit_bb = self.builder.get_insert_block().unwrap();
        self.builder.build_unconditional_branch(flt_done_bb).unwrap();

        self.builder.position_at_end(flt_done_bb);
        let phi = self.builder.build_phi(i64_ty, "flt_res").unwrap();
        phi.add_incoming(&[(&empty_inst_int, empty_exit_bb), (&new_inst_ptr_int, flt_exit_bb)]);
        Ok(phi.as_basic_value())
    }
}
