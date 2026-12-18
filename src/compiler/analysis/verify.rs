use std::collections::HashMap;
use crate::compiler::ast::{infer_shape_from_stack as infer_shape, Expr, FieldType, Param, ParamType};
use crate::compiler::analysis::VariableState;
use crate::compiler::lexer::Token;

pub struct VerificationContext {
    pub shapes: HashMap<String, Vec<String>>,
    pub functions: HashMap<String, usize>, // name -> arity
    pub stack: Vec<VariableState>,
    pub stack_shapes: Vec<Option<String>>,
    pub expand_map: HashMap<String, usize>,
    pub fn_shapes: HashMap<String, String>,
    /// Declared field types per shape (None for untyped fields).
    pub shape_types: HashMap<String, Vec<Option<FieldType>>>,
    /// Known type of each bound value (parallel to `stack`).
    pub stack_types: Vec<Option<ParamType>>,
    /// `insert` / `get` when imported from db (SPEC-db-helpers.md).
    pub db_helpers: std::collections::HashSet<String>,
    /// Declared parameter types of user and imported functions (None for
    /// an untyped parameter); call sites are checked against them.
    pub param_types: HashMap<String, Vec<Option<ParamType>>>,
    /// Declared or inferred return types of user and imported functions.
    pub fn_returns: HashMap<String, ParamType>,
}

impl VerificationContext {
    /// A function body's starting context: its parameters bound with their
    /// declared shapes and types.
    pub fn seed_params(&mut self, params: &[Param]) {
        self.stack = vec![VariableState::Available; params.len()];
        self.stack_shapes = params.iter().map(|p| p.shape().map(str::to_string)).collect();
        self.stack_types = params.iter().map(|p| p.ty.clone()).collect();
        self.expand_map = params.iter().enumerate().filter(|(_, p)| p.expand).map(|(i, p)| (p.name.clone(), i)).collect();
    }
}

/// E006 for a parameter or return type naming a shape that does not exist.
pub fn check_param_shapes(
    fn_name: &str,
    params: &[Param],
    ret_ty: Option<&ParamType>,
    shapes: &HashMap<String, Vec<String>>,
) -> Result<(), String> {
    for p in params {
        if let Some(shape) = p.shape() {
            if !shapes.contains_key(shape) {
                eprintln!("note: parameter '{}:{}' of '{}': no shape named '{}'", p.name, shape, fn_name, shape);
                return Err("E006".to_string());
            }
        }
    }
    if let Some(ParamType::Shape(shape)) = ret_ty {
        if !shapes.contains_key(shape) {
            eprintln!("note: return type '{}:{}': no shape named '{}'", fn_name, shape, shape);
            return Err("E006".to_string());
        }
    }
    Ok(())
}

/// E024 when a function's body produces a known type/shape incompatible with
/// its declared return type (`: fn:ret_type`).
pub fn check_return_type(
    fn_name: &str,
    ret_ty: Option<&ParamType>,
    body: &Expr,
    ctx: &VerificationContext,
) -> Result<(), String> {
    let Some(want) = ret_ty else { return Ok(()) };
    if crate::compiler::analysis::expr_diverges(body) {
        return Ok(());
    }
    // Returning literal `0` as the null/absent sentinel is legal for pointer
    // return types (Shape, Handle, Str, Bytes).
    if crate::compiler::analysis::is_null_sentinel(body) && want.returns_ptr() {
        return Ok(());
    }
    if let Some(given) = infer_type(body, ctx) {
        if !want.accepts(&given) {
            eprintln!(
                "note: function '{}' declares return type {}; its body produces {}",
                fn_name,
                want.name(),
                given.name()
            );
            return Err("E024".to_string());
        }
    }
    Ok(())
}

