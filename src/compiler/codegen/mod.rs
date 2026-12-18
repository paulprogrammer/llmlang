use inkwell::context::Context;
use inkwell::module::Module;
use inkwell::builder::Builder;
use inkwell::types::{BasicMetadataTypeEnum, BasicTypeEnum};
use inkwell::values::{FunctionValue, BasicValueEnum, IntValue, PointerValue};
use crate::compiler::ast::{Expr, Param, ParamType};
use std::collections::HashMap;
use crate::Config;
use std::hash::{Hash, Hasher};

pub mod expr;
pub mod symbol;
pub mod shape;
pub mod parallel;
pub mod soa;

pub use crate::compiler::analysis::VariableState;

/// Fixed-point scale for the Money type (4 decimal places); must match
/// `LLM_MONEY_SCALE` in `src/runtime/common.h`.
pub const MONEY_SCALE: u64 = 10000;

pub struct StackItem<'ctx> {
    pub value: BasicValueEnum<'ctx>,
    pub state: VariableState,
    pub shape: Option<String>,
    pub is_ptr: bool,
    /// This frame releases the value when it leaves scope (and so must
    /// release it when a panic unwinds through the frame). False for
    /// captures and for template parameters bound to borrowed arguments.
    pub owned: bool,
    pub known_non_ptr: bool,
}

/// An owned value produced by an expression that has not consumed it yet
/// (an earlier argument while a later one is evaluated, a result instance
/// while a map calls its function). A panic unwinding through the frame
/// at that moment releases it.
#[derive(Clone)]
pub struct PendingOwned<'ctx> {
    pub value: BasicValueEnum<'ctx>,
    pub shape: Option<String>,
}

fn get_stack_info() -> (usize, usize) {
    #[cfg(target_os = "macos")]
    unsafe {
        let thread = libc::pthread_self();
        let stackaddr = libc::pthread_get_stackaddr_np(thread) as usize;
        let stacksize = libc::pthread_get_stacksize_np(thread);
        let stack_bottom = stackaddr - stacksize;
        return (stack_bottom, stacksize);
    }
    #[cfg(target_os = "linux")]
    unsafe {
        let mut attr: libc::pthread_attr_t = std::mem::zeroed();
        let mut stackaddr: *mut libc::c_void = std::ptr::null_mut();
        let mut stacksize: libc::size_t = 0;
        if libc::pthread_getattr_np(libc::pthread_self(), &mut attr) == 0 {
            let res = libc::pthread_attr_getstack(&attr, &mut stackaddr, &mut stacksize);
            libc::pthread_attr_destroy(&mut attr);
            if res == 0 {
                return (stackaddr as usize, stacksize);
            }
        }
    }
    (0, 8 * 1024 * 1024)
}

pub struct CodeGen<'ctx> {
    pub context: &'ctx Context,
    pub module: Module<'ctx>,
    pub builder: Builder<'ctx>,
    pub shapes: std::cell::RefCell<HashMap<String, Vec<String>>>,
    /// Declared field types per shape, parallel to `shapes`.
    pub shape_types: std::cell::RefCell<HashMap<String, Vec<Option<crate::compiler::ast::FieldType>>>>,
    pub templates: std::cell::RefCell<HashMap<String, (Vec<Param>, Expr)>>,
    /// Result shape of each user function (analysis::function_result_shapes).
    pub fn_result_shapes: std::cell::RefCell<HashMap<String, String>>,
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
    pub ffi_modules: std::cell::RefCell<std::collections::HashSet<String>>,
    pub fn_returns_ptr: std::cell::RefCell<HashMap<String, bool>>,
    pub fn_param_ptrs: std::cell::RefCell<HashMap<String, Vec<bool>>>,
    /// (callee, parameter index) pairs where some call site passes a pointer.
    pub call_site_ptrs: std::cell::RefCell<Vec<(String, usize)>>,
    /// Declared parameter types of this module's functions (under the
    /// plain, mangled and resolved names). A declared type is final:
    /// ownership inference never overrides it.
    pub fn_param_decl: std::cell::RefCell<HashMap<String, Vec<Option<crate::compiler::ast::ParamType>>>>,
    /// Parameter names of typed functions, for `.llmi` signatures.
    pub fn_param_names: std::cell::RefCell<HashMap<String, Vec<String>>>,
    /// Declared parameter types of imported functions, from `.llmi`
    /// signatures (under the symbol and module_symbol names).
    pub import_param_decl: std::cell::RefCell<HashMap<String, Vec<Option<crate::compiler::ast::ParamType>>>>,
    /// Untyped parameters of imported functions that the callee only borrows.
    pub import_param_borrowed: std::cell::RefCell<HashMap<String, Vec<bool>>>,
    /// Declared or inferred return types of this module's functions (under
    /// plain, mangled and resolved names).
    pub fn_return_types: std::cell::RefCell<HashMap<String, ParamType>>,
    /// Declared or inferred return types of imported functions, from `.llmi`
    /// signatures (under symbol and module_symbol names).
    pub import_return_types: std::cell::RefCell<HashMap<String, ParamType>>,
    /// Parameters used as shape (SoA) instances. Instances have no reference
    /// count, so they are never duplicated for or dropped by a callee.
    pub fn_param_insts: std::cell::RefCell<HashMap<String, Vec<bool>>>,
    /// Parameter indices of the function being analyzed seen used as instances.
    pub inst_marks: std::cell::RefCell<Vec<usize>>,
    pub parallel_depth: std::cell::Cell<usize>,
    pub max_parallel_depth: usize,
    pub stack_bottom: usize,
    /// Monotonic counter for naming synthesized trap/parallel functions.
    pub synth_id: std::cell::Cell<usize>,
    /// Owned temporaries of the expression being generated, innermost last.
    pub pending_owned: std::cell::RefCell<Vec<PendingOwned<'ctx>>>,
}

