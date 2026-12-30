pub mod env;
mod expr;
mod parallel;

pub use env::{
    check_param_shapes, compute_final_name, typed_fields_csv, unwrap_metadata, ModuleLowerEnv,
};

use crate::compiler::analysis::VariableState;
use crate::compiler::ast::{Expr, FieldType, Param, ParamType};
use crate::compiler::error::CompileError;
use crate::compiler::hir::{
    HirBlock, HirFunction, HirImport, HirModule, HirParam, HirRvalue, HirShape, HirStmt,
    HirTemplateSig, HirType, LocalId, LowerOptions, Ownership, RuntimeOp,
};
use std::collections::{HashMap, HashSet};

pub(super) const NUMERIC: [FieldType; 4] = [
    FieldType::Int,
    FieldType::Money,
    FieldType::F64,
    FieldType::Bool,
];
pub(super) const MAX_EXPR_DEPTH: usize = 128;
pub(super) const TEXTUAL: [FieldType; 3] = [FieldType::Str, FieldType::Bytes, FieldType::Json];
pub(super) const NOT_MONEY: [FieldType; 4] =
    [FieldType::Str, FieldType::Bytes, FieldType::F64, FieldType::Json];

#[derive(Debug, Clone)]
pub struct LoweredVal {
    pub id: LocalId,
    pub ty: HirType,
    pub own: Ownership,
    pub is_null_sentinel: bool,
    pub is_shared_borrow: bool,
}

#[derive(Debug, Clone)]
pub(super) struct Binding {
    pub id: LocalId,
    pub name: Option<String>,
    pub ty: HirType,
    pub own: Ownership,
    pub state: VariableState,
    pub is_captured: bool,
}

/// Lowers an entire verified module into HIR.
pub fn lower_module(exprs: &[Expr], opts: &LowerOptions) -> Result<HirModule, CompileError> {
    let env = ModuleLowerEnv::from_exprs(exprs, opts);
    crate::compiler::analysis::concurrency::check_fork_cycles(
        exprs,
        &opts.filename,
        &env.fn_lines,
    )?;
    let mut shapes = Vec::new();
    let mut imports = Vec::new();
    let mut functions = Vec::new();
    let mut exported_templates = Vec::new();
    let mut seen_shapes = HashSet::new();
    let mut seen_functions = HashSet::new();

    for expr in exprs {
        if opts.strip_tests {
            if let meta @ Expr::Metadata(..) = expr {
                if meta.metadata_chain().0.iter().any(|(t, _)| *t == "test") {
                    continue;
                }
            }
        }
        let otel_span = expr.otel_span();
        let actual = unwrap_metadata(expr);
        match actual {
            Expr::Shape(b) => {
                let (name, fields, exported, types) = b.as_ref();
                if !seen_shapes.insert(name.clone()) {
                    return Err(CompileError::with_message(
                        "E023",
                        format!("duplicate shape definition '{}'", name),
                        &opts.filename,
                        1,
                    ));
                }
                shapes.push(HirShape {
                    name: name.clone(),
                    fields: fields.clone(),
                    types: types.clone(),
                    exported: *exported,
                });
            }
            Expr::Import(b) => {
                let (module, symbol, arity) = b.as_ref();
                let mangled_name = if module == "main" || module == "test" {
                    symbol.clone()
                } else {
                    format!("{}_{}", module, symbol)
                };
                let param_types = opts
                    .imported_params
                    .get(symbol)
                    .cloned()
                    .unwrap_or_else(|| vec![ParamType::Kind(FieldType::Int); *arity]);
                let return_type = opts
                    .imported_returns
                    .get(symbol)
                    .cloned()
                    .unwrap_or(ParamType::Kind(FieldType::Int));
                imports.push(HirImport {
                    module: module.clone(),
                    symbol: symbol.clone(),
                    mangled_name,
                    param_types,
                    return_type,
                });
            }
            Expr::Define(b) => {
                let (name, params, body, exported, ret_ty) = b.as_ref();
                let fn_line = env.fn_lines.get(name).copied().unwrap_or(1);
                if !seen_functions.insert(name.clone()) {
                    return Err(CompileError::with_message(
                        "E023",
                        format!("duplicate function definition '{}'", name),
                        &opts.filename,
                        fn_line,
                    ));
                }
                if name == "main" && ret_ty.is_f64() {
                    return Err(CompileError::with_message(
                        "E024",
                        "'main' cannot return f64 (must return an integer/exit status)",
                        &opts.filename,
                        fn_line,
                    ));
                }
                if *exported {
                    let final_name =
                        compute_final_name(&opts.module_name, &opts.mangle_prefix, name, true);
                    if final_name.starts_with("llm_") || final_name.starts_with("__llm_") {
                        return Err(CompileError::with_message(
                            "E002",
                            format!(
                                "exported function '{}' uses reserved runtime symbol prefix ('llm_' or '__llm_')",
                                name
                            ),
                            &opts.filename,
                            fn_line,
                        ));
                    }
                }
                check_param_shapes(name, params, ret_ty, &env.shapes)
                    .map_err(|(code, msg)| CompileError::with_message(code, msg, &opts.filename, fn_line))?;
                if params.iter().any(|p| p.expand) {
                    if *exported {
                        exported_templates.push(HirTemplateSig {
                            name: name.clone(),
                            params: params
                                .iter()
                                .map(|p| (p.name.clone(), p.ty.clone()))
                                .collect(),
                            return_type: ret_ty.clone(),
                        });
                    }
                    continue;
                }
                let hir_fn =
                    lower_single_function(name, params, body, *exported, ret_ty, otel_span, &env)?;
                functions.push(hir_fn);
            }
            _ => {
                return Err(CompileError::with_message(
                    "E001",
                    "unexpected top-level expression (only definitions ':', shapes '#', imports 'I', exports 'X', and metadata 'M' are allowed at top level)",
                    &opts.filename,
                    1,
                ));
            }
        }
    }

    let mut module = HirModule {
        shapes,
        imports,
        functions,
        exported_templates,
    };
    crate::compiler::analysis::compute::analyze_module(&mut module);
    Ok(module)
}

