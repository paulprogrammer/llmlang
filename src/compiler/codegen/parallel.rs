use crate::compiler::ast::Expr;
use crate::compiler::codegen::{CodeGen, StackItem, VariableState};
use inkwell::values::{FunctionValue, BasicValueEnum};
use std::collections::HashMap;

impl<'ctx> CodeGen<'ctx> {
    pub fn gen_parallel_expr(&self, expr: &Expr, stack: &mut Vec<StackItem<'ctx>>, expand_map: &HashMap<String, usize>) -> (BasicValueEnum<'ctx>, bool) {
        let mut captures = Vec::with_capacity(stack.len());
        for (i, item) in stack.iter().enumerate() {
            let live = item.state == VariableState::Available || item.state == VariableState::Borrowed;
            captures.push((i, item.value, item.shape.clone(), item.is_ptr, item.known_non_ptr, live));
        }

        let i64_ptr = self.context.ptr_type(inkwell::AddressSpace::default());
        let task_fn_type = self.context.i64_type().fn_type(&[i64_ptr.into()], false);
        let task_id = self.next_synth_id();
        let task_name = format!("parallel_task_{}", task_id);
        let task_fn = self.module.add_function(&task_name, task_fn_type, None);
        let entry = self.context.append_basic_block(task_fn, "entry");
        
        let current_bb = self.builder.get_insert_block().unwrap();
        self.builder.position_at_end(entry);

        let env_ptr = task_fn.get_nth_param(0).unwrap().into_pointer_value();
        let mut task_stack = Vec::with_capacity(captures.len());
        for (i, (_orig_idx, orig_val, shape, is_ptr, known_non_ptr, live)) in captures.iter().enumerate() {
            if !live {
                task_stack.push(StackItem {
                    value: self.context.i64_type().const_zero().into(),
                    state: VariableState::Moved,
                    shape: shape.clone(),
                    is_ptr: *is_ptr,
                    owned: false,
                    known_non_ptr: *known_non_ptr,
                });
                continue;
            }
            let member_ptr = self.build_gep_i64(env_ptr, i as u64, "cap");
            let loaded = self.builder.build_load(self.context.i64_type(), member_ptr, "val").unwrap();
            let loaded = if orig_val.is_float_value() {
                self.builder.build_bit_cast(loaded, self.context.f64_type(), "cap_i2f").unwrap()
            } else {
                loaded
            };
            task_stack.push(StackItem { value: loaded, state: VariableState::Borrowed, shape: shape.clone(), is_ptr: *is_ptr, owned: false, known_non_ptr: *known_non_ptr });
        }

        let old_depth = self.parallel_depth.get();
        self.parallel_depth.set(old_depth + 1);
        // A separate function: the enclosing expression's held temporaries
        // live in the caller's frame, not this one.
        let outer_holds = self.pending_owned.replace(Vec::new());
        let res = self.gen_expr(expr, &mut task_stack, expand_map);
        *self.pending_owned.borrow_mut() = outer_holds;
        self.parallel_depth.set(old_depth);
        let res_is_f64 = res.is_float_value();
        let res_i64: BasicValueEnum<'ctx> = if res_is_f64 {
            self.builder.build_bit_cast(res, self.context.i64_type(), "par_f2i").unwrap()
        } else {
            self.as_int(res).into()
        };
        self.builder.build_return(Some(&res_i64)).unwrap();
        self.builder.position_at_end(current_bb);