impl<'ctx> CodeGen<'ctx> {
    /// Registers what the parser learned from `.llmi` annotations: which
    /// imported functions return owned values and which modules are C
    /// component libraries.
    pub fn register_component_imports(&self, owned: &[(String, String)], ffi_modules: &std::collections::HashSet<String>) {
        let mut returns = self.fn_returns_ptr.borrow_mut();
        for (module, symbol) in owned {
            returns.insert(symbol.clone(), true);
            returns.insert(format!("{}_{}", module, symbol), true);
        }
        self.ffi_modules.borrow_mut().extend(ffi_modules.iter().cloned());
    }

    /// Registers declared parameter types of imported functions, keyed by
    /// symbol, with the module each comes from.
    pub fn register_imported_params(&self, params: &HashMap<String, (String, Vec<Option<crate::compiler::ast::ParamType>>)>) {
        let mut decl = self.import_param_decl.borrow_mut();
        for (symbol, (module, types)) in params {
            decl.insert(symbol.clone(), types.clone());
            decl.insert(format!("{}_{}", module, symbol), types.clone());
        }
    }

    /// Registers which untyped parameters of imported functions the callee
    /// only borrows (`name:&` in its .llmi).
    pub fn register_imported_borrows(&self, borrows: &HashMap<String, (String, Vec<bool>)>) {
        let mut b = self.import_param_borrowed.borrow_mut();
        for (symbol, (module, flags)) in borrows {
            b.insert(symbol.clone(), flags.clone());
            b.insert(format!("{}_{}", module, symbol), flags.clone());
        }
    }

    /// Registers declared or inferred return types of imported functions, from
    /// their `.llmi` signatures (`-> type`).
    pub fn register_imported_returns(&self, returns: &HashMap<String, (String, ParamType)>) {
        let mut r = self.import_return_types.borrow_mut();
        let mut ret_ptr = self.fn_returns_ptr.borrow_mut();
        for (symbol, (module, ty)) in returns {
            r.insert(symbol.clone(), ty.clone());
            let full = format!("{}_{}", module, symbol);
            r.insert(full.clone(), ty.clone());
            if !ty.returns_ptr() {
                ret_ptr.entry(symbol.clone()).or_insert(false);
                ret_ptr.entry(full).or_insert(false);
            }
        }
    }

    /// Builds the LLVM `FunctionType` for a user or imported function, using
    /// `f64` for `f64`-typed parameters and `f64` return types (never `main`).
    pub fn llvm_fn_type(&self, name: &str, final_name: &str, arity: usize) -> inkwell::types::FunctionType<'ctx> {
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
                    .and_then(|o| o.as_ref())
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

    /// Unique ID for synthesized helper functions (trap try/fallback,
    /// parallel tasks). Shared across both so names never collide.
    pub fn next_synth_id(&self) -> usize {
        let id = self.synth_id.get();
        self.synth_id.set(id + 1);
        id
    }

    pub fn has_sufficient_stack(&self) -> bool {
        if self.stack_bottom == 0 {
            return true;
        }
        let local_var = 0;
        let current_sp = &local_var as *const _ as usize;
        // Require at least 256 KB of remaining stack space to continue hoisting
        let min_safe_remaining = 256 * 1024;
        current_sp > self.stack_bottom + min_safe_remaining
    }