pub fn lower_single_function(
    name: &str,
    params: &[Param],
    body: &Expr,
    exported: bool,
    ret_ty: &ParamType,
    otel_span: Option<String>,
    env: &ModuleLowerEnv,
) -> Result<HirFunction, CompileError> {
    let fn_line = env.fn_lines.get(name).copied().unwrap_or(1);
    check_param_shapes(name, params, ret_ty, &env.shapes)
        .map_err(|(code, msg)| CompileError::with_message(code, msg, &env.filename, fn_line))?;
    let final_name = compute_final_name(&env.module_name, &env.mangle_prefix, name, exported);
    let hir_return_type = HirType::from_param_type(ret_ty);

    let mut lowerer = FnLowerer::new(env);
    lowerer.current_line = fn_line;
    lowerer.fn_name = name.to_string();
    lowerer.return_type = ret_ty.clone();
    lowerer.hir_return_type = hir_return_type.clone();
    lowerer.in_sub_fn = false;
    lowerer.in_concurrent_task = false;
    lowerer.max_fork_depth = env
        .fn_max_fork_depth
        .get(name)
        .or_else(|| env.fn_max_fork_depth.get(&final_name))
        .copied()
        .unwrap_or(0);
    let readonly_flags = env
        .fn_readonly_params
        .get(name)
        .or_else(|| env.fn_readonly_params.get(&final_name));
    let mut hir_params = Vec::with_capacity(params.len());

    for (idx, p) in params.iter().enumerate() {
        let id = lowerer.alloc_local();
        let ty = HirType::from_param_type(&p.ty);
        let is_readonly = readonly_flags.and_then(|v| v.get(idx)).copied().unwrap_or(false);
        let own = if p.ty.callee_drops() && !is_readonly {
            Ownership::Owned
        } else if is_readonly || matches!(p.ty, ParamType::Shape(_) | ParamType::AnyShape) {
            Ownership::Borrowed
        } else {
            Ownership::Scalar
        };
        if own == Ownership::Owned {
            lowerer.push_live_owned(id);
        }
        if p.expand {
            lowerer.expand_map.insert(p.name.clone(), lowerer.bindings.len());
        }
        lowerer.bindings.push(Binding {
            id,
            name: Some(p.name.clone()),
            ty: ty.clone(),
            own,
            state: VariableState::Available,
            is_captured: false,
        });
        hir_params.push(HirParam {
            id,
            name: p.name.clone(),
            ty,
            param_ty: p.ty.clone(),
        });
    }

    let mut body_val = lowerer.lower_expr(body)?;

    // Check declared return type compatibility (E024)
    if body_val.ty != HirType::Never
        && !(body_val.is_null_sentinel && hir_return_type.is_pointer_like())
        && !hir_return_type.accepts(&body_val.ty)
    {
        let body_line = env
            .expr_lines
            .get(&(body as *const Expr as usize))
            .copied()
            .unwrap_or(fn_line);
        return Err(CompileError::with_message(
            "E024",
            format!(
                "function '{}' declares return type {}; its body produces {}",
                name,
                ret_ty.name(),
                body_val.ty.name()
            ),
            &env.filename,
            body_line,
        ));
    }

    if body_val.ty != HirType::Never {
        // Functions returning Str/Bytes/Handle/Shape always return an owned reference.
        if ret_ty.returns_ptr() && !body_val.is_null_sentinel {
            body_val = lowerer.coerce_to_owned(body_val);
        }
        if body_val.own == Ownership::Owned {
            lowerer.remove_live_owned(body_val.id);
        }
        if ret_ty.is_f64() && !body_val.ty.is_f64() {
            let conv = lowerer.emit_let(HirType::F64, HirRvalue::IntToFloat(body_val.id));
            body_val = LoweredVal {
                id: conv,
                ty: HirType::F64,
                own: Ownership::Scalar,
                is_null_sentinel: false,
                is_shared_borrow: false,
            };
        }
    }

    for (i, param) in hir_params.iter().enumerate() {
        if lowerer.bindings[i].own == Ownership::Owned
            && lowerer.bindings[i].state == VariableState::Available
        {
            if body_val.ty != HirType::Never {
                lowerer.emit_drop(param.id);
            }
            lowerer.remove_live_owned(param.id);
        }
    }

    if body_val.ty != HirType::Never {
        debug_assert!(
            lowerer.live_owned.is_empty(),
            "leaked live_owned at exit of {}: {:?}",
            name,
            lowerer.live_owned
        );
    }

    Ok(HirFunction {
        name: name.to_string(),
        final_name,
        exported,
        is_main: name == "main",
        line: fn_line,
        params: hir_params,
        return_type: ret_ty.clone(),
        hir_return_type,
        otel_span,
        num_locals: lowerer.next_local,
        body: HirBlock {
            stmts: lowerer.stmts,
            result: body_val.id,
            result_ty: body_val.ty,
        },
    })
}