/// E024 when an argument's known kind, handle, or shape does not match the
/// declared type of the parameter it is passed to.
fn check_call_args(name: &str, args: &[Expr], ctx: &VerificationContext) -> Result<(), String> {
    let Some(types) = ctx.param_types.get(name) else { return Ok(()) };
    for (i, (arg, ty)) in args.iter().zip(types.iter()).enumerate() {
        let Some(want) = ty else { continue };
        match want {
            ParamType::Kind(want_k) => {
                if let Some(given) = infer_type(arg, ctx) {
                    if !want.accepts(&given) {
                        match given {
                            ParamType::Shape(shape) => eprintln!(
                                "note: parameter {} of '{}' is {}; the argument is a {} instance",
                                i + 1, name, want_k.name(), shape
                            ),
                            other => eprintln!(
                                "note: parameter {} of '{}' is {}; the argument is {} ({})",
                                i + 1, name, want_k.name(), other.name(),
                                crate::compiler::ast::display::PrettyExpr::new(arg, 0)
                            ),
                        }
                        return Err("E024".to_string());
                    }
                }
            }
            ParamType::Handle => {
                if let Some(given) = infer_type(arg, ctx) {
                    if !want.accepts(&given) {
                        eprintln!(
                            "note: parameter {} of '{}' is handle; the argument is {} ({})",
                            i + 1, name, given.name(),
                            crate::compiler::ast::display::PrettyExpr::new(arg, 0)
                        );
                        return Err("E024".to_string());
                    }
                }
            }
            ParamType::Shape(want_s) => {
                if let Some(given) = infer_shape(arg, &ctx.stack_shapes, &ctx.fn_shapes) {
                    if &given != want_s {
                        eprintln!(
                            "note: parameter {} of '{}' is a {} instance; the argument is a {} instance",
                            i + 1, name, want_s, given
                        );
                        return Err("E024".to_string());
                    }
                } else if let Some(given) = infer_type(arg, ctx) {
                    eprintln!(
                        "note: parameter {} of '{}' is a {} instance; the argument is {}",
                        i + 1, name, want_s, given.name()
                    );
                    return Err("E024".to_string());
                }
            }
        }
    }
    Ok(())
}

/// The declared type of `field` on the shape of `instance`, when both are known.
fn field_type(instance: &Expr, field: &str, ctx: &VerificationContext) -> Option<FieldType> {
    let shape = infer_shape(instance, &ctx.stack_shapes, &ctx.fn_shapes)?;
    let fields = ctx.shapes.get(&shape)?;
    let pos = fields.iter().position(|f| f == field)?;
    ctx.shape_types.get(&shape)?.get(pos).copied().flatten()
}

/// What type (`FieldType`, `Handle`, or `Shape`) an expression produces when
/// known from literals, operators, typed fields, parameters, and function returns.
fn infer_type(expr: &Expr, ctx: &VerificationContext) -> Option<ParamType> {
    let mut stack = ctx.stack_types.clone();
    crate::compiler::analysis::infer_expr_type(
        expr,
        &mut stack,
        &ctx.shapes,
        &ctx.shape_types,
        &ctx.fn_returns,
    )
}

/// What scalar/text kind an expression produces, when known.
fn infer_kind(expr: &Expr, ctx: &VerificationContext) -> Option<FieldType> {
    match infer_type(expr, ctx) {
        Some(ParamType::Kind(k)) => Some(k),
        _ => None,
    }
}

/// E024 when `expr` is known to be of a kind in `bad`.
fn expect_not(expr: &Expr, bad: &[FieldType], what: &str, ctx: &VerificationContext) -> Result<(), String> {
    if let Some(k) = infer_kind(expr, ctx) {
        if bad.contains(&k) {
            eprintln!("note: {} given a {} value ({})", what, k.name(), crate::compiler::ast::display::PrettyExpr::new(expr, 0));
            return Err("E024".to_string());
        }
    }
    Ok(())
}

