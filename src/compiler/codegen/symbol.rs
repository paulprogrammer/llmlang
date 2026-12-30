use crate::compiler::ast::{Expr, FieldType, Param, ParamType};
use crate::compiler::codegen::CodeGen;
use crate::compiler::error::CompileError;
use crate::compiler::hir::lower::{lower_single_function, ModuleLowerEnv};
use crate::compiler::hir::{HirFunction, HirModule};
use inkwell::values::{BasicValueEnum, FunctionValue};
use std::collections::HashMap;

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
        if name == "main" {
            return name.to_string();
        }
        // mangle_prefix is the input_path hash, computed once in CodeGen::new.
        format!("{}{}", self.mangle_prefix, name)
    }

    pub fn gen_import(&self, _module_alias: &str, symbol_name: &str, arity: usize) {
        self.imports
            .borrow_mut()
            .insert(symbol_name.to_string(), _module_alias.to_string());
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

    /// Emits a complete lowered HIR module into LLVM IR.
    pub fn emit_hir_module(&self, hir: &HirModule) -> Result<(), CompileError> {
        for shape in &hir.shapes {
            self.gen_shape(&shape.name, &shape.fields, &shape.types, shape.exported);
        }

        for imp in &hir.imports {
            self.imports
                .borrow_mut()
                .insert(imp.symbol.clone(), imp.module.clone());
            let fn_type = self.llvm_fn_type_from_sig(&imp.param_types, &imp.return_type, false);
            if self.module.get_function(&imp.mangled_name).is_none() {
                self.module.add_function(&imp.mangled_name, fn_type, None);
            }
        }

        for tmpl in &hir.exported_templates {
            self.has_exports.set(true);
            self.exports.borrow_mut().push(tmpl.name.clone());
            let params: Vec<Param> = tmpl
                .params
                .iter()
                .map(|(n, ty)| Param {
                    name: n.clone(),
                    expand: true,
                    ty: ty.clone(),
                })
                .collect();
            self.templates.borrow_mut().insert(
                tmpl.name.clone(),
                (params, Expr::Integer(0)),
            );
            self.fn_return_types
                .borrow_mut()
                .insert(tmpl.name.clone(), tmpl.return_type.clone());
        }

        // Pre-declare all function prototypes so mutual recursion and FnRef
        // callbacks resolve unconditionally before bodies are lowered to IR.
        for func in &hir.functions {
            if func.exported {
                self.has_exports.set(true);
                self.exports.borrow_mut().push(func.name.clone());
            }
            let decl: Vec<ParamType> = func.params.iter().map(|p| p.param_ty.clone()).collect();
            let pnames: Vec<String> = func.params.iter().map(|p| p.name.clone()).collect();
            self.fn_param_decl
                .borrow_mut()
                .insert(func.name.clone(), decl.clone());
            self.fn_param_decl
                .borrow_mut()
                .insert(func.final_name.clone(), decl.clone());
            self.fn_param_names
                .borrow_mut()
                .insert(func.name.clone(), pnames);
            self.fn_return_types
                .borrow_mut()
                .insert(func.name.clone(), func.return_type.clone());
            self.fn_return_types
                .borrow_mut()
                .insert(func.final_name.clone(), func.return_type.clone());

            let fn_type =
                self.llvm_fn_type_from_sig(&decl, &func.return_type, func.is_main);
            let llvm_fn = if let Some(f) = self.module.get_function(&func.final_name) {
                f
            } else {
                self.module.add_function(&func.final_name, fn_type, None)
            };
            if !func.exported && !func.is_main {
                llvm_fn.set_linkage(inkwell::module::Linkage::Internal);
            }
        }

        for func in &hir.functions {
            self.emit_hir_function(func)?;
        }
        Ok(())
    }

    pub fn emit_hir_function(&self, func: &HirFunction) -> Result<FunctionValue<'ctx>, CompileError> {
        self.current_line.set(func.line);
        let param_types: Vec<ParamType> = func.params.iter().map(|p| p.param_ty.clone()).collect();
        let fn_type = self.llvm_fn_type_from_sig(&param_types, &func.return_type, func.is_main);
        let llvm_fn = if let Some(f) = self.module.get_function(&func.final_name) {
            f
        } else {
            self.module.add_function(&func.final_name, fn_type, None)
        };
        if !func.exported && !func.is_main {
            llvm_fn.set_linkage(inkwell::module::Linkage::Internal);
        }

        let entry = self.context.append_basic_block(llvm_fn, "entry");
        let use_early_exit = func.body.has_early_return();
        let ret_llvm_ty: inkwell::types::BasicTypeEnum<'ctx> = llvm_fn
            .get_type()
            .get_return_type()
            .unwrap_or_else(|| self.context.i64_type().into());
        self.builder.position_at_end(entry);
        let early_exit = if use_early_exit {
            let fn_exit = self.context.append_basic_block(llvm_fn, "fn_exit");
            let ret_slot = self.builder.build_alloca(ret_llvm_ty, "ret_slot").unwrap();
            Some((ret_slot, ret_llvm_ty, fn_exit))
        } else {
            None
        };

        let mut locals: Vec<Option<BasicValueEnum<'ctx>>> =
            vec![None; func.num_locals.max(func.params.len() as u32) as usize];
        for (i, p) in func.params.iter().enumerate() {
            locals[p.id.0 as usize] = Some(llvm_fn.get_nth_param(i as u32).unwrap());
        }

        if func.is_main && func.params.is_empty() {
            let i32_ty: inkwell::types::BasicMetadataTypeEnum<'ctx> =
                self.context.i32_type().into();
            let ptr_ty: inkwell::types::BasicMetadataTypeEnum<'ctx> =
                self.context.ptr_type(inkwell::AddressSpace::default()).into();
            let args_init_fn = self.get_or_add_external_fn(
                "llm_args_init",
                self.context.void_type().fn_type(&[i32_ty, ptr_ty], false),
            );
            let argc = llvm_fn.get_nth_param(0).unwrap();
            let argv = llvm_fn.get_nth_param(1).unwrap();
            self.builder
                .build_call(args_init_fn, &[argc.into(), argv.into()], "args_init")
                .unwrap();
        }

        let mut start_time = None;
        if func.otel_span.is_some() {
            let get_time_fn = self.get_or_add_external_fn(
                "llm_get_time_ns",
                self.context.i64_type().fn_type(&[], false),
            );
            start_time = Some(self.get_call_res(
                self.builder
                    .build_call(get_time_fn, &[], "start_time")
                    .unwrap(),
            )?);
            let enter_span_fn = self.get_or_add_external_fn(
                "llm_otel_enter_span",
                self.context.void_type().fn_type(&[], false),
            );
            self.builder
                .build_call(enter_span_fn, &[], "enter_span")
                .unwrap();
        }

        let prev_ret_target = *self.fn_return_target.borrow();
        let prev_in_otel = self.in_otel_span.replace(func.otel_span.is_some());
        *self.fn_return_target.borrow_mut() = early_exit;
        let body_res = self.emit_hir_block(&func.body, &mut locals);
        *self.fn_return_target.borrow_mut() = prev_ret_target;
        self.in_otel_span.set(prev_in_otel);
        let ret_val_opt = body_res?;

        let direct_ret_val = if let Some((ret_slot, _, fn_exit)) = early_exit {
            if let Some(ret_val) = ret_val_opt {
                let coerced = self.coerce_value_for_type(ret_val, ret_llvm_ty)?;
                self.builder.build_store(ret_slot, coerced).unwrap();
                self.builder.build_unconditional_branch(fn_exit).unwrap();
            }
            self.builder.position_at_end(fn_exit);
            None
        } else {
            ret_val_opt
        };

        if let (Some(span_name), Some(start)) = (func.otel_span.as_deref(), start_time) {
            let get_time_fn = self.get_or_add_external_fn(
                "llm_get_time_ns",
                self.context.i64_type().fn_type(&[], false),
            );
            let end_time = self.get_call_res(
                self.builder
                    .build_call(get_time_fn, &[], "end_time")
                    .unwrap(),
            )?;
            let emit_span_fn = self.get_or_add_external_fn(
                "llm_otel_emit_span",
                self.context.void_type().fn_type(
                    &[
                        self.context.i64_type().into(),
                        self.context.i64_type().into(),
                        self.context.i64_type().into(),
                    ],
                    false,
                ),
            );
            let name_ptr = self.gen_string_constant(span_name);
            self.builder
                .build_call(
                    emit_span_fn,
                    &[self.as_int(name_ptr)?.into(), start.into(), end_time.into()],
                    "emit_span",
                )
                .unwrap();
            let exit_span_fn = self.get_or_add_external_fn(
                "llm_otel_exit_span",
                self.context.void_type().fn_type(&[], false),
            );
            self.builder
                .build_call(exit_span_fn, &[], "exit_span")
                .unwrap();
        }

        if func.is_main {
            let shutdown_fn = self.get_or_add_external_fn(
                "llm_runtime_shutdown",
                self.context.void_type().fn_type(&[], false),
            );
            self.builder
                .build_call(shutdown_fn, &[], "runtime_shutdown")
                .unwrap();
        }

        let ret_val = match (early_exit, direct_ret_val) {
            (Some((ret_slot, _, _)), _) => self
                .builder
                .build_load(ret_llvm_ty, ret_slot, "ret_val")
                .unwrap(),
            (None, Some(v)) => self.coerce_value_for_type(v, ret_llvm_ty)?,
            (None, None) => return Err(self.err("E029: missing return value on non-exit block")),
        };
        self.builder.build_return(Some(&ret_val)).unwrap();
        Ok(llvm_fn)
    }

    pub fn gen_function(
        &self,
        name: &str,
        params: Vec<Param>,
        body: &Expr,
        exported: bool,
        otel_span_name: Option<String>,
    ) -> Result<FunctionValue<'ctx>, CompileError> {
        self.gen_function_typed(
            name,
            params,
            body,
            exported,
            ParamType::Kind(FieldType::Int),
            otel_span_name,
        )
    }

    /// Adapter for unit tests calling `gen_function_typed` piecemeal without
    /// going through `lower_module`.
    pub fn gen_function_typed(
        &self,
        name: &str,
        params: Vec<Param>,
        body: &Expr,
        exported: bool,
        ret_ty: ParamType,
        otel_span_name: Option<String>,
    ) -> Result<FunctionValue<'ctx>, CompileError> {
        let final_name = crate::compiler::hir::lower::compute_final_name(
            self.get_module_name(),
            &self.mangle_prefix,
            name,
            exported,
        );
        let decl: Vec<ParamType> = params.iter().map(|p| p.ty.clone()).collect();
        let pnames: Vec<String> = params.iter().map(|p| p.name.clone()).collect();
        self.fn_param_decl
            .borrow_mut()
            .entry(name.to_string())
            .or_insert_with(|| decl.clone());
        self.fn_param_decl
            .borrow_mut()
            .entry(final_name.clone())
            .or_insert(decl);
        self.fn_param_names
            .borrow_mut()
            .entry(name.to_string())
            .or_insert(pnames);
        self.fn_return_types
            .borrow_mut()
            .entry(name.to_string())
            .or_insert_with(|| ret_ty.clone());
        self.fn_return_types
            .borrow_mut()
            .entry(final_name.clone())
            .or_insert_with(|| ret_ty.clone());

        if exported {
            self.has_exports.set(true);
            self.exports.borrow_mut().push(name.to_string());
        }
        if params.iter().any(|p| p.expand) {
            self.templates
                .borrow_mut()
                .insert(name.to_string(), (params.clone(), body.clone()));
            self.templates
                .borrow_mut()
                .insert(final_name.clone(), (params, body.clone()));
            let fn_type = self.context.i64_type().fn_type(&[], false);
            return Ok(self.module.add_function(&final_name, fn_type, None));
        }

        let env = self.build_lower_env(name, &params, &ret_ty, &final_name);
        let hir_fn =
            lower_single_function(name, &params, body, exported, &ret_ty, otel_span_name, &env)?;
        self.emit_hir_function(&hir_fn)
    }

    fn build_lower_env(
        &self,
        name: &str,
        params: &[Param],
        ret_ty: &ParamType,
        final_name: &str,
    ) -> ModuleLowerEnv {
        let shapes = self.shapes.borrow().clone();
        let mut param_types = self.import_param_decl.borrow().clone();
        param_types.extend(self.fn_param_decl.borrow().clone());
        let mut fn_returns = self.import_return_types.borrow().clone();
        fn_returns.extend(self.fn_return_types.borrow().clone());
        let mut functions = HashMap::new();
        for (k, v) in &param_types {
            functions.insert(k.clone(), v.len());
        }
        let mut f = self.module.get_first_function();
        while let Some(func) = f {
            if let Ok(n) = func.get_name().to_str() {
                functions.entry(n.to_string()).or_insert(func.count_params() as usize);
            }
            f = func.get_next_function();
        }
        functions.insert(name.to_string(), params.len());
        param_types.insert(
            name.to_string(),
            params.iter().map(|p| p.ty.clone()).collect(),
        );
        fn_returns.insert(name.to_string(), ret_ty.clone());

        let imports = self.imports.borrow().clone();
        let mut db_helpers = std::collections::HashSet::new();
        for (sym, m) in &imports {
            if m == "db" && (sym == "insert" || sym == "get") {
                db_helpers.insert(sym.clone());
            }
        }
        let mut fn_final_names = HashMap::new();
        fn_final_names.insert(name.to_string(), final_name.to_string());
        for (k, _) in self.fn_param_decl.borrow().iter() {
            if !imports.contains_key(k) {
                fn_final_names
                    .entry(k.clone())
                    .or_insert_with(|| self.resolve_func_name(k));
            }
        }
        let templates = self.templates.borrow().clone();
        for k in templates.keys() {
            functions
                .entry(k.clone())
                .or_insert_with(|| templates[k].0.len());
            fn_final_names.entry(k.clone()).or_insert_with(|| k.clone());
        }

        ModuleLowerEnv {
            filename: self.input_path.clone(),
            module_name: self.module_name.clone(),
            mangle_prefix: self.mangle_prefix.clone(),
            shapes,
            shape_types: self.shape_types.borrow().clone(),
            functions,
            param_types,
            param_names: HashMap::new(),
            fn_returns,
            fn_final_names,
            fn_max_fork_depth: self.fn_max_fork_depth.borrow().clone(),
            fn_mutates_shape_param: self.fn_mutates_shape_param.borrow().clone(),
            fn_readonly_params: HashMap::new(),
            imports,
            ffi_modules: self.ffi_modules.borrow().clone(),
            db_helpers,
            templates,
            expr_lines: HashMap::new(),
            fn_lines: HashMap::new(),
        }
    }

    pub fn analyze_module_types(&self, exprs: &[Expr]) {
        let imported_params: HashMap<_, _> = self
            .import_param_decl
            .borrow()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let imported_returns: HashMap<_, _> = self
            .import_return_types
            .borrow()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let opts = self.lower_options(false, imported_params, imported_returns);
        let env = ModuleLowerEnv::from_exprs(exprs, &opts);

        *self.imports.borrow_mut() = env.imports;
        *self.fn_max_fork_depth.borrow_mut() = env.fn_max_fork_depth;
        *self.fn_mutates_shape_param.borrow_mut() = env.fn_mutates_shape_param;

        let mod_name = self.get_module_name().to_string();
        let mut decls = self.fn_param_decl.borrow_mut();
        let mut names_map = self.fn_param_names.borrow_mut();
        let mut fn_rets = self.fn_return_types.borrow_mut();
        for (k, v) in &env.fn_returns {
            fn_rets.insert(k.clone(), v.clone());
            fn_rets.insert(self.mangle_name(k), v.clone());
            fn_rets.insert(self.resolve_func_name(k), v.clone());
            if mod_name != "main" && mod_name != "test" {
                fn_rets.insert(format!("{}_{}", mod_name, k), v.clone());
            }
        }
        for expr in exprs {
            let actual_expr = crate::compiler::hir::lower::unwrap_metadata(expr);
            if let Expr::Define(b) = actual_expr {
                let (name, params, _, exported, _) = b.as_ref();
                let decl: Vec<ParamType> = params.iter().map(|p| p.ty.clone()).collect();
                let pnames: Vec<String> = params.iter().map(|p| p.name.clone()).collect();
                let mut keys = vec![
                    name.clone(),
                    self.mangle_name(name),
                    self.resolve_func_name(name),
                ];
                if *exported && mod_name != "main" && mod_name != "test" {
                    keys.push(format!("{}_{}", mod_name, name));
                }
                for k in keys {
                    decls.insert(k.clone(), decl.clone());
                    names_map.insert(k, pnames.clone());
                }
            }
        }
    }
}