    pub fn new(context: &'ctx Context, module_name: &str, config: Config) -> Self {
        let module = context.create_module(module_name);
        let builder = context.create_builder();
        
        // Emit runtime configuration as global constants with WeakODR linkage
        let i64_type = context.i64_type();
        let threads_global = module.add_global(i64_type, None, "llm_max_threads");
        threads_global.set_initializer(&i64_type.const_int(config.max_threads as u64, false));
        threads_global.set_constant(true);
        threads_global.set_linkage(inkwell::module::Linkage::WeakODR);

        let queue_global = module.add_global(i64_type, None, "llm_queue_size");
        queue_global.set_initializer(&i64_type.const_int(config.queue_size as u64, false));
        queue_global.set_constant(true);
        queue_global.set_linkage(inkwell::module::Linkage::WeakODR);

        // Prepopulate with built-in/FFI functions that return pointers
        let mut fn_returns_ptr = HashMap::new();
        let ffi_funcs = vec![
            "http_get", "http_post", "get", "post",
            "json_parse", "parse",
            "json_stringify", "stringify",
            "json_get_str", "get_str",
            "sign", "encrypt", "decrypt", "unwrap",
            "serve", "https_serve", "accept",
            "connect", "connect_binding", "query", "error",
            "db_connect", "db_connect_binding", "db_query", "db_error"
        ];
        for f in ffi_funcs {
            fn_returns_ptr.insert(f.to_string(), true);
        }

        let (stack_bottom, stack_size) = get_stack_info();
        let max_parallel_depth = (stack_size / 32768).max(1);

        let cached_module_name = std::path::Path::new(module_name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("main")
            .to_string();
        let mangle_prefix = {
            use std::hash::{Hash, Hasher};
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
            fn_result_shapes: std::cell::RefCell::new(HashMap::new()),
            string_constants: std::cell::RefCell::new(HashMap::new()),
            config,
            input_path: module_name.to_string(),
            module_name: cached_module_name,
            mangle_prefix,
            has_exports: std::cell::Cell::new(false),
            exports: std::cell::RefCell::new(Vec::new()),
            imports: std::cell::RefCell::new(HashMap::new()),
            ffi_modules: std::cell::RefCell::new(std::collections::HashSet::new()),
            fn_returns_ptr: std::cell::RefCell::new(fn_returns_ptr),
            fn_param_ptrs: std::cell::RefCell::new(HashMap::new()),
            call_site_ptrs: std::cell::RefCell::new(Vec::new()),
            fn_param_decl: std::cell::RefCell::new(HashMap::new()),
            fn_param_names: std::cell::RefCell::new(HashMap::new()),
            import_param_decl: std::cell::RefCell::new(HashMap::new()),
            import_param_borrowed: std::cell::RefCell::new(HashMap::new()),
            fn_return_types: std::cell::RefCell::new(HashMap::new()),
            import_return_types: std::cell::RefCell::new(HashMap::new()),
            fn_param_insts: std::cell::RefCell::new(HashMap::new()),
            inst_marks: std::cell::RefCell::new(Vec::new()),
            parallel_depth: std::cell::Cell::new(0),
            max_parallel_depth,
            stack_bottom,
            synth_id: std::cell::Cell::new(0),
            pending_owned: std::cell::RefCell::new(Vec::new()),
        }
    }

    /// Holds an owned temporary while sibling expressions are generated;
    /// returns the depth to pass to `release_hold`.
    pub(crate) fn hold(&self, value: BasicValueEnum<'ctx>, shape: Option<String>) -> usize {
        let mut p = self.pending_owned.borrow_mut();
        p.push(PendingOwned { value, shape });
        p.len() - 1
    }

    /// Stops holding everything from `depth` on (the values were consumed).
    pub(crate) fn release_hold(&self, depth: usize) {
        self.pending_owned.borrow_mut().truncate(depth);
    }

    pub(crate) fn hold_depth(&self) -> usize {
        self.pending_owned.borrow().len()
    }

    /// The cleanup-only personality from libgcc / compiler-rt / libunwind.
    fn personality_fn(&self) -> FunctionValue<'ctx> {
        let ty = self.context.i32_type().fn_type(&[], true);
        self.get_or_add_external_fn("__gcc_personality_v0", ty)
    }