const NUMERIC: [FieldType; 4] = [FieldType::Int, FieldType::Money, FieldType::F64, FieldType::Bool];
const TEXTUAL: [FieldType; 2] = [FieldType::Str, FieldType::Bytes];
const NOT_MONEY: [FieldType; 3] = [FieldType::Str, FieldType::Bytes, FieldType::F64];


use crate::compiler::error::CompileError;

pub fn verify_module(exprs: &[Expr], filename: &str) -> Result<(), CompileError> {
    verify_module_with(exprs, filename, &HashMap::new(), &HashMap::new())
}

/// `imported_params`: declared parameter types of imported functions, from
/// their modules' `.llmi` signatures.
/// `imported_returns`: declared or inferred return types of imported functions.
pub fn verify_module_with(
    exprs: &[Expr],
    filename: &str,
    imported_params: &HashMap<String, Vec<Option<ParamType>>>,
    imported_returns: &HashMap<String, ParamType>,
) -> Result<(), CompileError> {
    let fn_returns = crate::compiler::analysis::function_result_types(exprs, imported_returns);
    let fn_shapes: HashMap<String, String> = fn_returns
        .iter()
        .filter_map(|(k, v)| match v {
            ParamType::Shape(s) => Some((k.clone(), s.clone())),
            _ => None,
        })
        .collect();
    let mut param_types = imported_params.clone();
    let mut shapes = HashMap::new();
    let mut shape_types = HashMap::new();
    let mut functions = HashMap::new();
    let mut db_helpers = std::collections::HashSet::new();

    // First pass: register shapes, functions, and imports
    for expr in exprs {
        let actual = match expr {
            Expr::Metadata(_, _, t) => &**t,
            _ => expr,
        };
        match actual {
            Expr::Shape(name, fields, _, types) => {
                shapes.insert(name.clone(), fields.clone());
                shape_types.insert(name.clone(), types.clone());
            }
            Expr::Import(module, symbol, arity) => {
                functions.insert(symbol.clone(), *arity);
                if module == "db" && (symbol == "insert" || symbol == "get") {
                    db_helpers.insert(symbol.clone());
                }
            }
            Expr::Define(name, params, _, _, _) => {
                functions.insert(name.clone(), params.len());
                if params.iter().any(|p| p.ty.is_some()) {
                    param_types.insert(name.clone(), params.iter().map(|p| p.ty.clone()).collect());
                }
            }
            _ => {}
        }
    }

    // Second pass: verify all function bodies and warn (W002) on untyped parameters
    for expr in exprs {
        let actual = match expr {
            Expr::Metadata(_, _, t) => &**t,
            _ => expr,
        };
        if let Expr::Define(name, params, body, _, ret_ty) = actual {
            check_param_shapes(name, params, ret_ty.as_ref(), &shapes)
                .map_err(|err_code| CompileError::new(&err_code, filename, 1))?;
            if !name.ends_with("__guarded") && !name.starts_with("_rt_dispatch_") {
                for p in params {
                    if p.ty.is_none() && !p.expand {
                        eprintln!(
                            "W002 ({}): parameter '{}' of '{}' is untyped; declare a type (e.g. {}:int, {}:str, {}:handle, or {}:<Shape>)",
                            filename, p.name, name, p.name, p.name, p.name, p.name
                        );
                    }
                }
            }
            let mut context = VerificationContext {
                shapes: shapes.clone(),
                functions: functions.clone(),
                stack: Vec::new(),
                stack_shapes: Vec::new(),
                expand_map: HashMap::new(),
                fn_shapes: fn_shapes.clone(),
                shape_types: shape_types.clone(),
                stack_types: Vec::new(),
                db_helpers: db_helpers.clone(),
                param_types: param_types.clone(),
                fn_returns: fn_returns.clone(),
            };
            context.seed_params(params);

            verify_expr(body, &mut context).map_err(|err_code| {
                CompileError::new(&err_code, filename, 1)
            })?;
            check_return_type(name, ret_ty.as_ref(), body, &context).map_err(|err_code| {
                CompileError::new(&err_code, filename, 1)
            })?;
        }
    }

    Ok(())
}

