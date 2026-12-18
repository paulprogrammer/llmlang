use crate::compiler::ast::{Expr, Param, ParamType};
use crate::compiler::codegen::{CodeGen, StackItem, VariableState};
use crate::compiler::error::CompileError;
use inkwell::values::FunctionValue;
use inkwell::targets::FileType;
use inkwell::OptimizationLevel;
use std::collections::HashMap;

use inkwell::passes::PassBuilderOptions;

impl<'ctx> CodeGen<'ctx> {
    pub fn get_module_name(&self) -> &str {
        // Computed once in CodeGen::new; input_path never changes afterwards.
        &self.module_name
    }

    pub fn resolve_func_name(&self, name: &str) -> String {
        if let Some(module) = self.imports.borrow().get(name) {
            if module == "main" || module == "test" {
                name.to_string()
            } else {
                format!("{}_{}", module, name)
            }
        } else {
            let mod_name = self.get_module_name();
            let namespaced = if mod_name == "main" || mod_name == "test" {
                name.to_string()
            } else {
                format!("{}_{}", mod_name, name)
            };
            let local_mangled = self.mangle_name(name);
            
            if self.module.get_function(&namespaced).is_some() {
                namespaced
            } else if self.module.get_function(&local_mangled).is_some() {
                local_mangled
            } else if self.module.get_function(name).is_some() {
                name.to_string()
            } else {
                local_mangled
            }
        }
    }

    pub fn mangle_name(&self, name: &str) -> String {
        if name == "main" { return name.to_string(); }
        // mangle_prefix is the input_path hash, computed once in CodeGen::new.
        format!("{}{}", self.mangle_prefix, name)
    }

    pub fn gen_import(&self, _module_alias: &str, symbol_name: &str, arity: usize) {
        self.imports.borrow_mut().insert(symbol_name.to_string(), _module_alias.to_string());
        let mangled_name = if _module_alias == "main" || _module_alias == "test" {
            symbol_name.to_string()
        } else {
            format!("{}_{}", _module_alias, symbol_name)
        };
        let fn_type = self.llvm_fn_type(symbol_name, &mangled_name, arity);
        if self.module.get_function(&mangled_name).is_none() {
            self.module.add_function(&mangled_name, fn_type, None);
        }
    }

