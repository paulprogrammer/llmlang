use crate::compiler::ast::{Expr, Param, ParamType};
use crate::compiler::error::CompileError;
use crate::compiler::hir::{LocalId, LowerOptions};
use crate::Config;
use inkwell::builder::Builder;
use inkwell::context::Context;
use inkwell::module::Module;
use inkwell::types::{BasicMetadataTypeEnum, BasicTypeEnum};
use inkwell::values::{BasicValueEnum, FunctionValue, IntValue, PointerValue};
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};

pub mod compute_ir;
pub mod expr;
pub mod loops;
pub mod object;
pub mod parallel;
pub mod shape;
pub mod signature;
pub mod soa;
pub mod symbol;

/// Fixed-point scale for the Money type (4 decimal places); must match
/// `LLM_MONEY_SCALE` in `src/runtime/common.h`.
pub const MONEY_SCALE: u64 = 10000;

pub struct CodeGen<'ctx> {
    pub context: &'ctx Context,
    pub module: Module<'ctx>,
    pub builder: Builder<'ctx>,
    pub shapes: std::cell::RefCell<HashMap<String, Vec<String>>>,
    /// Declared field types per shape, parallel to `shapes`.
    pub shape_types: std::cell::RefCell<HashMap<String, Vec<crate::compiler::ast::FieldType>>>,
    pub templates: std::cell::RefCell<HashMap<String, (Vec<Param>, Expr)>>,
    /// global name -> original content, so a 64-bit hash collision between
    /// two different string constants gets a disambiguated name instead of
    /// silently aliasing them (see `gen_string_constant`).
    pub string_constants: std::cell::RefCell<HashMap<String, String>>,
    pub config: Config,
    pub input_path: String,
    /// File stem of input_path, computed once (input_path never changes after construction).
    pub module_name: String,
    /// `__llm_{hash(input_path):x}_` prefix used by mangle_name, computed once.
    pub mangle_prefix: String,
    pub has_exports: std::cell::Cell<bool>,
    pub exports: std::cell::RefCell<Vec<String>>,
    pub imports: std::cell::RefCell<HashMap<String, String>>,
    /// Modules declared `@ffi` in their `.llmi` (C component libraries).
    pub ffi_modules: std::cell::RefCell<HashSet<String>>,
    /// Declared parameter types of this module's functions (under the
    /// plain, mangled and resolved names).
    pub fn_param_decl: std::cell::RefCell<HashMap<String, Vec<ParamType>>>,
    /// Parameter names of typed functions, for `.llmi` signatures.
    pub fn_param_names: std::cell::RefCell<HashMap<String, Vec<String>>>,
    /// Declared parameter types of imported functions, from `.llmi`
    /// signatures (under the symbol and module_symbol names).
    pub import_param_decl: std::cell::RefCell<HashMap<String, Vec<ParamType>>>,
    /// Declared return types of this module's functions (under plain,
    /// mangled and resolved names).
    pub fn_return_types: std::cell::RefCell<HashMap<String, ParamType>>,
    /// Declared return types of imported functions, from `.llmi`
    /// signatures (under symbol and module_symbol names).
    pub import_return_types: std::cell::RefCell<HashMap<String, ParamType>>,
    pub fn_max_fork_depth: std::cell::RefCell<HashMap<String, usize>>,
    pub fn_mutates_shape_param: std::cell::RefCell<HashMap<String, Vec<bool>>>,
    /// Monotonic counter for naming synthesized trap/parallel functions.
    pub synth_id: std::cell::Cell<usize>,
    pub current_line: std::cell::Cell<usize>,
    /// Active `(ret_slot, ret_llvm_ty, fn_exit_bb)` for early return (`R`).
    pub fn_return_target: std::cell::RefCell<
        Option<(
            inkwell::values::PointerValue<'ctx>,
            inkwell::types::BasicTypeEnum<'ctx>,
            inkwell::basic_block::BasicBlock<'ctx>,
        )>,
    >,
    /// True while emitting the body of a function with an active OTel span.
    pub in_otel_span: std::cell::Cell<bool>,
}

impl<'ctx> CodeGen<'ctx> {
    /// Registers which imported modules are declared `@ffi` in their `.llmi`.
    pub fn register_component_imports(&self, ffi_modules: &HashSet<String>) {
        self.ffi_modules.borrow_mut().extend(ffi_modules.iter().cloned());
    }

