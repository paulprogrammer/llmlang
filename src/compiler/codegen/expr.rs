use crate::compiler::ast::{Expr, FieldType};
use crate::compiler::lexer::Token;
use crate::compiler::codegen::{CodeGen, StackItem, VariableState};
use inkwell::values::BasicValueEnum;
use std::collections::HashMap;

impl<'ctx> CodeGen<'ctx> {
    pub fn gen_expr(&self, expr: &Expr, stack: &mut Vec<StackItem<'ctx>>, expand_map: &HashMap<String, usize>) -> BasicValueEnum<'ctx> {
        match expr {
            Expr::Integer(i) => self.context.i64_type().const_int(*i as u64, false).into(),
            Expr::Float(f) => self.context.f64_type().const_float(*f).into(),
            Expr::String(s) => self.gen_string_constant(s),
            Expr::Identifier(name) => {
                let resolved = self.resolve_func_name(name);
                if let Some(func) = self.module.get_function(&resolved) {
                    func.as_global_value().as_pointer_value().into()
                } else if let Some(func) = self.module.get_function(name) {
                    func.as_global_value().as_pointer_value().into()
                } else {
                    panic!("E013: Unknown identifier {}", name);
                }
            }
            Expr::DeBruijn(index) => {
                if *index >= stack.len() {
                    panic!("E003");
                }
                let actual_index = stack.len() - 1 - index;
                let item = stack.get(actual_index).expect("E003");
                if item.state == VariableState::Moved {
                    panic!("E004");
                }
                item.value
            }
            Expr::BinaryOp(op, left, right) => {
                let parallel_threshold = self.config.parallel_threshold;
                let mut left_handle = None;
                if self.parallel_depth.get() < self.max_parallel_depth && self.has_sufficient_stack() && left.is_pure() && left.complexity() > parallel_threshold {
                    left_handle = Some(self.gen_parallel_expr(left, stack, expand_map));
                }
                let lhs_val = if let Some((handle, is_f64)) = left_handle {
                    let join_fn_type = self.context.i64_type().fn_type(&[self.context.i64_type().into()], false);
                    let join_fn = self.get_or_add_external_fn("llm_join", join_fn_type);
                    let call = self.build_unwinding_call(join_fn, &[handle.into()], "join_res", stack, &[]);
                    let raw = self.get_call_res(call);
                    if is_f64 {
                        self.builder.build_bit_cast(raw, self.context.f64_type(), "join_f64").unwrap()
                    } else {
                        raw
                    }
                } else {
                    self.gen_expr(left, stack, expand_map)
                };
                let operand_hold = self.hold_depth();
                self.hold_operand(left, lhs_val, stack);
                let rhs_val = self.gen_expr(right, stack, expand_map);
                self.release_hold(operand_hold);

                let res: BasicValueEnum<'ctx> = if lhs_val.is_float_value() || rhs_val.is_float_value() {
                    let lhs = if lhs_val.is_int_value() {
                        self.builder.build_signed_int_to_float(lhs_val.into_int_value(), self.context.f64_type(), "fpromote").unwrap()
                    } else {
                        lhs_val.into_float_value()
                    };
                    let rhs = if rhs_val.is_int_value() {
                        self.builder.build_signed_int_to_float(rhs_val.into_int_value(), self.context.f64_type(), "fpromote").unwrap()
                    } else {
                        rhs_val.into_float_value()
                    };

                    match op {
                        Token::Add => self.builder.build_float_add(lhs, rhs, "fadd").unwrap().into(),
                        Token::Sub => self.builder.build_float_sub(lhs, rhs, "fsub").unwrap().into(),
                        Token::Mul => self.builder.build_float_mul(lhs, rhs, "fmul").unwrap().into(),
                        Token::Div => self.builder.build_float_div(lhs, rhs, "fdiv").unwrap().into(),
                        Token::Eq => {
                            let cmp = self.builder.build_float_compare(inkwell::FloatPredicate::OEQ, lhs, rhs, "feq").unwrap();
                            self.builder.build_int_z_extend(cmp, self.context.i64_type(), "zext").unwrap().into()
                        }
                        Token::Lt => {
                            let cmp = self.builder.build_float_compare(inkwell::FloatPredicate::OLT, lhs, rhs, "flt").unwrap();
                            self.builder.build_int_z_extend(cmp, self.context.i64_type(), "zext").unwrap().into()
                        }
                        Token::Gt => {
                            let cmp = self.builder.build_float_compare(inkwell::FloatPredicate::OGT, lhs, rhs, "fgt").unwrap();
                            self.builder.build_int_z_extend(cmp, self.context.i64_type(), "zext").unwrap().into()
                        }
                        _ => panic!("E008"),
                    }
                } else {
                    let lhs = self.as_int(lhs_val);
                    let rhs = self.as_int(rhs_val);
                    match op {
                        Token::Add => self.builder.build_int_add(lhs, rhs, "add").unwrap().into(),
                        Token::Sub => self.builder.build_int_sub(lhs, rhs, "sub").unwrap().into(),
                        Token::Mul => self.builder.build_int_mul(lhs, rhs, "mul").unwrap().into(),
                        Token::Div => self.builder.build_int_signed_div(lhs, rhs, "div").unwrap().into(),
                        Token::Eq => {
                            let cmp = self.builder.build_int_compare(inkwell::IntPredicate::EQ, lhs, rhs, "eq").unwrap();
                            self.builder.build_int_z_extend(cmp, self.context.i64_type(), "zext").unwrap().into()
                        }
                        Token::Lt => {
                            let cmp = self.builder.build_int_compare(inkwell::IntPredicate::SLT, lhs, rhs, "lt").unwrap();
                            self.builder.build_int_z_extend(cmp, self.context.i64_type(), "zext").unwrap().into()
                        }
                        Token::Gt => {
                            let cmp = self.builder.build_int_compare(inkwell::IntPredicate::SGT, lhs, rhs, "gt").unwrap();
                            self.builder.build_int_z_extend(cmp, self.context.i64_type(), "zext").unwrap().into()
                        }
                        Token::BitAnd => self.builder.build_and(lhs, rhs, "and").unwrap().into(),
                        Token::BitOr => self.builder.build_or(lhs, rhs, "or").unwrap().into(),
                        Token::BitXor => self.builder.build_xor(lhs, rhs, "xor").unwrap().into(),
                        _ => panic!("E008"),
                    }
                };
                self.maybe_drop_val(left, lhs_val, stack);
                self.maybe_drop_val(right, rhs_val, stack);
                res
            }
            Expr::Move(inner) => {
                if let Expr::DeBruijn(index) = **inner {
                    let actual_index = stack.len() - 1 - index;
                    let val = {
                        let item = stack.get_mut(actual_index).expect("E003");
                        if item.state == VariableState::Moved {
                            panic!("E005");
                        }
                        if item.state == VariableState::Borrowed {
                            panic!("E016");
                        }
                        item.state = VariableState::Moved;
                        item.value
                    };
                    val
                } else if let Expr::Expand(name) = &**inner {
                    let index = *expand_map.get(name).expect("E013");
                    let item = stack.get_mut(index).expect("E003");
                    if item.state == VariableState::Moved {
                        panic!("E005");
                    }
                    if item.state == VariableState::Borrowed {
                        panic!("E016");
                    }
                    item.state = VariableState::Moved;
                    item.value
                } else {
                    self.gen_expr(inner, stack, expand_map)
                }
            }
            Expr::Borrow(inner) | Expr::MutBorrow(inner) => self.gen_expr(inner, stack, expand_map),
            Expr::New(shape_name, count_expr) => {
                let count_val = self.gen_expr(count_expr, stack, expand_map);
                let count = self.as_int(count_val);
                let n_fields = self.shapes.borrow().get(shape_name).expect("E006").len();
                let (_, struct_ptr_int) = self.gen_soa_alloc(count, n_fields);
                struct_ptr_int.into()
            }
            Expr::Get(instance_expr, field_name, index_expr) => {
                let struct_ptr_val = self.gen_expr(instance_expr, stack, expand_map);
                let struct_ptr_int = self.as_int(struct_ptr_val);
                let struct_ptr = self.builder.build_int_to_ptr(struct_ptr_int, self.context.ptr_type(inkwell::AddressSpace::default()), "struct_ptr").unwrap();
                let operand_hold = self.hold_depth();
                self.hold_operand(instance_expr, struct_ptr_val, stack);
                let index_val = self.gen_expr(index_expr, stack, expand_map);
                self.release_hold(operand_hold);
                let index = self.as_int(index_val);
                let (field_idx, field_type_name) = self.resolve_soa_field(instance_expr, field_name, stack);
                // A typed f64 field holds IEEE bits: load it as a double.
                let inferred = self.infer_shape(instance_expr, stack);
                let llvm_field_type = if self.field_type_at(inferred.as_deref(), field_idx as usize) == Some(FieldType::F64) {
                    self.context.f64_type().into()
                } else {
                    self.get_llvm_type(&field_type_name)
                };
                let (col_ptr, _) = self.gen_soa_col_ptr(struct_ptr, field_idx);
                let loaded = self.gen_soa_elem_load(llvm_field_type, col_ptr, index);
                self.maybe_drop_val(instance_expr, struct_ptr_val, stack);
                self.maybe_drop_val(index_expr, index_val, stack);
                loaded
            }
            Expr::Set(instance_expr, field_name, index_expr, value_expr) => {
                let struct_ptr_val = self.gen_expr(instance_expr, stack, expand_map);
                let struct_ptr_int = self.as_int(struct_ptr_val);
                let struct_ptr = self.builder.build_int_to_ptr(struct_ptr_int, self.context.ptr_type(inkwell::AddressSpace::default()), "struct_ptr").unwrap();
                let operand_hold = self.hold_depth();
                self.hold_operand(instance_expr, struct_ptr_val, stack);
                let index_val = self.gen_expr(index_expr, stack, expand_map);
                let index = self.as_int(index_val);
                let value = self.gen_expr(value_expr, stack, expand_map);
                self.release_hold(operand_hold);
                let (field_idx, field_type_name) = self.resolve_soa_field(instance_expr, field_name, stack);
                // A typed f64 field holds IEEE bits; an integer value (a
                // parameter, say) is converted rather than stored raw.
                let inferred = self.infer_shape(instance_expr, stack);
                let (llvm_field_type, value) = if self.field_type_at(inferred.as_deref(), field_idx as usize) == Some(FieldType::F64) {
                    let v = if value.is_int_value() {
                        self.builder.build_signed_int_to_float(value.into_int_value(), self.context.f64_type(), "to_f64").unwrap().into()
                    } else if value.is_pointer_value() {
                        let i = self.as_int(value);
                        self.builder.build_signed_int_to_float(i, self.context.f64_type(), "to_f64").unwrap().into()
                    } else {
                        value
                    };
                    (self.context.f64_type().into(), v)
                } else {
                    (self.get_llvm_type(&field_type_name), value)
                };
                let (col_ptr, _) = self.gen_soa_col_ptr(struct_ptr, field_idx);
                // The instance owns what S stores when it is a runtime
                // string or buffer: a fresh or moved owned value is handed
                // over, while any non-owned value that may be a runtime pointer
                // (borrow, G cell, non-owned FFI call) gets a reference of its own.
                // Numeric-typed fields and nested instances are never adopted.
                let field_kind = self.field_type_at(inferred.as_deref(), field_idx as usize);
                let numeric_field = matches!(field_kind, Some(FieldType::Int | FieldType::Money | FieldType::F64 | FieldType::Bool));
                let value_may_be_ptr = value.is_int_value()
                    && !self.is_known_non_ptr(value_expr, stack)
                    && self.infer_shape(value_expr, stack).is_none();
                let mut stored = value;
                if value_may_be_ptr && !numeric_field {
                    let i64_type = self.context.i64_type();
                    if !self.is_owned_ptr(value_expr, stack) {
                        let dup_fn = self.get_or_add_external_fn("llm_dup", i64_type.fn_type(&[i64_type.into()], false));
                        let call = self.builder.build_call(dup_fn, &[value.into()], "cell_ref").unwrap();
                        stored = self.get_call_res(call);
                    }
                    let adopt_fn = self.get_or_add_external_fn(
                        "llm_soa_adopt",
                        self.context.void_type().fn_type(&[i64_type.into(), i64_type.into()], false),
                    );
                    self.builder.build_call(adopt_fn, &[struct_ptr_int.into(), stored.into()], "").unwrap();
                }
                self.gen_soa_elem_store(llvm_field_type, col_ptr, index, stored);
                self.maybe_drop_val(instance_expr, struct_ptr_val, stack);
                self.maybe_drop_val(index_expr, index_val, stack);
                value
            }
            Expr::If(cond_expr, true_expr, false_expr) => {
                // When the result is owned (one branch yields a fresh
                // value), every branch must hand over a reference of its
                // own: `? @1 is_null $ note "<null>" $ note` is dropped by its
                // binding, which used to free the borrowed note cell.
                let whole_owned = self.is_owned_ptr(expr, stack);
                let cond_val = self.gen_expr(cond_expr, stack, expand_map);
                let cond = self.as_int(cond_val);
                let zero = self.context.i64_type().const_int(0, false);
                let cond_bool = self.builder.build_int_compare(inkwell::IntPredicate::NE, cond, zero, "ifcond").unwrap();
                self.maybe_drop_val(cond_expr, cond_val, stack);
                let parent_func = self.builder.get_insert_block().unwrap().get_parent().unwrap();
                let true_bb = self.context.append_basic_block(parent_func, "then");
                let false_bb = self.context.append_basic_block(parent_func, "else");
                let merge_bb = self.context.append_basic_block(parent_func, "ifcont");
                self.builder.build_conditional_branch(cond_bool, true_bb, false_bb).unwrap();
                let initial_stack_state: Vec<VariableState> = stack.iter().map(|item| item.state).collect();
                let initial_shapes: Vec<Option<String>> = stack.iter().map(|item| item.shape.clone()).collect();
                let initial_is_ptr: Vec<bool> = stack.iter().map(|item| item.is_ptr).collect();
                self.builder.position_at_end(true_bb);
                let true_owned = self.is_owned_ptr(true_expr, stack);
                let mut true_val = self.gen_expr(true_expr, stack, expand_map);
                if whole_owned {
                    true_val = self.own_branch_value(true_val, true_owned);
                }
                let true_stack_state: Vec<VariableState> = stack.iter().map(|item| item.state).collect();
                self.builder.build_unconditional_branch(merge_bb).unwrap();
                let true_bb_final = self.builder.get_insert_block().unwrap();
                for (i, state) in initial_stack_state.iter().enumerate() {
                    stack[i].state = *state;
                    stack[i].shape = initial_shapes[i].clone();
                    stack[i].is_ptr = initial_is_ptr[i];
                }
                self.builder.position_at_end(false_bb);
                let false_owned = self.is_owned_ptr(false_expr, stack);
                let mut false_val = self.gen_expr(false_expr, stack, expand_map);
                if whole_owned {
                    false_val = self.own_branch_value(false_val, false_owned);
                }
                let false_stack_state: Vec<VariableState> = stack.iter().map(|item| item.state).collect();
                self.builder.build_unconditional_branch(merge_bb).unwrap();
                let false_bb_final = self.builder.get_insert_block().unwrap();
                if true_stack_state != false_stack_state {
                    panic!("E009");
                }
                self.builder.position_at_end(merge_bb);
                if true_val.get_type() != false_val.get_type() {
                    if true_val.is_float_value() && false_val.is_int_value() {
                        let term = false_bb_final.get_terminator().unwrap();
                        self.builder.position_before(&term);
                        false_val = self
                            .builder
                            .build_signed_int_to_float(false_val.into_int_value(), self.context.f64_type(), "else_f64")
                            .unwrap()
                            .into();
                        self.builder.position_at_end(merge_bb);
                    } else if false_val.is_float_value() && true_val.is_int_value() {
                        let term = true_bb_final.get_terminator().unwrap();
                        self.builder.position_before(&term);
                        true_val = self
                            .builder
                            .build_signed_int_to_float(true_val.into_int_value(), self.context.f64_type(), "then_f64")
                            .unwrap()
                            .into();
                        self.builder.position_at_end(merge_bb);
                    } else {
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
                }
                let phi = self.builder.build_phi(true_val.get_type(), "iftmp").unwrap();
                phi.add_incoming(&[(&true_val, true_bb_final), (&false_val, false_bb_final)]);
                phi.as_basic_value()
            }
            Expr::Apply(func_expr, args) => {
                if let Expr::Identifier(ref name) = **func_expr {
                    let final_func_name = self.resolve_func_name(name);

                    let template_opt = self.templates.borrow().get(&final_func_name).cloned();
                    let args_hold = self.hold_depth();
                    let mut args_vals = Vec::new();
                    let mut handles = Vec::new();
                    let parallel_threshold = self.config.parallel_threshold;
                    for (i, arg) in args.iter().enumerate() {
                        let is_db_query = name == "query" && self.imports.borrow().get(name).map(|m| m == "db").unwrap_or(false);
                        let is_db_call = (name == "query" || name == "exec")
                            && self.imports.borrow().get(name).map(|m| m == "db").unwrap_or(false);
                        let params_idx = if name == "query" { 3 } else { 2 };
                        let db_helper = self.imports.borrow().get(name).map(|m| m == "db").unwrap_or(false)
                            && ((name == "insert" && args.len() == 3) || (name == "get" && args.len() == 4));
                        let final_arg = if db_helper && (i == 1 || (i == 2 && name == "get")) {
                            // SPEC-db-helpers.md: generate the statement from the
                            // table and the row/key shape (checked by the verifier).
                            let shapes = self.shapes.borrow();
                            let fields_of = |e: &Expr| self.infer_shape(e, stack).and_then(|s| shapes.get(&s).cloned()).unwrap_or_default();
                            match (name.as_str(), i, &args[1], &args[2]) {
                                ("insert", 1, Expr::String(table), rows) => {
                                    Expr::String(crate::compiler::analysis::db_helpers::insert_sql(table, &fields_of(rows)))
                                }
                                ("get", 1, Expr::String(table), Expr::String(out)) => {
                                    let out_fields = shapes.get(out).cloned().unwrap_or_default();
                                    Expr::String(crate::compiler::analysis::db_helpers::get_sql(table, &out_fields, &fields_of(&args[3])))
                                }
                                ("get", 2, _, Expr::String(out)) => {
                                    Expr::String(shapes.get(out).cloned().unwrap_or_default().join(","))
                                }
                                _ => arg.clone(),
                            }
                        } else if is_db_call && i == 1 && args.len() == params_idx + 1 {
                            // :name placeholders become ?N by params field position.
                            match arg {
                                Expr::String(sql) => {
                                    let shape = self.infer_shape(&args[params_idx], stack);
                                    let shapes = self.shapes.borrow();
                                    let fields = shape.as_ref().and_then(|s| shapes.get(s)).cloned().unwrap_or_default();
                                    let known = shape.as_deref().map(|s| (s, fields.as_slice()));
                                    match crate::compiler::analysis::sql_params::resolve(sql, known, shapes.iter()) {
                                        Ok(Some(rewritten)) => Expr::String(rewritten),
                                        _ => arg.clone(),
                                    }
                                }
                                _ => arg.clone(),
                            }
                        } else if is_db_query && i == 2 {
                            if let Expr::String(shape_name) = arg {
                                if let Some(fields) = self.shapes.borrow().get(shape_name) {
                                    Expr::String(fields.join(","))
                                } else {
                                    arg.clone()
                                }
                            } else {
                                arg.clone()
                            }
                        } else {
                            arg.clone()
                        };

                        if self.parallel_depth.get() < self.max_parallel_depth && self.has_sufficient_stack() && i < args.len() - 1 && final_arg.is_pure() && final_arg.complexity() > parallel_threshold {
                            handles.push((i, self.gen_parallel_expr(&final_arg, stack, expand_map)));
                            args_vals.push(self.context.i64_type().const_int(0, false).into());
                        } else {
                            let v = self.gen_expr(&final_arg, stack, expand_map);
                            // Held until the call consumes it: a panic in a
                            // later argument releases it.
                            if self.is_owned_ptr(&final_arg, stack) {
                                self.hold(v, self.infer_shape(&final_arg, stack));
                            }
                            args_vals.push(v);
                        }
                    }
                    if !handles.is_empty() {
                        let join_fn_type = self.context.i64_type().fn_type(&[self.context.i64_type().into()], false);
                        let join_fn = self.get_or_add_external_fn("llm_join", join_fn_type);
                        for (idx, (handle, is_f64)) in handles {
                            let call = self.build_unwinding_call(join_fn, &[handle.into()], "arg_join", stack, &[]);
                            let raw = self.get_call_res(call);
                            args_vals[idx] = if is_f64 {
                                self.builder.build_bit_cast(raw, self.context.f64_type(), "arg_join_f64").unwrap()
                            } else {
                                raw
                            };
                        }
                    }
                    // The arguments are consumed from here on: by the
                    // template's scope, the callee, or the release after
                    // the call (held again there for its duration).
                    self.release_hold(args_hold);
                    if let Some((params, body)) = template_opt {
                        let initial_stack_len = stack.len();
                        let mut new_expand_map = HashMap::new();
                        let mut is_owned = Vec::new();
                        let prepared: Vec<_> = params
                            .iter()
                            .zip(args_vals.into_iter().zip(args.iter()))
                            .map(|(param, (val, arg_expr))| {
                                let stack_ptrs: Vec<bool> = stack.iter().map(|item| item.is_ptr).collect();
                                let is_ptr = arg_expr.returns_ptr_with_stack(&stack_ptrs, &self.fn_returns_ptr.borrow());
                                let shape = self.infer_shape(arg_expr, stack);
                                let owned = self.is_owned_ptr(arg_expr, stack);
                                let known_non_ptr = self.is_known_non_ptr(arg_expr, stack);
                                (param, val, shape, is_ptr, owned, known_non_ptr)
                            })
                            .collect();
                        for (param, val, shape, is_ptr, owned, known_non_ptr) in prepared {
                            stack.push(StackItem { value: val, state: VariableState::Available, shape, is_ptr, owned, known_non_ptr });
                            is_owned.push(owned);
                            if param.expand {
                                new_expand_map.insert(param.name.clone(), stack.len() - 1);
                            }
                        }
                        let res = self.gen_expr(&body, stack, &new_expand_map);
                        for (param_item, owned) in stack.drain(initial_stack_len..).zip(is_owned.into_iter()) {
                            if owned && param_item.state == VariableState::Available {
                                self.emit_auto_drop(param_item.value, param_item.shape.as_deref(), param_item.is_ptr);
                            }
                        }
                        res
                    } else {
                        let function = if let Some(f) = self.module.get_function(&final_func_name) {
                            f
                        } else {
                            let fn_param_ptrs = self.fn_param_ptrs.borrow();
                            let arity = fn_param_ptrs.get(name)
                                .or_else(|| fn_param_ptrs.get(&final_func_name))
                                .map(|ptrs| ptrs.len());
                            if let Some(arg_count) = arity {
                                let fn_type = self.llvm_fn_type(name, &final_func_name, arg_count);
                                self.module.add_function(&final_func_name, fn_type, None)
                            } else {
                                panic!("E010: Function '{}' not found and cannot be declared", final_func_name);
                            }
                        };
                        let mut call_args = Vec::new();
                        
                        let is_ffi = if let Some(module) = self.imports.borrow().get(name) {
                            module == "crypto" || module == "cms" || module == "file" || module == "http" || module == "json" || module == "db"
                                || module == "bytes" || module == "err" || module == "num" || self.ffi_modules.borrow().contains(module)
                        } else {
                            false
                        };
                        let is_user_defined = !is_ffi;

                        // A borrowed pointer gets its own reference only when the
                        // callee drops that parameter (its analysis marked it a
                        // pointer); otherwise the reference would never be freed.
                        // None: a callee from another module, with no analysis here.
                        let callee_drops: Option<Vec<bool>> = {
                            let fpp = self.fn_param_ptrs.borrow();
                            let fpi = self.fn_param_insts.borrow();
                            let insts = fpi.get(&final_func_name).or_else(|| fpi.get(name)).cloned().unwrap_or_default();
                            // An instance parameter is never dropped by the callee.
                            fpp.get(&final_func_name).or_else(|| fpp.get(name)).map(|p| {
                                p.iter().enumerate().map(|(i, d)| *d && !insts.get(i).copied().unwrap_or(false)).collect()
                            })
                        };
                        // Owned arguments (moved or fresh) to parameters the
                        // callee only borrows: the caller still holds them and
                        // releases them after the call. An imported function
                        // whose .llmi marks a parameter `&` used to leak a
                        // moved string. Instances are left alone, since the
                        // callee may return the same instance.
                        let mut release_after: Vec<usize> = Vec::new();
                        for (i, (arg, val)) in args.iter().zip(args_vals.clone().into_iter()).enumerate() {
                            let mut final_val = val;
                            let import_decl = if callee_drops.is_none() {
                                let d = self.import_param_decl.borrow();
                                d.get(&final_func_name).or_else(|| d.get(name)).and_then(|v| v.get(i).cloned()).flatten()
                            } else {
                                None
                            };
                            let param_dropped = match (&callee_drops, import_decl) {
                                (Some(p), _) => p.get(i).copied().unwrap_or(false),
                                // An imported function with a declared type here.
                                (None, Some(t)) => t.callee_drops(),
                                (None, None) => {
                                    let b = self.import_param_borrowed.borrow();
                                    let borrowed = b.get(&final_func_name).or_else(|| b.get(name)).and_then(|v| v.get(i).copied()).unwrap_or(false);
                                    !borrowed
                                }
                            };
                            // The callee drops this parameter: give it a reference
                            // of its own unless the caller hands over one it owns
                            // (a moved owned binding or a fresh owned temporary)
                            // or the argument is provably not a pointer. Instances
                            // are left alone, since the callee does not drop them.
                            let is_instance = self.infer_shape(arg, stack).is_some();
                            if is_user_defined && !param_dropped && !is_instance {
                                release_after.push(i);
                            }
                            if is_user_defined
                                && param_dropped
                                && !is_instance
                                && val.is_int_value()
                                && !self.is_owned_ptr(arg, stack)
                                && !self.is_known_non_ptr(arg, stack)
                            {
                                let dup_fn_type = self.context.i64_type().fn_type(&[self.context.i64_type().into()], false);
                                let dup_fn = self.get_or_add_external_fn("llm_dup", dup_fn_type);
                                let call = self.builder.build_call(dup_fn, &[val.into()], "dup_val").unwrap();
                                final_val = self.get_call_res(call);
                            }
                            // Coerce argument to match the callee's LLVM ABI parameter type
                            // (f64 vs i64, plus function pointers to i64 for FFI callbacks).
                            let expected_ty = function.get_type().get_param_types().get(i).copied();
                            match expected_ty {
                                Some(inkwell::types::BasicMetadataTypeEnum::FloatType(_)) if !final_val.is_float_value() => {
                                    let iv = self.as_int(final_val);
                                    final_val = self.builder.build_signed_int_to_float(iv, self.context.f64_type(), "arg_f64").unwrap().into();
                                }
                                Some(inkwell::types::BasicMetadataTypeEnum::IntType(_)) if !final_val.is_int_value() => {
                                    final_val = self.as_int(final_val).into();
                                }
                                _ if final_val.is_pointer_value() => {
                                    final_val = self.builder.build_ptr_to_int(final_val.into_pointer_value(), self.context.i64_type(), "fn_ptr_arg").unwrap().into();
                                }
                                _ => {}
                            }
                            call_args.push(final_val.into());
                        }
                        let call = if is_user_defined {
                            // Owned arguments to parameters the callee only
                            // borrows stay the caller's during the call.
                            let kept: Vec<super::PendingOwned<'ctx>> = release_after.iter()
                                .filter(|&&i| self.is_owned_ptr(&args[i], stack))
                                .map(|&i| super::PendingOwned { value: args_vals[i], shape: self.infer_shape(&args[i], stack) })
                                .collect();
                            let plain: Vec<BasicValueEnum<'ctx>> = call_args.iter().map(|a: &inkwell::values::BasicMetadataValueEnum<'ctx>| BasicValueEnum::try_from(*a).unwrap()).collect();
                            self.build_unwinding_call(function, &plain, "calltmp", stack, &kept)
                        } else {
                            let c = self.builder.build_call(function, &call_args, "calltmp").unwrap();
                            c.set_tail_call(true);
                            c
                        };
                        let res = self.get_call_res(call);
                        if is_ffi {
                            for (arg, val) in args.iter().zip(args_vals.into_iter()) {
                                self.maybe_drop_val(arg, val, stack);
                            }
                        } else {
                            for i in release_after {
                                self.maybe_drop_val(&args[i], args_vals[i], stack);
                            }
                        }
                        res
                    }
                } else {
                    panic!("E012");
                }
            }
            Expr::Expand(name) => {
                let stack_index = *expand_map.get(name).expect("E013");
                let item = stack.get(stack_index).expect("E003");
                if item.state == VariableState::Moved {
                    panic!("E004");
                }
                item.value
            }
            Expr::Let(_name, val_expr, body_expr) => {
                let val = self.gen_expr(val_expr, stack, expand_map);
                let shape = self.infer_shape(val_expr, stack);
                let stack_ptrs: Vec<bool> = stack.iter().map(|item| item.is_ptr).collect();
                let is_ptr = val_expr.returns_ptr_with_stack(&stack_ptrs, &self.fn_returns_ptr.borrow());
                let known_non_ptr = self.is_known_non_ptr(val_expr, stack);
                stack.push(StackItem { value: val, state: VariableState::Available, shape, is_ptr, owned: true, known_non_ptr });
                let mut res = self.gen_expr(body_expr, stack, expand_map);
                let mut body_stack_ptrs = stack_ptrs;
                body_stack_ptrs.push(is_ptr);
                if res.is_int_value()
                    && body_expr.returns_ptr_with_stack(&body_stack_ptrs, &self.fn_returns_ptr.borrow())
                    && self.infer_shape(body_expr, stack).is_none()
                    && !self.is_owned_ptr(body_expr, stack)
                    && !self.is_known_non_ptr(body_expr, stack)
                {
                    let dup_fn_type = self.context.i64_type().fn_type(&[self.context.i64_type().into()], false);
                    let dup_fn = self.get_or_add_external_fn("llm_dup", dup_fn_type);
                    let call = self.builder.build_call(dup_fn, &[res.into()], "let_ref").unwrap();
                    res = self.get_call_res(call);
                }
                let item = stack.pop().unwrap();
                if item.state == VariableState::Available {
                    self.emit_auto_drop(item.value, item.shape.as_deref(), item.is_ptr);
                }
                res
            }
            Expr::Len(e) => {
                let s_val = self.gen_expr(e, stack, expand_map);
                let res = if let Some(_shape) = self.infer_shape(e, stack) {
                    let s_int = self.as_int(s_val);
                    let ptr = self.builder.build_int_to_ptr(s_int, self.context.ptr_type(inkwell::AddressSpace::default()), "soa_ptr").unwrap();
                    self.builder.build_load(self.context.i64_type(), ptr, "count").unwrap()
                } else {
                    let fn_type = self.context.i64_type().fn_type(&[self.context.i64_type().into()], false);
                    let func = self.get_or_add_external_fn("llm_len", fn_type);
                    let call = self.builder.build_call(func, &[s_val.into()], "len").unwrap();
                    self.get_call_res(call)
                };
                // `sl hdr $ req "x"` measures a fresh string: drop it (as sf does).
                self.maybe_drop_val(e, s_val, stack);
                res
            }
            Expr::Cat(l, r) => {
                let l_val = self.gen_expr(l, stack, expand_map);
                let depth = self.hold_depth();
                if self.is_owned_ptr(l, stack) {
                    self.hold(l_val, None);
                }
                let r_val = self.gen_expr(r, stack, expand_map);
                self.release_hold(depth);
                let fn_type = self.context.i64_type().fn_type(&[self.context.i64_type().into(), self.context.i64_type().into()], false);
                let func = self.get_or_add_external_fn("llm_cat", fn_type);
                let call = self.builder.build_call(func, &[l_val.into(), r_val.into()], "cat").unwrap();
                let res = self.get_call_res(call);
                self.maybe_drop_val(l, l_val, stack);
                self.maybe_drop_val(r, r_val, stack);
                res
            }
            Expr::Sub(s, b, l) => {
                // Owned operands are held while later ones run (a panic there
                // releases them); the runtime call below consumes them.
                let operand_hold = self.hold_depth();
                let s_val = self.gen_expr(s, stack, expand_map);
                self.hold_operand(s, s_val, stack);
                let b_val = self.gen_expr(b, stack, expand_map);
                self.hold_operand(b, b_val, stack);
                let l_val = self.gen_expr(l, stack, expand_map);
                self.release_hold(operand_hold);
                let fn_type = self.context.i64_type().fn_type(&[
                    self.context.i64_type().into(),
                    self.context.i64_type().into(),
                    self.context.i64_type().into(),
                ], false);
                let func = self.get_or_add_external_fn("llm_sub", fn_type);
                let call = self.builder.build_call(func, &[s_val.into(), b_val.into(), l_val.into()], "sub").unwrap();
                let res = self.get_call_res(call);
                self.maybe_drop_val(s, s_val, stack);
                self.maybe_drop_val(b, b_val, stack);
                self.maybe_drop_val(l, l_val, stack);
                res
            }
            Expr::Loc(s, p) => {
                // Owned operands are held while later ones run (a panic there
                // releases them); the runtime call below consumes them.
                let operand_hold = self.hold_depth();
                let s_val = self.gen_expr(s, stack, expand_map);
                self.hold_operand(s, s_val, stack);
                let p_val = self.gen_expr(p, stack, expand_map);
                self.release_hold(operand_hold);
                let fn_type = self.context.i64_type().fn_type(&[self.context.i64_type().into(), self.context.i64_type().into()], false);
                let func = self.get_or_add_external_fn("llm_loc", fn_type);
                let call = self.builder.build_call(func, &[s_val.into(), p_val.into()], "loc").unwrap();
                let res = self.get_call_res(call);
                self.maybe_drop_val(s, s_val, stack);
                self.maybe_drop_val(p, p_val, stack);
                res
            }
            Expr::Reg(s, r) => {
                // Owned operands are held while later ones run (a panic there
                // releases them); the runtime call below consumes them.
                let operand_hold = self.hold_depth();
                let s_val = self.gen_expr(s, stack, expand_map);
                self.hold_operand(s, s_val, stack);
                let r_val = self.gen_expr(r, stack, expand_map);
                self.release_hold(operand_hold);
                let fn_type = self.context.i64_type().fn_type(&[self.context.i64_type().into(), self.context.i64_type().into()], false);
                let func = self.get_or_add_external_fn("llm_reg", fn_type);
                let call = self.builder.build_call(func, &[s_val.into(), r_val.into()], "reg").unwrap();
                let res = self.get_call_res(call);
                self.maybe_drop_val(s, s_val, stack);
                self.maybe_drop_val(r, r_val, stack);
                res
            }
            Expr::Read(h) => {
                let h_val = self.gen_expr(h, stack, expand_map);
                let fn_type = self.context.i64_type().fn_type(&[self.context.i64_type().into()], false);
                let func = self.get_or_add_external_fn("llm_read", fn_type);
                let call = self.builder.build_call(func, &[h_val.into()], "read").unwrap();
                let res = self.get_call_res(call);
                self.maybe_drop_val(h, h_val, stack);
                res
            }
            Expr::Write(h, s) => {
                // Owned operands are held while later ones run (a panic there
                // releases them); the runtime call below consumes them.
                let operand_hold = self.hold_depth();
                let h_val = self.gen_expr(h, stack, expand_map);
                self.hold_operand(h, h_val, stack);
                let s_val = self.gen_expr(s, stack, expand_map);
                self.release_hold(operand_hold);
                let fn_type = self.context.i64_type().fn_type(&[self.context.i64_type().into(), self.context.i64_type().into()], false);
                let func = self.get_or_add_external_fn("llm_write", fn_type);
                let call = self.builder.build_call(func, &[h_val.into(), s_val.into()], "write").unwrap();
                let res = self.get_call_res(call);
                self.maybe_drop_val(h, h_val, stack);
                self.maybe_drop_val(s, s_val, stack);
                res
            }
            Expr::Str(e) => {
                let val = self.gen_expr(e, stack, expand_map);
                let res = if val.is_float_value() {
                    let fn_type = self.context.i64_type().fn_type(&[self.context.f64_type().into()], false);
                    let func = self.get_or_add_external_fn("llm_ftoa", fn_type);
                    let call = self.builder.build_call(func, &[val.into()], "ftoa").unwrap();
                    self.get_call_res(call)
                } else {
                    let fn_type = self.context.i64_type().fn_type(&[self.context.i64_type().into()], false);
                    let func = self.get_or_add_external_fn("llm_itoa", fn_type);
                    let call = self.builder.build_call(func, &[val.into()], "itoa").unwrap();
                    self.get_call_res(call)
                };
                self.maybe_drop_val(e, val, stack);
                res
            }
            Expr::Split(s, d, i) => {
                // Owned operands are held while later ones run (a panic there
                // releases them); the runtime call below consumes them.
                let operand_hold = self.hold_depth();
                let s_val = self.gen_expr(s, stack, expand_map);
                self.hold_operand(s, s_val, stack);
                let d_val = self.gen_expr(d, stack, expand_map);
                self.hold_operand(d, d_val, stack);
                let i_val = self.gen_expr(i, stack, expand_map);
                self.release_hold(operand_hold);
                let fn_type = self.context.i64_type().fn_type(&[self.context.i64_type().into(), self.context.i64_type().into(), self.context.i64_type().into()], false);
                let func = self.get_or_add_external_fn("llm_split", fn_type);
                let call = self.builder.build_call(func, &[s_val.into(), d_val.into(), i_val.into()], "split").unwrap();
                let res = self.get_call_res(call);
                self.maybe_drop_val(s, s_val, stack);
                self.maybe_drop_val(d, d_val, stack);
                self.maybe_drop_val(i, i_val, stack);
                res
            }
            Expr::TimeNow => {
                let fn_type = self.context.i64_type().fn_type(&[], false);
                let func = self.get_or_add_external_fn("llm_tai_now", fn_type);
                let call = self.builder.build_call(func, &[], "now").unwrap();
                self.get_call_res(call)
            }
            Expr::TimeNano => {
                let fn_type = self.context.i64_type().fn_type(&[], false);
                let func = self.get_or_add_external_fn("llm_tai_nano", fn_type);
                let call = self.builder.build_call(func, &[], "nano").unwrap();
                self.get_call_res(call)
            }
            Expr::TimeGet(t, i) => {
                // Owned operands are held while later ones run (a panic there
                // releases them); the runtime call below consumes them.
                let operand_hold = self.hold_depth();
                let t_val = self.gen_expr(t, stack, expand_map);
                self.hold_operand(t, t_val, stack);
                let i_val = self.gen_expr(i, stack, expand_map);
                self.release_hold(operand_hold);
                let fn_type = self.context.i64_type().fn_type(&[self.context.i64_type().into(), self.context.i64_type().into()], false);
                let func = self.get_or_add_external_fn("llm_tai_get", fn_type);
                let call = self.builder.build_call(func, &[t_val.into(), i_val.into()], "get").unwrap();
                let res = self.get_call_res(call);
                self.maybe_drop_val(t, t_val, stack);
                self.maybe_drop_val(i, i_val, stack);
                res
            }
            Expr::TimeSet(y, m, d, h, mn, s) => {
                // Owned operands are held while later ones run (a panic there
                // releases them); the runtime call below consumes them.
                let operand_hold = self.hold_depth();
                let y_val = self.gen_expr(y, stack, expand_map);
                self.hold_operand(y, y_val, stack);
                let m_val = self.gen_expr(m, stack, expand_map);
                self.hold_operand(m, m_val, stack);
                let d_val = self.gen_expr(d, stack, expand_map);
                self.hold_operand(d, d_val, stack);
                let h_val = self.gen_expr(h, stack, expand_map);
                self.hold_operand(h, h_val, stack);
                let mn_val = self.gen_expr(mn, stack, expand_map);
                self.hold_operand(mn, mn_val, stack);
                let s_val = self.gen_expr(s, stack, expand_map);
                self.release_hold(operand_hold);
                let i64_type = self.context.i64_type();
                let fn_type = i64_type.fn_type(&[i64_type.into(); 6], false);
                let func = self.get_or_add_external_fn("llm_tai_set", fn_type);
                let call = self.builder.build_call(func, &[y_val.into(), m_val.into(), d_val.into(), h_val.into(), mn_val.into(), s_val.into()], "set").unwrap();
                let res = self.get_call_res(call);
                self.maybe_drop_val(y, y_val, stack);
                self.maybe_drop_val(m, m_val, stack);
                self.maybe_drop_val(d, d_val, stack);
                self.maybe_drop_val(h, h_val, stack);
                self.maybe_drop_val(mn, mn_val, stack);
                self.maybe_drop_val(s, s_val, stack);
                res
            }
            Expr::Env(k) => {
                let k_val = self.gen_expr(k, stack, expand_map);
                let fn_type = self.context.i64_type().fn_type(&[self.context.i64_type().into()], false);
                let func = self.get_or_add_external_fn("llm_getenv", fn_type);
                let call = self.builder.build_call(func, &[k_val.into()], "getenv").unwrap();
                let res = self.get_call_res(call);
                self.maybe_drop_val(k, k_val, stack);
                res
            }
            Expr::HttpClient(method, url, body) => {
                // Owned operands are held while later ones run (a panic there
                // releases them); the runtime call below consumes them.
                let operand_hold = self.hold_depth();
                let method_val = self.gen_expr(method, stack, expand_map);
                self.hold_operand(method, method_val, stack);
                let url_val = self.gen_expr(url, stack, expand_map);
                self.hold_operand(url, url_val, stack);
                let body_val = self.gen_expr(body, stack, expand_map);
                self.release_hold(operand_hold);
                let fn_type = self.context.i64_type().fn_type(&[
                    self.context.i64_type().into(),
                    self.context.i64_type().into(),
                    self.context.i64_type().into(),
                ], false);
                let func = self.get_or_add_external_fn("llm_http_client", fn_type);
                let call = self.builder.build_call(func, &[method_val.into(), url_val.into(), body_val.into()], "http_client").unwrap();
                let res = self.get_call_res(call);
                self.maybe_drop_val(method, method_val, stack);
                self.maybe_drop_val(url, url_val, stack);
                self.maybe_drop_val(body, body_val, stack);
                res
            }
            Expr::HttpServer(op, arg) => {
                // Owned operands are held while later ones run (a panic there
                // releases them); the runtime call below consumes them.
                let operand_hold = self.hold_depth();
                let op_val = self.gen_expr(op, stack, expand_map);
                self.hold_operand(op, op_val, stack);
                let arg_val = self.gen_expr(arg, stack, expand_map);
                self.release_hold(operand_hold);
                let fn_type = self.context.i64_type().fn_type(&[
                    self.context.i64_type().into(),
                    self.context.i64_type().into(),
                ], false);
                let func = self.get_or_add_external_fn("llm_http_server", fn_type);
                let call = self.builder.build_call(func, &[op_val.into(), arg_val.into()], "http_server").unwrap();
                let res = self.get_call_res(call);
                self.maybe_drop_val(op, op_val, stack);
                self.maybe_drop_val(arg, arg_val, stack);
                res
            }
            Expr::HttpHeader(req, name) => {
                // Owned operands are held while later ones run (a panic there
                // releases them); the runtime call below consumes them.
                let operand_hold = self.hold_depth();
                let req_val = self.gen_expr(req, stack, expand_map);
                self.hold_operand(req, req_val, stack);
                let name_val = self.gen_expr(name, stack, expand_map);
                self.release_hold(operand_hold);
                let fn_type = self.context.i64_type().fn_type(&[
                    self.context.i64_type().into(),
                    self.context.i64_type().into(),
                ], false);
                let func = self.get_or_add_external_fn("llm_http_get_header", fn_type);
                let call = self.builder.build_call(func, &[req_val.into(), name_val.into()], "http_get_header").unwrap();
                let res = self.get_call_res(call);
                self.maybe_drop_val(req, req_val, stack);
                self.maybe_drop_val(name, name_val, stack);
                res
            }
            Expr::FileOpen(path, mode) => {
                // Owned operands are held while later ones run (a panic there
                // releases them); the runtime call below consumes them.
                let operand_hold = self.hold_depth();
                let path_val = self.gen_expr(path, stack, expand_map);
                self.hold_operand(path, path_val, stack);
                let mode_val = self.gen_expr(mode, stack, expand_map);
                self.release_hold(operand_hold);
                let fn_type = self.context.i64_type().fn_type(&[
                    self.context.i64_type().into(),
                    self.context.i64_type().into(),
                ], false);
                let func = self.get_or_add_external_fn("llm_file_open", fn_type);
                let call = self.builder.build_call(func, &[path_val.into(), mode_val.into()], "file_open").unwrap();
                let res = self.get_call_res(call);
                self.maybe_drop_val(path, path_val, stack);
                self.maybe_drop_val(mode, mode_val, stack);
                res
            }
            Expr::Seq(e1, e2) => {
                if let Expr::HttpClient(method, url, body) = &**e1 {
                    // Owned operands are held while later ones run (a panic there
                    // releases them); the runtime call below consumes them.
                    let operand_hold = self.hold_depth();
                    let method_val = self.gen_expr(method, stack, expand_map);
                    self.hold_operand(method, method_val, stack);
                    let url_val = self.gen_expr(url, stack, expand_map);
                    self.hold_operand(url, url_val, stack);
                    let body_val = self.gen_expr(body, stack, expand_map);
                    self.release_hold(operand_hold);
                    
                    let fn_type = self.context.i64_type().fn_type(&[
                        self.context.i64_type().into(), 
                        self.context.i64_type().into(),
                        self.context.i64_type().into(),
                        self.context.i64_type().into()
                    ], false);
                    let func = self.get_or_add_external_fn("llm_emit_async", fn_type);
                    self.builder.build_call(func, &[
                        self.context.i64_type().const_int(1, false).into(),
                        self.as_int(method_val).into(),
                        self.as_int(url_val).into(),
                        self.as_int(body_val).into(),
                    ], "async_http").unwrap();
                    
                    self.maybe_drop_val(method, method_val, stack);
                    self.maybe_drop_val(url, url_val, stack);
                    self.maybe_drop_val(body, body_val, stack);
                    
                    self.gen_expr(e2, stack, expand_map)
                } else {
                    let v1 = self.gen_expr(e1, stack, expand_map);
                    self.maybe_drop_val(e1, v1, stack);
                    self.gen_expr(e2, stack, expand_map)
                }
            }
            Expr::Pack(e) => {
                let val = self.gen_expr(e, stack, expand_map);
                let shape_name = self.infer_shape(e, stack).expect("E006");
                let fields_csv = self.typed_fields_csv(&shape_name).expect("E006");
                let val_int = self.as_int(val);
                let fields_val = self.gen_string_constant(&fields_csv);
                let fields_int = self.as_int(fields_val);
                let fn_type = self.context.i64_type().fn_type(&[self.context.i64_type().into(), self.context.i64_type().into()], false);
                let func = self.get_or_add_external_fn("llm_pack", fn_type);
                let call = self.builder.build_call(func, &[val_int.into(), fields_int.into()], "json").unwrap();
                let res = self.get_call_res(call);
                self.maybe_drop_val(e, val, stack);
                res
            }
            Expr::OtelEmit(t, a1, a2, a3) => {
                // Owned operands are held while later ones run (a panic there
                // releases them); the runtime call below consumes them.
                let operand_hold = self.hold_depth();
                let t_val = self.gen_expr(t, stack, expand_map);
                self.hold_operand(t, t_val, stack);
                let a1_val = self.gen_expr(a1, stack, expand_map);
                self.hold_operand(a1, a1_val, stack);
                let a2_val = self.gen_expr(a2, stack, expand_map);
                self.hold_operand(a2, a2_val, stack);
                let a3_val = self.gen_expr(a3, stack, expand_map);
                self.release_hold(operand_hold);
                
                let fn_type = self.context.i64_type().fn_type(&[
                    self.context.i64_type().into(), 
                    self.context.i64_type().into(),
                    self.context.i64_type().into(),
                    self.context.i64_type().into()
                ], false);
                let func = self.get_or_add_external_fn("llm_emit_async", fn_type);
                self.builder.build_call(func, &[
                    self.as_int(t_val).into(),
                    self.as_int(a1_val).into(),
                    self.as_int(a2_val).into(),
                    self.as_int(a3_val).into(),
                ], "otel_emit").unwrap();
                
                self.maybe_drop_val(t, t_val, stack);
                self.maybe_drop_val(a1, a1_val, stack);
                self.maybe_drop_val(a2, a2_val, stack);
                self.maybe_drop_val(a3, a3_val, stack);
                
                self.context.i64_type().const_zero().into()
            }
            Expr::Join(left, right, key, out) => {
                let shapes = self.shapes.borrow().clone();
                let fields_of = |e: &Expr| self.infer_shape(e, stack).and_then(|s| shapes.get(&s).cloned()).expect("E027");
                let plan = crate::compiler::analysis::db_helpers::join_plan(
                    &fields_of(left), &fields_of(right), key, shapes.get(out).expect("E027"),
                ).expect("E027");
                // Owned operands are held while later ones run (a panic there
                // releases them); the runtime call below consumes them.
                let operand_hold = self.hold_depth();
                let l_val = self.gen_expr(left, stack, expand_map);
                self.hold_operand(left, l_val, stack);
                let r_val = self.gen_expr(right, stack, expand_map);
                self.release_hold(operand_hold);
                let plan_val = self.gen_string_constant(&plan.encode());
                let plan_int = self.as_int(plan_val);
                let i64t = self.context.i64_type();
                let fn_type = i64t.fn_type(&[i64t.into(), i64t.into(), i64t.into(), i64t.into(), i64t.into()], false);
                let func = self.get_or_add_external_fn("llm_shape_join", fn_type);
                let l_int = self.as_int(l_val);
                let r_int = self.as_int(r_val);
                let call = self.builder.build_call(func, &[
                    l_int.into(), r_int.into(),
                    i64t.const_int(plan.left_key as u64, false).into(),
                    i64t.const_int(plan.right_key as u64, false).into(),
                    plan_int.into(),
                ], "joined").unwrap();
                let res = self.get_call_res(call);
                self.maybe_drop_val(left, l_val, stack);
                self.maybe_drop_val(right, r_val, stack);
                res
            }
            Expr::Unpack(e, shape_name) => {
                let json_val = self.gen_expr(e, stack, expand_map);
                let fields_csv = self.typed_fields_csv(shape_name).expect("E006");
                let fields_val = self.gen_string_constant(&fields_csv);
                let fields_int = self.as_int(fields_val);
                let fn_type = self.context.i64_type().fn_type(&[self.context.i64_type().into(), self.context.i64_type().into()], false);
                let func = self.get_or_add_external_fn("llm_unpack", fn_type);
                let call = self.builder.build_call(func, &[json_val.into(), fields_int.into()], "inst").unwrap();
                let res = self.get_call_res(call);
                self.maybe_drop_val(e, json_val, stack);
                res
            }
            Expr::Map(inst_expr, field_name, func_expr) => {
                let inst_ptr_val = self.gen_expr(inst_expr, stack, expand_map);
                let map_hold = self.hold_depth();
                if self.is_owned_ptr(inst_expr, stack) {
                    self.hold(inst_ptr_val, self.infer_shape(inst_expr, stack));
                }
                let inst_ptr_int = self.as_int(inst_ptr_val);
                let inst_ptr = self.builder.build_int_to_ptr(inst_ptr_int, self.context.ptr_type(inkwell::AddressSpace::default()), "inst_ptr").unwrap();
                let count_val = self.builder.build_load(self.context.i64_type(), inst_ptr, "count").unwrap();
                let count = self.as_int(count_val);
                let shape_name = self.infer_shape(inst_expr, stack).expect("E006");
                let shapes = self.shapes.borrow();
                let fields = shapes.get(&shape_name).expect("E006");
                let (struct_ptr_raw, new_inst_ptr_int) = self.gen_soa_alloc(count, fields.len());
                // The result under construction: released if the function panics.
                self.hold(new_inst_ptr_int.into(), Some(shape_name.clone()));

                let mut field_idx = 0;
                for (idx, f) in fields.iter().enumerate() { if f == field_name { field_idx = idx + 1; break; } }
                let (col_ptr, col_ptr_int) = self.gen_soa_col_ptr(inst_ptr, field_idx as u64);
                let (new_col_ptr, new_col_ptr_int) = self.gen_soa_col_ptr(struct_ptr_raw, field_idx as u64);

                let is_f64_col = self.field_type_at(Some(&shape_name), field_idx) == Some(FieldType::F64);
                let col_elem_ty: inkwell::types::BasicTypeEnum = if is_f64_col {
                    self.context.f64_type().into()
                } else {
                    self.context.i64_type().into()
                };

                // OpenCL Dynamic execution translation
                let ocl_kernel_src = if !is_f64_col {
                    if let Expr::Identifier(ref name) = **func_expr {
                        self.translate_to_opencl(name)
                    } else {
                        None
                    }
                } else {
                    None
                };

                let parent_func = self.builder.get_insert_block().unwrap().get_parent().unwrap();
                let cpu_map_bb = self.context.append_basic_block(parent_func, "cpu_map");
                let after_map_bb = self.context.append_basic_block(parent_func, "after_map");

                if let Some(kernel_src) = ocl_kernel_src {
                    let ocl_fn_type = self.context.i64_type().fn_type(&[
                        self.context.i64_type().into(),
                        self.context.i64_type().into(),
                        self.context.i64_type().into(),
                        self.context.ptr_type(inkwell::AddressSpace::default()).into(),
                    ], false);
                    let ocl_func = self.get_or_add_external_fn("llm_opencl_map", ocl_fn_type);
                    let kernel_src_val = self.gen_string_constant(&kernel_src);
                    let call = self.builder.build_call(ocl_func, &[
                        col_ptr_int.into(),
                        new_col_ptr_int.into(),
                        count.into(),
                        kernel_src_val.into(),
                    ], "ocl_res").unwrap();
                    let ocl_res = self.get_call_res(call);
                    let is_success = self.builder.build_int_compare(
                        inkwell::IntPredicate::EQ,
                        self.as_int(ocl_res),
                        self.context.i64_type().const_int(1, false),
                        "ocl_ok"
                    ).unwrap();
                    self.builder.build_conditional_branch(is_success, after_map_bb, cpu_map_bb).unwrap();
                } else {
                    self.builder.build_unconditional_branch(cpu_map_bb).unwrap();
                }

                // CPU Map block
                self.builder.position_at_end(cpu_map_bb);
                let loop_bb = self.context.append_basic_block(parent_func, "map_loop");
                let loop_body_bb = self.context.append_basic_block(parent_func, "map_body");
                let cpu_map_end_bb = self.context.append_basic_block(parent_func, "cpu_map_end");
                let i_ptr = self.builder.build_alloca(self.context.i64_type(), "i").unwrap();
                self.builder.build_store(i_ptr, self.context.i64_type().const_int(0, false)).unwrap();
                self.builder.build_unconditional_branch(loop_bb).unwrap();

                self.builder.position_at_end(loop_bb);
                let i_val = self.builder.build_load(self.context.i64_type(), i_ptr, "i_val").unwrap();
                let i = self.as_int(i_val);
                let cond = self.builder.build_int_compare(inkwell::IntPredicate::SLT, i, count, "loopcond").unwrap();
                self.builder.build_conditional_branch(cond, loop_body_bb, cpu_map_end_bb).unwrap();

                self.builder.position_at_end(loop_body_bb);
                let old_val = self.gen_soa_elem_load(col_elem_ty, col_ptr, i);
                let res_val = if let Expr::Identifier(ref name) = **func_expr {
                    let resolved = self.resolve_func_name(name);
                    let function = self.module.get_function(&resolved).expect("E010");
                    let arg_val = match function.get_type().get_param_types().first() {
                        Some(inkwell::types::BasicMetadataTypeEnum::FloatType(_)) if !old_val.is_float_value() => {
                            self.builder.build_signed_int_to_float(self.as_int(old_val), self.context.f64_type(), "map_f64").unwrap().into()
                        }
                        Some(inkwell::types::BasicMetadataTypeEnum::IntType(_)) if !old_val.is_int_value() => {
                            self.as_int(old_val).into()
                        }
                        _ => old_val,
                    };
                    let mut out = self.get_call_res(self.build_unwinding_call(function, &[arg_val], "mapped", stack, &[]));
                    if is_f64_col && !out.is_float_value() {
                        out = self.builder.build_signed_int_to_float(self.as_int(out), self.context.f64_type(), "map_out_f64").unwrap().into();
                    } else if !is_f64_col && out.is_float_value() {
                        out = self.as_int(out).into();
                    }
                    out
                } else {
                    old_val
                };
                self.gen_soa_elem_store(col_elem_ty, new_col_ptr, i, res_val);
                self.builder.build_store(i_ptr, self.builder.build_int_add(i, self.context.i64_type().const_int(1, false), "next_i").unwrap()).unwrap();
                self.builder.build_unconditional_branch(loop_bb).unwrap();

                self.builder.position_at_end(cpu_map_end_bb);
                self.builder.build_unconditional_branch(after_map_bb).unwrap();

                // After Map block (now execute the copy loop for other columns)
                self.builder.position_at_end(after_map_bb);
                if fields.len() > 1 {
                    let copy_loop_bb = self.context.append_basic_block(parent_func, "copy_loop");
                    let copy_body_bb = self.context.append_basic_block(parent_func, "copy_body");
                    let copy_after_bb = self.context.append_basic_block(parent_func, "after_copy");
                    let i_ptr_copy = self.builder.build_alloca(self.context.i64_type(), "i_copy").unwrap();
                    self.builder.build_store(i_ptr_copy, self.context.i64_type().const_int(0, false)).unwrap();
                    self.builder.build_unconditional_branch(copy_loop_bb).unwrap();

                    self.builder.position_at_end(copy_loop_bb);
                    let ic_val = self.builder.build_load(self.context.i64_type(), i_ptr_copy, "ic_val").unwrap();
                    let ic = self.as_int(ic_val);
                    let condc = self.builder.build_int_compare(inkwell::IntPredicate::SLT, ic, count, "loopcond_c").unwrap();
                    self.builder.build_conditional_branch(condc, copy_body_bb, copy_after_bb).unwrap();

                    self.builder.position_at_end(copy_body_bb);
                    for (idx, _) in fields.iter().enumerate() {
                        let current_idx = idx + 1;
                        if current_idx != field_idx {
                            let (src_col, _) = self.gen_soa_col_ptr(inst_ptr, current_idx as u64);
                            let val = self.gen_soa_elem_load(self.context.i64_type().into(), src_col, ic);
                            let (dst_col, _) = self.gen_soa_col_ptr(struct_ptr_raw, current_idx as u64);
                            self.gen_soa_elem_store(self.context.i64_type().into(), dst_col, ic, val);
                        }
                    }
                    self.builder.build_store(i_ptr_copy, self.builder.build_int_add(ic, self.context.i64_type().const_int(1, false), "next_ic").unwrap()).unwrap();
                    self.builder.build_unconditional_branch(copy_loop_bb).unwrap();

                    self.builder.position_at_end(copy_after_bb);
                }

                self.release_hold(map_hold);
                self.maybe_drop_val(inst_expr, inst_ptr_val, stack);
                new_inst_ptr_int.into()
            }
            Expr::Filter(inst_expr, func_expr) => {
                let inst_ptr_val = self.gen_expr(inst_expr, stack, expand_map);
                let filter_hold = self.hold_depth();
                if self.is_owned_ptr(inst_expr, stack) {
                    self.hold(inst_ptr_val, self.infer_shape(inst_expr, stack));
                }
                let inst_ptr_int = self.as_int(inst_ptr_val);
                let inst_ptr = self.builder.build_int_to_ptr(inst_ptr_int, self.context.ptr_type(inkwell::AddressSpace::default()), "inst_ptr").unwrap();
                let count_val = self.builder.build_load(self.context.i64_type(), inst_ptr, "count").unwrap();
                let count = self.as_int(count_val);
                let shape_name = self.infer_shape(inst_expr, stack).expect("E006");
                let shapes = self.shapes.borrow();
                let fields = shapes.get(&shape_name).expect("E006");
                let parent_func = self.builder.get_insert_block().unwrap().get_parent().unwrap();
                let count_loop_bb = self.context.append_basic_block(parent_func, "filter_count_loop");
                let count_after_bb = self.context.append_basic_block(parent_func, "after_filter_count");
                let matching_count_ptr = self.builder.build_alloca(self.context.i64_type(), "matching_count").unwrap();
                self.builder.build_store(matching_count_ptr, self.context.i64_type().const_int(0, false)).unwrap();
                let i_ptr = self.builder.build_alloca(self.context.i64_type(), "i").unwrap();
                self.builder.build_store(i_ptr, self.context.i64_type().const_int(0, false)).unwrap();
                self.builder.build_unconditional_branch(count_loop_bb).unwrap();
                self.builder.position_at_end(count_loop_bb);
                let i_val = self.builder.build_load(self.context.i64_type(), i_ptr, "i_val").unwrap();
                let i = self.as_int(i_val);
                let cond = self.builder.build_int_compare(inkwell::IntPredicate::SLT, i, count, "loopcond").unwrap();
                let count_body_bb = self.context.append_basic_block(parent_func, "filter_count_body");
                self.builder.build_conditional_branch(cond, count_body_bb, count_after_bb).unwrap();
                self.builder.position_at_end(count_body_bb);
                let row_vals = self.gen_soa_row_load(inst_ptr, fields, i);
                let matched = self.gen_soa_predicate(func_expr, &row_vals, stack);
                let cur_matching_val = self.builder.build_load(self.context.i64_type(), matching_count_ptr, "c").unwrap();
                let cur_matching = self.as_int(cur_matching_val);
                let inc = self.builder.build_int_z_extend(matched, self.context.i64_type(), "inc").unwrap();
                self.builder.build_store(matching_count_ptr, self.builder.build_int_add(cur_matching, inc, "new_c").unwrap()).unwrap();
                self.builder.build_store(i_ptr, self.builder.build_int_add(i, self.context.i64_type().const_int(1, false), "next_i").unwrap()).unwrap();
                self.builder.build_unconditional_branch(count_loop_bb).unwrap();
                self.builder.position_at_end(count_after_bb);
                let final_matching_count_val = self.builder.build_load(self.context.i64_type(), matching_count_ptr, "final_c").unwrap();
                let final_matching_count = self.as_int(final_matching_count_val);
                let (struct_ptr_raw, new_inst_ptr_int) = self.gen_soa_alloc(final_matching_count, fields.len());
                // The result under construction: released if a predicate panics.
                self.hold(new_inst_ptr_int.into(), Some(shape_name.clone()));
                let copy_loop_bb = self.context.append_basic_block(parent_func, "filter_copy_loop");
                let copy_after_bb = self.context.append_basic_block(parent_func, "after_filter_copy");
                let next_dst_idx_ptr = self.builder.build_alloca(self.context.i64_type(), "dst_idx").unwrap();
                self.builder.build_store(next_dst_idx_ptr, self.context.i64_type().const_int(0, false)).unwrap();
                self.builder.build_store(i_ptr, self.context.i64_type().const_int(0, false)).unwrap();
                self.builder.build_unconditional_branch(copy_loop_bb).unwrap();
                self.builder.position_at_end(copy_loop_bb);
                let i_val2 = self.builder.build_load(self.context.i64_type(), i_ptr, "i_val").unwrap();
                let i2 = self.as_int(i_val2);
                let cond2 = self.builder.build_int_compare(inkwell::IntPredicate::SLT, i2, count, "loopcond").unwrap();
                let copy_body_bb = self.context.append_basic_block(parent_func, "filter_copy_body");
                self.builder.build_conditional_branch(cond2, copy_body_bb, copy_after_bb).unwrap();
                self.builder.position_at_end(copy_body_bb);
                let row_vals2 = self.gen_soa_row_load(inst_ptr, fields, i2);
                let matched2 = self.gen_soa_predicate(func_expr, &row_vals2, stack);
                let then_copy_bb = self.context.append_basic_block(parent_func, "then_copy");
                let end_copy_bb = self.context.append_basic_block(parent_func, "end_copy");
                self.builder.build_conditional_branch(matched2, then_copy_bb, end_copy_bb).unwrap();
                self.builder.position_at_end(then_copy_bb);
                let dst_idx_val = self.builder.build_load(self.context.i64_type(), next_dst_idx_ptr, "d").unwrap();
                let dst_idx = self.as_int(dst_idx_val);
                for (idx, _) in fields.iter().enumerate() {
                    let (dst_col, _) = self.gen_soa_col_ptr(struct_ptr_raw, (idx + 1) as u64);
                    let llvm_type = self.get_llvm_type(&fields[idx]);
                    self.gen_soa_elem_store(llvm_type, dst_col, dst_idx, row_vals2[idx]);
                }
                self.builder.build_store(next_dst_idx_ptr, self.builder.build_int_add(dst_idx, self.context.i64_type().const_int(1, false), "next_d").unwrap()).unwrap();
                self.builder.build_unconditional_branch(end_copy_bb).unwrap();
                self.builder.position_at_end(end_copy_bb);
                self.builder.build_store(i_ptr, self.builder.build_int_add(i2, self.context.i64_type().const_int(1, false), "next_i").unwrap()).unwrap();
                self.builder.build_unconditional_branch(copy_loop_bb).unwrap();
                self.builder.position_at_end(copy_after_bb);
                self.release_hold(filter_hold);
                self.maybe_drop_val(inst_expr, inst_ptr_val, stack);
                new_inst_ptr_int.into()
            }
            Expr::MoneyOp(op, left, right) => {
                // Owned operands are held while later ones run (a panic there
                // releases them); the runtime call below consumes them.
                let operand_hold = self.hold_depth();
                let lhs_val = self.gen_expr(left, stack, expand_map);
                self.hold_operand(left, lhs_val, stack);
                let rhs_val = self.gen_expr(right, stack, expand_map);
                self.release_hold(operand_hold);
                let lhs = self.as_int(lhs_val);
                let rhs = self.as_int(rhs_val);
                let scale = self.context.i64_type().const_int(crate::compiler::codegen::MONEY_SCALE, false);
                let res: BasicValueEnum<'ctx> = match op {
                    Token::Add => self.builder.build_int_add(lhs, rhs, "money_add").unwrap().into(),
                    Token::Sub => self.builder.build_int_sub(lhs, rhs, "money_sub").unwrap().into(),
                    Token::Mul => {
                        let mul = self.builder.build_int_mul(lhs, rhs, "mul_raw").unwrap();
                        self.builder.build_int_signed_div(mul, scale, "money_mul").unwrap().into()
                    }
                    Token::Div => {
                        let scaled_lhs = self.builder.build_int_mul(lhs, scale, "lhs_scaled").unwrap();
                        self.builder.build_int_signed_div(scaled_lhs, rhs, "money_div").unwrap().into()
                    }
                    _ => panic!("E008"),
                };
                self.maybe_drop_val(left, lhs_val, stack);
                self.maybe_drop_val(right, rhs_val, stack);
                res
            }
            Expr::MoneyStr(e) => {
                let val = self.gen_expr(e, stack, expand_map);
                let fn_type = self.context.i64_type().fn_type(&[self.context.i64_type().into()], false);
                let func = self.get_or_add_external_fn("llm_money_format", fn_type);
                let call = self.builder.build_call(func, &[val.into()], "mstr").unwrap();
                let res = self.get_call_res(call);
                self.maybe_drop_val(e, val, stack);
                res
            }
            Expr::TimeOp(op, left, right) => {
                // Owned operands are held while later ones run (a panic there
                // releases them); the runtime call below consumes them.
                let operand_hold = self.hold_depth();
                let lhs_val = self.gen_expr(left, stack, expand_map);
                self.hold_operand(left, lhs_val, stack);
                let rhs_val = self.gen_expr(right, stack, expand_map);
                self.release_hold(operand_hold);
                let lhs = self.as_int(lhs_val);
                let rhs = self.as_int(rhs_val);
                let res: BasicValueEnum<'ctx> = match op {
                    Token::Add => self.builder.build_int_add(lhs, rhs, "time_add").unwrap().into(),
                    Token::Sub => self.builder.build_int_sub(lhs, rhs, "time_sub").unwrap().into(),
                    _ => panic!("E008"),
                };
                self.maybe_drop_val(left, lhs_val, stack);
                self.maybe_drop_val(right, rhs_val, stack);
                res
            }
            Expr::TimeZone => {
                let fn_type = self.context.i64_type().fn_type(&[], false);
                let func = self.get_or_add_external_fn("llm_timezone", fn_type);
                let call = self.builder.build_call(func, &[], "tz").unwrap();
                self.get_call_res(call)
            }
            Expr::Panic(e) => {
                let msg = self.gen_expr(e, stack, expand_map);
                let fn_type = self.context.void_type().fn_type(&[self.context.i64_type().into()], false);
                let func = self.get_or_add_external_fn("llm_panic", fn_type);
                // The message is the panic's; this frame's own values are
                // released by the unwind.
                self.build_unwinding_call(func, &[msg], "", stack, &[]);
                self.context.i64_type().const_int(0, false).into()
            }
            Expr::Trap(try_expr, fallback_expr) => {
                let whole_owned = self.is_owned_ptr(expr, stack);
                // Preserve every stack slot so De Bruijn indices inside the trap
                // match the enclosing scope even when an intermediate binding was moved.
                let mut captures = Vec::with_capacity(stack.len());
                for (i, item) in stack.iter().enumerate() {
                    let live = item.state == VariableState::Available || item.state == VariableState::Borrowed;
                    captures.push((i, item.value, item.shape.clone(), item.is_ptr, item.known_non_ptr, live));
                }

                let trap_id = self.next_synth_id();
                let try_name = format!("trap_try_{}", trap_id);
                let fallback_name = format!("trap_fallback_{}", trap_id);

                let (try_fn, try_is_f64) = self.gen_trap_sub_fn(try_expr, stack, expand_map, &captures, &try_name, whole_owned);
                let (fallback_fn, fall_is_f64) = self.gen_trap_sub_fn(fallback_expr, stack, expand_map, &captures, &fallback_name, whole_owned);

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

                let i64_type = self.context.i64_type();
                let try_fn_type = i64_type.fn_type(&[i64_type.into(), i64_type.into(), i64_type.into(), i64_type.into()], false);
                let try_func = self.get_or_add_external_fn("llm_try", try_fn_type);
                
                let try_fn_int = self.builder.build_ptr_to_int(try_fn.as_global_value().as_pointer_value(), i64_type, "try_ptr").unwrap();
                let fallback_fn_int = self.builder.build_ptr_to_int(fallback_fn.as_global_value().as_pointer_value(), i64_type, "fallback_ptr").unwrap();
                let env_int = self.builder.build_ptr_to_int(env_alloc, i64_type, "env_ptr").unwrap();
                
                let call = self.build_unwinding_call(try_func, &[try_fn_int.into(), env_int.into(), fallback_fn_int.into(), env_int.into()], "try_res", stack, &[]);
                let raw = self.get_call_res(call);
                if try_is_f64 && fall_is_f64 {
                    self.builder.build_bit_cast(raw, self.context.f64_type(), "try_f64").unwrap()
                } else {
                    raw
                }
            }
            Expr::Shape(..) | Expr::Import(..) | Expr::Define(_, _, _, _, _) => {
                self.context.i64_type().const_int(0, false).into()
            }
            Expr::Metadata(_, _, t) => {
                self.gen_expr(t, stack, expand_map)
            }
        }
    }

    /// Holds an evaluated operand while later operands of the same
    /// expression run, if this frame owns it (see `build_unwinding_call`).
    fn hold_operand(&self, expr: &Expr, val: BasicValueEnum<'ctx>, stack: &[StackItem<'ctx>]) {
        if self.is_owned_ptr(expr, stack) {
            self.hold(val, self.infer_shape(expr, stack));
        }
    }

    pub(super) fn is_known_non_ptr(&self, expr: &Expr, stack: &[StackItem<'ctx>]) -> bool {
        match expr {
            Expr::Integer(_)
            | Expr::Float(_)
            | Expr::Identifier(_)
            | Expr::BinaryOp(..)
            | Expr::MoneyOp(..)
            | Expr::TimeOp(..)
            | Expr::Len(_)
            | Expr::Loc(..)
            | Expr::Reg(..)
            | Expr::Write(..)
            | Expr::TimeNow
            | Expr::TimeNano
            | Expr::TimeGet(..)
            | Expr::TimeSet(..)
            | Expr::OtelEmit(..)
            | Expr::Shape(..)
            | Expr::Import(..)
            | Expr::Define(..)
            | Expr::Panic(_) => true,
            Expr::HttpServer(op, _) => matches!(&**op, Expr::Integer(4)),
            Expr::Metadata(_, _, t)
            | Expr::Seq(_, t)
            | Expr::Move(t)
            | Expr::Borrow(t)
            | Expr::MutBorrow(t) => self.is_known_non_ptr(t, stack),
            Expr::Set(_, _, _, v) => self.is_known_non_ptr(v, stack),
            Expr::If(_, t, f) | Expr::Trap(t, f) => {
                self.is_known_non_ptr(t, stack) && self.is_known_non_ptr(f, stack)
            }
            Expr::DeBruijn(idx) => {
                *idx < stack.len() && stack[stack.len() - 1 - idx].known_non_ptr
            }
            Expr::Get(inst, field, _) => {
                let Some(shape) = self.infer_shape(inst, stack) else {
                    return false;
                };
                let pos = {
                    let shapes = self.shapes.borrow();
                    let Some(fields) = shapes.get(&shape) else {
                        return false;
                    };
                    let Some(pos) = fields.iter().position(|f| f == field) else {
                        return false;
                    };
                    pos
                };
                matches!(
                    self.field_type_at(Some(&shape), pos + 1),
                    Some(FieldType::Int | FieldType::Money | FieldType::F64 | FieldType::Bool)
                )
            }
            Expr::Apply(f, _) => {
                if let Expr::Identifier(name) = &**f {
                    let resolved = self.resolve_func_name(name);
                    let fn_ret = self.fn_return_types.borrow();
                    let imp_ret = self.import_return_types.borrow();
                    let rt = fn_ret
                        .get(&resolved)
                        .or_else(|| fn_ret.get(name))
                        .or_else(|| imp_ret.get(&resolved))
                        .or_else(|| imp_ret.get(name));
                    rt.is_some_and(|t| !t.returns_ptr())
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    pub(super) fn is_owned_ptr(&self, expr: &Expr, stack: &[StackItem<'ctx>]) -> bool {
        let stack_ptrs: Vec<bool> = stack.iter().map(|item| item.is_ptr).collect();
        if !expr.returns_ptr_with_stack(&stack_ptrs, &self.fn_returns_ptr.borrow()) {
            return false;
        }
        match expr {
            Expr::Borrow(_) | Expr::MutBorrow(_) => false,
            // S stores its value in the shape and returns it: the shape
            // holds that pointer now, so the result is never an owned
            // temporary. Dropping it (`. S $ p f 0 $ x`) freed x while the
            // shape and x's own binding still referenced it.
            Expr::Set(..) => false,
            Expr::DeBruijn(_) => false,
            Expr::Expand(_) => false,
            Expr::Metadata(_, _, t) | Expr::Seq(_, t) => self.is_owned_ptr(t, stack),
            Expr::Move(inner) => match &**inner {
                Expr::DeBruijn(idx) => {
                    *idx < stack.len()
                        && stack[stack.len() - 1 - idx].is_ptr
                        && stack[stack.len() - 1 - idx].owned
                }
                _ => self.is_owned_ptr(inner, stack),
            },
            _ => true,
        }
    }

    // An if-branch value in an owned if: as an i64, with a reference of its
    // own unless the branch already produced one (llm_dup leaves integers
    // below the pointer floor untouched).
    pub(super) fn own_branch_value(&self, val: BasicValueEnum<'ctx>, owned: bool) -> BasicValueEnum<'ctx> {
        if val.is_float_value() {
            return val;
        }
        let as_int = if val.is_pointer_value() {
            self.builder.build_ptr_to_int(val.into_pointer_value(), self.context.i64_type(), "branch_int").unwrap().into()
        } else {
            val
        };
        if owned {
            return as_int;
        }
        let dup_fn_type = self.context.i64_type().fn_type(&[self.context.i64_type().into()], false);
        let dup_fn = self.get_or_add_external_fn("llm_dup", dup_fn_type);
        let call = self.builder.build_call(dup_fn, &[as_int.into()], "branch_ref").unwrap();
        self.get_call_res(call)
    }

    fn maybe_drop_val(&self, expr: &Expr, val: BasicValueEnum<'ctx>, stack: &[StackItem<'ctx>]) {
        if self.is_owned_ptr(expr, stack) {
            let shape = self.infer_shape(expr, stack);
            self.emit_auto_drop(val, shape.as_deref(), true);
        }
    }

    pub fn translate_to_opencl(&self, func_name: &str) -> Option<String> {
        let templates = self.templates.borrow();
        let (params, body) = templates.get(func_name)?;
        
        let mut stack_names = Vec::new();
        for i in 0..params.len() {
            stack_names.push(format!("param_{}", i));
        }
        
        fn translate_expr(expr: &Expr, stack_names: &mut Vec<String>) -> Result<String, String> {
            match expr {
                Expr::Integer(i) => Ok(i.to_string()),
                Expr::Float(f) => Ok(f.to_string()),
                Expr::DeBruijn(idx) => {
                    if *idx >= stack_names.len() {
                        return Err("Invalid DeBruijn index".to_string());
                    }
                    let actual_idx = stack_names.len() - 1 - idx;
                    Ok(stack_names[actual_idx].clone())
                }
                Expr::BinaryOp(op, left, right) => {
                    let l = translate_expr(left, stack_names)?;
                    let r = translate_expr(right, stack_names)?;
                    let op_str = match op {
                        Token::Add => "+",
                        Token::Sub => "-",
                        Token::Mul => "*",
                        Token::Div => "/",
                        Token::Eq => "==",
                        Token::Lt => "<",
                        Token::Gt => ">",
                        _ => return Err(format!("Unsupported operator {:?}", op)),
                    };
                    Ok(format!("({} {} {})", l, op_str, r))
                }
                Expr::Let(name, val_expr, body_expr) => {
                    let val = translate_expr(val_expr, stack_names)?;
                    let local_name = format!("local_{}", name);
                    stack_names.push(local_name.clone());
                    let body_str = translate_expr(body_expr, stack_names)?;
                    stack_names.pop();
                    // Use GNU C statement expression
                    Ok(format!("({{ long {} = {}; {}; }})", local_name, val, body_str))
                }
                Expr::If(cond, true_branch, false_branch) => {
                    let c = translate_expr(cond, stack_names)?;
                    let t = translate_expr(true_branch, stack_names)?;
                    let f = translate_expr(false_branch, stack_names)?;
                    Ok(format!("(({}) ? ({}) : ({}))", c, t, f))
                }
                _ => Err(format!("Unsupported expression in OpenCL translator: {:?}", expr)),
            }
        }
        
        let expr_str = translate_expr(body, &mut stack_names).ok()?;
        
        // Construct the full kernel source
        let mut kernel = String::new();
        kernel.push_str("__kernel void map_kernel(__global const long* input, __global long* output, const long count) {\n");
        kernel.push_str("    int id = get_global_id(0);\n");
        kernel.push_str("    if (id < count) {\n");
        kernel.push_str("        long param_0 = input[id];\n");
        kernel.push_str(&format!("        output[id] = {};\n", expr_str));
        kernel.push_str("    }\n");
        kernel.push_str("}\n");
        
        Some(kernel)
    }
}

