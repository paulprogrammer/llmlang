use crate::compiler::codegen::CodeGen;
use crate::compiler::error::CompileError;
use crate::compiler::hir::{Capture, HirBlock};
use inkwell::values::{BasicValueEnum, FunctionValue, IntValue};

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
}
