use crate::compiler::analysis::db_helpers::{get_sql, insert_sql, join_plan, valid_table};
use crate::compiler::analysis::{sql_params, VariableState};
use crate::compiler::ast::{Expr, FieldType, Param, ParamType};
use crate::compiler::error::CompileError;
use crate::compiler::hir::{
    Capture, DropKind, HirBlock, HirFunction, HirImport, HirModule, HirParam, HirRvalue, HirShape,
    HirStmt, HirTemplateSig, HirType, LocalId, LowerOptions, Ownership, RuntimeOp, UnwindDrop,
};
use crate::compiler::lexer::Token;
use std::collections::{HashMap, HashSet};

const NUMERIC: [FieldType; 4] = [
    FieldType::Int,
    FieldType::Money,
    FieldType::F64,
    FieldType::Bool,
];
const TEXTUAL: [FieldType; 2] = [FieldType::Str, FieldType::Bytes];
const NOT_MONEY: [FieldType; 3] = [FieldType::Str, FieldType::Bytes, FieldType::F64];

#[derive(Debug, Clone)]
pub struct LoweredVal {
    pub id: LocalId,
    pub ty: HirType,
    pub own: Ownership,
    pub is_null_sentinel: bool,
}

#[derive(Debug, Clone)]
struct Binding {
    id: LocalId,
    ty: HirType,
    own: Ownership,
    state: VariableState,
}

/// Module-wide type and signature environment built from AST definitions and `.llmi` imports.
#[derive(Debug, Clone)]
pub struct ModuleLowerEnv {
    pub module_name: String,
    pub mangle_prefix: String,
    pub parallel_threshold: usize,
    pub max_parallel_depth: usize,
    pub shapes: HashMap<String, Vec<String>>,
    pub shape_types: HashMap<String, Vec<FieldType>>,
    pub shape_field_counts: HashMap<String, usize>,
    pub functions: HashMap<String, usize>,
    pub param_types: HashMap<String, Vec<ParamType>>,
    pub fn_returns: HashMap<String, ParamType>,
    pub fn_final_names: HashMap<String, String>,
    pub fn_returns_owned: HashMap<String, bool>,
    pub imports: HashMap<String, String>,
    pub ffi_modules: HashSet<String>,
    pub db_helpers: HashSet<String>,
    pub templates: HashMap<String, (Vec<Param>, Expr)>,
}

