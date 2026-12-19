use crate::compiler::ast::{Expr, FieldType, Param, ParamType};
use crate::compiler::codegen::CodeGen;
use crate::compiler::error::CompileError;
use crate::compiler::hir::lower::{lower_single_function, ModuleLowerEnv};
use crate::compiler::hir::{HirFunction, HirModule};
use inkwell::passes::PassBuilderOptions;
use inkwell::targets::FileType;
use inkwell::values::{BasicValueEnum, FunctionValue};
use inkwell::OptimizationLevel;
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
    pub fn emit_hir_module(&self, hir: &HirModule) {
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
            self.emit_hir_function(func);
        }
    }

    pub fn emit_hir_function(&self, func: &HirFunction) -> FunctionValue<'ctx> {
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
        self.builder.position_at_end(entry);

        let mut locals: Vec<Option<BasicValueEnum<'ctx>>> =
            vec![None; func.num_locals.max(func.params.len() as u32) as usize];
        for (i, p) in func.params.iter().enumerate() {
            locals[p.id.0 as usize] = Some(llvm_fn.get_nth_param(i as u32).unwrap());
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
            ));
            let enter_span_fn = self.get_or_add_external_fn(
                "llm_otel_enter_span",
                self.context.void_type().fn_type(&[], false),
            );
            self.builder
                .build_call(enter_span_fn, &[], "enter_span")
                .unwrap();
        }

        let ret_val = self.emit_hir_block(&func.body, &mut locals);

        if let (Some(span_name), Some(start)) = (func.otel_span.as_deref(), start_time) {
            let get_time_fn = self.get_or_add_external_fn(
                "llm_get_time_ns",
                self.context.i64_type().fn_type(&[], false),
            );
            let end_time = self.get_call_res(
                self.builder
                    .build_call(get_time_fn, &[], "end_time")
                    .unwrap(),
            );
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
                    &[self.as_int(name_ptr).into(), start.into(), end_time.into()],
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
            let wait_all_fn = self.get_or_add_external_fn(
                "llm_emit_wait_all",
                self.context.void_type().fn_type(&[], false),
            );
            self.builder
                .build_call(wait_all_fn, &[], "wait_all")
                .unwrap();
        }

        let ret_val = match llvm_fn.get_type().get_return_type() {
            Some(inkwell::types::BasicTypeEnum::FloatType(_)) if !ret_val.is_float_value() => {
                let i = self.as_int(ret_val);
                self.builder
                    .build_signed_int_to_float(i, self.context.f64_type(), "ret_f64")
                    .unwrap()
                    .into()
            }
            Some(inkwell::types::BasicTypeEnum::IntType(_)) if !ret_val.is_int_value() => {
                self.as_int(ret_val).into()
            }
            _ => ret_val,
        };
        self.builder.build_return(Some(&ret_val)).unwrap();
        llvm_fn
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
            lower_single_function(name, &params, body, exported, &ret_ty, otel_span_name, &env)
                .map_err(|code| CompileError::new(&code, &self.input_path, 1))?;
        Ok(self.emit_hir_function(&hir_fn))
    }

    fn build_lower_env(
        &self,
        name: &str,
        params: &[Param],
        ret_ty: &ParamType,
        final_name: &str,
    ) -> ModuleLowerEnv {
        let shapes = self.shapes.borrow().clone();
        let shape_field_counts = shapes.iter().map(|(k, v)| (k.clone(), v.len())).collect();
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
            module_name: self.module_name.clone(),
            mangle_prefix: self.mangle_prefix.clone(),
            parallel_threshold: self.config.parallel_threshold,
            max_parallel_depth: self.max_parallel_depth,
            shapes,
            shape_types: self.shape_types.borrow().clone(),
            shape_field_counts,
            functions,
            param_types,
            fn_returns,
            fn_final_names,
            fn_returns_owned: self.fn_returns_owned.borrow().clone(),
            imports,
            ffi_modules: self.ffi_modules.borrow().clone(),
            db_helpers,
            templates,
        }
    }

    pub fn emit_to_file(&self, path: &str) -> Result<(), String> {
        let sel = crate::compiler::targets::select(
            self.config.target.as_deref(),
            self.config.cpu.as_deref(),
        )?;
        let target_machine = sel
            .target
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
        self.module
            .set_data_layout(&target_machine.get_target_data().get_data_layout());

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
                    func.add_attribute(
                        inkwell::attributes::AttributeLoc::Function,
                        self.context.create_enum_attribute(uwtable, 2),
                    );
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
                    func.add_attribute(
                        inkwell::attributes::AttributeLoc::Function,
                        self.context.create_enum_attribute(asan, 0),
                    );
                    func.add_attribute(
                        inkwell::attributes::AttributeLoc::Function,
                        self.context.create_string_attribute("frame-pointer", "all"),
                    );
                }
                f = func.get_next_function();
            }
        }

        // Run LLVM vectorization passes via PassBuilderOptions
        let options = PassBuilderOptions::create();
        options.set_loop_vectorization(true);
        options.set_loop_slp_vectorization(true);
        let pipeline = if self.config.sanitize {
            "default<O3>,asan"
        } else {
            "default<O3>"
        };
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
                let types = self
                    .shape_types
                    .borrow()
                    .get(name)
                    .cloned()
                    .unwrap_or_default();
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
            if full_name == "main"
                || full_name.starts_with("trap_")
                || full_name.starts_with("parallel_")
                || full_name.starts_with("__llm_")
            {
                continue;
            }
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
                        ParamType::Shape(s) if !prefix.is_empty() && s.starts_with(&prefix) => {
                            &s[prefix.len()..]
                        }
                        other => other.name(),
                    };
                    sig.push_str(&format!(" -> {}", rt_name));
                }
                let decl = self
                    .fn_param_decl
                    .borrow()
                    .get(name)
                    .cloned()
                    .unwrap_or_default();
                let names = self.fn_param_names.borrow().get(name).cloned();
                if let Some(names) = names.filter(|n| n.len() == param_count as usize) {
                    for (i, n) in names.iter().enumerate() {
                        let ty_name = match &decl[i] {
                            ParamType::Shape(s) if !prefix.is_empty() && s.starts_with(&prefix) => {
                                &s[prefix.len()..]
                            }
                            other => other.name(),
                        };
                        sig.push_str(&format!(" {}:{}", n, ty_name));
                    }
                }
                sig.push('\n');
            }
        }
        let mut seen_templates = std::collections::HashSet::new();
        for (name, (params, _)) in self.templates.borrow().iter() {
            let clean_name = if !prefix.is_empty() && name.starts_with(&prefix) {
                &name[prefix.len()..]
            } else {
                name
            };
            if exports.contains(&clean_name.to_string()) && seen_templates.insert(clean_name.to_string()) {
                sig.push_str(&format!(": {} {}", clean_name, params.len()));
                if let Some(rt) = self.fn_return_types.borrow().get(clean_name) {
                    let rt_name = match rt {
                        ParamType::Shape(s) if !prefix.is_empty() && s.starts_with(&prefix) => {
                            &s[prefix.len()..]
                        }
                        other => other.name(),
                    };
                    sig.push_str(&format!(" -> {}", rt_name));
                }
                for p in params {
                    let ty_name = match &p.ty {
                        ParamType::Shape(s) if !prefix.is_empty() && s.starts_with(&prefix) => {
                            &s[prefix.len()..]
                        }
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
        *self.fn_returns_owned.borrow_mut() = env.fn_returns_owned;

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
            if let Expr::Define(name, params, _, exported, _) = actual_expr {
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