    /// Calls `function`, which may panic. If this frame owns anything at
    /// this point (live owned locals, pending temporaries, `extra`), the
    /// call becomes an invoke whose cleanup releases them all and resumes
    /// the unwind (SPEC-panic-unwinding.md); otherwise a plain call.
    pub(crate) fn build_unwinding_call(
        &self,
        function: FunctionValue<'ctx>,
        args: &[BasicValueEnum<'ctx>],
        name: &str,
        stack: &[StackItem<'ctx>],
        extra: &[PendingOwned<'ctx>],
    ) -> inkwell::values::CallSiteValue<'ctx> {
        let mut owned: Vec<PendingOwned<'ctx>> = stack
            .iter()
            .filter(|i| i.state == VariableState::Available && i.is_ptr && i.owned)
            .map(|i| PendingOwned { value: i.value, shape: i.shape.clone() })
            .collect();
        owned.extend(self.pending_owned.borrow().iter().cloned());
        owned.extend(extra.iter().cloned());
        if owned.is_empty() {
            let meta: Vec<inkwell::values::BasicMetadataValueEnum<'ctx>> = args.iter().map(|a| (*a).into()).collect();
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
        let lp_ty = self.context.struct_type(&[ptr_ty.into(), self.context.i32_type().into()], false);
        let lp = self.builder.build_landing_pad(lp_ty, personality, &[], true, "unwind").unwrap();
        for o in &owned {
            let v = if o.value.is_pointer_value() {
                self.builder.build_ptr_to_int(o.value.into_pointer_value(), self.context.i64_type(), "unwind_ptr").unwrap().into()
            } else {
                o.value
            };
            if v.is_int_value() {
                self.emit_auto_drop(v, o.shape.as_deref(), true);
            }
        }
        self.builder.build_resume(lp).unwrap();
        self.builder.position_at_end(cont);
        call
    }

    fn get_llvm_type(&self, name: &str) -> inkwell::types::BasicTypeEnum<'ctx> {
        match name {
            "i64" => self.context.i64_type().into(),
            "f64" => self.context.f64_type().into(),
            _ => self.context.i64_type().into(),
        }
    }

    fn get_or_add_external_fn(&self, name: &str, fn_type: inkwell::types::FunctionType<'ctx>) -> FunctionValue<'ctx> {
        if let Some(f) = self.module.get_function(name) {
            f
        } else {
            self.module.add_function(name, fn_type, None)
        }
    }

    fn get_call_res(&self, call: inkwell::values::CallSiteValue<'ctx>) -> BasicValueEnum<'ctx> {
        call.try_as_basic_value().basic().expect("expected non-void call result")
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

    fn as_int(&self, val: BasicValueEnum<'ctx>) -> IntValue<'ctx> {
        if val.is_int_value() {
            val.into_int_value()
        } else if val.is_pointer_value() {
            self.builder.build_ptr_to_int(val.into_pointer_value(), self.context.i64_type(), "ptr_to_int").unwrap()
        } else if val.is_float_value() {
            self.builder.build_float_to_signed_int(val.into_float_value(), self.context.i64_type(), "f_to_i").unwrap()
        } else {
            panic!("E996: Expected integer-convertible value");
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
        let header_type = self.context.struct_type(&[
            self.context.i32_type().into(),
            self.context.i32_type().into(),
            self.context.i32_type().into(),
        ], false);

        let struct_type = self.context.struct_type(&[
            header_type.into(),
            string_val.get_type().into(),
        ], false);

        let global = if let Some(g) = self.module.get_global(&global_name) {
            g
        } else {
            let magic_val = self.context.i32_type().const_int(0, false);
            let type_val = self.context.i32_type().const_int(1, false); // RT_TYPE_STRING = 1
            let ref_cnt_val = self.context.i32_type().const_int(1, false);

            let header_val = header_type.const_named_struct(&[
                magic_val.into(),
                type_val.into(),
                ref_cnt_val.into(),
            ]);

            let global_val = struct_type.const_named_struct(&[
                header_val.into(),
                string_val.into(),
            ]);

            let g = self.module.add_global(struct_type, None, &global_name);
            g.set_initializer(&global_val);
            g.set_constant(true);
            g.set_linkage(inkwell::module::Linkage::LinkOnceODR);
            g
        };

        let ptr = global.as_pointer_value();
        let str_ptr = self.builder.build_struct_gep(struct_type, ptr, 1, "str_ptr").unwrap();
        let ptr_int = self.builder.build_ptr_to_int(str_ptr, self.context.i64_type(), "str_ptr_int").unwrap();
        ptr_int.into()
    }

    /// Emits a module constructor registering every compiler string constant's
    /// payload address with `llm_rt_register_static_strs`, so runtime value
    /// classification (`db_param_kind`) identifies string literals without
    /// memory probes or pointer-floor heuristics.
    pub(crate) fn emit_static_str_registration(&self) {
        if self.module.get_global("__llm_str_node").is_some() {
            return;
        }
        let mut names: Vec<String> = self.string_constants.borrow().keys().cloned().collect();
        if names.is_empty() {
            return;
        }
        names.sort();

        let i8_type = self.context.i8_type();
        let i32_type = self.context.i32_type();
        let i64_type = self.context.i64_type();
        let ptr_type = self.context.ptr_type(inkwell::AddressSpace::default());
        let header_off = i64_type.const_int(12, false);

        let mut ptrs = Vec::with_capacity(names.len());
        for name in &names {
            if let Some(g) = self.module.get_global(name) {
                let data_ptr = unsafe { g.as_pointer_value().const_gep(i8_type, &[header_off]) };
                ptrs.push(data_ptr);
            }
        }
        if ptrs.is_empty() {
            return;
        }

        let arr_val = ptr_type.const_array(&ptrs);
        let arr_global = self.module.add_global(arr_val.get_type(), None, "__llm_str_ptrs");
        arr_global.set_initializer(&arr_val);
        arr_global.set_constant(true);
        arr_global.set_linkage(inkwell::module::Linkage::Private);

        // Matches `StaticStrNode` in `lib/memory/src/lib.rs`:
        // { next: *mut StaticStrNode, ptrs: *const c_long, len: usize, min_addr: usize, max_addr: usize }
        let node_ty = self.context.struct_type(
            &[
                ptr_type.into(),
                ptr_type.into(),
                i64_type.into(),
                i64_type.into(),
                i64_type.into(),
            ],
            false,
        );
        let zero = i64_type.const_int(0, false);
        let node_val = node_ty.const_named_struct(&[
            ptr_type.const_null().into(),
            arr_global.as_pointer_value().into(),
            i64_type.const_int(ptrs.len() as u64, false).into(),
            zero.into(),
            zero.into(),
        ]);
        let node_global = self.module.add_global(node_ty, None, "__llm_str_node");
        node_global.set_initializer(&node_val);
        node_global.set_linkage(inkwell::module::Linkage::Private);

        let reg_fn_ty = self.context.void_type().fn_type(&[ptr_type.into()], false);
        let reg_fn = self.get_or_add_external_fn("llm_rt_register_static_strs", reg_fn_ty);

        let ctor_ty = self.context.void_type().fn_type(&[], false);
        let ctor_fn = self.module.add_function(
            "__llm_register_strs",
            ctor_ty,
            Some(inkwell::module::Linkage::Internal),
        );
        let bb = self.context.append_basic_block(ctor_fn, "entry");
        self.builder.position_at_end(bb);
        self.builder
            .build_call(reg_fn, &[node_global.as_pointer_value().into()], "")
            .unwrap();
        self.builder.build_return(None).unwrap();

        let entry_ty = self.context.struct_type(
            &[i32_type.into(), ptr_type.into(), ptr_type.into()],
            false,
        );
        let entry = entry_ty.const_named_struct(&[
            i32_type.const_int(102, false).into(),
            ctor_fn.as_global_value().as_pointer_value().into(),
            ptr_type.const_null().into(),
        ]);
        let ctors_arr = entry_ty.const_array(&[entry]);
        let ctors_g = self
            .module
            .add_global(ctors_arr.get_type(), None, "llvm.global_ctors");
        ctors_g.set_initializer(&ctors_arr);
        ctors_g.set_linkage(inkwell::module::Linkage::Appending);
    }

    fn emit_auto_drop(&self, val: BasicValueEnum<'ctx>, shape: Option<&str>, is_ptr: bool) {
        if !is_ptr || val.is_float_value() { return; }
        if let Some(s) = shape {
            let shapes = self.shapes.borrow();
            let fields = shapes.get(s).expect("E006");
            let field_count = fields.len() as u64;
            let fn_type = self.context.void_type().fn_type(&[self.context.i64_type().into(), self.context.i64_type().into()], false);
            let func = self.get_or_add_external_fn("llm_drop_soa", fn_type);
            self.builder.build_call(func, &[val.into(), self.context.i64_type().const_int(field_count, false).into()], "").unwrap();
        } else {
            let fn_type = self.context.void_type().fn_type(&[self.context.i64_type().into()], false);
            let func = self.get_or_add_external_fn("llm_drop", fn_type);
            self.builder.build_call(func, &[val.into()], "").unwrap();
        }
    }
}