/// `db insert conn "table" rows` and `db get conn "table" "Shape" key`
/// (SPEC-db-helpers.md): the table must be a literal identifier and the row
/// or key shape must be known, because the SQL is generated from it.
fn verify_db_helper(name: &str, args: &[Expr], context: &VerificationContext) -> Result<(), String> {
    use crate::compiler::analysis::db_helpers::valid_table;
    let fail = |msg: String| {
        eprintln!("note: {}", msg);
        Err("E027".to_string())
    };
    match args.get(1) {
        Some(Expr::String(t)) if valid_table(t) => {}
        Some(Expr::String(t)) => return fail(format!("db {}: '{}' is not a table name (letters, digits and _, optionally schema.table); use db query/exec for anything else", name, t)),
        _ => return fail(format!("db {} takes the table as a string literal; for a computed table use db query/exec", name)),
    }
    let (value, what) = if name == "insert" { (args.get(2), "rows") } else { (args.get(3), "key") };
    let shape = value.and_then(|v| infer_shape(v, &context.stack_shapes, &context.fn_shapes));
    match shape.as_ref().and_then(|s| context.shapes.get(s)) {
        Some(fields) if !fields.is_empty() => {}
        _ => return fail(format!("db {}: cannot tell the shape of the {}; bind it from N, ju, db query, db get, jn or a function returning one", name, what)),
    }
    if name == "get" {
        match args.get(2) {
            Some(Expr::String(s)) if context.shapes.contains_key(s) => {}
            Some(Expr::String(s)) => return fail(format!("db get: result shape '{}' is not declared", s)),
            _ => return fail("db get takes the result shape as a string literal".to_string()),
        }
    }
    Ok(())
}