        let env_alloc = self.builder.build_array_alloca(self.context.i64_type(), self.context.i64_type().const_int(captures.len() as u64, false), "env").unwrap();
        for (i, (_orig_idx, val, _shape, _is_ptr, _known_non_ptr, live)) in captures.iter().enumerate() {
            if !live {
                continue;
            }
            let member_ptr = self.build_gep_i64(env_alloc, i as u64, "cap_store");
            let stored: BasicValueEnum<'ctx> = if val.is_float_value() {
                self.builder.build_bit_cast(*val, self.context.i64_type(), "cap_f2i").unwrap()
            } else {
                *val
            };
            self.builder.build_store(member_ptr, stored).unwrap();
        }

        let fork_fn_type = self.context.i64_type().fn_type(&[self.context.i64_type().into(), self.context.i64_type().into()], false);
        let fork_fn = self.get_or_add_external_fn("llm_fork", fork_fn_type);
        let fn_int = self.builder.build_ptr_to_int(task_fn.as_global_value().as_pointer_value(), self.context.i64_type(), "fn_ptr").unwrap();
        let env_int = self.builder.build_ptr_to_int(env_alloc, self.context.i64_type(), "env_ptr").unwrap();
        let call = self.builder.build_call(fork_fn, &[fn_int.into(), env_int.into()], "handle").unwrap();
        (self.get_call_res(call), res_is_f64)
    }

    pub fn gen_trap_sub_fn(&self, expr: &Expr, _stack: &mut Vec<StackItem<'ctx>>, expand_map: &HashMap<String, usize>, captures: &[(usize, BasicValueEnum<'ctx>, Option<String>, bool, bool, bool)], name: &str, whole_owned: bool) -> (FunctionValue<'ctx>, bool) {
        let i64_ptr = self.context.ptr_type(inkwell::AddressSpace::default());
        let task_fn_type = self.context.i64_type().fn_type(&[i64_ptr.into()], false);
        let task_fn = self.module.add_function(name, task_fn_type, None);
        let entry = self.context.append_basic_block(task_fn, "entry");
        
        let current_bb = self.builder.get_insert_block().unwrap();
        self.builder.position_at_end(entry);

        let env_ptr = task_fn.get_nth_param(0).unwrap().into_pointer_value();
        let mut task_stack = Vec::with_capacity(captures.len());
        for (i, (_orig_idx, orig_val, shape, is_ptr, known_non_ptr, live)) in captures.iter().enumerate() {
            if !live {
                task_stack.push(StackItem {
                    value: self.context.i64_type().const_zero().into(),
                    state: VariableState::Moved,
                    shape: shape.clone(),
                    is_ptr: *is_ptr,
                    owned: false,
                    known_non_ptr: *known_non_ptr,
                });
                continue;
            }
            let member_ptr = self.build_gep_i64(env_ptr, i as u64, "cap");
            let loaded = self.builder.build_load(self.context.i64_type(), member_ptr, "val").unwrap();
            let loaded = if orig_val.is_float_value() {
                self.builder.build_bit_cast(loaded, self.context.f64_type(), "cap_i2f").unwrap()
            } else {
                loaded
            };
            task_stack.push(StackItem { value: loaded, state: VariableState::Borrowed, shape: shape.clone(), is_ptr: *is_ptr, owned: false, known_non_ptr: *known_non_ptr });
        }

        // A separate function: the enclosing expression's held temporaries
        // live in the caller's frame, not this one.
        let outer_holds = self.pending_owned.replace(Vec::new());
        let mut res = self.gen_expr(expr, &mut task_stack, expand_map);
        *self.pending_owned.borrow_mut() = outer_holds;
        if whole_owned
            && res.is_int_value()
            && self.infer_shape(expr, &task_stack).is_none()
            && !self.is_owned_ptr(expr, &task_stack)
            && !self.is_known_non_ptr(expr, &task_stack)
        {
            res = self.own_branch_value(res, false);
        }
        for item in task_stack {
            if item.state == VariableState::Available {
                self.emit_auto_drop(item.value, item.shape.as_deref(), item.is_ptr);
            }
        }
        let is_f64 = res.is_float_value();
        let ret_i64: BasicValueEnum<'ctx> = if is_f64 {
            self.builder.build_bit_cast(res, self.context.i64_type(), "trap_f2i").unwrap()
        } else {
            self.as_int(res).into()
        };
        self.builder.build_return(Some(&ret_i64)).unwrap();
        self.builder.position_at_end(current_bb);
        (task_fn, is_f64)
    }
}
