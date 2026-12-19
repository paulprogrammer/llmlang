use crate::compiler::codegen::CodeGen;
use crate::compiler::hir::{DropKind, UnwindDrop};
use inkwell::types::{BasicMetadataTypeEnum, BasicTypeEnum};
use inkwell::values::{BasicValue, BasicValueEnum, IntValue, PointerValue};

// SoA (structure-of-arrays) codegen shared by the Soa* HIR arms in expr.rs.
// Descriptor layout: [count, col_ptr_0, col_ptr_1, ...], one SOA_SLOT_BYTES
// slot per entry; each column is a `count`-element array of SOA_SLOT_BYTES slots.
const SOA_SLOT_BYTES: u64 = 8;

impl<'ctx> CodeGen<'ctx> {
    /// Allocate a SoA instance for `n_fields` columns of `count` elements
    /// and store the populated descriptor. Returns the descriptor as
    /// (raw pointer, same pointer as i64).
    pub fn gen_soa_alloc(
        &self,
        count: IntValue<'ctx>,
        n_fields: usize,
    ) -> (PointerValue<'ctx>, IntValue<'ctx>) {
        let i64_type = self.context.i64_type();
        let alloc_fn_type = self
            .context
            .ptr_type(inkwell::AddressSpace::default())
            .fn_type(&[i64_type.into()], false);
        let alloc_fn = self.get_or_add_external_fn("llm_alloc", alloc_fn_type);

        let mut members: Vec<BasicValueEnum<'ctx>> = Vec::new();
        members.push(count.into());
        for _ in 0..n_fields {
            let size_bytes = self
                .builder
                .build_int_mul(count, i64_type.const_int(SOA_SLOT_BYTES, false), "size")
                .unwrap();
            let call = self
                .builder
                .build_call(alloc_fn, &[size_bytes.into()], "col_ptr_raw")
                .unwrap();
            let ptr_val = self.get_call_res(call);
            let ptr = self
                .builder
                .build_ptr_to_int(ptr_val.into_pointer_value(), i64_type, "col_ptr")
                .unwrap();
            members.push(ptr.into());
        }
        let struct_size = (members.len() as u64) * SOA_SLOT_BYTES;
        let call = self
            .builder
            .build_call(
                alloc_fn,
                &[i64_type.const_int(struct_size, false).into()],
                "struct_ptr_raw",
            )
            .unwrap();
        let struct_ptr_raw = self.get_call_res(call).into_pointer_value();
        let struct_ptr_int = self
            .builder
            .build_ptr_to_int(struct_ptr_raw, i64_type, "struct_ptr")
            .unwrap();
        for (i, val) in members.into_iter().enumerate() {
            let member_ptr = self.build_gep_i64(struct_ptr_raw, i as u64, "member_ptr");
            self.builder.build_store(member_ptr, val).unwrap();
        }
        (struct_ptr_raw, struct_ptr_int)
    }

    /// Load column `field_idx`'s base pointer out of a SoA descriptor.
    /// Returns (pointer, i64) forms of the column base.
    pub fn gen_soa_col_ptr(
        &self,
        struct_ptr: PointerValue<'ctx>,
        field_idx: u64,
    ) -> (PointerValue<'ctx>, IntValue<'ctx>) {
        let i64_type = self.context.i64_type();
        let col_ptr_ptr = self.build_gep_i64(struct_ptr, field_idx, "col_ptr_ptr");
        let col_ptr_int_val = self
            .builder
            .build_load(i64_type, col_ptr_ptr, "col_ptr_int")
            .unwrap();
        let col_ptr_int = self.as_int(col_ptr_int_val);
        let col_ptr = self
            .builder
            .build_int_to_ptr(
                col_ptr_int,
                self.context.ptr_type(inkwell::AddressSpace::default()),
                "col_ptr",
            )
            .unwrap();
        (col_ptr, col_ptr_int)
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
    ) -> Vec<BasicValueEnum<'ctx>> {
        field_is_f64
            .iter()
            .enumerate()
            .map(|(idx, &is_f64)| {
                let (col_ptr, _) = self.gen_soa_col_ptr(inst_ptr, (idx + 1) as u64);
                let llvm_type: BasicTypeEnum = if is_f64 {
                    self.context.f64_type().into()
                } else {
                    self.context.i64_type().into()
                };
                self.gen_soa_elem_load(llvm_type, col_ptr, index)
            })
            .collect()
    }

    /// Evaluate a Filter predicate on one row: calls `pred_name` with the row
    /// values and returns an i1 that is true when the row matches.
    pub fn gen_soa_predicate(
        &self,
        pred_name: Option<&str>,
        row_vals: &[BasicValueEnum<'ctx>],
        unwind_drops: &[UnwindDrop],
        locals: &[Option<BasicValueEnum<'ctx>>],
        extra: &[(BasicValueEnum<'ctx>, DropKind)],
    ) -> IntValue<'ctx> {
        if let Some(resolved) = pred_name {
            let function = self.module.get_function(resolved).expect("E010");
            let param_types = function.get_type().get_param_types();
            let coerced: Vec<BasicValueEnum<'ctx>> = row_vals
                .iter()
                .enumerate()
                .map(|(i, &val)| match param_types.get(i).copied() {
                    Some(BasicMetadataTypeEnum::FloatType(_)) if !val.is_float_value() => self
                        .builder
                        .build_signed_int_to_float(
                            self.as_int(val),
                            self.context.f64_type(),
                            "pred_f64",
                        )
                        .unwrap()
                        .into(),
                    Some(BasicMetadataTypeEnum::IntType(_)) if !val.is_int_value() => {
                        self.as_int(val).into()
                    }
                    _ => val,
                })
                .collect();
            let res_val = self.get_call_res(self.build_unwinding_call(
                function,
                &coerced,
                "pred",
                unwind_drops,
                locals,
                extra,
            ));
            let res = self.as_int(res_val);
            self.builder
                .build_int_compare(
                    inkwell::IntPredicate::NE,
                    res,
                    self.context.i64_type().const_int(0, false),
                    "is_matched",
                )
                .unwrap()
        } else {
            self.context.bool_type().const_int(1, false)
        }
    }
}