/// Standalone expression verification facade for unit tests in `compiler_tests.rs`.
pub fn verify_single_expr(
    expr: &Expr,
    ctx: &mut crate::compiler::analysis::verify::VerificationContext,
) -> Result<(), CompileError> {
    let env = ModuleLowerEnv {
        filename: "test.llm".to_string(),
        module_name: "test".to_string(),
        mangle_prefix: String::new(),
        shapes: ctx.shapes.clone(),
        shape_types: ctx.shape_types.clone(),
        functions: ctx.functions.clone(),
        param_types: ctx.param_types.clone(),
        param_names: HashMap::new(),
        fn_returns: ctx.fn_returns.clone(),
        fn_final_names: HashMap::new(),
        fn_max_fork_depth: HashMap::new(),
        fn_mutates_shape_param: HashMap::new(),
        fn_readonly_params: HashMap::new(),
        imports: HashMap::new(),
        ffi_modules: HashSet::new(),
        db_helpers: ctx.db_helpers.clone(),
        templates: HashMap::new(),
        expr_lines: HashMap::new(),
        fn_lines: HashMap::new(),
    };
    let mut lowerer = FnLowerer::new(&env);
    lowerer.expand_map = ctx.expand_map.clone();
    for (i, state) in ctx.stack.iter().enumerate() {
        let id = lowerer.alloc_local();
        let ty = ctx
            .stack_types
            .get(i)
            .and_then(|t| t.as_ref())
            .map(HirType::from_param_type)
            .or_else(|| {
                ctx.stack_shapes
                    .get(i)
                    .and_then(|s| s.as_ref())
                    .map(|s| HirType::Shape(s.clone()))
            })
            .unwrap_or(HirType::Int);
        let own = if ty.is_shape() {
            Ownership::Borrowed
        } else if ty.is_refcounted() {
            Ownership::Owned
        } else {
            Ownership::Scalar
        };
        lowerer.bindings.push(Binding {
            id,
            name: None,
            ty,
            own,
            state: *state,
            is_captured: false,
        });
    }
    lowerer.lower_expr(expr)?;
    for (i, b) in lowerer.bindings.iter().enumerate() {
        if i < ctx.stack.len() {
            ctx.stack[i] = b.state;
        }
    }
    Ok(())
}

pub(super) struct FnLowerer<'a> {
    pub(super) env: &'a ModuleLowerEnv,
    pub(super) current_line: usize,
    pub(super) fn_name: String,
    pub(super) return_type: ParamType,
    pub(super) hir_return_type: HirType,
    pub(super) in_sub_fn: bool,
    pub(super) in_concurrent_task: bool,
    pub(super) max_fork_depth: usize,
    pub(super) next_local: u32,
    pub(super) stmts: Vec<HirStmt>,
    pub(super) bindings: Vec<Binding>,
    pub(super) expand_map: HashMap<String, usize>,
    pub(super) live_owned: Vec<LocalId>,
    pub(super) expr_depth: usize,
}