impl ModuleLowerEnv {
    pub fn from_exprs(exprs: &[Expr], opts: &LowerOptions) -> Self {
        let mut shapes = HashMap::new();
        let mut shape_types = HashMap::new();
        let mut shape_field_counts = HashMap::new();
        let mut functions = HashMap::new();
        let mut param_types = opts.imported_params.clone();
        let mut fn_returns = opts.imported_returns.clone();
        let mut imports = HashMap::new();
        let mut db_helpers = HashSet::new();
        let mut templates = HashMap::new();
        let mut fn_final_names = HashMap::new();
        let mut fn_returns_owned = HashMap::new();

        for (sym, ret_ty) in &opts.imported_returns {
            fn_returns_owned.insert(sym.clone(), ret_ty.returns_ptr());
        }

        let mut shape_defs: Vec<(String, String, Vec<Param>, &Expr)> = Vec::new();

        for expr in exprs {
            let actual = unwrap_metadata(expr);
            match actual {
                Expr::Shape(name, fields, _, types) => {
                    shape_field_counts.insert(name.clone(), fields.len());
                    shapes.insert(name.clone(), fields.clone());
                    shape_types.insert(name.clone(), types.clone());
                }
                Expr::Import(module, symbol, arity) => {
                    imports.insert(symbol.clone(), module.clone());
                    functions.insert(symbol.clone(), *arity);
                    if module == "db" && (symbol == "insert" || symbol == "get") {
                        db_helpers.insert(symbol.clone());
                    }
                    let mangled = if module == "main" || module == "test" {
                        symbol.clone()
                    } else {
                        format!("{}_{}", module, symbol)
                    };
                    fn_final_names.insert(symbol.clone(), mangled);
                }
                Expr::Define(name, params, body, exported, ret_ty) => {
                    functions.insert(name.clone(), params.len());
                    param_types.insert(name.clone(), params.iter().map(|p| p.ty.clone()).collect());
                    fn_returns.insert(name.clone(), ret_ty.clone());

                    let final_name = compute_final_name(
                        &opts.module_name,
                        &opts.mangle_prefix,
                        name,
                        *exported,
                    );
                    fn_final_names.insert(name.clone(), final_name.clone());

                    if params.iter().any(|p| p.expand) {
                        templates.insert(name.clone(), (params.clone(), (**body).clone()));
                        templates.insert(final_name.clone(), (params.clone(), (**body).clone()));
                    }

                    let is_shape = matches!(ret_ty, ParamType::Shape(_));
                    let init_owned = if is_shape { false } else { ret_ty.returns_ptr() };
                    fn_returns_owned.insert(name.clone(), init_owned);
                    fn_returns_owned.insert(final_name.clone(), init_owned);
                    if is_shape {
                        shape_defs.push((name.clone(), final_name, params.clone(), &**body));
                    }
                }
                _ => {}
            }
        }

        // Fixed-point check: a local Shape-returning function produces an owned
        // instance iff its body returns a freshly allocated/returned owned
        // instance rather than forwarding a borrowed Shape parameter.
        loop {
            let mut changed = false;
            for (name, final_name, params, body) in &shape_defs {
                let stack_owned: Vec<bool> = params.iter().map(|p| p.ty.callee_drops()).collect();
                let new_val = shape_expr_is_owned(body, &stack_owned, &fn_returns_owned);
                if fn_returns_owned.get(name).copied() != Some(new_val) {
                    fn_returns_owned.insert(name.clone(), new_val);
                    fn_returns_owned.insert(final_name.clone(), new_val);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }

        Self {
            module_name: opts.module_name.clone(),
            mangle_prefix: opts.mangle_prefix.clone(),
            parallel_threshold: opts.parallel_threshold,
            max_parallel_depth: opts.max_parallel_depth,
            shapes,
            shape_types,
            shape_field_counts,
            functions,
            param_types,
            fn_returns,
            fn_final_names,
            fn_returns_owned,
            imports,
            ffi_modules: opts.ffi_modules.clone(),
            db_helpers,
            templates,
        }
    }

    pub fn resolve_func_name(&self, name: &str) -> String {
        if let Some(module) = self.imports.get(name) {
            if module == "main" || module == "test" {
                name.to_string()
            } else {
                format!("{}_{}", module, name)
            }
        } else if let Some(final_name) = self.fn_final_names.get(name) {
            final_name.clone()
        } else if name == "main" {
            name.to_string()
        } else {
            format!("{}{}", self.mangle_prefix, name)
        }
    }

    pub fn lookup_param_types(&self, name: &str, final_name: &str) -> Option<&[ParamType]> {
        self.param_types
            .get(name)
            .or_else(|| self.param_types.get(final_name))
            .map(Vec::as_slice)
    }

    pub fn lookup_return_type(&self, name: &str, final_name: &str) -> Option<&ParamType> {
        self.fn_returns
            .get(name)
            .or_else(|| self.fn_returns.get(final_name))
    }

    pub fn is_ffi(&self, name: &str) -> bool {
        self.imports
            .get(name)
            .is_some_and(|m| self.ffi_modules.contains(m))
    }
}

pub fn unwrap_metadata(expr: &Expr) -> &Expr {
    let mut cur = expr;
    while let Expr::Metadata(_, _, t) = cur {
        cur = t;
    }
    cur
}

pub fn compute_final_name(module_name: &str, mangle_prefix: &str, name: &str, exported: bool) -> String {
    if name == "main" {
        name.to_string()
    } else if exported {
        if module_name == "main" || module_name == "test" {
            name.to_string()
        } else {
            format!("{}_{}", module_name, name)
        }
    } else {
        format!("{}{}", mangle_prefix, name)
    }
}

fn shape_expr_is_owned(
    expr: &Expr,
    stack_owned: &[bool],
    fn_returns_owned: &HashMap<String, bool>,
) -> bool {
    match expr {
        Expr::New(_, _) | Expr::Unpack(_, _) | Expr::Join(_, _, _, _) | Expr::Map(_, _, _) | Expr::Filter(_, _) => {
            true
        }
        Expr::Metadata(_, _, t)
        | Expr::Seq(_, t)
        | Expr::Move(t)
        | Expr::Borrow(t)
        | Expr::MutBorrow(t) => shape_expr_is_owned(t, stack_owned, fn_returns_owned),
        Expr::Let(_, val, body) => {
            let val_owned = shape_expr_is_owned(val, stack_owned, fn_returns_owned);
            let mut next = stack_owned.to_vec();
            next.push(val_owned);
            shape_expr_is_owned(body, &next, fn_returns_owned)
        }
        Expr::Trap(t, f) | Expr::If(_, t, f) => {
            shape_expr_is_owned(t, stack_owned, fn_returns_owned)
                || shape_expr_is_owned(f, stack_owned, fn_returns_owned)
        }
        Expr::DeBruijn(idx) => stack_owned
            .len()
            .checked_sub(1 + *idx)
            .and_then(|i| stack_owned.get(i))
            .copied()
            .unwrap_or(false),
        Expr::Apply(f, _) => match &**f {
            Expr::Identifier(name) => fn_returns_owned.get(name).copied().unwrap_or(false),
            _ => false,
        },
        _ => false,
    }
}

pub fn check_param_shapes(
    fn_name: &str,
    params: &[Param],
    ret_ty: &ParamType,
    shapes: &HashMap<String, Vec<String>>,
) -> Result<(), String> {
    for p in params {
        if let Some(shape) = p.shape() {
            if !shapes.contains_key(shape) {
                eprintln!(
                    "note: parameter '{}:{}' of '{}': no shape named '{}'",
                    p.name, shape, fn_name, shape
                );
                return Err("E006".to_string());
            }
        }
    }
    if let ParamType::Shape(shape) = ret_ty {
        if !shapes.contains_key(shape) {
            eprintln!(
                "note: return type '{}:{}': no shape named '{}'",
                fn_name, shape, shape
            );
            return Err("E006".to_string());
        }
    }
    Ok(())
}

/// Lowers an entire verified module into HIR.
pub fn lower_module(exprs: &[Expr], opts: &LowerOptions) -> Result<HirModule, CompileError> {
    let env = ModuleLowerEnv::from_exprs(exprs, opts);
    let mut shapes = Vec::new();
    let mut imports = Vec::new();
    let mut functions = Vec::new();
    let mut exported_templates = Vec::new();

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
            Expr::Shape(name, fields, exported, types) => {
                shapes.push(HirShape {
                    name: name.clone(),
                    fields: fields.clone(),
                    types: types.clone(),
                    exported: *exported,
                });
            }
            Expr::Import(module, symbol, arity) => {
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
            Expr::Define(name, params, body, exported, ret_ty) => {
                check_param_shapes(name, params, ret_ty, &env.shapes)
                    .map_err(|code| CompileError::new(&code, &opts.filename, 1))?;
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
                    lower_single_function(name, params, body, *exported, ret_ty, otel_span, &env)
                        .map_err(|code| CompileError::new(&code, &opts.filename, 1))?;
                functions.push(hir_fn);
            }
            _ => {}
        }
    }

    Ok(HirModule {
        shapes,
        imports,
        functions,
        exported_templates,
    })
}

pub fn lower_single_function(
    name: &str,
    params: &[Param],
    body: &Expr,
    exported: bool,
    ret_ty: &ParamType,
    otel_span: Option<String>,
    env: &ModuleLowerEnv,
) -> Result<HirFunction, String> {
    check_param_shapes(name, params, ret_ty, &env.shapes)?;
    let final_name = compute_final_name(&env.module_name, &env.mangle_prefix, name, exported);
    let hir_return_type = HirType::from_param_type(ret_ty);

    let mut lowerer = FnLowerer::new(env);
    let mut hir_params = Vec::with_capacity(params.len());

    for p in params {
        let id = lowerer.alloc_local();
        let ty = HirType::from_param_type(&p.ty);
        let own = if p.ty.callee_drops() {
            Ownership::Owned
        } else if matches!(p.ty, ParamType::Shape(_) | ParamType::AnyShape) {
            Ownership::Borrowed
        } else {
            Ownership::Scalar
        };
        if own == Ownership::Owned {
            lowerer.push_live_owned(id, DropKind::RtValue);
        }
        if p.expand {
            lowerer.expand_map.insert(p.name.clone(), lowerer.bindings.len());
        }
        lowerer.bindings.push(Binding {
            id,
            ty: ty.clone(),
            own,
            state: VariableState::Available,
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
        eprintln!(
            "note: function '{}' declares return type {}; its body produces {}",
            name,
            ret_ty.name(),
            body_val.ty.name()
        );
        return Err("E024".to_string());
    }

    if body_val.ty != HirType::Never {
        // Functions returning Str/Bytes/Handle always return an owned reference.
        if ret_ty.callee_drops() && !body_val.is_null_sentinel {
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
            };
        }
    }

    for (i, param) in hir_params.iter().enumerate() {
        if param.param_ty.callee_drops() && lowerer.bindings[i].state == VariableState::Available {
            if body_val.ty != HirType::Never {
                lowerer.emit_drop(param.id, DropKind::RtValue);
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
) -> Result<(), String> {
    let mut shape_field_counts = HashMap::new();
    for (s, fields) in &ctx.shapes {
        shape_field_counts.insert(s.clone(), fields.len());
    }
    let fn_returns_owned = ctx
        .fn_returns
        .iter()
        .map(|(k, v)| (k.clone(), v.returns_ptr()))
        .collect();
    let env = ModuleLowerEnv {
        module_name: "test".to_string(),
        mangle_prefix: String::new(),
        parallel_threshold: 50,
        max_parallel_depth: 64,
        shapes: ctx.shapes.clone(),
        shape_types: ctx.shape_types.clone(),
        shape_field_counts,
        functions: ctx.functions.clone(),
        param_types: ctx.param_types.clone(),
        fn_returns: ctx.fn_returns.clone(),
        fn_final_names: HashMap::new(),
        fn_returns_owned,
        imports: HashMap::new(),
        ffi_modules: HashSet::new(),
        db_helpers: ctx.db_helpers.clone(),
        templates: HashMap::new(),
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
        let own = if ty.is_refcounted() {
            Ownership::Owned
        } else if ty.is_shape() {
            Ownership::Borrowed
        } else {
            Ownership::Scalar
        };
        lowerer.bindings.push(Binding {
            id,
            ty,
            own,
            state: *state,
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

struct FnLowerer<'a> {
    env: &'a ModuleLowerEnv,
    next_local: u32,
    stmts: Vec<HirStmt>,
    bindings: Vec<Binding>,
    expand_map: HashMap<String, usize>,
    live_owned: Vec<UnwindDrop>,
    parallel_depth: usize,
}

impl<'a> FnLowerer<'a> {
    fn new(env: &'a ModuleLowerEnv) -> Self {
        Self {
            env,
            next_local: 0,
            stmts: Vec::new(),
            bindings: Vec::new(),
            expand_map: HashMap::new(),
            live_owned: Vec::new(),
            parallel_depth: 0,
        }
    }

    fn alloc_local(&mut self) -> LocalId {
        let id = LocalId(self.next_local);
        self.next_local += 1;
        id
    }

    fn emit_let(&mut self, ty: HirType, rvalue: HirRvalue) -> LocalId {
        let id = self.alloc_local();
        self.stmts.push(HirStmt::Let { id, ty, rvalue });
        id
    }

    fn emit_drop(&mut self, local: LocalId, kind: DropKind) {
        self.stmts.push(HirStmt::Drop { local, kind });
    }

    fn push_live_owned(&mut self, local: LocalId, kind: DropKind) {
        self.live_owned.push(UnwindDrop { local, kind });
    }

    fn push_live_owned_if_needed(&mut self, val: &LoweredVal) {
        if val.own == Ownership::Owned {
            if let Some(kind) = val.ty.drop_kind(&self.env.shape_field_counts) {
                self.live_owned.push(UnwindDrop { local: val.id, kind });
            }
        }
    }

    fn remove_live_owned(&mut self, local: LocalId) {
        if let Some(pos) = self.live_owned.iter().rposition(|d| d.local == local) {
            self.live_owned.remove(pos);
        }
    }

    fn consume_or_drop_temp(&mut self, val: &LoweredVal) {
        if val.own == Ownership::Owned {
            if let Some(kind) = val.ty.drop_kind(&self.env.shape_field_counts) {
                self.remove_live_owned(val.id);
                self.emit_drop(val.id, kind);
            }
        }
    }

    fn coerce_to_owned(&mut self, val: LoweredVal) -> LoweredVal {
        if val.own == Ownership::Borrowed && val.ty.is_refcounted() && !val.is_null_sentinel {
            let dup_id = self.emit_let(val.ty.clone(), HirRvalue::Dup(val.id));
            self.push_live_owned(dup_id, DropKind::RtValue);
            LoweredVal {
                id: dup_id,
                ty: val.ty,
                own: Ownership::Owned,
                is_null_sentinel: false,
            }
        } else {
            val
        }
    }

    fn coerce_to_f64(&mut self, val: LoweredVal) -> LocalId {
        if val.ty.is_f64() {
            val.id
        } else {
            self.emit_let(HirType::F64, HirRvalue::IntToFloat(val.id))
        }
    }

    fn coerce_for_param(&mut self, val: LoweredVal, want: &ParamType) -> LoweredVal {
        if want.is_f64() && !val.ty.is_f64() {
            let id = self.emit_let(HirType::F64, HirRvalue::IntToFloat(val.id));
            LoweredVal {
                id,
                ty: HirType::F64,
                own: Ownership::Scalar,
                is_null_sentinel: false,
            }
        } else if !want.is_f64() && val.ty.is_f64() {
            let id = self.emit_let(HirType::Int, HirRvalue::ToInt(val.id));
            LoweredVal {
                id,
                ty: HirType::Int,
                own: Ownership::Scalar,
                is_null_sentinel: false,
            }
        } else {
            val
        }
    }

    fn expect_not(&self, val: &LoweredVal, bad: &[FieldType], what: &str, ast_expr: &Expr) -> Result<(), String> {
        if let Some(ParamType::Kind(k)) = val.ty.to_param_type() {
            if bad.contains(&k) {
                eprintln!(
                    "note: {} given a {} value ({})",
                    what,
                    k.name(),
                    crate::compiler::ast::display::PrettyExpr::new(ast_expr, 0)
                );
                return Err("E024".to_string());
            }
        }
        Ok(())
    }

    /// Lightweight shape peek before lowering `Apply` arguments so DB helper SQL
    /// generation (`insert`, `get`) and SQL parameter rewriting (`query`, `exec`)
    /// can validate `E027`/`E025` and rewrite literal strings while preserving
    /// left-to-right operand evaluation.
    fn peek_ast_shape(&self, expr: &Expr) -> Option<String> {
        match expr {
            Expr::New(name, _) | Expr::Unpack(_, name) | Expr::Join(_, _, _, name) => {
                Some(name.clone())
            }
            Expr::Map(e, _, _)
            | Expr::Filter(e, _)
            | Expr::Move(e)
            | Expr::Borrow(e)
            | Expr::MutBorrow(e) => self.peek_ast_shape(e),
            Expr::Metadata(_, _, t) | Expr::Seq(_, t) => self.peek_ast_shape(t),
            Expr::Expand(name) => self
                .expand_map
                .get(name)
                .and_then(|&idx| self.bindings.get(idx))
                .and_then(|b| match &b.ty {
                    HirType::Shape(s) if !s.is_empty() => Some(s.clone()),
                    _ => None,
                }),
            Expr::DeBruijn(idx) => self
                .bindings
                .len()
                .checked_sub(1 + *idx)
                .and_then(|i| self.bindings.get(i))
                .and_then(|b| match &b.ty {
                    HirType::Shape(s) if !s.is_empty() => Some(s.clone()),
                    _ => None,
                }),
            Expr::Apply(f, args) => match (&**f, args.get(2)) {
                (Expr::Identifier(name), Some(Expr::String(shape)))
                    if name == "query" || (name == "get" && args.len() == 4) =>
                {
                    Some(shape.clone())
                }
                (Expr::Identifier(name), _) => match self.env.fn_returns.get(name) {
                    Some(ParamType::Shape(s)) => Some(s.clone()),
                    _ => None,
                },
                _ => None,
            },
            _ => None,
        }
    }

    fn verify_db_helper(&self, name: &str, args: &[Expr]) -> Result<(), String> {
        let fail = |msg: String| -> Result<(), String> {
            eprintln!("note: {}", msg);
            Err("E027".to_string())
        };
        match args.get(1) {
            Some(Expr::String(t)) if valid_table(t) => {}
            Some(Expr::String(t)) => {
                return fail(format!(
                    "db {}: '{}' is not a table name (letters, digits and _, optionally schema.table); use db query/exec for anything else",
                    name, t
                ))
            }
            _ => {
                return fail(format!(
                    "db {} takes the table as a string literal; for a computed table use db query/exec",
                    name
                ))
            }
        }
        let (value, what) = if name == "insert" {
            (args.get(2), "rows")
        } else {
            (args.get(3), "key")
        };
        let shape = value.and_then(|v| self.peek_ast_shape(v));
        match shape.as_ref().and_then(|s| self.env.shapes.get(s)) {
            Some(fields) if !fields.is_empty() => {}
            _ => {
                return fail(format!(
                    "db {}: cannot tell the shape of the {}; bind it from N, ju, db query, db get, jn or a function returning one",
                    name, what
                ))
            }
        }
        if name == "get" {
            match args.get(2) {
                Some(Expr::String(s)) if self.env.shapes.contains_key(s) => {}
                Some(Expr::String(s)) => return fail(format!("db get: result shape '{}' is not declared", s)),
                _ => return fail("db get takes the result shape as a string literal".to_string()),
            }
        }
        Ok(())
    }

    fn lower_sub_fn(
        &mut self,
        expr: &Expr,
        captures: &[Capture],
        captured_meta: &[(VariableState, Ownership, bool)],
        parallel_depth: usize,
    ) -> Result<(u32, HirBlock, LoweredVal), String> {
        let mut sub = FnLowerer::new(self.env);
        sub.parallel_depth = parallel_depth;
        sub.expand_map = self.expand_map.clone();
        for (cap, (state, own, _null)) in captures.iter().zip(captured_meta.iter()) {
            let id = sub.alloc_local();
            debug_assert_eq!(id, cap.inner);
            sub.bindings.push(Binding {
                id,
                ty: cap.ty.clone(),
                own: *own,
                state: *state,
            });
        }
        let val = sub.lower_expr(expr)?;
        Ok((
            sub.next_local,
            HirBlock {
                stmts: sub.stmts,
                result: val.id,
                result_ty: val.ty.clone(),
            },
            val,
        ))
    }

    fn prepare_captures(&self) -> (Vec<Capture>, Vec<(VariableState, Ownership, bool)>) {
        let mut captures = Vec::with_capacity(self.bindings.len());
        let mut meta = Vec::with_capacity(self.bindings.len());
        for (i, b) in self.bindings.iter().enumerate() {
            let live = b.state == VariableState::Available || b.state == VariableState::Borrowed;
            captures.push(Capture {
                outer: b.id,
                inner: LocalId(i as u32),
                ty: b.ty.clone(),
            });
            let inner_state = if live {
                VariableState::Borrowed
            } else {
                VariableState::Moved
            };
            let inner_own = if b.own == Ownership::Owned {
                Ownership::Borrowed
            } else {
                b.own
            };
            meta.push((inner_state, inner_own, false));
        }
        (captures, meta)
    }

    fn lower_parallel_fork(&mut self, expr: &Expr) -> Result<(LocalId, HirType, Ownership, bool), String> {
        let (captures, meta) = self.prepare_captures();
        let next_depth = self.parallel_depth + 1;
        let (num_locals, mut block, mut val) = self.lower_sub_fn(expr, &captures, &meta, next_depth)?;
        if val.ty != HirType::Never && val.own == Ownership::Borrowed && val.ty.is_refcounted() && !val.is_null_sentinel {
            let dup_id = LocalId(num_locals);
            block.stmts.push(HirStmt::Let {
                id: dup_id,
                ty: val.ty.clone(),
                rvalue: HirRvalue::Dup(val.id),
            });
            block.result = dup_id;
            val.id = dup_id;
            val.own = Ownership::Owned;
            let fork_id = self.emit_let(
                HirType::Int,
                HirRvalue::ParallelFork {
                    captures,
                    num_locals: num_locals + 1,
                    body: block,
                    result_is_f64: val.ty.is_f64(),
                },
            );
            return Ok((fork_id, val.ty, val.own, val.is_null_sentinel));
        }
        let fork_id = self.emit_let(
            HirType::Int,
            HirRvalue::ParallelFork {
                captures,
                num_locals,
                body: block,
                result_is_f64: val.ty.is_f64(),
            },
        );
        Ok((fork_id, val.ty, val.own, val.is_null_sentinel))
    }

    fn lower_expr(&mut self, expr: &Expr) -> Result<LoweredVal, String> {
        match expr {
            Expr::Integer(i) => {
                let id = self.emit_let(HirType::Int, HirRvalue::IntConst(*i));
                Ok(LoweredVal {
                    id,
                    ty: HirType::Int,
                    own: Ownership::Scalar,
                    is_null_sentinel: *i == 0,
                })
            }
            Expr::Float(f) => {
                let id = self.emit_let(HirType::F64, HirRvalue::FloatConst(*f));
                Ok(LoweredVal {
                    id,
                    ty: HirType::F64,
                    own: Ownership::Scalar,
                    is_null_sentinel: false,
                })
            }
            Expr::String(s) => {
                let id = self.emit_let(HirType::Str, HirRvalue::StrConst(s.clone()));
                Ok(LoweredVal {
                    id,
                    ty: HirType::Str,
                    own: Ownership::Static,
                    is_null_sentinel: false,
                })
            }
            Expr::Identifier(name) => {
                if !self.env.functions.contains_key(name) {
                    return Err(format!("E013: Unknown identifier {}", name));
                }
                let resolved = self.env.resolve_func_name(name);
                let ty = HirType::FnRef(name.clone());
                let id = self.emit_let(ty.clone(), HirRvalue::FnRef(resolved));
                Ok(LoweredVal {
                    id,
                    ty,
                    own: Ownership::Scalar,
                    is_null_sentinel: false,
                })
            }
            Expr::DeBruijn(index) => {
                if *index >= self.bindings.len() {
                    return Err("E003".to_string());
                }
                let actual = self.bindings.len() - 1 - *index;
                let b = &self.bindings[actual];
                if b.state == VariableState::Moved {
                    return Err("E004".to_string());
                }
                let own = if b.own == Ownership::Owned {
                    Ownership::Borrowed
                } else {
                    b.own
                };
                Ok(LoweredVal {
                    id: b.id,
                    ty: b.ty.clone(),
                    own,
                    is_null_sentinel: false,
                })
            }
            Expr::Expand(name) => {
                let Some(&idx) = self.expand_map.get(name) else {
                    return Err(format!("E013: Unknown identifier {}", name));
                };
                if idx >= self.bindings.len() {
                    return Err("E003".to_string());
                }
                let b = &self.bindings[idx];
                if b.state == VariableState::Moved {
                    return Err("E004".to_string());
                }
                let own = if b.own == Ownership::Owned {
                    Ownership::Borrowed
                } else {
                    b.own
                };
                Ok(LoweredVal {
                    id: b.id,
                    ty: b.ty.clone(),
                    own,
                    is_null_sentinel: false,
                })
            }
            Expr::Move(inner) => match &**inner {
                Expr::DeBruijn(index) => {
                    if *index >= self.bindings.len() {
                        return Err("E003".to_string());
                    }
                    let actual = self.bindings.len() - 1 - *index;
                    let b = &mut self.bindings[actual];
                    if b.state == VariableState::Moved {
                        return Err("E005".to_string());
                    }
                    if b.state == VariableState::Borrowed {
                        return Err("E016".to_string());
                    }
                    b.state = VariableState::Moved;
                    Ok(LoweredVal {
                        id: b.id,
                        ty: b.ty.clone(),
                        own: b.own,
                        is_null_sentinel: false,
                    })
                }
                Expr::Expand(name) => {
                    let Some(&idx) = self.expand_map.get(name) else {
                        return Err(format!("E013: Unknown identifier {}", name));
                    };
                    if idx >= self.bindings.len() {
                        return Err("E003".to_string());
                    }
                    let b = &mut self.bindings[idx];
                    if b.state == VariableState::Moved {
                        return Err("E005".to_string());
                    }
                    if b.state == VariableState::Borrowed {
                        return Err("E016".to_string());
                    }
                    b.state = VariableState::Moved;
                    Ok(LoweredVal {
                        id: b.id,
                        ty: b.ty.clone(),
                        own: b.own,
                        is_null_sentinel: false,
                    })
                }
                _ => self.lower_expr(inner),
            },
            Expr::Borrow(inner) | Expr::MutBorrow(inner) => self.lower_expr(inner),
            Expr::BinaryOp(op, left, right) => {
                match op {
                    Token::Add
                    | Token::Sub
                    | Token::Mul
                    | Token::Div
                    | Token::BitAnd
                    | Token::BitOr
                    | Token::BitXor
                    | Token::Eq
                    | Token::Lt
                    | Token::Gt => {}
                    _ => return Err("E008".to_string()),
                }

                let lhs = if self.parallel_depth < self.env.max_parallel_depth
                    && left.is_pure()
                    && left.complexity() > self.env.parallel_threshold
                {
                    let (handle, ty, own, is_null) = self.lower_parallel_fork(left)?;
                    let joined = self.emit_let(
                        ty.clone(),
                        HirRvalue::ParallelJoin {
                            handle,
                            result_is_f64: ty.is_f64(),
                            unwind_drops: self.live_owned.clone(),
                        },
                    );
                    let v = LoweredVal {
                        id: joined,
                        ty,
                        own,
                        is_null_sentinel: is_null,
                    };
                    self.push_live_owned_if_needed(&v);
                    v
                } else {
                    self.lower_expr(left)?
                };
                let rhs = self.lower_expr(right)?;

                if matches!(
                    op,
                    Token::Add
                        | Token::Sub
                        | Token::Mul
                        | Token::Div
                        | Token::BitAnd
                        | Token::BitOr
                        | Token::BitXor
                ) {
                    self.expect_not(&lhs, &TEXTUAL, "arithmetic", left)?;
                    self.expect_not(&rhs, &TEXTUAL, "arithmetic", right)?;
                }

                let res_ty = match op {
                    Token::Eq | Token::Lt | Token::Gt => HirType::Bool,
                    _ if lhs.ty.is_f64() || rhs.ty.is_f64() => HirType::F64,
                    _ if matches!(lhs.ty, HirType::Money) || matches!(rhs.ty, HirType::Money) => {
                        HirType::Money
                    }
                    _ => HirType::Int,
                };

                let res_id = if lhs.ty.is_f64() || rhs.ty.is_f64() {
                    let lf = self.coerce_to_f64(lhs.clone());
                    let rf = self.coerce_to_f64(rhs.clone());
                    self.emit_let(res_ty.clone(), HirRvalue::FloatBinOp { op: op.clone(), lhs: lf, rhs: rf })
                } else {
                    self.emit_let(
                        res_ty.clone(),
                        HirRvalue::IntBinOp {
                            op: op.clone(),
                            lhs: lhs.id,
                            rhs: rhs.id,
                        },
                    )
                };

                self.consume_or_drop_temp(&lhs);
                self.consume_or_drop_temp(&rhs);

                Ok(LoweredVal {
                    id: res_id,
                    ty: res_ty,
                    own: Ownership::Scalar,
                    is_null_sentinel: false,
                })
            }
            Expr::Let(_name, val_expr, body_expr) => {
                let val = self.lower_expr(val_expr)?;
                self.bindings.push(Binding {
                    id: val.id,
                    ty: val.ty.clone(),
                    own: val.own,
                    state: VariableState::Available,
                });
                let mut body = self.lower_expr(body_expr)?;
                let binding = self.bindings.pop().unwrap();
                if binding.own == Ownership::Owned && binding.state == VariableState::Available {
                    if let Some(kind) = binding.ty.drop_kind(&self.env.shape_field_counts) {
                        if body.ty == HirType::Never {
                            self.remove_live_owned(binding.id);
                        } else {
                            if body.own == Ownership::Borrowed && body.ty.is_refcounted() {
                                body = self.coerce_to_owned(body);
                            }
                            self.remove_live_owned(binding.id);
                            self.emit_drop(binding.id, kind);
                        }
                    }
                }
                Ok(body)
            }
            Expr::Seq(e1, e2) => {
                if let Expr::HttpClient(method, url, body) = &**e1 {
                    let m_val = self.lower_expr(method)?;
                    let u_val = self.lower_expr(url)?;
                    let b_val = self.lower_expr(body)?;
                    self.emit_let(
                        HirType::Int,
                        HirRvalue::RuntimeCall {
                            op: RuntimeOp::AsyncHttp,
                            args: vec![m_val.id, u_val.id, b_val.id],
                        },
                    );
                    self.consume_or_drop_temp(&m_val);
                    self.consume_or_drop_temp(&u_val);
                    self.consume_or_drop_temp(&b_val);
                    return self.lower_expr(e2);
                }
                let v1 = self.lower_expr(e1)?;
                self.consume_or_drop_temp(&v1);
                self.lower_expr(e2)
            }
            Expr::If(cond_expr, then_expr, else_expr) => {
                let cond = self.lower_expr(cond_expr)?;
                self.consume_or_drop_temp(&cond);

                let saved_states: Vec<VariableState> = self.bindings.iter().map(|b| b.state).collect();
                let saved_live = self.live_owned.clone();
                let outer_stmts = std::mem::take(&mut self.stmts);

                // Then branch
                let then_val = self.lower_expr(then_expr)?;
                let then_states: Vec<VariableState> = self.bindings.iter().map(|b| b.state).collect();
                let mut then_live = self.live_owned.clone();
                let mut then_stmts = std::mem::take(&mut self.stmts);

                // Restore before else branch
                for (b, st) in self.bindings.iter_mut().zip(saved_states.iter()) {
                    b.state = *st;
                }
                self.live_owned = saved_live;

                // Else branch
                let else_val = self.lower_expr(else_expr)?;
                let else_states: Vec<VariableState> = self.bindings.iter().map(|b| b.state).collect();
                let mut else_live = self.live_owned.clone();
                let mut else_stmts = std::mem::take(&mut self.stmts);

                self.stmts = outer_stmts;

                if then_states != else_states {
                    return Err("E009".to_string());
                }

                let (then_block, else_block, res_ty, res_own, res_null, post_live) =
                    self.unify_if_branches(
                        then_val,
                        &mut then_stmts,
                        &mut then_live,
                        else_val,
                        &mut else_stmts,
                        &mut else_live,
                    );

                let res_id = self.emit_let(
                    res_ty.clone(),
                    HirRvalue::If {
                        cond: cond.id,
                        then_block,
                        else_block,
                    },
                );
                self.live_owned = post_live;
                let res = LoweredVal {
                    id: res_id,
                    ty: res_ty,
                    own: res_own,
                    is_null_sentinel: res_null,
                };
                self.push_live_owned_if_needed(&res);
                Ok(res)
            }
            Expr::New(shape_name, count_expr) => {
                let Some(&field_count) = self.env.shape_field_counts.get(shape_name) else {
                    return Err("E006".to_string());
                };
                let count = self.lower_expr(count_expr)?;
                let id = self.emit_let(
                    HirType::Shape(shape_name.clone()),
                    HirRvalue::SoaNew {
                        field_count,
                        count: count.id,
                    },
                );
                self.consume_or_drop_temp(&count);
                let res = LoweredVal {
                    id,
                    ty: HirType::Shape(shape_name.clone()),
                    own: Ownership::Owned,
                    is_null_sentinel: false,
                };
                self.push_live_owned_if_needed(&res);
                Ok(res)
            }
            Expr::Get(inst_expr, field_name, index_expr) => {
                let inst = self.lower_expr(inst_expr)?;
                let index = self.lower_expr(index_expr)?;
                let HirType::Shape(ref shape_name) = inst.ty else {
                    eprintln!(
                        "note: G on '{}' requires a value with a declared shape type",
                        field_name
                    );
                    return Err("E024".to_string());
                };
                let fields = self.env.shapes.get(shape_name).ok_or_else(|| "E006".to_string())?;
                let Some(pos) = fields.iter().position(|f| f == field_name) else {
                    eprintln!("note: shape '{}' has no field '{}'", shape_name, field_name);
                    return Err("E007".to_string());
                };
                let ft = self
                    .env
                    .shape_types
                    .get(shape_name)
                    .and_then(|ts| ts.get(pos))
                    .copied()
                    .unwrap_or(FieldType::Int);
                let ret_ty = HirType::from_field_type(ft);
                let loaded_id = self.emit_let(
                    ret_ty.clone(),
                    HirRvalue::SoaGet {
                        inst: inst.id,
                        field_idx: (pos + 1) as u64,
                        is_f64: ft == FieldType::F64,
                        index: index.id,
                    },
                );
                self.consume_or_drop_temp(&index);
                let mut res = LoweredVal {
                    id: loaded_id,
                    ty: ret_ty,
                    own: if matches!(ft, FieldType::Str | FieldType::Bytes) {
                        Ownership::Borrowed
                    } else {
                        Ownership::Scalar
                    },
                    is_null_sentinel: false,
                };
                if inst.own == Ownership::Owned && res.ty.is_refcounted() {
                    // Preserve loaded string/bytes before dropping the temporary instance.
                    res = self.coerce_to_owned(res);
                }
                self.consume_or_drop_temp(&inst);
                Ok(res)
            }
            Expr::Set(inst_expr, field_name, index_expr, val_expr) => {
                let inst = self.lower_expr(inst_expr)?;
                let index = self.lower_expr(index_expr)?;
                let val = self.lower_expr(val_expr)?;

                let HirType::Shape(ref shape_name) = inst.ty else {
                    eprintln!(
                        "note: S on '{}' requires a value with a declared shape type",
                        field_name
                    );
                    return Err("E024".to_string());
                };
                let fields = self.env.shapes.get(shape_name).ok_or_else(|| "E006".to_string())?;
                let Some(pos) = fields.iter().position(|f| f == field_name) else {
                    eprintln!("note: shape '{}' has no field '{}'", shape_name, field_name);
                    return Err("E007".to_string());
                };
                let ft = self
                    .env
                    .shape_types
                    .get(shape_name)
                    .and_then(|ts| ts.get(pos))
                    .copied()
                    .unwrap_or(FieldType::Int);
                if let Some(ParamType::Kind(given)) = val.ty.to_param_type() {
                    if !ft.accepts(given) {
                        eprintln!(
                            "note: field '{}' of shape '{}' is {}; the value stored is {}",
                            field_name,
                            shape_name,
                            ft.name(),
                            given.name()
                        );
                        return Err("E024".to_string());
                    }
                }

                let stored_val = if ft == FieldType::F64 && !val.ty.is_f64() {
                    let id = self.coerce_to_f64(val.clone());
                    LoweredVal {
                        id,
                        ty: HirType::F64,
                        own: Ownership::Scalar,
                        is_null_sentinel: false,
                    }
                } else {
                    val.clone()
                };

                let is_text_or_bytes = matches!(ft, FieldType::Str | FieldType::Bytes);
                let (final_stored, adopt) =
                    if is_text_or_bytes && !val.is_null_sentinel && val.own != Ownership::Static {
                        let owned = self.coerce_to_owned(stored_val);
                        if owned.own == Ownership::Owned {
                            self.remove_live_owned(owned.id);
                        }
                        (owned, true)
                    } else {
                        (stored_val, false)
                    };

                self.emit_let(
                    final_stored.ty.clone(),
                    HirRvalue::SoaSet {
                        inst: inst.id,
                        field_idx: (pos + 1) as u64,
                        is_f64: ft == FieldType::F64,
                        index: index.id,
                        val: final_stored.id,
                        adopt,
                    },
                );
                self.consume_or_drop_temp(&index);

                let mut res = LoweredVal {
                    id: final_stored.id,
                    ty: final_stored.ty,
                    own: if adopt {
                        Ownership::Borrowed
                    } else {
                        final_stored.own
                    },
                    is_null_sentinel: final_stored.is_null_sentinel,
                };
                if inst.own == Ownership::Owned && adopt && res.ty.is_refcounted() {
                    res = self.coerce_to_owned(res);
                }
                self.consume_or_drop_temp(&inst);
                Ok(res)
            }
            Expr::Pack(e) => {
                let inst = self.lower_expr(e)?;
                let HirType::Shape(ref shape_name) = inst.ty else {
                    return Err("E006".to_string());
                };
                let csv = typed_fields_csv(&self.env.shapes, &self.env.shape_types, shape_name)
                    .ok_or_else(|| "E006".to_string())?;
                let csv_id = self.emit_let(HirType::Str, HirRvalue::StrConst(csv));
                let res_id = self.emit_let(
                    HirType::Str,
                    HirRvalue::RuntimeCall {
                        op: RuntimeOp::JsonPack,
                        args: vec![inst.id, csv_id],
                    },
                );
                self.consume_or_drop_temp(&inst);
                let res = LoweredVal {
                    id: res_id,
                    ty: HirType::Str,
                    own: Ownership::Owned,
                    is_null_sentinel: false,
                };
                self.push_live_owned_if_needed(&res);
                Ok(res)
            }
            Expr::Unpack(e, shape_name) => {
                let json = self.lower_expr(e)?;
                let csv = typed_fields_csv(&self.env.shapes, &self.env.shape_types, shape_name)
                    .ok_or_else(|| "E006".to_string())?;
                let csv_id = self.emit_let(HirType::Str, HirRvalue::StrConst(csv));
                let ty = HirType::Shape(shape_name.clone());
                let res_id = self.emit_let(
                    ty.clone(),
                    HirRvalue::RuntimeCall {
                        op: RuntimeOp::JsonUnpack,
                        args: vec![json.id, csv_id],
                    },
                );
                self.consume_or_drop_temp(&json);
                let res = LoweredVal {
                    id: res_id,
                    ty,
                    own: Ownership::Owned,
                    is_null_sentinel: false,
                };
                self.push_live_owned_if_needed(&res);
                Ok(res)
            }
            Expr::Join(left, right, key, out) => {
                let l = self.lower_expr(left)?;
                let r = self.lower_expr(right)?;
                let shape_info = |v: &LoweredVal, which: &str| -> Result<(Vec<String>, Vec<FieldType>), String> {
                    if let HirType::Shape(ref s) = v.ty {
                        if let (Some(f), Some(t)) = (self.env.shapes.get(s), self.env.shape_types.get(s)) {
                            return Ok((f.clone(), t.clone()));
                        }
                    }
                    eprintln!(
                        "note: jn cannot tell the shape of the {} input; bind it from N, ju, db query, db get, jn or a function returning one",
                        which
                    );
                    Err("E027".to_string())
                };
                let (lf, lt) = shape_info(&l, "left")?;
                let (rf, rt) = shape_info(&r, "right")?;
                let of = self.env.shapes.get(out).cloned().ok_or_else(|| {
                    eprintln!("note: jn output shape '{}' is not declared", out);
                    "E027".to_string()
                })?;
                let plan = join_plan(&lf, &lt, &rf, &rt, key, &of).map_err(|e| {
                    eprintln!("note: {}", e);
                    "E027".to_string()
                })?;
                let lk_id = self.emit_let(HirType::Int, HirRvalue::IntConst(plan.left_key as i64));
                let rk_id = self.emit_let(HirType::Int, HirRvalue::IntConst(plan.right_key as i64));
                let plan_id = self.emit_let(HirType::Str, HirRvalue::StrConst(plan.encode()));
                let ty = HirType::Shape(out.clone());
                let res_id = self.emit_let(
                    ty.clone(),
                    HirRvalue::RuntimeCall {
                        op: RuntimeOp::ShapeJoin,
                        args: vec![l.id, r.id, lk_id, rk_id, plan_id],
                    },
                );
                self.consume_or_drop_temp(&l);
                self.consume_or_drop_temp(&r);
                let res = LoweredVal {
                    id: res_id,
                    ty,
                    own: Ownership::Owned,
                    is_null_sentinel: false,
                };
                self.push_live_owned_if_needed(&res);
                Ok(res)
            }
            Expr::Map(inst_expr, field_name, func_expr) => {
                let inst = self.lower_expr(inst_expr)?;
                let HirType::Shape(ref shape_name) = inst.ty else {
                    return Err("E006".to_string());
                };
                let fields = self.env.shapes.get(shape_name).ok_or_else(|| "E006".to_string())?;
                let Some(pos) = fields.iter().position(|f| f == field_name) else {
                    eprintln!("note: shape '{}' has no field '{}'", shape_name, field_name);
                    return Err("E007".to_string());
                };
                let field_idx = pos + 1;
                let is_f64_col = self
                    .env
                    .shape_types
                    .get(shape_name)
                    .and_then(|ts| ts.get(pos))
                    .copied()
                    == Some(FieldType::F64);

                let mut func_name = None;
                let mut ocl_kernel = None;
                if let Expr::Identifier(name) = &**func_expr {
                    if !self.env.functions.contains_key(name) {
                        return Err("E010".to_string());
                    }
                    let resolved = self.env.resolve_func_name(name);
                    if !is_f64_col {
                        if let Some((params, body)) = self.env.templates.get(&resolved) {
                            ocl_kernel = translate_to_opencl(params, body);
                        }
                    }
                    func_name = Some(resolved);
                }

                let unwind_drops = self.live_owned.clone();
                let res_id = self.emit_let(
                    inst.ty.clone(),
                    HirRvalue::SoaMap {
                        inst: inst.id,
                        field_count: fields.len(),
                        field_idx,
                        is_f64_col,
                        func_name,
                        ocl_kernel,
                        unwind_drops,
                    },
                );
                let res = LoweredVal {
                    id: res_id,
                    ty: inst.ty.clone(),
                    own: Ownership::Owned,
                    is_null_sentinel: false,
                };
                self.push_live_owned_if_needed(&res);
                self.consume_or_drop_temp(&inst);
                Ok(res)
            }
            Expr::Filter(inst_expr, func_expr) => {
                let inst = self.lower_expr(inst_expr)?;
                let HirType::Shape(ref shape_name) = inst.ty else {
                    return Err("E006".to_string());
                };
                let fields = self.env.shapes.get(shape_name).ok_or_else(|| "E006".to_string())?;
                let field_is_f64: Vec<bool> = self
                    .env
                    .shape_types
                    .get(shape_name)
                    .map(|ts| ts.iter().map(|t| *t == FieldType::F64).collect())
                    .unwrap_or_else(|| vec![false; fields.len()]);
                let pred_name = if let Expr::Identifier(name) = &**func_expr {
                    if !self.env.functions.contains_key(name) {
                        return Err("E010".to_string());
                    }
                    Some(self.env.resolve_func_name(name))
                } else {
                    None
                };

                let unwind_drops = self.live_owned.clone();
                let res_id = self.emit_let(
                    inst.ty.clone(),
                    HirRvalue::SoaFilter {
                        inst: inst.id,
                        field_count: fields.len(),
                        field_is_f64,
                        pred_name,
                        unwind_drops,
                    },
                );
                let res = LoweredVal {
                    id: res_id,
                    ty: inst.ty.clone(),
                    own: Ownership::Owned,
                    is_null_sentinel: false,
                };
                self.push_live_owned_if_needed(&res);
                self.consume_or_drop_temp(&inst);
                Ok(res)
            }
            Expr::Apply(func_expr, args) => {
                let Expr::Identifier(name) = &**func_expr else {
                    return Err("E012".to_string());
                };
                if self.env.db_helpers.contains(name) {
                    self.verify_db_helper(name, args)?;
                }
                let is_db_mod = self.env.imports.get(name).is_some_and(|m| m == "db");
                let is_db_query = name == "query" && is_db_mod;
                let is_db_call = (name == "query" || name == "exec") && is_db_mod;
                let params_idx = if name == "query" { 3 } else { 2 };
                if is_db_call && args.len() == params_idx + 1 {
                    if let Some(Expr::String(sql)) = args.get(1) {
                        let shape = self.peek_ast_shape(&args[params_idx]);
                        let fields = shape
                            .as_ref()
                            .and_then(|s| self.env.shapes.get(s))
                            .cloned()
                            .unwrap_or_default();
                        let known = shape.as_deref().map(|s| (s, fields.as_slice()));
                        if let Err(e) = sql_params::resolve(sql, known, self.env.shapes.iter()) {
                            eprintln!("note: {}", e);
                            return Err("E025".to_string());
                        }
                    }
                }
                if !self.env.functions.contains_key(name) {
                    eprintln!("note: unknown function '{}' (not defined or imported)", name);
                    return Err("E010".to_string());
                }

                // Rewrite DB helper SQL / column-list string args before lowering operands.
                let db_helper = is_db_mod
                    && ((name == "insert" && args.len() == 3) || (name == "get" && args.len() == 4));
                let mut effective_args = Vec::with_capacity(args.len());
                for (i, arg) in args.iter().enumerate() {
                    let final_arg = if db_helper && (i == 1 || (i == 2 && name == "get")) {
                        let fields_of = |e: &Expr| {
                            self.peek_ast_shape(e)
                                .and_then(|s| self.env.shapes.get(&s).cloned())
                                .unwrap_or_default()
                        };
                        match (name.as_str(), i, &args[1], &args[2]) {
                            ("insert", 1, Expr::String(table), rows) => {
                                Expr::String(insert_sql(table, &fields_of(rows)))
                            }
                            ("get", 1, Expr::String(table), Expr::String(out)) => {
                                let out_fields = self.env.shapes.get(out).cloned().unwrap_or_default();
                                Expr::String(get_sql(table, &out_fields, &fields_of(&args[3])))
                            }
                            ("get", 2, _, Expr::String(out)) => Expr::String(
                                self.env
                                    .shapes
                                    .get(out)
                                    .cloned()
                                    .unwrap_or_default()
                                    .join(","),
                            ),
                            _ => arg.clone(),
                        }
                    } else if is_db_call && i == 1 && args.len() == params_idx + 1 {
                        match arg {
                            Expr::String(sql) => {
                                let shape = self.peek_ast_shape(&args[params_idx]);
                                let fields = shape
                                    .as_ref()
                                    .and_then(|s| self.env.shapes.get(s))
                                    .cloned()
                                    .unwrap_or_default();
                                let known = shape.as_deref().map(|s| (s, fields.as_slice()));
                                match sql_params::resolve(sql, known, self.env.shapes.iter()) {
                                    Ok(Some(rewritten)) => Expr::String(rewritten),
                                    _ => arg.clone(),
                                }
                            }
                            _ => arg.clone(),
                        }
                    } else if is_db_query && i == 2 {
                        if let Expr::String(shape_name) = arg {
                            if let Some(fields) = self.env.shapes.get(shape_name) {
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
                    effective_args.push(final_arg);
                }

                // Lower arguments left-to-right, forking complex pure leading args when enabled.
                enum ArgEval {
                    Ready(LoweredVal),
                    Forked {
                        handle: LocalId,
                        ty: HirType,
                        own: Ownership,
                        is_null: bool,
                    },
                }
                let mut evals = Vec::with_capacity(effective_args.len());
                for (i, arg) in effective_args.iter().enumerate() {
                    if self.parallel_depth < self.env.max_parallel_depth
                        && i + 1 < effective_args.len()
                        && arg.is_pure()
                        && arg.complexity() > self.env.parallel_threshold
                    {
                        let (handle, ty, own, is_null) = self.lower_parallel_fork(arg)?;
                        evals.push(ArgEval::Forked {
                            handle,
                            ty,
                            own,
                            is_null,
                        });
                    } else {
                        evals.push(ArgEval::Ready(self.lower_expr(arg)?));
                    }
                }
                let mut lowered_args = Vec::with_capacity(evals.len());
                for ev in evals {
                    match ev {
                        ArgEval::Ready(v) => lowered_args.push(v),
                        ArgEval::Forked {
                            handle,
                            ty,
                            own,
                            is_null,
                        } => {
                            let id = self.emit_let(
                                ty.clone(),
                                HirRvalue::ParallelJoin {
                                    handle,
                                    result_is_f64: ty.is_f64(),
                                    unwind_drops: self.live_owned.clone(),
                                },
                            );
                            let v = LoweredVal {
                                id,
                                ty,
                                own,
                                is_null_sentinel: is_null,
                            };
                            self.push_live_owned_if_needed(&v);
                            lowered_args.push(v);
                        }
                    }
                }

                // Type-check lowered arguments against callee parameter types (E024).
                let resolved = self.env.resolve_func_name(name);
                if let Some(types) = self.env.lookup_param_types(name, &resolved) {
                    for (i, ((arg_val, arg_ast), want)) in lowered_args
                        .iter()
                        .zip(args.iter())
                        .zip(types.iter())
                        .enumerate()
                    {
                        let want_hir = HirType::from_param_type(want);
                        if arg_val.is_null_sentinel && want.returns_ptr() {
                            continue;
                        }
                        if matches!(want, ParamType::AnyShape) {
                            if !arg_val.ty.is_shape() {
                                eprintln!(
                                    "note: parameter {} of '{}' expects a shape instance; the argument is {}",
                                    i + 1,
                                    name,
                                    arg_val.ty.name()
                                );
                                return Err("E024".to_string());
                            }
                            continue;
                        }
                        if arg_val.ty != HirType::Never && !want_hir.accepts(&arg_val.ty) {
                            match (want, &arg_val.ty) {
                                (ParamType::Kind(want_k), HirType::Shape(shape)) => eprintln!(
                                    "note: parameter {} of '{}' is {}; the argument is a {} instance",
                                    i + 1,
                                    name,
                                    want_k.name(),
                                    shape
                                ),
                                (ParamType::Kind(want_k), _) => eprintln!(
                                    "note: parameter {} of '{}' is {}; the argument is {} ({})",
                                    i + 1,
                                    name,
                                    want_k.name(),
                                    arg_val.ty.name(),
                                    crate::compiler::ast::display::PrettyExpr::new(arg_ast, 0)
                                ),
                                (ParamType::Handle, _) => eprintln!(
                                    "note: parameter {} of '{}' is handle; the argument is {} ({})",
                                    i + 1,
                                    name,
                                    arg_val.ty.name(),
                                    crate::compiler::ast::display::PrettyExpr::new(arg_ast, 0)
                                ),
                                (ParamType::Shape(want_s), HirType::Shape(given_s)) => eprintln!(
                                    "note: parameter {} of '{}' is a {} instance; the argument is a {} instance",
                                    i + 1,
                                    name,
                                    want_s,
                                    given_s
                                ),
                                (ParamType::Shape(want_s), _) => eprintln!(
                                    "note: parameter {} of '{}' is a {} instance; the argument is {}",
                                    i + 1,
                                    name,
                                    want_s,
                                    arg_val.ty.name()
                                ),
                                (ParamType::AnyShape, _) => unreachable!(),
                            }
                            return Err("E024".to_string());
                        }
                    }
                }

                // Inline template expansion (`expand` parameters)
                if let Some((params, body)) = self.env.templates.get(&resolved).cloned() {
                    let saved_bindings_len = self.bindings.len();
                    let saved_expand = self.expand_map.clone();
                    for (param, val) in params.iter().zip(lowered_args.into_iter()) {
                        if param.expand {
                            self.expand_map.insert(param.name.clone(), self.bindings.len());
                        }
                        self.bindings.push(Binding {
                            id: val.id,
                            ty: val.ty,
                            own: val.own,
                            state: VariableState::Available,
                        });
                    }
                    let mut res = self.lower_expr(&body)?;
                    let drained: Vec<Binding> = self.bindings.drain(saved_bindings_len..).collect();
                    self.expand_map = saved_expand;
                    for b in drained {
                        if b.own == Ownership::Owned && b.state == VariableState::Available {
                            if let Some(kind) = b.ty.drop_kind(&self.env.shape_field_counts) {
                                if res.ty == HirType::Never {
                                    self.remove_live_owned(b.id);
                                } else {
                                    if res.own == Ownership::Borrowed && res.ty.is_refcounted() {
                                        res = self.coerce_to_owned(res);
                                    }
                                    self.remove_live_owned(b.id);
                                    self.emit_drop(b.id, kind);
                                }
                            }
                        }
                    }
                    return Ok(res);
                }

                // Determine return type and ownership
                let ret_param_ty = self
                    .env
                    .lookup_return_type(name, &resolved)
                    .cloned()
                    .unwrap_or(ParamType::Kind(FieldType::Int));
                let ret_ty = if is_db_query || (is_db_mod && name == "get" && args.len() == 4) {
                    if let Some(Expr::String(s)) = args.get(2) {
                        HirType::Shape(s.clone())
                    } else {
                        HirType::from_param_type(&ret_param_ty)
                    }
                } else {
                    HirType::from_param_type(&ret_param_ty)
                };

                let is_ffi = self.env.is_ffi(name);
                let param_decls = self.env.lookup_param_types(name, &resolved).map(|s| s.to_vec());

                if is_ffi {
                    let mut arg_ids = Vec::with_capacity(lowered_args.len());
                    for (i, val) in lowered_args.iter().enumerate() {
                        let coerced = if let Some(want) = param_decls.as_ref().and_then(|v| v.get(i)) {
                            self.coerce_for_param(val.clone(), want)
                        } else {
                            val.clone()
                        };
                        arg_ids.push(coerced.id);
                    }
                    let call_id = self.emit_let(
                        ret_ty.clone(),
                        HirRvalue::Call {
                            callee: resolved.clone(),
                            args: arg_ids,
                            is_ffi: true,
                            unwind_drops: Vec::new(),
                        },
                    );
                    for val in &lowered_args {
                        self.consume_or_drop_temp(val);
                    }
                    let returns_owned = self
                        .env
                        .fn_returns_owned
                        .get(name)
                        .or_else(|| self.env.fn_returns_owned.get(&resolved))
                        .copied()
                        .unwrap_or_else(|| ret_param_ty.returns_ptr());
                    let res = LoweredVal {
                        id: call_id,
                        ty: ret_ty,
                        own: if returns_owned {
                            Ownership::Owned
                        } else {
                            Ownership::Scalar
                        },
                        is_null_sentinel: false,
                    };
                    self.push_live_owned_if_needed(&res);
                    return Ok(res);
                }

                // User / llmlang function call
                let callee_returns_owned = self
                    .env
                    .fn_returns_owned
                    .get(&resolved)
                    .or_else(|| self.env.fn_returns_owned.get(name))
                    .copied()
                    .unwrap_or_else(|| ret_param_ty.returns_ptr());

                let mut arg_ids = Vec::with_capacity(lowered_args.len());
                let mut drop_after: Vec<LoweredVal> = Vec::new();
                let mut transferred_owned_shape_arg = false;

                for (i, val) in lowered_args.into_iter().enumerate() {
                    let want = param_decls.as_ref().and_then(|v| v.get(i));
                    if let Some(want_ty) = want {
                        if want_ty.callee_drops() {
                            let owned = self.coerce_to_owned(val);
                            if owned.own == Ownership::Owned {
                                self.remove_live_owned(owned.id);
                            }
                            arg_ids.push(owned.id);
                            continue;
                        }
                        if matches!(want_ty, ParamType::Shape(_) | ParamType::AnyShape) {
                            // If the callee forwards a borrowed Shape param (`!callee_returns_owned`)
                            // and the caller passed a temporary Owned Shape matching `ret_ty`,
                            // transfer that temporary ownership directly into the return value.
                            if val.own == Ownership::Owned
                                && !callee_returns_owned
                                && !transferred_owned_shape_arg
                                && val.ty == ret_ty
                            {
                                self.remove_live_owned(val.id);
                                transferred_owned_shape_arg = true;
                            } else if val.own == Ownership::Owned {
                                drop_after.push(val.clone());
                            }
                            arg_ids.push(val.id);
                            continue;
                        }
                        let coerced = self.coerce_for_param(val.clone(), want_ty);
                        if val.own == Ownership::Owned {
                            drop_after.push(val);
                        }
                        arg_ids.push(coerced.id);
                    } else {
                        if val.own == Ownership::Owned {
                            drop_after.push(val.clone());
                        }
                        arg_ids.push(val.id);
                    }
                }

                let unwind_drops = self.live_owned.clone();
                let call_id = self.emit_let(
                    ret_ty.clone(),
                    HirRvalue::Call {
                        callee: resolved,
                        args: arg_ids,
                        is_ffi: false,
                        unwind_drops,
                    },
                );
                for val in &drop_after {
                    self.consume_or_drop_temp(val);
                }
                let res_own = if ret_ty.is_refcounted() || callee_returns_owned || transferred_owned_shape_arg {
                    Ownership::Owned
                } else if ret_ty.is_shape() {
                    Ownership::Borrowed
                } else {
                    Ownership::Scalar
                };
                let res = LoweredVal {
                    id: call_id,
                    ty: ret_ty,
                    own: res_own,
                    is_null_sentinel: false,
                };
                self.push_live_owned_if_needed(&res);
                Ok(res)
            }
            Expr::Len(e) => {
                let s = self.lower_expr(e)?;
                let res_id = if s.ty.is_shape() {
                    self.emit_let(HirType::Int, HirRvalue::SoaLen { inst: s.id })
                } else {
                    self.emit_let(
                        HirType::Int,
                        HirRvalue::RuntimeCall {
                            op: RuntimeOp::StrLen,
                            args: vec![s.id],
                        },
                    )
                };
                self.consume_or_drop_temp(&s);
                Ok(LoweredVal {
                    id: res_id,
                    ty: HirType::Int,
                    own: Ownership::Scalar,
                    is_null_sentinel: false,
                })
            }
            Expr::Cat(l, r) => {
                let lv = self.lower_expr(l)?;
                self.expect_not(&lv, &NUMERIC, "sc (string concatenation)", l)?;
                let rv = self.lower_expr(r)?;
                self.expect_not(&rv, &NUMERIC, "sc (string concatenation)", r)?;
                self.emit_runtime_owned(RuntimeOp::StrCat, vec![lv, rv], HirType::Str)
            }
            Expr::Sub(s, b, l) => {
                let sv = self.lower_expr(s)?;
                self.expect_not(&sv, &NUMERIC, "ss/sp (substring)", s)?;
                let bv = self.lower_expr(b)?;
                let lv = self.lower_expr(l)?;
                self.emit_runtime_owned(RuntimeOp::StrSub, vec![sv, bv, lv], HirType::Str)
            }
            Expr::Split(s, d, i) => {
                let sv = self.lower_expr(s)?;
                self.expect_not(&sv, &NUMERIC, "ss/sp (substring)", s)?;
                let dv = self.lower_expr(d)?;
                let iv = self.lower_expr(i)?;
                self.emit_runtime_owned(RuntimeOp::StrSplit, vec![sv, dv, iv], HirType::Str)
            }
            Expr::Loc(s, p) => {
                let sv = self.lower_expr(s)?;
                self.expect_not(&sv, &NUMERIC, "a string search", s)?;
                let pv = self.lower_expr(p)?;
                self.expect_not(&pv, &NUMERIC, "a string search", p)?;
                self.emit_runtime_scalar(RuntimeOp::StrLoc, vec![sv, pv], HirType::Int)
            }
            Expr::Reg(s, r) => {
                let sv = self.lower_expr(s)?;
                self.expect_not(&sv, &NUMERIC, "a string search", s)?;
                let rv = self.lower_expr(r)?;
                self.expect_not(&rv, &NUMERIC, "a string search", r)?;
                self.emit_runtime_scalar(RuntimeOp::StrReg, vec![sv, rv], HirType::Bool)
            }
            Expr::Read(h) => {
                let hv = self.lower_expr(h)?;
                if hv.is_null_sentinel {
                    eprintln!("note: ( expects handle, got null 0 (use I io stdin)");
                    return Err("E024".to_string());
                }
                if hv.ty != HirType::Never && !HirType::Handle.accepts(&hv.ty) {
                    eprintln!(
                        "note: ( expects handle, got {} ({})",
                        hv.ty.name(),
                        crate::compiler::ast::display::PrettyExpr::new(h, 0)
                    );
                    return Err("E024".to_string());
                }
                self.emit_runtime_owned(RuntimeOp::IoRead, vec![hv], HirType::DynRef)
            }
            Expr::Write(h, s) => {
                let hv = self.lower_expr(h)?;
                if hv.is_null_sentinel {
                    eprintln!("note: ) expects handle, got null 0 (use I io stdout / stderr)");
                    return Err("E024".to_string());
                }
                if hv.ty != HirType::Never && !HirType::Handle.accepts(&hv.ty) {
                    eprintln!(
                        "note: ) expects handle, got {} ({})",
                        hv.ty.name(),
                        crate::compiler::ast::display::PrettyExpr::new(h, 0)
                    );
                    return Err("E024".to_string());
                }
                let sv = self.lower_expr(s)?;
                if sv.ty != HirType::Never && !HirType::Str.accepts(&sv.ty) {
                    eprintln!(
                        "note: ) expects str data, got {} ({})",
                        sv.ty.name(),
                        crate::compiler::ast::display::PrettyExpr::new(s, 0)
                    );
                    return Err("E024".to_string());
                }
                self.emit_runtime_scalar(RuntimeOp::IoWrite, vec![hv, sv], HirType::Int)
            }
            Expr::Str(e) => {
                let v = self.lower_expr(e)?;
                self.expect_not(&v, &TEXTUAL, "str (number to text)", e)?;
                let op = if v.ty.is_f64() {
                    RuntimeOp::FloatToStr
                } else {
                    RuntimeOp::IntToStr
                };
                self.emit_runtime_owned(op, vec![v], HirType::Str)
            }
            Expr::MoneyOp(op, left, right) => {
                let lv = self.lower_expr(left)?;
                let rv = self.lower_expr(right)?;
                self.expect_not(&lv, &NOT_MONEY, "money arithmetic", left)?;
                self.expect_not(&rv, &NOT_MONEY, "money arithmetic", right)?;
                let res_id = match op {
                    Token::Add | Token::Sub | Token::Mul | Token::Div => self.emit_let(
                        HirType::Money,
                        HirRvalue::MoneyOp {
                            op: op.clone(),
                            lhs: lv.id,
                            rhs: rv.id,
                        },
                    ),
                    _ => return Err("E008".to_string()),
                };
                self.consume_or_drop_temp(&lv);
                self.consume_or_drop_temp(&rv);
                Ok(LoweredVal {
                    id: res_id,
                    ty: HirType::Money,
                    own: Ownership::Scalar,
                    is_null_sentinel: false,
                })
            }
            Expr::MoneyStr(e) => {
                let v = self.lower_expr(e)?;
                self.expect_not(&v, &NOT_MONEY, "% str (money to text)", e)?;
                self.emit_runtime_owned(RuntimeOp::MoneyToStr, vec![v], HirType::Str)
            }
            Expr::TimeNow => self.emit_runtime_scalar(RuntimeOp::TimeNow, vec![], HirType::Int),
            Expr::TimeNano => self.emit_runtime_scalar(RuntimeOp::TimeNano, vec![], HirType::Int),
            Expr::TimeZone => self.emit_runtime_owned(RuntimeOp::TimeZone, vec![], HirType::Str),
            Expr::TimeGet(t, i) => {
                let tv = self.lower_expr(t)?;
                let iv = self.lower_expr(i)?;
                self.emit_runtime_scalar(RuntimeOp::TimeGet, vec![tv, iv], HirType::Int)
            }
            Expr::TimeSet(y, m, d, h, mn, s) => {
                let vals = vec![
                    self.lower_expr(y)?,
                    self.lower_expr(m)?,
                    self.lower_expr(d)?,
                    self.lower_expr(h)?,
                    self.lower_expr(mn)?,
                    self.lower_expr(s)?,
                ];
                self.emit_runtime_scalar(RuntimeOp::TimeSet, vals, HirType::Int)
            }
            Expr::TimeOp(op, left, right) => {
                let lv = self.lower_expr(left)?;
                let rv = self.lower_expr(right)?;
                let res_id = match op {
                    Token::Add | Token::Sub => self.emit_let(
                        HirType::Int,
                        HirRvalue::TimeOp {
                            op: op.clone(),
                            lhs: lv.id,
                            rhs: rv.id,
                        },
                    ),
                    _ => return Err("E008".to_string()),
                };
                self.consume_or_drop_temp(&lv);
                self.consume_or_drop_temp(&rv);
                Ok(LoweredVal {
                    id: res_id,
                    ty: HirType::Int,
                    own: Ownership::Scalar,
                    is_null_sentinel: false,
                })
            }
            Expr::Env(k) => {
                let kv = self.lower_expr(k)?;
                self.emit_runtime_owned(RuntimeOp::EnvGet, vec![kv], HirType::Str)
            }
            Expr::HttpClient(method, url, body) => {
                let vals = vec![
                    self.lower_expr(method)?,
                    self.lower_expr(url)?,
                    self.lower_expr(body)?,
                ];
                self.emit_runtime_owned(RuntimeOp::HttpClient, vals, HirType::Str)
            }
            Expr::HttpServer(op, arg) => {
                let ov = self.lower_expr(op)?;
                let av = self.lower_expr(arg)?;
                match &**op {
                    Expr::Integer(0) | Expr::Integer(3) => {
                        self.emit_runtime_owned(RuntimeOp::HttpServer, vec![ov, av], HirType::Handle)
                    }
                    Expr::Integer(1) | Expr::Integer(2) => {
                        self.emit_runtime_owned(RuntimeOp::HttpServer, vec![ov, av], HirType::Str)
                    }
                    _ => self.emit_runtime_scalar(RuntimeOp::HttpServer, vec![ov, av], HirType::Int),
                }
            }
            Expr::HttpHeader(req, name) => {
                let rv = self.lower_expr(req)?;
                let nv = self.lower_expr(name)?;
                self.emit_runtime_owned(RuntimeOp::HttpHeader, vec![rv, nv], HirType::Str)
            }
            Expr::FileOpen(path, mode) => {
                let pv = self.lower_expr(path)?;
                let mv = self.lower_expr(mode)?;
                self.emit_runtime_owned(RuntimeOp::FileOpen, vec![pv, mv], HirType::Handle)
            }
            Expr::OtelEmit(t, a1, a2, a3) => {
                let vals = vec![
                    self.lower_expr(t)?,
                    self.lower_expr(a1)?,
                    self.lower_expr(a2)?,
                    self.lower_expr(a3)?,
                ];
                self.emit_runtime_scalar(RuntimeOp::OtelEmit, vals, HirType::Int)
            }
            Expr::Panic(e) => {
                let msg = self.lower_expr(e)?;
                if msg.ty != HirType::Never && !HirType::Str.accepts(&msg.ty) {
                    eprintln!(
                        "note: ! expects str message, got {} ({})",
                        msg.ty.name(),
                        crate::compiler::ast::display::PrettyExpr::new(e, 0)
                    );
                    return Err("E024".to_string());
                }
                let unwind_drops = self.live_owned.clone();
                let id = self.emit_let(
                    HirType::Never,
                    HirRvalue::Panic {
                        msg: msg.id,
                        unwind_drops,
                    },
                );
                Ok(LoweredVal {
                    id,
                    ty: HirType::Never,
                    own: Ownership::Scalar,
                    is_null_sentinel: false,
                })
            }
            Expr::Trap(try_expr, fallback_expr) => {
                let (captures, meta) = self.prepare_captures();
                let (mut try_num_locals, mut try_block, try_val) =
                    self.lower_sub_fn(try_expr, &captures, &meta, self.parallel_depth)?;
                let (mut fallback_num_locals, mut fallback_block, fallback_val) =
                    self.lower_sub_fn(fallback_expr, &captures, &meta, self.parallel_depth)?;

                let (res_ty, res_own, res_null) = unify_sub_fn_blocks(
                    &try_val,
                    &mut try_block,
                    &mut try_num_locals,
                    &fallback_val,
                    &mut fallback_block,
                    &mut fallback_num_locals,
                );

                let unwind_drops = self.live_owned.clone();
                let id = self.emit_let(
                    res_ty.clone(),
                    HirRvalue::Trap {
                        captures,
                        try_num_locals,
                        try_block,
                        fallback_num_locals,
                        fallback_block,
                        result_is_f64: res_ty.is_f64(),
                        unwind_drops,
                    },
                );
                let res = LoweredVal {
                    id,
                    ty: res_ty,
                    own: res_own,
                    is_null_sentinel: res_null,
                };
                self.push_live_owned_if_needed(&res);
                Ok(res)
            }
            Expr::Metadata(tag, val, t) => {
                let tv = self.lower_expr(tag)?;
                self.consume_or_drop_temp(&tv);
                let vv = self.lower_expr(val)?;
                self.consume_or_drop_temp(&vv);
                self.lower_expr(t)
            }
            Expr::Shape(..) | Expr::Import(..) => {
                let id = self.emit_let(HirType::Int, HirRvalue::IntConst(0));
                Ok(LoweredVal {
                    id,
                    ty: HirType::Int,
                    own: Ownership::Scalar,
                    is_null_sentinel: false,
                })
            }
            Expr::Define(_, _, body, _, _) => self.lower_expr(body),
        }
    }

    fn emit_runtime_owned(
        &mut self,
        op: RuntimeOp,
        args: Vec<LoweredVal>,
        ret_ty: HirType,
    ) -> Result<LoweredVal, String> {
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
        };
        self.push_live_owned_if_needed(&res);
        Ok(res)
    }

    fn emit_runtime_scalar(
        &mut self,
        op: RuntimeOp,
        args: Vec<LoweredVal>,
        ret_ty: HirType,
    ) -> Result<LoweredVal, String> {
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
        })
    }

    fn unify_if_branches(
        &mut self,
        then_val: LoweredVal,
        then_stmts: &mut Vec<HirStmt>,
        then_live: &mut Vec<UnwindDrop>,
        else_val: LoweredVal,
        else_stmts: &mut Vec<HirStmt>,
        else_live: &mut Vec<UnwindDrop>,
    ) -> (HirBlock, HirBlock, HirType, Ownership, bool, Vec<UnwindDrop>) {
        if then_val.ty == HirType::Never && else_val.ty == HirType::Never {
            return (
                HirBlock {
                    stmts: std::mem::take(then_stmts),
                    result: then_val.id,
                    result_ty: HirType::Never,
                },
                HirBlock {
                    stmts: std::mem::take(else_stmts),
                    result: else_val.id,
                    result_ty: HirType::Never,
                },
                HirType::Never,
                Ownership::Scalar,
                false,
                std::mem::take(then_live),
            );
        }
        if then_val.ty == HirType::Never {
            if else_val.own == Ownership::Owned {
                remove_from(else_live, else_val.id);
            }
            return (
                HirBlock {
                    stmts: std::mem::take(then_stmts),
                    result: then_val.id,
                    result_ty: HirType::Never,
                },
                HirBlock {
                    stmts: std::mem::take(else_stmts),
                    result: else_val.id,
                    result_ty: else_val.ty.clone(),
                },
                else_val.ty,
                else_val.own,
                else_val.is_null_sentinel,
                std::mem::take(else_live),
            );
        }
        if else_val.ty == HirType::Never {
            if then_val.own == Ownership::Owned {
                remove_from(then_live, then_val.id);
            }
            return (
                HirBlock {
                    stmts: std::mem::take(then_stmts),
                    result: then_val.id,
                    result_ty: then_val.ty.clone(),
                },
                HirBlock {
                    stmts: std::mem::take(else_stmts),
                    result: else_val.id,
                    result_ty: HirType::Never,
                },
                then_val.ty,
                then_val.own,
                then_val.is_null_sentinel,
                std::mem::take(then_live),
            );
        }

        let (res_ty, res_null, then_is_null_for_ptr, else_is_null_for_ptr) =
            merge_types(&then_val, &else_val);

        let mut t_res = then_val.id;
        let mut e_res = else_val.id;

        if res_ty.is_f64() {
            if !then_val.ty.is_f64() {
                t_res = self.alloc_local();
                then_stmts.push(HirStmt::Let {
                    id: t_res,
                    ty: HirType::F64,
                    rvalue: HirRvalue::IntToFloat(then_val.id),
                });
            }
            if !else_val.ty.is_f64() {
                e_res = self.alloc_local();
                else_stmts.push(HirStmt::Let {
                    id: e_res,
                    ty: HirType::F64,
                    rvalue: HirRvalue::IntToFloat(else_val.id),
                });
            }
        }

        let t_eff_own = if then_is_null_for_ptr {
            Ownership::Static
        } else {
            then_val.own
        };
        let e_eff_own = if else_is_null_for_ptr {
            Ownership::Static
        } else {
            else_val.own
        };

        let res_own = if res_ty.is_refcounted() {
            if t_eff_own == Ownership::Owned || e_eff_own == Ownership::Owned {
                if t_eff_own == Ownership::Borrowed {
                    let dup = self.alloc_local();
                    then_stmts.push(HirStmt::Let {
                        id: dup,
                        ty: res_ty.clone(),
                        rvalue: HirRvalue::Dup(t_res),
                    });
                    t_res = dup;
                } else if then_val.own == Ownership::Owned {
                    remove_from(then_live, then_val.id);
                }
                if e_eff_own == Ownership::Borrowed {
                    let dup = self.alloc_local();
                    else_stmts.push(HirStmt::Let {
                        id: dup,
                        ty: res_ty.clone(),
                        rvalue: HirRvalue::Dup(e_res),
                    });
                    e_res = dup;
                } else if else_val.own == Ownership::Owned {
                    remove_from(else_live, else_val.id);
                }
                Ownership::Owned
            } else if t_eff_own == Ownership::Borrowed || e_eff_own == Ownership::Borrowed {
                Ownership::Borrowed
            } else {
                Ownership::Static
            }
        } else if res_ty.is_shape() {
            if then_val.own == Ownership::Owned {
                remove_from(then_live, then_val.id);
            }
            if else_val.own == Ownership::Owned {
                remove_from(else_live, else_val.id);
            }
            if t_eff_own == Ownership::Owned || e_eff_own == Ownership::Owned {
                Ownership::Owned
            } else {
                Ownership::Borrowed
            }
        } else {
            Ownership::Scalar
        };

        (
            HirBlock {
                stmts: std::mem::take(then_stmts),
                result: t_res,
                result_ty: res_ty.clone(),
            },
            HirBlock {
                stmts: std::mem::take(else_stmts),
                result: e_res,
                result_ty: res_ty.clone(),
            },
            res_ty,
            res_own,
            res_null,
            std::mem::take(then_live),
        )
    }
}

fn unify_sub_fn_blocks(
    try_val: &LoweredVal,
    try_block: &mut HirBlock,
    try_num_locals: &mut u32,
    fb_val: &LoweredVal,
    fb_block: &mut HirBlock,
    fb_num_locals: &mut u32,
) -> (HirType, Ownership, bool) {
    if try_val.ty == HirType::Never && fb_val.ty == HirType::Never {
        return (HirType::Never, Ownership::Scalar, false);
    }
    if try_val.ty == HirType::Never {
        return (fb_val.ty.clone(), fb_val.own, fb_val.is_null_sentinel);
    }
    if fb_val.ty == HirType::Never {
        return (try_val.ty.clone(), try_val.own, try_val.is_null_sentinel);
    }

    let (res_ty, res_null, try_is_null, fb_is_null) = merge_types(try_val, fb_val);

    if res_ty.is_f64() {
        if !try_val.ty.is_f64() {
            let new_id = LocalId(*try_num_locals);
            *try_num_locals += 1;
            try_block.stmts.push(HirStmt::Let {
                id: new_id,
                ty: HirType::F64,
                rvalue: HirRvalue::IntToFloat(try_block.result),
            });
            try_block.result = new_id;
            try_block.result_ty = HirType::F64;
        }
        if !fb_val.ty.is_f64() {
            let new_id = LocalId(*fb_num_locals);
            *fb_num_locals += 1;
            fb_block.stmts.push(HirStmt::Let {
                id: new_id,
                ty: HirType::F64,
                rvalue: HirRvalue::IntToFloat(fb_block.result),
            });
            fb_block.result = new_id;
            fb_block.result_ty = HirType::F64;
        }
    }

    let t_own = if try_is_null {
        Ownership::Static
    } else {
        try_val.own
    };
    let f_own = if fb_is_null {
        Ownership::Static
    } else {
        fb_val.own
    };

    let res_own = if res_ty.is_refcounted() {
        if t_own == Ownership::Owned || f_own == Ownership::Owned {
            if t_own == Ownership::Borrowed {
                let new_id = LocalId(*try_num_locals);
                *try_num_locals += 1;
                try_block.stmts.push(HirStmt::Let {
                    id: new_id,
                    ty: res_ty.clone(),
                    rvalue: HirRvalue::Dup(try_block.result),
                });
                try_block.result = new_id;
            }
            if f_own == Ownership::Borrowed {
                let new_id = LocalId(*fb_num_locals);
                *fb_num_locals += 1;
                fb_block.stmts.push(HirStmt::Let {
                    id: new_id,
                    ty: res_ty.clone(),
                    rvalue: HirRvalue::Dup(fb_block.result),
                });
                fb_block.result = new_id;
            }
            Ownership::Owned
        } else if t_own == Ownership::Borrowed || f_own == Ownership::Borrowed {
            Ownership::Borrowed
        } else {
            Ownership::Static
        }
    } else if res_ty.is_shape() {
        if t_own == Ownership::Owned || f_own == Ownership::Owned {
            Ownership::Owned
        } else {
            Ownership::Borrowed
        }
    } else {
        Ownership::Scalar
    };

    (res_ty, res_own, res_null)
}

fn merge_types(a: &LoweredVal, b: &LoweredVal) -> (HirType, bool, bool, bool) {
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
        _ => (a.ty.clone(), a.is_null_sentinel, a.is_null_sentinel, false),
    }
}

fn remove_from(list: &mut Vec<UnwindDrop>, local: LocalId) {
    if let Some(pos) = list.iter().rposition(|d| d.local == local) {
        list.remove(pos);
    }
}

pub fn typed_fields_csv(
    shapes: &HashMap<String, Vec<String>>,
    shape_types: &HashMap<String, Vec<FieldType>>,
    shape: &str,
) -> Option<String> {
    let fields = shapes.get(shape)?;
    let types = shape_types.get(shape)?;
    Some(
        fields
            .iter()
            .enumerate()
            .map(|(i, f)| format!("{}:{}", f, types[i].name()))
            .collect::<Vec<_>>()
            .join(","),
    )
}

pub fn translate_to_opencl(params: &[Param], body: &Expr) -> Option<String> {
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
                Ok(format!("({{ long {} = {}; {}; }})", local_name, val, body_str))
            }
            Expr::If(cond, true_branch, false_branch) => {
                let c = translate_expr(cond, stack_names)?;
                let t = translate_expr(true_branch, stack_names)?;
                let f = translate_expr(false_branch, stack_names)?;
                Ok(format!("(({}) ? ({}) : ({}))", c, t, f))
            }
            _ => Err(format!(
                "Unsupported expression in OpenCL translator: {:?}",
                expr
            )),
        }
    }

    let expr_str = translate_expr(body, &mut stack_names).ok()?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::lexer::Lexer;
    use crate::compiler::parser::Parser;

    fn lower_src(src: &str) -> HirModule {
        let mut parser = Parser::new(Lexer::new(src), "unit.llm".to_string()).unwrap();
        let exprs = parser.parse_module().unwrap();
        lower_module(&exprs, &LowerOptions::default()).unwrap()
    }

    #[test]
    fn explicit_dup_and_drop_for_borrowed_arg_to_owned_param() {
        let m = lower_src(
            ": take_str:int s:str\n    sl $ s\n\
             : caller:int\n    L s sc \"a\" \"b\"\n    @1 take_str $ s\n",
        );
        let stmts = &m.functions[1].body.stmts;
        assert!(stmts.iter().any(|st| matches!(st, HirStmt::Let { rvalue: HirRvalue::Dup(_), .. })));
        assert!(stmts.iter().any(|st| matches!(st, HirStmt::Drop { kind: DropKind::RtValue, .. })));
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
                    rvalue: HirRvalue::Call { callee, unwind_drops, .. },
                    ..
                } if callee.ends_with("may_fail") => Some(unwind_drops),
                _ => None,
            })
            .collect();
        assert_eq!(unwinds.len(), 1);
        assert_eq!(unwinds[0].len(), 1);
    }
}