pub fn verify_expr(expr: &Expr, context: &mut VerificationContext) -> Result<(), String> {
    match expr {
        Expr::Integer(_) | Expr::Float(_) | Expr::String(_) | Expr::TimeZone | Expr::TimeNow | Expr::TimeNano => Ok(()),
        Expr::DeBruijn(index) => {
            if *index >= context.stack.len() {
                return Err("E003".to_string());
            }
            let actual_idx = context.stack.len() - 1 - index;
            if context.stack[actual_idx] == VariableState::Moved {
                return Err("E004".to_string());
            }
            Ok(())
        }
        Expr::Identifier(name) => {
            if context.functions.contains_key(name) {
                Ok(())
            } else {
                Err(format!("E013: Unknown identifier {}", name))
            }
        }
        Expr::Expand(name) => {
            if let Some(&index) = context.expand_map.get(name) {
                if index >= context.stack.len() {
                    return Err("E003".to_string());
                }
                if context.stack[index] == VariableState::Moved {
                    return Err("E004".to_string());
                }
                Ok(())
            } else {
                Err(format!("E013: Unknown identifier {}", name))
            }
        }
        Expr::Move(inner) => {
            if let Expr::DeBruijn(index) = &**inner {
                if *index >= context.stack.len() {
                    return Err("E003".to_string());
                }
                let actual_idx = context.stack.len() - 1 - index;
                if context.stack[actual_idx] == VariableState::Moved {
                    return Err("E005".to_string());
                }
                if context.stack[actual_idx] == VariableState::Borrowed {
                    return Err("E016".to_string());
                }
                context.stack[actual_idx] = VariableState::Moved;
                Ok(())
            } else if let Expr::Expand(name) = &**inner {
                if let Some(&index) = context.expand_map.get(name) {
                    if index >= context.stack.len() {
                        return Err("E003".to_string());
                    }
                    if context.stack[index] == VariableState::Moved {
                        return Err("E005".to_string());
                    }
                    if context.stack[index] == VariableState::Borrowed {
                        return Err("E016".to_string());
                    }
                    context.stack[index] = VariableState::Moved;
                    Ok(())
                } else {
                    Err(format!("E013: Unknown identifier {}", name))
                }
            } else {
                verify_expr(inner, context)
            }
        }
        Expr::Borrow(inner) | Expr::MutBorrow(inner) => {
            verify_expr(inner, context)
        }
        Expr::Let(_, val_expr, body_expr) => {
            verify_expr(val_expr, context)?;
            let val_shape = infer_shape(val_expr, &context.stack_shapes, &context.fn_shapes);
            let val_type = infer_type(val_expr, context);
            context.stack.push(VariableState::Available);
            context.stack_shapes.push(val_shape);
            context.stack_types.push(val_type);
            let res = verify_expr(body_expr, context);
            context.stack.pop();
            context.stack_shapes.pop();
            context.stack_types.pop();
            res
        }
        Expr::If(cond, then_branch, else_branch) => {
            verify_expr(cond, context)?;
            let initial_states = context.stack.clone();
            let initial_shapes = context.stack_shapes.clone();

            verify_expr(then_branch, context)?;
            let then_states = context.stack.clone();

            context.stack = initial_states;
            context.stack_shapes = initial_shapes;

            verify_expr(else_branch, context)?;
            let else_states = context.stack.clone();

            if then_states != else_states {
                return Err("E009".to_string());
            }
            Ok(())
        }
        Expr::Seq(e1, e2) => {
            verify_expr(e1, context)?;
            verify_expr(e2, context)
        }
        Expr::New(shape_name, count_expr) => {
            if !context.shapes.contains_key(shape_name) {
                return Err("E006".to_string());
            }
            verify_expr(count_expr, context)
        }
        Expr::Get(instance, field, index) => {
            verify_expr(instance, context)?;
            verify_expr(index, context)?;
            let inferred = infer_shape(instance, &context.stack_shapes, &context.fn_shapes);
            let mut found = false;
            if let Some(ref shape_name) = inferred {
                if let Some(fields) = context.shapes.get(shape_name) {
                    if fields.iter().any(|f| f == field) {
                        found = true;
                    }
                }
            } else {
                // Untyped instance: the field must sit at the same position
                // in every shape that has it, or G/S would pick one at random.
                let mut holders: Vec<(&String, usize)> = context
                    .shapes
                    .iter()
                    .filter_map(|(name, fields)| fields.iter().position(|f| f == field).map(|i| (name, i)))
                    .collect();
                found = !holders.is_empty();
                holders.sort();
                if holders.iter().any(|(_, i)| *i != holders[0].1) {
                    let list: Vec<String> = holders.iter().map(|(n, i)| format!("{}[{}]", n, i)).collect();
                    eprintln!(
                        "note: field '{}' is at different positions in {}; the value's shape is unknown here. Bind it from N, ju, db query or a function returning one of these.",
                        field,
                        list.join(", ")
                    );
                    return Err("E020".to_string());
                }
            }
            if !found {
                match inferred {
                    Some(ref shape) => eprintln!("note: shape '{}' has no field '{}'", shape, field),
                    None => eprintln!("note: no shape has a field '{}'", field),
                }
                return Err("E007".to_string());
            }
            Ok(())
        }
        Expr::Set(instance, field, index, value) => {
            verify_expr(instance, context)?;
            verify_expr(index, context)?;
            verify_expr(value, context)?;
            if let (Some(declared), Some(given)) = (field_type(instance, field, context), infer_kind(value, context)) {
                if !declared.accepts(given) {
                    let shape = infer_shape(instance, &context.stack_shapes, &context.fn_shapes).unwrap_or_default();
                    eprintln!("note: field '{}' of shape '{}' is {}; the value stored is {}", field, shape, declared.name(), given.name());
                    return Err("E024".to_string());
                }
            }
            let inferred = infer_shape(instance, &context.stack_shapes, &context.fn_shapes);
            let mut found = false;
            if let Some(ref shape_name) = inferred {
                if let Some(fields) = context.shapes.get(shape_name) {
                    if fields.iter().any(|f| f == field) {
                        found = true;
                    }
                }
            } else {
                // Untyped instance: the field must sit at the same position
                // in every shape that has it, or G/S would pick one at random.
                let mut holders: Vec<(&String, usize)> = context
                    .shapes
                    .iter()
                    .filter_map(|(name, fields)| fields.iter().position(|f| f == field).map(|i| (name, i)))
                    .collect();
                found = !holders.is_empty();
                holders.sort();
                if holders.iter().any(|(_, i)| *i != holders[0].1) {
                    let list: Vec<String> = holders.iter().map(|(n, i)| format!("{}[{}]", n, i)).collect();
                    eprintln!(
                        "note: field '{}' is at different positions in {}; the value's shape is unknown here. Bind it from N, ju, db query or a function returning one of these.",
                        field,
                        list.join(", ")
                    );
                    return Err("E020".to_string());
                }
            }
            if !found {
                match inferred {
                    Some(ref shape) => eprintln!("note: shape '{}' has no field '{}'", shape, field),
                    None => eprintln!("note: no shape has a field '{}'", field),
                }
                return Err("E007".to_string());
            }
            Ok(())
        }
        Expr::Pack(e) => {
            verify_expr(e, context)?;
            let inferred = infer_shape(e, &context.stack_shapes, &context.fn_shapes);
            if let Some(ref shape_name) = inferred {
                if context.shapes.contains_key(shape_name) {
                    Ok(())
                } else {
                    Err("E006".to_string())
                }
            } else {
                Err("E006".to_string())
            }
        }
        Expr::Unpack(e, shape_name) => {
            verify_expr(e, context)?;
            if !context.shapes.contains_key(shape_name) {
                return Err("E006".to_string());
            }
            Ok(())
        }
        Expr::Join(left, right, key, out) => {
            verify_expr(left, context)?;
            verify_expr(right, context)?;
            let side = |e: &Expr, which: &str, ctx: &VerificationContext| -> Result<Vec<String>, String> {
                infer_shape(e, &ctx.stack_shapes, &ctx.fn_shapes)
                    .and_then(|s| ctx.shapes.get(&s).cloned())
                    .ok_or_else(|| {
                        eprintln!("note: jn cannot tell the shape of the {} input; bind it from N, ju, db query, db get, jn or a function returning one", which);
                        "E027".to_string()
                    })
            };
            let lf = side(left, "left", context)?;
            let rf = side(right, "right", context)?;
            let of = context.shapes.get(out).cloned().ok_or_else(|| {
                eprintln!("note: jn output shape '{}' is not declared", out);
                "E027".to_string()
            })?;
            crate::compiler::analysis::db_helpers::join_plan(&lf, &rf, key, &of).map_err(|e| {
                eprintln!("note: {}", e);
                "E027".to_string()
            })?;
            Ok(())
        }
        Expr::Map(e, field, func_expr) => {
            verify_expr(e, context)?;
            let inferred = infer_shape(e, &context.stack_shapes, &context.fn_shapes);
            let fields = if let Some(ref shape_name) = inferred {
                if let Some(fields) = context.shapes.get(shape_name) {
                    fields
                } else {
                    return Err("E006".to_string());
                }
            } else {
                return Err("E006".to_string());
            };
            if !fields.iter().any(|f| f == field) {
                eprintln!("note: shape '{}' has no field '{}'", inferred.as_deref().unwrap_or("?"), field);
                return Err("E007".to_string());
            }
            if let Expr::Identifier(name) = &**func_expr {
                if !context.functions.contains_key(name) {
                    return Err("E010".to_string());
                }
            }
            Ok(())
        }
        Expr::Filter(e, func_expr) => {
            verify_expr(e, context)?;
            let inferred = infer_shape(e, &context.stack_shapes, &context.fn_shapes);
            if let Some(ref shape_name) = inferred {
                if !context.shapes.contains_key(shape_name) {
                    return Err("E006".to_string());
                }
            } else {
                return Err("E006".to_string());
            };
            if let Expr::Identifier(name) = &**func_expr {
                if !context.functions.contains_key(name) {
                    return Err("E010".to_string());
                }
            }
            Ok(())
        }
        Expr::Apply(func_expr, args) => {
            if let Expr::Identifier(name) = &**func_expr {
                if context.db_helpers.contains(name) {
                    verify_db_helper(name, args, context)?;
                }
            }
            // `db query conn sql "Shape" params` / `db exec conn sql params`:
            // :name placeholders must name fields of the params shape.
            if let (Expr::Identifier(name), Some(Expr::String(sql))) = (&**func_expr, args.get(1)) {
                let params = match (name.as_str(), args.len()) {
                    ("query", 4) => args.get(3),
                    ("exec", 3) => args.get(2),
                    _ => None,
                };
                if let Some(params) = params {
                    let shape = infer_shape(params, &context.stack_shapes, &context.fn_shapes);
                    let fields = shape.as_ref().and_then(|s| context.shapes.get(s)).cloned().unwrap_or_default();
                    let known = shape.as_deref().map(|s| (s, fields.as_slice()));
                    if let Err(e) = crate::compiler::analysis::sql_params::resolve(sql, known, context.shapes.iter()) {
                        eprintln!("note: {}", e);
                        return Err("E025".to_string());
                    }
                }
            }
            if let Expr::Identifier(name) = &**func_expr {
                if !context.functions.contains_key(name) {
                    eprintln!("note: unknown function '{}' (not defined or imported)", name);
                    return Err("E010".to_string());
                }
            } else {
                return Err("E012".to_string());
            }
            for arg in args {
                verify_expr(arg, context)?;
            }
            if let Expr::Identifier(name) = &**func_expr {
                check_call_args(name, args, context)?;
            }
            Ok(())
        }
        Expr::Trap(try_expr, fallback_expr) => {
            let mut captures_states = Vec::with_capacity(context.stack.len());
            let mut captures_shapes = Vec::with_capacity(context.stack.len());
            let mut captures_types = Vec::with_capacity(context.stack.len());
            for (i, state) in context.stack.iter().enumerate() {
                let live = *state == VariableState::Available || *state == VariableState::Borrowed;
                captures_states.push(if live { VariableState::Borrowed } else { VariableState::Moved });
                captures_shapes.push(context.stack_shapes[i].clone());
                captures_types.push(context.stack_types.get(i).cloned().flatten());
            }

            let mut try_context = VerificationContext {
                shapes: context.shapes.clone(),
                functions: context.functions.clone(),
                stack: captures_states.clone(),
                stack_shapes: captures_shapes.clone(),
                expand_map: context.expand_map.clone(),
                fn_shapes: context.fn_shapes.clone(),
                shape_types: context.shape_types.clone(),
                stack_types: captures_types.clone(),
                db_helpers: context.db_helpers.clone(),
                param_types: context.param_types.clone(),
                fn_returns: context.fn_returns.clone(),
            };
            verify_expr(try_expr, &mut try_context)?;

            let mut fallback_context = VerificationContext {
                shapes: context.shapes.clone(),
                functions: context.functions.clone(),
                stack: captures_states,
                stack_shapes: captures_shapes,
                expand_map: context.expand_map.clone(),
                fn_shapes: context.fn_shapes.clone(),
                shape_types: context.shape_types.clone(),
                stack_types: captures_types,
                db_helpers: context.db_helpers.clone(),
                param_types: context.param_types.clone(),
                fn_returns: context.fn_returns.clone(),
            };
            verify_expr(fallback_expr, &mut fallback_context)?;
            Ok(())
        }
        Expr::BinaryOp(op, left, right) => {
            match op {
                Token::Add | Token::Sub | Token::Mul | Token::Div |
                Token::BitAnd | Token::BitOr | Token::BitXor => {
                    verify_expr(left, context)?;
                    verify_expr(right, context)?;
                    expect_not(left, &TEXTUAL, "arithmetic", context)?;
                    expect_not(right, &TEXTUAL, "arithmetic", context)
                }
                Token::Eq | Token::Lt | Token::Gt => {
                    verify_expr(left, context)?;
                    verify_expr(right, context)
                }
                _ => Err("E008".to_string()),
            }
        }
        Expr::Cat(l, r) => {
            verify_expr(l, context)?;
            verify_expr(r, context)?;
            expect_not(l, &NUMERIC, "sc (string concatenation)", context)?;
            expect_not(r, &NUMERIC, "sc (string concatenation)", context)
        }
        Expr::Loc(l, r) | Expr::Reg(l, r) => {
            verify_expr(l, context)?;
            verify_expr(r, context)?;
            expect_not(l, &NUMERIC, "a string search", context)?;
            expect_not(r, &NUMERIC, "a string search", context)
        }
        Expr::Write(l, r) => {
            verify_expr(l, context)?;
            verify_expr(r, context)
        }
        Expr::Sub(s, b, l) | Expr::Split(s, b, l) => {
            verify_expr(s, context)?;
            expect_not(s, &NUMERIC, "ss/sp (substring)", context)?;
            verify_expr(b, context)?;
            verify_expr(l, context)
        }
        Expr::TimeGet(t, i) => {
            verify_expr(t, context)?;
            verify_expr(i, context)
        }
        Expr::TimeSet(y, m, d, h, mn, s) => {
            verify_expr(y, context)?;
            verify_expr(m, context)?;
            verify_expr(d, context)?;
            verify_expr(h, context)?;
            verify_expr(mn, context)?;
            verify_expr(s, context)
        }
        Expr::MoneyOp(_, l, r) => {
            verify_expr(l, context)?;
            verify_expr(r, context)?;
            expect_not(l, &NOT_MONEY, "money arithmetic", context)?;
            expect_not(r, &NOT_MONEY, "money arithmetic", context)
        }
        Expr::TimeOp(_, l, r) => {
            verify_expr(l, context)?;
            verify_expr(r, context)
        }
        Expr::HttpClient(method, url, body) => {
            verify_expr(method, context)?;
            verify_expr(url, context)?;
            verify_expr(body, context)
        }
        Expr::HttpServer(op, arg) => {
            verify_expr(op, context)?;
            verify_expr(arg, context)
        }
        Expr::HttpHeader(req, name) => {
            verify_expr(req, context)?;
            verify_expr(name, context)
        }
        Expr::FileOpen(path, mode) => {
            verify_expr(path, context)?;
            verify_expr(mode, context)
        }
        Expr::Str(e) => {
            verify_expr(e, context)?;
            expect_not(e, &TEXTUAL, "str (number to text)", context)
        }
        Expr::MoneyStr(e) => {
            verify_expr(e, context)?;
            expect_not(e, &NOT_MONEY, "% str (money to text)", context)
        }
        Expr::Len(e) | Expr::Read(e) | Expr::Env(e) | Expr::Panic(e) => verify_expr(e, context),
        Expr::Define(_, _, body, _, _) => verify_expr(body, context),
        Expr::Shape(..) | Expr::Import(..) => Ok(()),
        Expr::Metadata(tag, val, t) => {
            verify_expr(tag, context)?;
            verify_expr(val, context)?;
            verify_expr(t, context)
        }
        Expr::OtelEmit(t, a1, a2, a3) => {
            verify_expr(t, context)?;
            verify_expr(a1, context)?;
            verify_expr(a2, context)?;
            verify_expr(a3, context)
        }
    }
}
