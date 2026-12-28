use crate::compiler::codegen::CodeGen;
use crate::compiler::error::CompileError;
use crate::compiler::hir::{LocalId, SOA_COL_BYTES, SOA_COL_STR};
use inkwell::types::{BasicMetadataTypeEnum, BasicTypeEnum};
use inkwell::values::{BasicValue, BasicValueEnum, IntValue, PointerValue};

// SoA (structure-of-arrays) codegen shared by the Soa* HIR arms in expr.rs.
// Descriptor layout: [count, col_ptr_0, col_ptr_1, ...] preceded by LlmSoaPrefix
// (32 bytes) and followed by `field_count` column type tags (`SOA_COL_*`).

impl<'ctx> CodeGen<'ctx> {
    pub(crate) fn gen_soa_col_types_global(&self, col_types: &[u8]) -> PointerValue<'ctx> {
        let ptr_type = self.context.ptr_type(inkwell::AddressSpace::default());
        if col_types.is_empty() {
            return ptr_type.const_null();
        }
        let hex: String = col_types.iter().map(|b| format!("{:02x}", b)).collect();
        let name = format!("__llm_soa_ct_{}", hex);
        let global = if let Some(g) = self.module.get_global(&name) {
            g
        } else {
            let i8_ty = self.context.i8_type();
            let elems: Vec<_> = col_types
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

    /// Allocate a refcounted `RT_TYPE_SOA` instance for `col_types.len()`
    /// columns of `count` elements via `llm_soa_alloc`. Returns the descriptor
    /// as (raw pointer, same pointer as i64).
    pub fn gen_soa_alloc(
        &self,
        count: IntValue<'ctx>,
        col_types: &[u8],
        unwind_drops: &[LocalId],
        locals: &[Option<BasicValueEnum<'ctx>>],
    ) -> Result<(PointerValue<'ctx>, IntValue<'ctx>), CompileError> {
        let i64_type = self.context.i64_type();
        let ptr_type = self.context.ptr_type(inkwell::AddressSpace::default());
        let alloc_fn_type =
            ptr_type.fn_type(&[i64_type.into(), i64_type.into(), ptr_type.into()], false);
        let alloc_fn = self.get_or_add_external_fn("llm_soa_alloc", alloc_fn_type);

        let nfields = i64_type.const_int(col_types.len() as u64, false);
        let col_types_ptr = self.gen_soa_col_types_global(col_types);
        let call = self
            .builder
            .build_call(
                alloc_fn,
                &[count.into(), nfields.into(), col_types_ptr.into()],
                "struct_ptr_raw",
            )
            .unwrap();
        let struct_ptr_raw = self.get_call_res(call)?.into_pointer_value();
        let struct_ptr_int = self
            .builder
            .build_ptr_to_int(struct_ptr_raw, i64_type, "struct_ptr")
            .unwrap();
        let is_null = self
            .builder
            .build_int_compare(
                inkwell::IntPredicate::EQ,
                struct_ptr_int,
                i64_type.const_int(0, false),
                "soa_null",
            )
            .unwrap();
        self.emit_panic_if(
            is_null,
            "shape allocation failed (negative count or out of memory)",
            unwind_drops,
            locals,
            &[],
        );
        Ok((struct_ptr_raw, struct_ptr_int))
    }

    /// Load column `field_idx`'s base pointer out of a SoA descriptor.
    /// Returns (pointer, i64) forms of the column base.
    pub fn gen_soa_col_ptr(
        &self,
        struct_ptr: PointerValue<'ctx>,
        field_idx: u64,
    ) -> Result<(PointerValue<'ctx>, IntValue<'ctx>), CompileError> {
        let i64_type = self.context.i64_type();
        let col_ptr_ptr = self.build_gep_i64(struct_ptr, field_idx, "col_ptr_ptr");
        let col_ptr_int_val = self
            .builder
            .build_load(i64_type, col_ptr_ptr, "col_ptr_int")
            .unwrap();
        let col_ptr_int = self.as_int(col_ptr_int_val)?;
        let col_ptr = self
            .builder
            .build_int_to_ptr(
                col_ptr_int,
                self.context.ptr_type(inkwell::AddressSpace::default()),
                "col_ptr",
            )
            .unwrap();
        Ok((col_ptr, col_ptr_int))
    }

    /// 8-byte-aligned element load from `col_ptr[index]`.
    pub fn gen_soa_elem_load(
        &self,
        elem_type: BasicTypeEnum<'ctx>,
        col_ptr: PointerValue<'ctx>,
        index: IntValue<'ctx>,
    ) -> BasicValueEnum<'ctx> {
        let gep = self.build_gep_elem(elem_type, col_ptr, index, "gep");
        let loaded = self.builder.build_load(elem_type, gep, "load").unwrap();
        if let Some(inst) = loaded.as_instruction_value() {
            inst.set_alignment(8).unwrap();
        }
        loaded
    }

    /// 8-byte-aligned element store to `col_ptr[index]`.
    pub fn gen_soa_elem_store(
        &self,
        elem_type: BasicTypeEnum<'ctx>,
        col_ptr: PointerValue<'ctx>,
        index: IntValue<'ctx>,
        value: BasicValueEnum<'ctx>,
    ) {
        let gep = self.build_gep_elem(elem_type, col_ptr, index, "gep");
        let store = self.builder.build_store(gep, value).unwrap();
        store.set_alignment(8).unwrap();
    }

    /// Load one logical row — every field at `index` — from a SoA instance.
    pub fn gen_soa_row_load(
        &self,
        inst_ptr: PointerValue<'ctx>,
        field_is_f64: &[bool],
        index: IntValue<'ctx>,
    ) -> Result<Vec<BasicValueEnum<'ctx>>, CompileError> {
        field_is_f64
            .iter()
            .enumerate()
            .map(|(idx, &is_f64)| {
                let (col_ptr, _) = self.gen_soa_col_ptr(inst_ptr, (idx + 1) as u64)?;
                let llvm_type: BasicTypeEnum = if is_f64 {
                    self.context.f64_type().into()
                } else {
                    self.context.i64_type().into()
                };
                Ok(self.gen_soa_elem_load(llvm_type, col_ptr, index))
            })
            .collect()
    }