    /// Registers declared parameter types of imported functions, keyed by
    /// symbol, with the module each comes from.
    pub fn register_imported_params(
        &self,
        params: &HashMap<String, (String, Vec<ParamType>)>,
    ) {
        let mut decl = self.import_param_decl.borrow_mut();
        for (symbol, (module, types)) in params {
            decl.insert(symbol.clone(), types.clone());
            decl.insert(format!("{}_{}", module, symbol), types.clone());
        }
    }

    /// Registers declared return types of imported functions, from their
    /// `.llmi` signatures (`-> type`).
    pub fn register_imported_returns(&self, returns: &HashMap<String, (String, ParamType)>) {
        let mut r = self.import_return_types.borrow_mut();
        for (symbol, (module, ty)) in returns {
            r.insert(symbol.clone(), ty.clone());
            let full = format!("{}_{}", module, symbol);
            r.insert(full, ty.clone());
        }
    }

    pub fn lower_options(
        &self,
        strip_tests: bool,
        imported_params: HashMap<String, Vec<ParamType>>,
        imported_returns: HashMap<String, ParamType>,
    ) -> LowerOptions {
        LowerOptions {
            filename: self.input_path.clone(),
            module_name: self.module_name.clone(),
            mangle_prefix: self.mangle_prefix.clone(),
            strip_tests,
            ffi_modules: self.ffi_modules.borrow().clone(),
            imported_params,
            imported_returns,
            expr_lines: HashMap::new(),
            fn_lines: HashMap::new(),
        }
    }