    pub fn gen_function(&self, name: &str, params: Vec<Param>, body: &Expr, exported: bool, otel_span_name: Option<String>) -> Result<FunctionValue<'ctx>, CompileError> {
        self.gen_function_typed(name, params, body, exported, None, otel_span_name)
    }

    pub fn gen_function_typed(
        &self,
        name: &str,
        params: Vec<Param>,
        body: &Expr,
        exported: bool,
        ret_ty: Option<ParamType>,
        otel_span_name: Option<String>,
    ) -> Result<FunctionValue<'ctx>, CompileError> {
        // Run semantic verification
        {
            let mut shapes = HashMap::new();
            for (shape_name, fields) in self.shapes.borrow().iter() {
                shapes.insert(shape_name.clone(), fields.clone());
            }

            let mut functions = HashMap::new();
            for call_name in body.get_calls() {
                let resolved = self.resolve_func_name(&call_name);
                if self.module.get_function(&resolved).is_some() 
                    || self.templates.borrow().contains_key(&resolved) 
                    || self.module.get_function(&call_name).is_some() 
                    || self.fn_param_ptrs.borrow().contains_key(&resolved)
                    || self.fn_param_ptrs.borrow().contains_key(&call_name)
                {
                    functions.insert(call_name, 0);
                }
            }
            functions.insert(name.to_string(), params.len());

            if let Err(err_code) = crate::compiler::analysis::verify::check_param_shapes(name, &params, ret_ty.as_ref(), &shapes) {
                return Err(CompileError::new(&err_code, &self.input_path, 1));
            }
            let mut param_types = self.import_param_decl.borrow().clone();
            param_types.extend(self.fn_param_decl.borrow().iter().map(|(k, v)| (k.clone(), v.clone())));
            let mut fn_returns = self.import_return_types.borrow().clone();
            fn_returns.extend(self.fn_return_types.borrow().iter().map(|(k, v)| (k.clone(), v.clone())));
            let mut verify_ctx = crate::compiler::analysis::verify::VerificationContext {
                shapes,
                functions,
                stack: Vec::new(),
                stack_shapes: Vec::new(),
                expand_map: HashMap::new(),
                fn_shapes: self.fn_result_shapes.borrow().clone(),
                shape_types: self.shape_types.borrow().clone(),
                stack_types: Vec::new(),
                db_helpers: self.imports.borrow().iter()
                    .filter(|(n, m)| m.as_str() == "db" && (n.as_str() == "insert" || n.as_str() == "get"))
                    .map(|(n, _)| n.clone())
                    .collect(),
                param_types,
                fn_returns,
            };
            verify_ctx.seed_params(&params);
            if let Err(err_code) = crate::compiler::analysis::verify::verify_expr(body, &mut verify_ctx) {
                return Err(CompileError::new(&err_code, &self.input_path, 1));
            }
            if let Err(err_code) = crate::compiler::analysis::verify::check_return_type(name, ret_ty.as_ref(), body, &verify_ctx) {
                return Err(CompileError::new(&err_code, &self.input_path, 1));
            }
        }

        if exported { 
            self.has_exports.set(true); 
            self.exports.borrow_mut().push(name.to_string());
        }
        let final_name = if name == "main" {
            name.to_string()
        } else if exported {
            let mod_name = self.get_module_name();
            if mod_name == "main" || mod_name == "test" {
                name.to_string()
            } else {
                format!("{}_{}", mod_name, name)
            }
        } else {
            self.mangle_name(name)
        };

        if params.iter().any(|p| p.expand) {
            self.templates.borrow_mut().insert(final_name.clone(), (params, body.clone()));
            let fn_type = self.context.i64_type().fn_type(&[], false);
            return Ok(self.module.add_function(&final_name, fn_type, None));
        }

        let arg_count = params.len();
        let fn_type = self.llvm_fn_type(name, &final_name, arg_count);
        let function = if let Some(f) = self.module.get_function(&final_name) {
            f
        } else {
            self.module.add_function(&final_name, fn_type, None)
        };
        if !exported && name != "main" {
            function.set_linkage(inkwell::module::Linkage::Internal);
        }
        
        let basic_block = self.context.append_basic_block(function, "entry");
        self.builder.position_at_end(basic_block);
        let mut stack = Vec::new();
        let param_ptrs = self.fn_param_ptrs.borrow().get(name).cloned().unwrap_or_else(|| vec![false; arg_count]);
        let insts_in = self.fn_param_insts.borrow().get(name).cloned().unwrap_or_default();
        for i in 0..arg_count {
            // An instance parameter is borrowed and has no reference count:
            // returning it or yielding it from an if hands back the caller's
            // own instance, never a new reference (llm_dup on it read before
            // the block, and the caller then dropped the result).
            let is_ptr = param_ptrs.get(i).copied().unwrap_or(false) && !insts_in.get(i).copied().unwrap_or(false);
            stack.push(StackItem {
                value: function.get_nth_param(i as u32).unwrap(),
                state: VariableState::Available,
                // A shape-typed parameter carries its shape (G, S, jn, insert).
                shape: params[i].shape().map(str::to_string),
                is_ptr,
                owned: true,
                known_non_ptr: params[i].ty.as_ref().is_some_and(|t| !t.returns_ptr()),
            });
        }
        let mut start_time = None;
        if otel_span_name.is_some() {
            let get_time_fn = self.get_or_add_external_fn("llm_get_time_ns", self.context.i64_type().fn_type(&[], false));
            start_time = Some(self.get_call_res(self.builder.build_call(get_time_fn, &[], "start_time").unwrap()));
            
            let enter_span_fn = self.get_or_add_external_fn("llm_otel_enter_span", self.context.void_type().fn_type(&[], false));
            self.builder.build_call(enter_span_fn, &[], "enter_span").unwrap();
        }
        
        let mut ret_val = self.gen_expr(body, &mut stack, &HashMap::new());
        
        if let (Some(span_name), Some(start)) = (otel_span_name, start_time) {
            let get_time_fn = self.get_or_add_external_fn("llm_get_time_ns", self.context.i64_type().fn_type(&[], false));
            let end_time = self.get_call_res(self.builder.build_call(get_time_fn, &[], "end_time").unwrap());
            
            let emit_span_fn = self.get_or_add_external_fn("llm_otel_emit_span", self.context.void_type().fn_type(&[
                self.context.i64_type().into(), // name (string ptr as i64)
                self.context.i64_type().into(), // start
                self.context.i64_type().into()  // end
            ], false));
            
            let name_ptr = self.gen_string_constant(&span_name);
            self.builder.build_call(emit_span_fn, &[
                self.as_int(name_ptr).into(),
                start.into(),
                end_time.into()
            ], "emit_span").unwrap();
            
            let exit_span_fn = self.get_or_add_external_fn("llm_otel_exit_span", self.context.void_type().fn_type(&[], false));
            self.builder.build_call(exit_span_fn, &[], "exit_span").unwrap();
        }
        let fn_owns_ret = self.fn_returns_ptr.borrow().get(name).copied().unwrap_or(false);
        if fn_owns_ret
            && ret_val.is_int_value()
            && self.infer_shape(body, &stack).is_none()
            && !self.is_owned_ptr(body, &stack)
            && !self.is_known_non_ptr(body, &stack)
        {
            let i64_type = self.context.i64_type();
            let dup_fn = self.get_or_add_external_fn("llm_dup", i64_type.fn_type(&[i64_type.into()], false));
            let call = self.builder.build_call(dup_fn, &[ret_val.into()], "ret_ref").unwrap();
            ret_val = self.get_call_res(call);
        }
        // Instance parameters arrive borrowed: an instance has no reference
        // count, so the caller keeps (and frees) it.
        let param_insts = self.fn_param_insts.borrow().get(name).cloned().unwrap_or_default();
        for (i, item) in stack.iter().enumerate() {
            if param_insts.get(i).copied().unwrap_or(false) {
                continue;
            }
            if item.state == VariableState::Available {
                self.emit_auto_drop(item.value, item.shape.as_deref(), item.is_ptr);
            }
        }
        
        if final_name == "main" {
            let wait_all_fn = if let Some(f) = self.module.get_function("llm_emit_wait_all") {
                f
            } else {
                self.module.add_function("llm_emit_wait_all", self.context.void_type().fn_type(&[], false), None)
            };
            self.builder.build_call(wait_all_fn, &[], "wait_all").unwrap();
        }
        
        let ret_val = match function.get_type().get_return_type() {
            Some(inkwell::types::BasicTypeEnum::FloatType(_)) if !ret_val.is_float_value() => {
                let i = self.as_int(ret_val);
                self.builder.build_signed_int_to_float(i, self.context.f64_type(), "ret_f64").unwrap().into()
            }
            Some(inkwell::types::BasicTypeEnum::IntType(_)) if !ret_val.is_int_value() => {
                self.as_int(ret_val).into()
            }
            _ => ret_val,
        };
        self.builder.build_return(Some(&ret_val)).unwrap();
        Ok(function)
    }

    pub fn emit_to_file(&self, path: &str) -> Result<(), String> {
        let sel = crate::compiler::targets::select(self.config.target.as_deref(), self.config.cpu.as_deref())?;
        let target_machine = sel.target
            .create_target_machine(
                &sel.triple,
                &sel.cpu,
                &sel.features,
                OptimizationLevel::Aggressive,
                // PIC: binaries are linked as PIE so the runtime can tell file
                // descriptors from heap pointers (core-fd-handles).
                inkwell::targets::RelocMode::PIC,
                inkwell::targets::CodeModel::Default,
            )
            .ok_or_else(|| "Could not create target machine".to_string())?;

        // The module carries the chosen target, so data layout and ABI
        // lowering match it (cross builds included).
        self.module.set_triple(&sel.triple);
        self.module.set_data_layout(&target_machine.get_target_data().get_data_layout());

        // Register compiler string constants with the runtime value table.
        self.emit_static_str_registration();

        // Unwind tables on every function: a panic unwinds through
        // generated frames to the nearest trap, running their cleanup
        // blocks (SPEC-panic-unwinding.md). 2 = asynchronous tables, as
        // clang emits for C.
        {
            let uwtable = inkwell::attributes::Attribute::get_named_enum_kind_id("uwtable");
            let mut f = self.module.get_first_function();
            while let Some(func) = f {
                if func.count_basic_blocks() > 0 {
                    func.add_attribute(inkwell::attributes::AttributeLoc::Function, self.context.create_enum_attribute(uwtable, 2));
                }
                f = func.get_next_function();
            }
        }

        // AddressSanitizer: functions opt in with sanitize_address, and the
        // asan pass runs after the optimizer, as clang places it. Frame
        // pointers keep the reports' stack traces readable.
        if self.config.sanitize {
            let asan = inkwell::attributes::Attribute::get_named_enum_kind_id("sanitize_address");
            let mut f = self.module.get_first_function();
            while let Some(func) = f {
                if func.count_basic_blocks() > 0 {
                    func.add_attribute(inkwell::attributes::AttributeLoc::Function, self.context.create_enum_attribute(asan, 0));
                    func.add_attribute(inkwell::attributes::AttributeLoc::Function, self.context.create_string_attribute("frame-pointer", "all"));
                }
                f = func.get_next_function();
            }
        }

        // Run LLVM vectorization passes via PassBuilderOptions
        let options = PassBuilderOptions::create();
        options.set_loop_vectorization(true);
        options.set_loop_slp_vectorization(true);
        let pipeline = if self.config.sanitize { "default<O3>,asan" } else { "default<O3>" };
        self.module
            .run_passes(pipeline, &target_machine, options)
            .map_err(|e| e.to_string())?;

        target_machine
            .write_to_file(&self.module, FileType::Object, path.as_ref())
            .map_err(|e| e.to_string())?;

        Ok(())
    }

    pub fn emit_signature_file(&self) -> String {
        let mut sig = String::new();
        let exports = self.exports.borrow();
        let shapes = self.shapes.borrow();
        
        let mod_name = self.get_module_name();
        let prefix = if mod_name == "main" || mod_name == "test" {
            String::new()
        } else {
            format!("{}_", mod_name)
        };

        for (name, fields) in shapes.iter() {
            let clean_name = if !prefix.is_empty() && name.starts_with(&prefix) {
                &name[prefix.len()..]
            } else {
                name
            };
            if exports.contains(&clean_name.to_string()) {
                // Typed fields keep their types (`cents:money`), so importers
                // check and encode them the same way.
                let types = self.shape_types.borrow().get(name).cloned().unwrap_or_default();
                let cols: Vec<String> = fields
                    .iter()
                    .enumerate()
                    .map(|(i, f)| match types.get(i).copied().flatten() {
                        Some(t) => format!("{}:{}", f, t.name()),
                        None => f.clone(),
                    })
                    .collect();
                sig.push_str(&format!("# {} {}\n", clean_name, cols.join(" ")));
            }
        }
        for func in self.module.get_functions() {
            let full_name = func.get_name().to_str().unwrap();
            if full_name == "main" || full_name.starts_with("trap_") || full_name.starts_with("parallel_") || full_name.starts_with("__llm_") { continue; }
            let name = if !prefix.is_empty() && full_name.starts_with(&prefix) {
                &full_name[prefix.len()..]
            } else {
                full_name
            };
            if exports.contains(&name.to_string()) {
                let param_count = func.count_params();
                sig.push_str(&format!(": {} {}", name, param_count));
                // `owned`: the result is a pointer the caller now owns. Without
                // it an importer took the result for a plain number: it never
                // released it, and passed it to functions that release their
                // parameters without a reference of its own (use after free).
                // Shape instances are left out (no header, not releasable as
                // a value).
                let returns_ptr = self.fn_returns_ptr.borrow().get(name).copied().unwrap_or(false);
                let returns_shape = self.fn_result_shapes.borrow().contains_key(name);
                let ret_ty = self.fn_return_types.borrow().get(name).cloned();
                if returns_ptr && !returns_shape && ret_ty.as_ref().is_none_or(|t| t.returns_ptr()) {
                    sig.push_str(" owned");
                }
                if let Some(rt) = ret_ty {
                    let rt_name = match &rt {
                        ParamType::Shape(s) if !prefix.is_empty() && s.starts_with(&prefix) => &s[prefix.len()..],
                        other => other.name(),
                    };
                    sig.push_str(&format!(" -> {}", rt_name));
                }
                // One entry per parameter, so importers check calls and pass
                // ownership the way this function expects: the declared type,
                // or for an untyped parameter `_` when this function releases
                // it and `&` when it only borrows it (passes it to @ffi
                // calls, reads it, uses it as an instance). Without `&` an
                // importer took a reference for the callee that nobody
                // released.
                let decl = self.fn_param_decl.borrow().get(name).cloned().unwrap_or_default();
                let names = self.fn_param_names.borrow().get(name).cloned();
                let drops = self.fn_param_ptrs.borrow().get(name).cloned().unwrap_or_default();
                let insts = self.fn_param_insts.borrow().get(name).cloned().unwrap_or_default();
                if let Some(names) = names.filter(|n| n.len() == param_count as usize) {
                    for (i, n) in names.iter().enumerate() {
                        let ty = match decl.get(i).cloned().flatten() {
                            Some(t) => t.name().to_string(),
                            None if drops.get(i).copied().unwrap_or(false) && !insts.get(i).copied().unwrap_or(false) => "_".to_string(),
                            None => "&".to_string(),
                        };
                        sig.push_str(&format!(" {}:{}", n, ty));
                    }
                }
                sig.push('\n');
            }
        }
        for (name, (params, _)) in self.templates.borrow().iter() {
            let clean_name = if !prefix.is_empty() && name.starts_with(&prefix) {
                &name[prefix.len()..]
            } else {
                name
            };
            if exports.contains(&clean_name.to_string()) {
                sig.push_str(&format!(": {} {}\n", clean_name, params.len()));
            }
        }
        sig
    }

    pub fn analyze_module_types(&self, exprs: &[Expr]) {
        // Imports are generated in source order, after this analysis; record
        // which module each imported symbol comes from now, so the analysis
        // can recognize calls into db and the like.
        for expr in exprs {
            if let Expr::Import(module, symbol, _) = expr {
                self.imports.borrow_mut().insert(symbol.clone(), module.clone());
            }
        }
        let imported_rets = self.import_return_types.borrow().clone();
        let all_returns = crate::compiler::analysis::function_result_types(exprs, &imported_rets);
        *self.fn_result_shapes.borrow_mut() = all_returns
            .iter()
            .filter_map(|(k, v)| match v {
                ParamType::Shape(s) => Some((k.clone(), s.clone())),
                _ => None,
            })
            .collect();
        {
            let mut fn_rets = self.fn_return_types.borrow_mut();
            for (k, v) in &all_returns {
                fn_rets.insert(k.clone(), v.clone());
                fn_rets.insert(self.mangle_name(k), v.clone());
                fn_rets.insert(self.resolve_func_name(k), v.clone());
            }
        }
        let mut fn_returns_ptr = self.fn_returns_ptr.borrow_mut();
        let mut fn_param_ptrs = self.fn_param_ptrs.borrow_mut();
        
        // 1. Initialize user-defined functions
        for expr in exprs {
            let actual_expr = match expr {
                Expr::Metadata(_, _, t) => &**t,
                _ => expr,
            };
            if let Expr::Define(name, params, _, _, _) = actual_expr {
                fn_returns_ptr.insert(name.clone(), false);
                let mangled = self.mangle_name(name);
                let resolved = self.resolve_func_name(name);
                fn_returns_ptr.insert(mangled.clone(), false);
                fn_returns_ptr.insert(resolved.clone(), false);
                
                // Declared types seed the flags; untyped parameters start
                // as plain values and are inferred below.
                let ptrs: Vec<bool> = params.iter().map(|p| p.ty.as_ref().is_some_and(|t| t.callee_drops())).collect();
                let inst: Vec<bool> = params.iter().map(|p| p.shape().is_some()).collect();
                let decl: Vec<Option<crate::compiler::ast::ParamType>> = params.iter().map(|p| p.ty.clone()).collect();
                let mut insts = self.fn_param_insts.borrow_mut();
                let mut decls = self.fn_param_decl.borrow_mut();
                for k in [name.clone(), mangled.clone(), resolved.clone()] {
                    fn_param_ptrs.insert(k.clone(), ptrs.clone());
                    insts.insert(k.clone(), inst.clone());
                    if decl.iter().any(Option::is_some) {
                        decls.insert(k.clone(), decl.clone());
                    }
                    self.fn_param_names.borrow_mut().insert(k, params.iter().map(|p| p.name.clone()).collect());
                }
            }
        }
        
        // 2. Iterate to fixed point
        let mut changed = true;
        let mut iterations = 0;
        while changed && iterations < 100 {
            changed = false;
            iterations += 1;
            
            for expr in exprs {
                let actual_expr = match expr {
                    Expr::Metadata(_, _, t) => &**t,
                    _ => expr,
                };
                if let Expr::Define(name, params, body, _, _) = actual_expr {
                    let mangled = self.mangle_name(name);
                    let resolved = self.resolve_func_name(name);
                    
                    let current_params = fn_param_ptrs.get(name).cloned().unwrap_or_else(|| vec![false; params.len()]);
                    
                    // Run a recursive constraints check on body
                    let mut stack_ptrs = current_params.clone();
                    let mut new_params = current_params.clone();
                    
                    self.infer_constraints(body, &mut stack_ptrs, &mut new_params, &fn_returns_ptr, &fn_param_ptrs);
                    
                    // Parameters this function uses as instances.
                    let declared = self.fn_param_decl.borrow().get(name).cloned().unwrap_or_default();
                    let is_declared = |i: usize| declared.get(i).is_some_and(Option::is_some);
                    let marks: Vec<usize> = self.inst_marks.borrow_mut().drain(..).filter(|i| !is_declared(*i)).collect();
                    if !marks.is_empty() {
                        let mut insts = self.fn_param_insts.borrow_mut();
                        let mut cur = insts.get(name).cloned().unwrap_or_else(|| vec![false; params.len()]);
                        let before = cur.clone();
                        for i in marks {
                            if i < cur.len() { cur[i] = true; }
                        }
                        if cur != before {
                            for k in [name.clone(), mangled.clone(), resolved.clone()] {
                                insts.insert(k, cur.clone());
                            }
                            changed = true;
                        }
                    }

                    // Parameters some caller passes a pointer to.
                    let site_ptrs: Vec<(String, usize)> = self.call_site_ptrs.borrow_mut().drain(..).collect();
                    for (callee, i) in site_ptrs {
                        let keys = [callee.clone(), self.mangle_name(&callee), self.resolve_func_name(&callee)];
                        let callee_declared = keys.iter().find_map(|k| self.fn_param_decl.borrow().get(k).cloned());
                        if callee_declared.is_some_and(|d| d.get(i).is_some_and(Option::is_some)) {
                            continue; // a declared type is final
                        }
                        let mut updated = None;
                        if let Some(p) = keys.iter().find_map(|k| fn_param_ptrs.get(k)) {
                            if i < p.len() && !p[i] {
                                let mut p = p.clone();
                                p[i] = true;
                                updated = Some(p);
                            }
                        }
                        if let Some(p) = updated {
                            for k in &keys {
                                if fn_param_ptrs.contains_key(k) {
                                    fn_param_ptrs.insert(k.clone(), p.clone());
                                }
                            }
                            changed = true;
                        }
                    }
                    // Keep flags a call site just set on this function (recursion).
                    let mut new_params: Vec<bool> = match fn_param_ptrs.get(name) {
                        Some(cur) => cur.iter().zip(new_params.iter()).map(|(a, b)| *a || *b).collect(),
                        None => new_params,
                    };
                    for (i, t) in declared.iter().enumerate() {
                        if let (Some(t), Some(flag)) = (t, new_params.get_mut(i)) {
                            *flag = t.callee_drops();
                        }
                    }

                    if new_params != current_params {
                        fn_param_ptrs.insert(name.clone(), new_params.clone());
                        fn_param_ptrs.insert(mangled.clone(), new_params.clone());
                        fn_param_ptrs.insert(resolved.clone(), new_params.clone());
                        changed = true;
                    }
                    
                    // Determine if the body returns a pointer. Instance
                    // parameters are borrowed, so returning one (fill the
                    // instance, hand it back) is not an owned result.
                    let insts_now = self.fn_param_insts.borrow().get(name).cloned().unwrap_or_default();
                    let ret_stack: Vec<bool> = fn_param_ptrs.get(name).unwrap().iter().enumerate()
                        .map(|(i, &p)| p && !insts_now.get(i).copied().unwrap_or(false))
                        .collect();
                    let returns_ptr = body.returns_ptr_with_stack(&ret_stack, &fn_returns_ptr);
                    if returns_ptr {
                        if fn_returns_ptr.get(name) != Some(&true) {
                            fn_returns_ptr.insert(name.clone(), true);
                            fn_returns_ptr.insert(mangled.clone(), true);
                            fn_returns_ptr.insert(resolved.clone(), true);
                            changed = true;
                        }
                    }
                }
            }
        }
    }

    fn infer_constraints(
        &self,
        expr: &Expr,
        stack_ptrs: &mut Vec<bool>,
        param_ptrs: &mut Vec<bool>,
        fn_returns_ptr: &HashMap<String, bool>,
        fn_param_ptrs: &HashMap<String, Vec<bool>>,
    ) {
        match expr {
            Expr::Let(_, val_expr, body_expr) => {
                self.infer_constraints(val_expr, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
                let val_ptr = val_expr.returns_ptr_with_stack(stack_ptrs, fn_returns_ptr);
                stack_ptrs.push(val_ptr);
                self.infer_constraints(body_expr, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
                stack_ptrs.pop();
            }
            Expr::Seq(l, r) => {
                self.infer_constraints(l, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
                self.infer_constraints(r, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
            }
            Expr::If(c, t, f) => {
                self.infer_constraints(c, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
                self.infer_constraints(t, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
                self.infer_constraints(f, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
            }
            Expr::Move(e) | Expr::Borrow(e) | Expr::MutBorrow(e) => {
                self.infer_constraints(e, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
            }
            Expr::Trap(t, f) => {
                self.infer_constraints(t, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
                self.infer_constraints(f, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
            }
            Expr::Cat(l, r) => {
                self.mark_as_ptr(l, stack_ptrs, param_ptrs);
                self.mark_as_ptr(r, stack_ptrs, param_ptrs);
                self.infer_constraints(l, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
                self.infer_constraints(r, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
            }
            Expr::Sub(s, b, l) => {
                self.mark_as_ptr(s, stack_ptrs, param_ptrs);
                self.infer_constraints(s, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
                self.infer_constraints(b, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
                self.infer_constraints(l, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
            }
            Expr::Len(e) => {
                self.mark_as_ptr(e, stack_ptrs, param_ptrs);
                self.infer_constraints(e, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
            }
            Expr::Loc(s, p) => {
                self.mark_as_ptr(s, stack_ptrs, param_ptrs);
                self.mark_as_ptr(p, stack_ptrs, param_ptrs);
                self.infer_constraints(s, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
                self.infer_constraints(p, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
            }
            Expr::Reg(s, r) => {
                self.mark_as_ptr(s, stack_ptrs, param_ptrs);
                self.mark_as_ptr(r, stack_ptrs, param_ptrs);
                self.infer_constraints(s, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
                self.infer_constraints(r, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
            }
            Expr::Split(s, d, idx) => {
                self.mark_as_ptr(s, stack_ptrs, param_ptrs);
                self.mark_as_ptr(d, stack_ptrs, param_ptrs);
                self.infer_constraints(s, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
                self.infer_constraints(d, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
                self.infer_constraints(idx, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
            }
            Expr::Write(h, s) => {
                self.mark_as_ptr(h, stack_ptrs, param_ptrs);
                self.mark_as_ptr(s, stack_ptrs, param_ptrs);
                self.infer_constraints(h, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
                self.infer_constraints(s, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
            }
            Expr::Apply(f, args) => {
                self.infer_constraints(f, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
                for arg in args {
                    self.infer_constraints(arg, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
                }
                if let Expr::Identifier(ref callee_name) = **f {
                    let resolved = self.resolve_func_name(callee_name);
                    // The parameter rows of db exec, query, insert and get are
                    // shape instances: a parameter handed straight to one of
                    // them is used as an instance even though the body never
                    // reads a field (it was released as a string).
                    let db_rows_arg = match self.imports.borrow().get(callee_name).map(String::as_str) {
                        Some("db") => match callee_name.as_str() {
                            "exec" | "insert" => Some(2),
                            "query" | "get" => Some(3),
                            _ => None,
                        },
                        _ => None,
                    };
                    if let Some(i) = db_rows_arg {
                        if let Some(arg) = args.get(i) {
                            self.mark_as_inst(arg, stack_ptrs.len(), param_ptrs.len());
                        }
                    }
                    // HTTP builtins whose first argument is a request handle (pointer),
                    // plus set_guard_deny whose callback takes a request handle.
                    if self.imports.borrow().get(callee_name).map(String::as_str) == Some("http") {
                        match callee_name.as_str() {
                            "reply" | "respond" | "guard_deny" | "ctx" | "set_ctx"
                            | "body" | "read_body" | "body_error" | "get_header" => {
                                if let Some(arg) = args.first() {
                                    self.mark_as_ptr(arg, stack_ptrs, param_ptrs);
                                }
                            }
                            "set_guard_deny" => {
                                if let Some(Expr::Identifier(cb)) = args.first() {
                                    self.call_site_ptrs.borrow_mut().push((cb.clone(), 0));
                                }
                            }
                            _ => {}
                        }
                    }
                    
                    if resolved == "verify" || resolved == "crypto_verify" {
                        if args.len() >= 3 {
                            self.mark_as_ptr(&args[0], stack_ptrs, param_ptrs);
                            self.mark_as_ptr(&args[1], stack_ptrs, param_ptrs);
                            self.mark_as_ptr(&args[2], stack_ptrs, param_ptrs);
                        }
                    } else if resolved == "sign" || resolved == "crypto_sign" {
                        if args.len() >= 2 {
                            self.mark_as_ptr(&args[0], stack_ptrs, param_ptrs);
                            self.mark_as_ptr(&args[1], stack_ptrs, param_ptrs);
                        }
                    } else if let Some(param_types) = fn_param_ptrs.get(&resolved).or_else(|| fn_param_ptrs.get(callee_name)) {
                        let callee_insts = {
                            let fpi = self.fn_param_insts.borrow();
                            fpi.get(&resolved).or_else(|| fpi.get(callee_name)).cloned().unwrap_or_default()
                        };
                        for (i, arg) in args.iter().enumerate() {
                            if callee_insts.get(i).copied().unwrap_or(false) {
                                self.mark_as_inst(arg, stack_ptrs.len(), param_ptrs.len());
                            }
                        }
                        for (i, (arg, &is_ptr)) in args.iter().zip(param_types.iter()).enumerate() {
                            if is_ptr {
                                self.mark_as_ptr(arg, stack_ptrs, param_ptrs);
                            } else if arg.returns_ptr_with_stack(stack_ptrs, fn_returns_ptr) {
                                // The caller passes a pointer here, so the callee
                                // owns (and must drop) this parameter even if its
                                // body never uses it as one.
                                self.call_site_ptrs.borrow_mut().push((callee_name.clone(), i));
                            }
                        }
                    }
                }
            }
            Expr::Get(inst, _, idx) => {
                self.mark_as_inst(inst, stack_ptrs.len(), param_ptrs.len());
                self.mark_as_ptr(inst, stack_ptrs, param_ptrs);
                self.infer_constraints(inst, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
                self.infer_constraints(idx, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
            }
            Expr::Set(inst, _, idx, val) => {
                self.mark_as_inst(inst, stack_ptrs.len(), param_ptrs.len());
                self.mark_as_ptr(inst, stack_ptrs, param_ptrs);
                self.infer_constraints(inst, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
                self.infer_constraints(idx, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
                self.infer_constraints(val, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
            }
            Expr::Unpack(expr, _) => {
                self.mark_as_ptr(expr, stack_ptrs, param_ptrs);
                self.infer_constraints(expr, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
            }
            Expr::Join(l, r, _, _) => {
                self.mark_as_ptr(l, stack_ptrs, param_ptrs);
                self.mark_as_ptr(r, stack_ptrs, param_ptrs);
                self.infer_constraints(l, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
                self.infer_constraints(r, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
            }
            Expr::Pack(expr) => {
                self.mark_as_inst(expr, stack_ptrs.len(), param_ptrs.len());
                self.mark_as_ptr(expr, stack_ptrs, param_ptrs);
                self.infer_constraints(expr, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
            }
            Expr::Map(inst, _, func) => {
                self.mark_as_inst(inst, stack_ptrs.len(), param_ptrs.len());
                self.mark_as_ptr(inst, stack_ptrs, param_ptrs);
                self.infer_constraints(inst, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
                self.infer_constraints(func, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
            }
            Expr::Filter(inst, func) => {
                self.mark_as_inst(inst, stack_ptrs.len(), param_ptrs.len());
                self.mark_as_ptr(inst, stack_ptrs, param_ptrs);
                self.infer_constraints(inst, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
                self.infer_constraints(func, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
            }
            Expr::HttpClient(m, u, b) => {
                self.mark_as_ptr(m, stack_ptrs, param_ptrs);
                self.mark_as_ptr(u, stack_ptrs, param_ptrs);
                self.mark_as_ptr(b, stack_ptrs, param_ptrs);
                self.infer_constraints(m, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
                self.infer_constraints(u, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
                self.infer_constraints(b, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
            }
            Expr::HttpServer(_, arg) => {
                self.mark_as_ptr(arg, stack_ptrs, param_ptrs);
                self.infer_constraints(arg, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
            }
            Expr::FileOpen(p, m) => {
                self.mark_as_ptr(p, stack_ptrs, param_ptrs);
                self.mark_as_ptr(m, stack_ptrs, param_ptrs);
                self.infer_constraints(p, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
                self.infer_constraints(m, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
            }
            // Text operands: the value is a string.
            Expr::Env(e) | Expr::Panic(e) | Expr::Read(e) => {
                self.mark_as_ptr(e, stack_ptrs, param_ptrs);
                self.infer_constraints(e, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
            }
            Expr::HttpHeader(r, n) => {
                self.mark_as_ptr(r, stack_ptrs, param_ptrs);
                self.mark_as_ptr(n, stack_ptrs, param_ptrs);
                self.infer_constraints(r, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
                self.infer_constraints(n, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
            }
            // Numeric operands: nothing to mark, but a parameter used further
            // down (`= sl $ s 2`) must still be found.
            Expr::BinaryOp(_, l, r) | Expr::MoneyOp(_, l, r) | Expr::TimeGet(l, r) => {
                self.infer_constraints(l, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
                self.infer_constraints(r, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
            }
            Expr::Str(e) | Expr::MoneyStr(e) | Expr::New(_, e) => {
                self.infer_constraints(e, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
            }
            Expr::TimeSet(a, b, c, d, e, f) => {
                for x in [a, b, c, d, e, f] {
                    self.infer_constraints(x, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
                }
            }
            Expr::OtelEmit(t, a, b, c) => {
                for x in [t, a, b, c] {
                    self.infer_constraints(x, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
                }
            }
            Expr::Metadata(_, _, t) => {
                self.infer_constraints(t, stack_ptrs, param_ptrs, fn_returns_ptr, fn_param_ptrs);
            }
            _ => {}
        }
    }

    /// Records that `expr`, if it names a parameter, is used as a shape instance.
    fn mark_as_inst(&self, expr: &Expr, stack_len: usize, param_count: usize) {
        match expr {
            Expr::DeBruijn(idx) => {
                if *idx < stack_len {
                    let actual_idx = stack_len - 1 - idx;
                    if actual_idx < param_count {
                        self.inst_marks.borrow_mut().push(actual_idx);
                    }
                }
            }
            Expr::Move(e) | Expr::Borrow(e) | Expr::MutBorrow(e) => self.mark_as_inst(e, stack_len, param_count),
            _ => {}
        }
    }

    fn mark_as_ptr(&self, expr: &Expr, stack_ptrs: &mut [bool], param_ptrs: &mut [bool]) {
        match expr {
            Expr::DeBruijn(idx) => {
                if *idx < stack_ptrs.len() {
                    let actual_idx = stack_ptrs.len() - 1 - idx;
                    stack_ptrs[actual_idx] = true;
                    if actual_idx < param_ptrs.len() {
                        param_ptrs[actual_idx] = true;
                    }
                }
            }
            Expr::Move(e) | Expr::Borrow(e) | Expr::MutBorrow(e) => {
                self.mark_as_ptr(e, stack_ptrs, param_ptrs);
            }
            _ => {}
        }
    }
}