    /// Evaluate a Filter predicate on one row: calls `pred_name` with the row
    /// values and returns an i1 that is true when the row matches.
    pub fn gen_soa_predicate(
        &self,
        pred_name: Option<&str>,
        col_types: &[u8],
        row_vals: &[BasicValueEnum<'ctx>],
        unwind_drops: &[LocalId],
        locals: &[Option<BasicValueEnum<'ctx>>],
        extra: &[BasicValueEnum<'ctx>],
    ) -> Result<IntValue<'ctx>, CompileError> {
        if let Some(resolved) = pred_name {
            let function = self
                .module
                .get_function(resolved)
                .ok_or_else(|| self.err_msg("E010", format!("unknown function '{}'", resolved)))?;
            let param_types = function.get_type().get_param_types();
            let i64_ty = self.context.i64_type();
            let mut coerced: Vec<BasicValueEnum<'ctx>> = Vec::with_capacity(row_vals.len());
            for (i, &val) in row_vals.iter().enumerate() {
                let v = match param_types.get(i).copied() {
                    Some(BasicMetadataTypeEnum::FloatType(_)) if !val.is_float_value() => self
                        .builder
                        .build_signed_int_to_float(
                            self.as_int(val)?,
                            self.context.f64_type(),
                            "pred_f64",
                        )
                        .unwrap()
                        .into(),
                    Some(BasicMetadataTypeEnum::IntType(_)) if !val.is_int_value() => {
                        self.as_int(val)?.into()
                    }
                    _ => val,
                };
                if !self.is_ffi_symbol(resolved)
                    && matches!(col_types.get(i).copied(), Some(SOA_COL_STR | SOA_COL_BYTES))
                {
                    let dup_fn = self.get_or_add_external_fn(
                        "llm_dup",
                        i64_ty.fn_type(&[i64_ty.into()], false),
                    );
                    let call = self.builder.build_call(dup_fn, &[v.into()], "pred_dup").unwrap();
                    coerced.push(self.get_call_res(call)?);
                } else {
                    coerced.push(v);
                }
            }
            let res_val = self.get_call_res(self.build_unwinding_call(
                function,
                &coerced,
                "pred",
                unwind_drops,
                locals,
                extra,
            ))?;
            let res = self.as_int(res_val)?;
            Ok(self
                .builder
                .build_int_compare(
                    inkwell::IntPredicate::NE,
                    res,
                    self.context.i64_type().const_int(0, false),
                    "is_matched",
                )
                .unwrap())
        } else {
            Ok(self.context.bool_type().const_int(1, false))
        }
    }
}