impl<'a> FnLowerer<'a> {
    pub(super) fn new(env: &'a ModuleLowerEnv) -> Self {
        Self {
            env,
            current_line: 1,
            fn_name: String::new(),
            return_type: ParamType::Kind(FieldType::Int),
            hir_return_type: HirType::Int,
            in_sub_fn: false,
            in_concurrent_task: false,
            max_fork_depth: 0,
            next_local: 0,
            stmts: Vec::new(),
            bindings: Vec::new(),
            expand_map: HashMap::new(),
            live_owned: Vec::new(),
            expr_depth: 0,
        }
    }

    pub(super) fn err(&self, code: &str) -> CompileError {
        CompileError::new(code, &self.env.filename, self.current_line)
    }

    pub(super) fn err_msg(&self, code: &str, msg: impl Into<String>) -> CompileError {
        CompileError::with_message(code, msg, &self.env.filename, self.current_line)
    }

    pub(super) fn alloc_local(&mut self) -> LocalId {
        let id = LocalId(self.next_local);
        self.next_local += 1;
        id
    }

    pub(super) fn emit_let(&mut self, ty: HirType, rvalue: HirRvalue) -> LocalId {
        let id = self.alloc_local();
        self.stmts.push(HirStmt::Let {
            id,
            ty,
            rvalue,
            line: self.current_line,
        });
        id
    }

    pub(super) fn emit_drop(&mut self, local: LocalId) {
        self.stmts.push(HirStmt::Drop { local });
    }

    pub(super) fn push_live_owned(&mut self, local: LocalId) {
        self.live_owned.push(local);
    }

    pub(super) fn push_live_owned_if_needed(&mut self, val: &LoweredVal) {
        if val.own == Ownership::Owned && val.ty.is_refcounted() {
            self.live_owned.push(val.id);
        }
    }

    pub(super) fn remove_live_owned(&mut self, local: LocalId) {
        if let Some(pos) = self.live_owned.iter().rposition(|&d| d == local) {
            self.live_owned.remove(pos);
        }
    }

    pub(super) fn consume_or_drop_temp(&mut self, val: &LoweredVal) {
        if val.own == Ownership::Owned && val.ty.is_refcounted() {
            self.remove_live_owned(val.id);
            self.emit_drop(val.id);
        }
    }

    pub(super) fn coerce_to_owned(&mut self, val: LoweredVal) -> LoweredVal {
        if val.own == Ownership::Borrowed && val.ty.is_refcounted() && !val.is_null_sentinel {
            let dup_id = self.emit_let(val.ty.clone(), HirRvalue::Dup(val.id));
            self.push_live_owned(dup_id);
            LoweredVal {
                id: dup_id,
                ty: val.ty,
                own: Ownership::Owned,
                is_null_sentinel: false,
                is_shared_borrow: val.is_shared_borrow,
            }
        } else {
            val
        }
    }

    pub(super) fn coerce_to_f64(&mut self, val: LoweredVal) -> LocalId {
        if val.ty.is_f64() {
            val.id
        } else {
            self.emit_let(HirType::F64, HirRvalue::IntToFloat(val.id))
        }
    }

    pub(super) fn coerce_for_param(&mut self, val: LoweredVal, want: &ParamType) -> LoweredVal {
        if want.is_f64() && !val.ty.is_f64() {
            let id = self.emit_let(HirType::F64, HirRvalue::IntToFloat(val.id));
            LoweredVal {
                id,
                ty: HirType::F64,
                own: Ownership::Scalar,
                is_null_sentinel: false,
                is_shared_borrow: false,
            }
        } else if !want.is_f64() && val.ty.is_f64() {
            let id = self.emit_let(HirType::Int, HirRvalue::ToInt(val.id));
            LoweredVal {
                id,
                ty: HirType::Int,
                own: Ownership::Scalar,
                is_null_sentinel: false,
                is_shared_borrow: false,
            }
        } else {
            val
        }
    }

