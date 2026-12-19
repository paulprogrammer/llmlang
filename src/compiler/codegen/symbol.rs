use crate::compiler::ast::{Expr, FieldType, Param, ParamType};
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
        self.gen_function_typed(name, params, body, exported, ParamType::Kind(FieldType::Int), otel_span_name)
    }

    pub fn gen_function_typed(
        &self,
        name: &str,
        params: Vec<Param>,
        body: &Expr,
        exported: bool,
        ret_ty: ParamType,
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
                    || self.fn_param_decl.borrow().contains_key(&resolved)
                    || self.fn_param_decl.borrow().contains_key(&call_name)
                {
                    functions.insert(call_name, 0);
                }
            }
            functions.insert(name.to_string(), params.len());

            if let Err(err_code) = crate::compiler::analysis::verify::check_param_shapes(name, &params, &ret_ty, &shapes) {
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
            if let Err(err_code) = crate::compiler::analysis::verify::check_return_type(name, &ret_ty, body, &verify_ctx) {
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
        for i in 0..arg_count {
            // An instance parameter is borrowed and has no reference count:
            // returning it or yielding it from an if hands back the caller's
            // own instance, never a new reference.
            let is_ptr = params[i].ty.callee_drops();
            stack.push(StackItem {
                value: function.get_nth_param(i as u32).unwrap(),
                state: VariableState::Available,
                // A shape-typed parameter carries its shape (G, S, jn, insert).
                shape: params[i].shape().map(str::to_string),
                is_ptr,
                owned: is_ptr,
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
        let fn_owns_ret = !matches!(ret_ty, ParamType::Shape(_)) && ret_ty.returns_ptr();
        if fn_owns_ret
            && ret_val.is_int_value()
            && self.infer_shape(body, &stack).is_none()
            && !self.is_owned_ptr(body, &stack)
            && !crate::compiler::analysis::is_null_sentinel(body)
        {
            let i64_type = self.context.i64_type();
            let dup_fn = self.get_or_add_external_fn("llm_dup", i64_type.fn_type(&[i64_type.into()], false));
            let call = self.builder.build_call(dup_fn, &[ret_val.into()], "ret_ref").unwrap();
            ret_val = self.get_call_res(call);
        }
        // Shape parameters arrive borrowed; skip auto-dropping them.
        for (i, item) in stack.iter().enumerate() {
            if params[i].shape().is_some() {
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
                    .map(|(i, f)| format!("{}:{}", f, types[i].name()))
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
                if let Some(rt) = self.fn_return_types.borrow().get(name) {
                    let rt_name = match rt {
                        ParamType::Shape(s) if !prefix.is_empty() && s.starts_with(&prefix) => &s[prefix.len()..],
                        other => other.name(),
                    };
                    sig.push_str(&format!(" -> {}", rt_name));
                }
                let decl = self.fn_param_decl.borrow().get(name).cloned().unwrap_or_default();
                let names = self.fn_param_names.borrow().get(name).cloned();
                if let Some(names) = names.filter(|n| n.len() == param_count as usize) {
                    for (i, n) in names.iter().enumerate() {
                        let ty_name = match &decl[i] {
                            ParamType::Shape(s) if !prefix.is_empty() && s.starts_with(&prefix) => &s[prefix.len()..],
                            other => other.name(),
                        };
                        sig.push_str(&format!(" {}:{}", n, ty_name));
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
                sig.push_str(&format!(": {} {}", clean_name, params.len()));
                if let Some(rt) = self.fn_return_types.borrow().get(clean_name) {
                    let rt_name = match rt {
                        ParamType::Shape(s) if !prefix.is_empty() && s.starts_with(&prefix) => &s[prefix.len()..],
                        other => other.name(),
                    };
                    sig.push_str(&format!(" -> {}", rt_name));
                }
                for p in params {
                    let ty_name = match &p.ty {
                        ParamType::Shape(s) if !prefix.is_empty() && s.starts_with(&prefix) => &s[prefix.len()..],
                        other => other.name(),
                    };
                    sig.push_str(&format!(" {}:{}", p.name, ty_name));
                }
                sig.push('\n');
            }
        }
        sig
    }

    pub fn analyze_module_types(&self, exprs: &[Expr]) {
        // Imports are generated in source order; record which module each
        // imported symbol comes from now so codegen and verification see them.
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

        let mod_name = self.get_module_name().to_string();
        let mut fn_rets = self.fn_return_types.borrow_mut();
        for (k, v) in &all_returns {
            fn_rets.insert(k.clone(), v.clone());
            fn_rets.insert(self.mangle_name(k), v.clone());
            fn_rets.insert(self.resolve_func_name(k), v.clone());
            if mod_name != "main" && mod_name != "test" {
                fn_rets.insert(format!("{}_{}", mod_name, k), v.clone());
            }
        }
        drop(fn_rets);

        let mut fn_returns_ptr = self.fn_returns_ptr.borrow_mut();
        let mut decls = self.fn_param_decl.borrow_mut();
        let mut names_map = self.fn_param_names.borrow_mut();
        let mut shape_fns = Vec::new();
        for expr in exprs {
            let actual_expr = match expr {
                Expr::Metadata(_, _, t) => &**t,
                _ => expr,
            };
            if let Expr::Define(name, params, body, exported, ret_ty) = actual_expr {
                let is_shape = matches!(ret_ty, ParamType::Shape(_));
                let returns_ptr = if is_shape { false } else { ret_ty.returns_ptr() };
                let decl: Vec<ParamType> = params.iter().map(|p| p.ty.clone()).collect();
                let pnames: Vec<String> = params.iter().map(|p| p.name.clone()).collect();
                let mut keys = vec![name.clone(), self.mangle_name(name), self.resolve_func_name(name)];
                if *exported && mod_name != "main" && mod_name != "test" {
                    keys.push(format!("{}_{}", mod_name, name));
                }
                for k in &keys {
                    fn_returns_ptr.insert(k.clone(), returns_ptr);
                    decls.insert(k.clone(), decl.clone());
                    names_map.insert(k.clone(), pnames.clone());
                }
                if is_shape {
                    shape_fns.push((keys, params, body));
                }
            }
        }
        loop {
            let mut changed = false;
            for (keys, params, body) in &shape_fns {
                let ret_stack: Vec<bool> = params.iter().map(|p| p.ty.callee_drops()).collect();
                let new_val = body.returns_ptr_with_stack(&ret_stack, &fn_returns_ptr);
                if fn_returns_ptr.get(&keys[0]).copied() != Some(new_val) {
                    for k in keys {
                        fn_returns_ptr.insert(k.clone(), new_val);
                    }
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
    }
}
