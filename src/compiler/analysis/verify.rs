use std::collections::HashMap;
use crate::compiler::analysis::VariableState;
use crate::compiler::ast::{Expr, FieldType, Param, ParamType};
use crate::compiler::error::CompileError;
use crate::compiler::hir::LowerOptions;

pub struct VerificationContext {
    pub shapes: HashMap<String, Vec<String>>,
    pub functions: HashMap<String, usize>,
    pub stack: Vec<VariableState>,
    pub stack_shapes: Vec<Option<String>>,
    pub expand_map: HashMap<String, usize>,
    pub fn_shapes: HashMap<String, String>,
    pub shape_types: HashMap<String, Vec<FieldType>>,
    pub stack_types: Vec<Option<ParamType>>,
    pub db_helpers: std::collections::HashSet<String>,
    pub param_types: HashMap<String, Vec<ParamType>>,
    pub fn_returns: HashMap<String, ParamType>,
}

impl VerificationContext {
    pub fn seed_params(&mut self, params: &[Param]) {
        self.stack = vec![VariableState::Available; params.len()];
        self.stack_shapes = params.iter().map(|p| p.shape().map(str::to_string)).collect();
        self.stack_types = params.iter().map(|p| Some(p.ty.clone())).collect();
        self.expand_map = params
            .iter()
            .enumerate()
            .filter(|(_, p)| p.expand)
            .map(|(i, p)| (p.name.clone(), i))
            .collect();
    }
}

pub fn verify_module(exprs: &[Expr], filename: &str) -> Result<(), CompileError> {
    verify_module_with(exprs, filename, &HashMap::new(), &HashMap::new())
}

/// Verifies every function and shape in a parsed module by lowering it into
/// typed ownership HIR.
pub fn verify_module_with(
    exprs: &[Expr],
    filename: &str,
    imported_params: &HashMap<String, Vec<ParamType>>,
    imported_returns: &HashMap<String, ParamType>,
) -> Result<(), CompileError> {
    verify_module_with_spans(
        exprs,
        filename,
        imported_params,
        imported_returns,
        &HashMap::new(),
        &HashMap::new(),
    )
}

pub fn verify_module_with_spans(
    exprs: &[Expr],
    filename: &str,
    imported_params: &HashMap<String, Vec<ParamType>>,
    imported_returns: &HashMap<String, ParamType>,
    expr_lines: &HashMap<usize, usize>,
    fn_lines: &HashMap<String, usize>,
) -> Result<(), CompileError> {
    let opts = LowerOptions {
        filename: filename.to_string(),
        strip_tests: false,
        imported_params: imported_params.clone(),
        imported_returns: imported_returns.clone(),
        expr_lines: expr_lines.clone(),
        fn_lines: fn_lines.clone(),
        ..LowerOptions::default()
    };
    crate::compiler::hir::lower::lower_module(exprs, &opts).map(|_| ())
}

pub fn verify_expr(expr: &Expr, context: &mut VerificationContext) -> Result<(), String> {
    crate::compiler::hir::lower::verify_single_expr(expr, context).map_err(|e| e.code.clone())
}