    pub(super) fn expect_not(
        &self,
        val: &LoweredVal,
        bad: &[FieldType],
        what: &str,
        ast_expr: &Expr,
    ) -> Result<(), CompileError> {
        let reject_ty = match val.ty.to_param_type() {
            Some(ParamType::Kind(k)) if bad.contains(&k) => Some(k.name().to_string()),
            Some(ParamType::Kind(_)) => None,
            _ if matches!(val.ty, HirType::DynRef | HirType::Never) => None,
            _ => Some(val.ty.name().into_owned()),
        };
        if let Some(got) = reject_ty {
            let line = self
                .env
                .expr_lines
                .get(&(ast_expr as *const Expr as usize))
                .copied()
                .unwrap_or(self.current_line);
            return Err(CompileError::with_message(
                "E024",
                format!(
                    "{} expected a compatible value, got {} ({})",
                    what,
                    got,
                    crate::compiler::ast::display::PrettyExpr::new(ast_expr, 0)
                ),
                &self.env.filename,
                line,
            ));
        }
        Ok(())
    }

    pub(super) fn expect_int_index(
        &self,
        val: &LoweredVal,
        what: &str,
        ast_expr: &Expr,
    ) -> Result<(), CompileError> {
        if !matches!(val.ty, HirType::Int | HirType::Bool | HirType::Money | HirType::Never) {
            let line = self
                .env
                .expr_lines
                .get(&(ast_expr as *const Expr as usize))
                .copied()
                .unwrap_or(self.current_line);
            return Err(CompileError::with_message(
                "E024",
                format!(
                    "{} expected an integer, got {} ({})",
                    what,
                    val.ty.name(),
                    crate::compiler::ast::display::PrettyExpr::new(ast_expr, 0)
                ),
                &self.env.filename,
                line,
            ));
        }
        Ok(())
    }

    pub(super) fn expect_text(
        &self,
        val: &LoweredVal,
        what: &str,
        ast_expr: &Expr,
    ) -> Result<(), CompileError> {
        if !matches!(
            val.ty,
            HirType::Str | HirType::Bytes | HirType::Json | HirType::DynRef | HirType::Never
        ) {
            let line = self
                .env
                .expr_lines
                .get(&(ast_expr as *const Expr as usize))
                .copied()
                .unwrap_or(self.current_line);
            return Err(CompileError::with_message(
                "E024",
                format!(
                    "{} expected text, got {} ({})",
                    what,
                    val.ty.name(),
                    crate::compiler::ast::display::PrettyExpr::new(ast_expr, 0)
                ),
                &self.env.filename,
                line,
            ));
        }
        Ok(())
    }

    pub(super) fn emit_runtime_owned(
        &mut self,
        op: RuntimeOp,
        args: Vec<LoweredVal>,
        ret_ty: HirType,
    ) -> Result<LoweredVal, CompileError> {
        let arg_ids: Vec<LocalId> = args.iter().map(|v| v.id).collect();
        let res_id = self.emit_let(
            ret_ty.clone(),
            HirRvalue::RuntimeCall { op, args: arg_ids },
        );
        for v in &args {
            self.consume_or_drop_temp(v);
        }
        let res = LoweredVal {
            id: res_id,
            ty: ret_ty,
            own: Ownership::Owned,
            is_null_sentinel: false,
            is_shared_borrow: false,
        };
        self.push_live_owned_if_needed(&res);
        Ok(res)
    }

    pub(super) fn emit_runtime_scalar(
        &mut self,
        op: RuntimeOp,
        args: Vec<LoweredVal>,
        ret_ty: HirType,
    ) -> Result<LoweredVal, CompileError> {
        let arg_ids: Vec<LocalId> = args.iter().map(|v| v.id).collect();
        let res_id = self.emit_let(
            ret_ty.clone(),
            HirRvalue::RuntimeCall { op, args: arg_ids },
        );
        for v in &args {
            self.consume_or_drop_temp(v);
        }
        Ok(LoweredVal {
            id: res_id,
            ty: ret_ty,
            own: Ownership::Scalar,
            is_null_sentinel: false,
            is_shared_borrow: false,
        })
    }