    /// Builds the LLVM `FunctionType` for a user or imported function, using
    /// `f64` for `f64`-typed parameters and `f64` return types (never `main`).
    pub fn llvm_fn_type(
        &self,
        name: &str,
        final_name: &str,
        arity: usize,
    ) -> inkwell::types::FunctionType<'ctx> {
        let i64_ty: BasicMetadataTypeEnum<'ctx> = self.context.i64_type().into();
        let f64_ty: BasicMetadataTypeEnum<'ctx> = self.context.f64_type().into();
        let param_decl = {
            let fn_decl = self.fn_param_decl.borrow();
            let imp_decl = self.import_param_decl.borrow();
            fn_decl
                .get(final_name)
                .or_else(|| fn_decl.get(name))
                .or_else(|| imp_decl.get(final_name))
                .or_else(|| imp_decl.get(name))
                .cloned()
        };
        let args_types: Vec<BasicMetadataTypeEnum<'ctx>> = (0..arity)
            .map(|i| {
                if param_decl
                    .as_ref()
                    .and_then(|v| v.get(i))
                    .is_some_and(|t| t.is_f64())
                {
                    f64_ty
                } else {
                    i64_ty
                }
            })
            .collect();
        let ret_is_f64 = final_name != "main" && name != "main" && {
            let fn_ret = self.fn_return_types.borrow();
            let imp_ret = self.import_return_types.borrow();
            fn_ret
                .get(final_name)
                .or_else(|| fn_ret.get(name))
                .or_else(|| imp_ret.get(final_name))
                .or_else(|| imp_ret.get(name))
                .is_some_and(|t| t.is_f64())
        };
        if ret_is_f64 {
            self.context.f64_type().fn_type(&args_types, false)
        } else {
            self.context.i64_type().fn_type(&args_types, false)
        }
    }

    pub fn llvm_fn_type_from_sig(
        &self,
        param_types: &[ParamType],
        return_type: &ParamType,
        is_main: bool,
    ) -> inkwell::types::FunctionType<'ctx> {
        if is_main && param_types.is_empty() {
            let i32_ty: BasicMetadataTypeEnum<'ctx> = self.context.i32_type().into();
            let ptr_ty: BasicMetadataTypeEnum<'ctx> =
                self.context.ptr_type(inkwell::AddressSpace::default()).into();
            return self.context.i64_type().fn_type(&[i32_ty, ptr_ty], false);
        }
        let i64_ty: BasicMetadataTypeEnum<'ctx> = self.context.i64_type().into();
        let f64_ty: BasicMetadataTypeEnum<'ctx> = self.context.f64_type().into();
        let args: Vec<BasicMetadataTypeEnum<'ctx>> = param_types
            .iter()
            .map(|t| if t.is_f64() { f64_ty } else { i64_ty })
            .collect();
        if !is_main && return_type.is_f64() {
            self.context.f64_type().fn_type(&args, false)
        } else {
            self.context.i64_type().fn_type(&args, false)
        }
    }

    /// Unique ID for synthesized helper functions (trap try/fallback,
    /// parallel tasks). Shared across both so names never collide.
    pub fn next_synth_id(&self) -> usize {
        let id = self.synth_id.get();
        self.synth_id.set(id + 1);
        id
    }

    pub fn new(context: &'ctx Context, module_name: &str, config: Config) -> Self {
        let module = context.create_module(module_name);
        let builder = context.create_builder();

        let i64_type = context.i64_type();
        let threads_global = module.add_global(i64_type, None, "llm_max_threads");
        threads_global.set_initializer(&i64_type.const_int(config.max_threads as u64, false));
        threads_global.set_constant(true);
        threads_global.set_linkage(inkwell::module::Linkage::WeakODR);

        let queue_global = module.add_global(i64_type, None, "llm_queue_size");
        queue_global.set_initializer(&i64_type.const_int(config.queue_size as u64, false));
        queue_global.set_constant(true);
        queue_global.set_linkage(inkwell::module::Linkage::WeakODR);

        let cached_module_name = std::path::Path::new(module_name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("main")
            .to_string();
        let mangle_prefix = {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            module_name.hash(&mut hasher);
            format!("__llm_{:x}_", hasher.finish())
        };

        Self {
            context,
            module,
            builder,
            shapes: std::cell::RefCell::new(HashMap::new()),
            shape_types: std::cell::RefCell::new(HashMap::new()),
            templates: std::cell::RefCell::new(HashMap::new()),
            string_constants: std::cell::RefCell::new(HashMap::new()),
            config,
            input_path: module_name.to_string(),
            module_name: cached_module_name,
            mangle_prefix,
            has_exports: std::cell::Cell::new(false),
            exports: std::cell::RefCell::new(Vec::new()),
            imports: std::cell::RefCell::new(HashMap::new()),
            ffi_modules: std::cell::RefCell::new(HashSet::new()),
            fn_param_decl: std::cell::RefCell::new(HashMap::new()),
            fn_param_names: std::cell::RefCell::new(HashMap::new()),
            import_param_decl: std::cell::RefCell::new(HashMap::new()),
            fn_return_types: std::cell::RefCell::new(HashMap::new()),
            import_return_types: std::cell::RefCell::new(HashMap::new()),
            fn_max_fork_depth: std::cell::RefCell::new(HashMap::new()),
            fn_mutates_shape_param: std::cell::RefCell::new(HashMap::new()),
            synth_id: std::cell::Cell::new(0),
            current_line: std::cell::Cell::new(1),
            fn_return_target: std::cell::RefCell::new(None),
            in_otel_span: std::cell::Cell::new(false),
        }
    }

    /// Returns true if `resolved` refers to an `@ffi` imported symbol (which
    /// borrows refcounted arguments instead of dropping them).
    pub(crate) fn is_ffi_symbol(&self, resolved: &str) -> bool {
        let ffi = self.ffi_modules.borrow();
        self.imports
            .borrow()
            .iter()
            .any(|(sym, m)| ffi.contains(m) && (resolved == sym || resolved == format!("{}_{}", m, sym)))
    }

    pub(crate) fn err(&self, code: &str) -> CompileError {
        CompileError::new(code, &self.input_path, self.current_line.get())
    }

    pub(crate) fn err_msg(&self, code: &str, msg: impl Into<String>) -> CompileError {
        CompileError::with_message(code, msg, &self.input_path, self.current_line.get())
    }

    /// The cleanup-only personality from libgcc / compiler-rt / libunwind.
    fn personality_fn(&self) -> FunctionValue<'ctx> {
        let ty = self.context.i32_type().fn_type(&[], true);
        self.get_or_add_external_fn("__gcc_personality_v0", ty)
    }

    /// Calls `function`, which may panic. If HIR recorded any live owned
    /// locals (`unwind_drops`) or `extra` temporaries, emits an invoke with a
    /// cleanup landing pad that drops them all and resumes unwinding.
    pub(crate) fn build_unwinding_call(
        &self,
        function: FunctionValue<'ctx>,
        args: &[BasicValueEnum<'ctx>],
        name: &str,
        unwind_drops: &[LocalId],
        locals: &[Option<BasicValueEnum<'ctx>>],
        extra: &[BasicValueEnum<'ctx>],
    ) -> inkwell::values::CallSiteValue<'ctx> {
        let mut drops: Vec<BasicValueEnum<'ctx>> =
            Vec::with_capacity(unwind_drops.len() + extra.len());
        for d in unwind_drops {
            if let Some(val) = locals.get(d.0 as usize).copied().flatten() {
                drops.push(val);
            }
        }
        drops.extend(extra.iter().copied());
        let exit_otel = self.in_otel_span.get();
        if drops.is_empty() && !exit_otel {
            let meta: Vec<inkwell::values::BasicMetadataValueEnum<'ctx>> =
                args.iter().map(|a| (*a).into()).collect();
            return self.builder.build_call(function, &meta, name).unwrap();
        }
        let parent = self.builder.get_insert_block().unwrap().get_parent().unwrap();
        let cont = self.context.append_basic_block(parent, "invoke_cont");
        let cleanup = self.context.append_basic_block(parent, "unwind_cleanup");
        let call = self.builder.build_invoke(function, args, cont, cleanup, name).unwrap();
        let personality = self.personality_fn();
        parent.set_personality_function(personality);
        self.builder.position_at_end(cleanup);
        let ptr_ty = self.context.ptr_type(inkwell::AddressSpace::default());
        let lp_ty = self
            .context
            .struct_type(&[ptr_ty.into(), self.context.i32_type().into()], false);
        let lp = self
            .builder
            .build_landing_pad(lp_ty, personality, &[], true, "unwind")
            .unwrap();
        for val in drops {
            let v = if val.is_pointer_value() {
                self.builder
                    .build_ptr_to_int(
                        val.into_pointer_value(),
                        self.context.i64_type(),
                        "unwind_ptr",
                    )
                    .unwrap()
                    .into()
            } else {
                val
            };
            if v.is_int_value() {
                self.emit_drop(v);
            }
        }
        if exit_otel {
            let exit_span_fn = self.get_or_add_external_fn(
                "llm_otel_exit_span",
                self.context.void_type().fn_type(&[], false),
            );
            self.builder
                .build_call(exit_span_fn, &[], "unwind_exit_span")
                .unwrap();
        }
        self.builder.build_resume(lp).unwrap();
        self.builder.position_at_end(cont);
        call
    }

    fn get_or_add_external_fn(
        &self,
        name: &str,
        fn_type: inkwell::types::FunctionType<'ctx>,
    ) -> FunctionValue<'ctx> {
        if let Some(f) = self.module.get_function(name) {
            f
        } else {
            self.module.add_function(name, fn_type, None)
        }
    }

    pub(crate) fn get_call_res(
        &self,
        call: inkwell::values::CallSiteValue<'ctx>,
    ) -> Result<BasicValueEnum<'ctx>, CompileError> {
        call.try_as_basic_value()
            .basic()
            .ok_or_else(|| self.err("E999: Expected non-void call result"))
    }

    fn build_gep_elem(
        &self,
        elem_type: BasicTypeEnum<'ctx>,
        ptr: PointerValue<'ctx>,
        index: IntValue<'ctx>,
        name: &str,
    ) -> PointerValue<'ctx> {
        // SAFETY: LLVM GEP instruction emission; caller guarantees element type and index validity.
        unsafe { self.builder.build_gep(elem_type, ptr, &[index], name).unwrap() }
    }

    fn build_gep_i64(&self, ptr: PointerValue<'ctx>, index: u64, name: &str) -> PointerValue<'ctx> {
        let i64_type = self.context.i64_type();
        self.build_gep_elem(i64_type.into(), ptr, i64_type.const_int(index, false), name)
    }

    pub(crate) fn as_int(&self, val: BasicValueEnum<'ctx>) -> Result<IntValue<'ctx>, CompileError> {
        if val.is_int_value() {
            Ok(val.into_int_value())
        } else if val.is_pointer_value() {
            Ok(self
                .builder
                .build_ptr_to_int(
                    val.into_pointer_value(),
                    self.context.i64_type(),
                    "ptr_to_int",
                )
                .unwrap())
        } else if val.is_float_value() {
            Ok(self
                .builder
                .build_float_to_signed_int(val.into_float_value(), self.context.i64_type(), "f_to_i")
                .unwrap())
        } else {
            Err(self.err("E996: Expected integer-convertible value"))
        }
    }

    fn gen_string_constant(&self, s: &str) -> BasicValueEnum<'ctx> {
        let string_val = self.context.const_string(s.as_bytes(), true);
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        s.hash(&mut hasher);
        let hash = hasher.finish();

        // A 64-bit hash can collide between two different strings; verify
        // the name actually belongs to this content and disambiguate with a
        // suffix rather than silently aliasing two distinct constants.
        let global_name = {
            let mut interned = self.string_constants.borrow_mut();
            let mut name = format!("str_const_{:x}", hash);
            let mut suffix = 0u32;
            loop {
                match interned.get(&name) {
                    Some(existing) if existing == s => break,
                    Some(_) => {
                        suffix += 1;
                        name = format!("str_const_{:x}_{}", hash, suffix);
                    }
                    None => {
                        interned.insert(name.clone(), s.to_string());
                        break;
                    }
                }
            }
            name
        };

        // Must mirror LlmRtHeader in src/runtime/common.h: {magic: u32,
        // type: u32, ref_cnt: atomic u32} — three 4-byte fields, no padding.
        let header_type = self.context.struct_type(
            &[
                self.context.i32_type().into(),
                self.context.i32_type().into(),
                self.context.i32_type().into(),
            ],
            false,
        );

        let struct_type = self
            .context
            .struct_type(&[header_type.into(), string_val.get_type().into()], false);

        let global = if let Some(g) = self.module.get_global(&global_name) {
            g
        } else {
            let magic_val = self.context.i32_type().const_int(0x4C4C_4D52, false);
            let type_val = self.context.i32_type().const_int(1, false); // RT_TYPE_STRING = 1
            let ref_cnt_val = self.context.i32_type().const_int(0xFFFF_FFFF, false); // LLM_RT_IMMORTAL

            let header_val = header_type.const_named_struct(&[
                magic_val.into(),
                type_val.into(),
                ref_cnt_val.into(),
            ]);

            let global_val =
                struct_type.const_named_struct(&[header_val.into(), string_val.into()]);

            let g = self.module.add_global(struct_type, None, &global_name);
            g.set_initializer(&global_val);
            g.set_constant(true);
            g.set_alignment(4);
            g.set_linkage(inkwell::module::Linkage::LinkOnceODR);
            g
        };

        let ptr = global.as_pointer_value();
        let str_ptr = self
            .builder
            .build_struct_gep(struct_type, ptr, 1, "str_ptr")
            .unwrap();
        let ptr_int = self
            .builder
            .build_ptr_to_int(str_ptr, self.context.i64_type(), "str_ptr_int")
            .unwrap();
        ptr_int.into()
    }

    pub(crate) fn emit_runtime_panic(
        &self,
        msg: &str,
        unwind_drops: &[LocalId],
        locals: &[Option<BasicValueEnum<'ctx>>],
        extra: &[BasicValueEnum<'ctx>],
    ) {
        let i64_ty = self.context.i64_type();
        let panic_fn = self.get_or_add_external_fn(
            "llm_panic",
            self.context.void_type().fn_type(&[i64_ty.into()], false),
        );
        let msg_val = self.gen_string_constant(msg);
        self.build_unwinding_call(panic_fn, &[msg_val], "", unwind_drops, locals, extra);
        self.builder.build_unreachable().unwrap();
    }

    pub(crate) fn emit_panic_if(
        &self,
        cond: IntValue<'ctx>,
        msg: &str,
        unwind_drops: &[LocalId],
        locals: &[Option<BasicValueEnum<'ctx>>],
        extra: &[BasicValueEnum<'ctx>],
    ) {
        let parent = self.builder.get_insert_block().unwrap().get_parent().unwrap();
        let panic_bb = self.context.append_basic_block(parent, "panic_trap");
        let ok_bb = self.context.append_basic_block(parent, "trap_ok");
        self.builder
            .build_conditional_branch(cond, panic_bb, ok_bb)
            .unwrap();
        self.builder.position_at_end(panic_bb);
        self.emit_runtime_panic(msg, unwind_drops, locals, extra);
        self.builder.position_at_end(ok_bb);
    }

    pub(crate) fn emit_drop(&self, val: BasicValueEnum<'ctx>) {
        if val.is_float_value() {
            return;
        }
        let fn_type = self
            .context
            .void_type()
            .fn_type(&[self.context.i64_type().into()], false);
        let func = self.get_or_add_external_fn("llm_drop", fn_type);
        self.builder.build_call(func, &[val.into()], "").unwrap();
    }
}