    pub(super) fn unify_branches(
        &mut self,
        branches: Vec<(LoweredVal, Vec<HirStmt>, Vec<LocalId>)>,
    ) -> (Vec<HirBlock>, HirType, Ownership, bool, Vec<LocalId>) {
        let non_never: Vec<&LoweredVal> = branches
            .iter()
            .map(|(v, _, _)| v)
            .filter(|v| v.ty != HirType::Never)
            .collect();
        if non_never.is_empty() {
            let blocks = branches
                .into_iter()
                .map(|(val, stmts, _)| HirBlock {
                    stmts,
                    result: val.id,
                    result_ty: HirType::Never,
                })
                .collect();
            return (blocks, HirType::Never, Ownership::Scalar, false, Vec::new());
        }

        let mut merged = non_never[0].clone();
        for v in &non_never[1..] {
            let (nt, nn, _, _) = merge_types(&merged, v);
            merged.ty = nt;
            merged.is_null_sentinel = nn;
        }
        let res_ty = merged.ty;
        let res_null = merged.is_null_sentinel;

        let eff_own_of = |v: &LoweredVal| -> Ownership {
            if res_ty.is_pointer_like() && v.is_null_sentinel {
                Ownership::Static
            } else {
                v.own
            }
        };
        let res_own = if res_ty.is_refcounted() {
            if non_never.iter().any(|v| eff_own_of(v) == Ownership::Owned) {
                Ownership::Owned
            } else if non_never.iter().any(|v| eff_own_of(v) == Ownership::Borrowed) {
                Ownership::Borrowed
            } else {
                Ownership::Static
            }
        } else {
            Ownership::Scalar
        };

        let mut blocks = Vec::with_capacity(branches.len());
        let mut post_live: Option<Vec<LocalId>> = None;
        for (val, mut stmts, mut live) in branches {
            if val.ty == HirType::Never {
                blocks.push(HirBlock {
                    stmts,
                    result: val.id,
                    result_ty: HirType::Never,
                });
                continue;
            }
            let mut res_id = val.id;
            if res_ty.is_f64() && !val.ty.is_f64() {
                res_id = self.alloc_local();
                stmts.push(HirStmt::Let {
                    id: res_id,
                    ty: HirType::F64,
                    rvalue: HirRvalue::IntToFloat(val.id),
                    line: self.current_line,
                });
            }
            if res_own == Ownership::Owned {
                let eff = eff_own_of(&val);
                if eff == Ownership::Borrowed {
                    let dup = self.alloc_local();
                    stmts.push(HirStmt::Let {
                        id: dup,
                        ty: res_ty.clone(),
                        rvalue: HirRvalue::Dup(res_id),
                        line: self.current_line,
                    });
                    res_id = dup;
                } else if val.own == Ownership::Owned {
                    remove_from(&mut live, val.id);
                }
            }
            if post_live.is_none() {
                post_live = Some(live);
            }
            blocks.push(HirBlock {
                stmts,
                result: res_id,
                result_ty: res_ty.clone(),
            });
        }

        (
            blocks,
            res_ty,
            res_own,
            res_null,
            post_live.unwrap_or_default(),
        )
    }

    pub(super) fn unify_if_branches(
        &mut self,
        then_val: LoweredVal,
        then_stmts: &mut Vec<HirStmt>,
        then_live: &mut Vec<LocalId>,
        else_val: LoweredVal,
        else_stmts: &mut Vec<HirStmt>,
        else_live: &mut Vec<LocalId>,
    ) -> (HirBlock, HirBlock, HirType, Ownership, bool, Vec<LocalId>) {
        let (mut blocks, res_ty, res_own, res_null, post_live) = self.unify_branches(vec![
            (then_val, std::mem::take(then_stmts), std::mem::take(then_live)),
            (else_val, std::mem::take(else_stmts), std::mem::take(else_live)),
        ]);
        let else_block = blocks.pop().unwrap();
        let then_block = blocks.pop().unwrap();
        (then_block, else_block, res_ty, res_own, res_null, post_live)
    }
}

pub(super) fn merge_types(a: &LoweredVal, b: &LoweredVal) -> (HirType, bool, bool, bool) {
    if a.ty == b.ty {
        return (
            a.ty.clone(),
            a.is_null_sentinel && b.is_null_sentinel,
            a.is_null_sentinel,
            b.is_null_sentinel,
        );
    }
    if a.ty.is_pointer_like() && b.is_null_sentinel {
        return (a.ty.clone(), false, a.is_null_sentinel, true);
    }
    if b.ty.is_pointer_like() && a.is_null_sentinel {
        return (b.ty.clone(), false, true, b.is_null_sentinel);
    }
    match (&a.ty, &b.ty) {
        (HirType::Money, HirType::Int) | (HirType::Int, HirType::Money) => {
            (HirType::Money, false, false, false)
        }
        (HirType::Bool, HirType::Int) | (HirType::Int, HirType::Bool) => {
            (HirType::Int, false, false, false)
        }
        (HirType::F64, HirType::Int | HirType::Money | HirType::Bool)
        | (HirType::Int | HirType::Money | HirType::Bool, HirType::F64) => {
            (HirType::F64, false, false, false)
        }
        (HirType::Json, HirType::Str) | (HirType::Str, HirType::Json) => {
            (HirType::Str, false, false, false)
        }
        (HirType::DynRef, HirType::Str | HirType::Json)
        | (HirType::Str | HirType::Json, HirType::DynRef) => {
            (HirType::Str, false, false, false)
        }
        (HirType::DynRef, HirType::Handle) | (HirType::Handle, HirType::DynRef) => {
            (HirType::Handle, false, false, false)
        }
        (HirType::DynRef, HirType::Bytes) | (HirType::Bytes, HirType::DynRef) => {
            (HirType::Bytes, false, false, false)
        }
        (HirType::DynRef, HirType::Shape(s)) | (HirType::Shape(s), HirType::DynRef) => {
            (HirType::Shape(s.clone()), false, false, false)
        }
        _ => (a.ty.clone(), a.is_null_sentinel, a.is_null_sentinel, false),
    }
}

fn remove_from(list: &mut Vec<LocalId>, local: LocalId) {
    if let Some(pos) = list.iter().rposition(|&d| d == local) {
        list.remove(pos);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::lexer::Lexer;
    use crate::compiler::parser::Parser;

    fn try_lower_src(src: &str) -> Result<HirModule, CompileError> {
        let mut parser = Parser::new(Lexer::new(src), "unit.llm".to_string())?;
        let exprs = parser.parse_module()?;
        let opts = LowerOptions {
            filename: "unit.llm".to_string(),
            expr_lines: parser.expr_lines.clone(),
            fn_lines: parser.fn_lines(),
            ..LowerOptions::default()
        };
        lower_module(&exprs, &opts)
    }

    fn lower_src(src: &str) -> HirModule {
        try_lower_src(src).unwrap()
    }

    #[test]
    fn explicit_dup_and_drop_for_borrowed_arg_to_owned_param() {
        let m = lower_src(
            "X : take_str:int s:str\n    sl $ s\n\
             : caller:int\n    L s sc \"a\" \"b\"\n    @1 take_str $ s\n",
        );
        let stmts = &m.functions[1].body.stmts;
        assert!(stmts.iter().any(|st| matches!(st, HirStmt::Let { rvalue: HirRvalue::Dup(_), .. })));
        assert!(stmts.iter().any(|st| matches!(st, HirStmt::Drop { .. })));
    }

    #[test]
    fn returning_borrowed_shape_param_emits_dup() {
        let m = lower_src(
            "# Row id:int name:str\n\
             : passthrough:Row r:Row\n    $ r\n",
        );
        let stmts = &m.functions[0].body.stmts;
        assert!(stmts.iter().any(|st| matches!(st, HirStmt::Let { rvalue: HirRvalue::Dup(_), .. })));
    }

    #[test]
    fn static_string_and_scalars_skip_dup_and_drop() {
        let m = lower_src(
            ": take_str:int s:str\n    0\n\
             : take_int:int n:int\n    $ n\n\
             : caller:int n:int\n    . @1 take_str \"lit\"\n    . @1 take_str 0\n    @1 take_int $ n\n",
        );
        let stmts = &m.functions[2].body.stmts;
        assert!(!stmts.iter().any(|st| matches!(st, HirStmt::Let { rvalue: HirRvalue::Dup(_), .. })));
        assert!(!stmts.iter().any(|st| matches!(st, HirStmt::Drop { .. })));
    }

    #[test]
    fn unwind_drops_track_live_owned_temporaries() {
        let m = lower_src(
            ": may_fail:int n:int\n    ? lt $ n 0 ! \"neg\" $ n\n\
             : caller:int n:int\n    L tmp sc \"id-\" str $ n\n    + @1 may_fail $ n sl $ tmp\n",
        );
        let caller = &m.functions[1];
        let unwinds: Vec<_> = caller
            .body
            .stmts
            .iter()
            .filter_map(|st| match st {
                HirStmt::Let {
                    rvalue: HirRvalue::Call(b),
                    ..
                } if b.callee.ends_with("may_fail") => Some(&b.unwind_drops),
                _ => None,
            })
            .collect();
        assert_eq!(unwinds.len(), 1);
        assert_eq!(unwinds[0].len(), 1);
    }

    #[test]
    fn if_reconciles_owned_and_borrowed_branches() {
        let m = lower_src(
            ": pick:str flag:int s:str\n    ? $ flag sc $ s \"!\" $ s\n",
        );
        let stmts = &m.functions[0].body.stmts;
        // Borrowed branch must Dup so both branches yield Owned Str.
        let has_dup_in_else = stmts.iter().any(|st| match st {
            HirStmt::Let {
                rvalue: HirRvalue::If(b),
                ..
            } => b.else_block
                .stmts
                .iter()
                .any(|bst| matches!(bst, HirStmt::Let { rvalue: HirRvalue::Dup(_), .. })),
            _ => false,
        });
        assert!(has_dup_in_else);
    }

    #[test]
    fn negative_ownership_and_type_errors() {
        // Use after move (E004)
        let uaf = try_lower_src(": sink:int s:str\n    0\n: bad:int s:str\n    . @1 sink > s sl $ s\n").unwrap_err();
        assert!(uaf.code.contains("E004"), "{:?}", uaf);

        // Double move (E005)
        let dbl = try_lower_src(": sink:int s:str\n    0\n: bad:int s:str\n    . @1 sink > s @1 sink > s\n").unwrap_err();
        assert!(dbl.code.contains("E005"), "{:?}", dbl);

        // Unbalanced moves across If branches (E009)
        let if_err = try_lower_src(": sink:int s:str\n    0\n: bad:int f:int s:str\n    ? $ f @1 sink > s 0\n").unwrap_err();
        assert!(if_err.code.contains("E009"), "{:?}", if_err);

        // Declared return type mismatch (E024)
        let ret_err = try_lower_src(": bad:int\n    \"hello\"\n").unwrap_err();
        assert!(ret_err.code.contains("E024"), "{:?}", ret_err);
        assert!(ret_err.to_string().contains("expected") || ret_err.to_string().contains("declares return type"), "{}", ret_err);

        // Raw 0 handle rejected in io read (E024)
        let io_err = try_lower_src(": bad:str\n    ( 0\n").unwrap_err();
        assert!(io_err.code.contains("E024"), "{:?}", io_err);
        assert!(io_err.to_string().contains("I io stdin"), "{}", io_err);

        // Non-int SoA count/index and bad map/flt callbacks (E024)
        assert_eq!(try_lower_src("# Row id:int\n: main:int\n    sl N Row \"bad\"\n").unwrap_err().code, "E024");
        assert_eq!(try_lower_src("# Row id:int\n: main:int\n    L r N Row 1\n    . G $ r id \"0\"\n    sl > r\n").unwrap_err().code, "E024");
        assert_eq!(try_lower_src("# Row id:int\n: main:int\n    L r N Row 1\n    . S $ r id \"0\" 1\n    sl > r\n").unwrap_err().code, "E024");
        assert_eq!(try_lower_src("# Row id:int\n: bad_cb:int x:int y:int\n    + $ x $ y\n: main:int\n    L r N Row 1\n    sl map > r \"id\" bad_cb\n").unwrap_err().code, "E024");
        assert_eq!(try_lower_src("# Row id:int name:str\n: bad_pred:int id:int\n    $ id\n: main:int\n    L r N Row 1\n    sl flt > r bad_pred\n").unwrap_err().code, "E024");

        // Incompatible ? / ^ branches (E024)
        assert_eq!(try_lower_src(": main:int\n    . ? 1 \"str\" 5\n    0\n").unwrap_err().code, "E024");
        assert_eq!(try_lower_src(": main:int\n    . ^ \"str\" 5\n    0\n").unwrap_err().code, "E024");
        // Pointer branch with 0 null sentinel remains valid
        assert!(try_lower_src(": main:int\n    L s ? 1 sc \"a\" \"b\" 0\n    sl > s\n").is_ok());
    }

    #[test]
    fn reports_accurate_source_lines_across_multiline_functions() {
        let src = ": sink:int s:str\n\
                   \x20   0\n\
                   : helper:int x:int\n\
                   \x20   + $ x 1\n\
                   : bad_uaf:int s:str\n\
                   \x20   . @1 sink > s\n\
                   \x20   sl $ s\n";
        let err = try_lower_src(src).unwrap_err();
        assert_eq!(err.code, "E004");
        assert_eq!(err.line, 7, "expected UAF on line 7, got {:?}", err);

        let src_call = ": ok:int x:int\n\
                        \x20   $ x\n\
                        : caller:int\n\
                        \x20   L a 1\n\
                        \x20   L b 2\n\
                        \x20   @1 missing $ b\n";
        let err_call = try_lower_src(src_call).unwrap_err();
        assert_eq!(err_call.code, "E010");
        assert_eq!(err_call.line, 6, "expected E010 on line 6, got {:?}", err_call);

        let src_ret = ": ok:int\n\
                       \x20   1\n\
                       : wrong_ret:int\n\
                       \x20   \"oops\"\n";
        let err_ret = try_lower_src(src_ret).unwrap_err();
        assert_eq!(err_ret.code, "E024");
        assert_eq!(err_ret.line, 4, "expected E024 on line 4, got {:?}", err_ret);
    }
}
