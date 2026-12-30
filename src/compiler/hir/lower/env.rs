use crate::compiler::ast::{Expr, FieldType, Param, ParamType};
use crate::compiler::hir::LowerOptions;
use std::collections::{HashMap, HashSet};

/// Module-wide type and signature environment built from AST definitions and `.llmi` imports.
#[derive(Debug, Clone)]
pub struct ModuleLowerEnv {
    pub filename: String,
    pub module_name: String,
    pub mangle_prefix: String,
    pub shapes: HashMap<String, Vec<String>>,
    pub shape_types: HashMap<String, Vec<FieldType>>,
    pub functions: HashMap<String, usize>,
    pub param_types: HashMap<String, Vec<ParamType>>,
    pub param_names: HashMap<String, Vec<String>>,
    pub fn_returns: HashMap<String, ParamType>,
    pub fn_final_names: HashMap<String, String>,
    pub fn_max_fork_depth: HashMap<String, usize>,
    pub fn_mutates_shape_param: HashMap<String, Vec<bool>>,
    pub fn_readonly_params: HashMap<String, Vec<bool>>,
    pub imports: HashMap<String, String>,
    pub ffi_modules: HashSet<String>,
    pub db_helpers: HashSet<String>,
    pub templates: HashMap<String, (Vec<Param>, Expr)>,
    pub expr_lines: HashMap<usize, usize>,
    pub fn_lines: HashMap<String, usize>,
}

impl ModuleLowerEnv {
    pub fn from_exprs(exprs: &[Expr], opts: &LowerOptions) -> Self {
        let mut shapes = HashMap::new();
        let mut shape_types = HashMap::new();
        let mut functions = HashMap::new();
        let mut param_types = opts.imported_params.clone();
        let mut param_names = HashMap::new();
        let mut fn_returns = opts.imported_returns.clone();
        let mut imports = HashMap::new();
        let mut db_helpers = HashSet::new();
        let mut templates = HashMap::new();
        let mut fn_final_names = HashMap::new();
        let mut fn_max_fork_depth = HashMap::new();

        for expr in exprs {
            let depth_opt = expr.max_fork_depth();
            let actual = unwrap_metadata(expr);
            match actual {
                Expr::Shape(b) => {
                    let (name, fields, _, types) = b.as_ref();
                    shapes.insert(name.clone(), fields.clone());
                    shape_types.insert(name.clone(), types.clone());
                }
                Expr::Import(b) => {
                    let (module, symbol, arity) = b.as_ref();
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
                Expr::Define(b) => {
                    let (name, params, body, exported, ret_ty) = b.as_ref();
                    functions.insert(name.clone(), params.len());
                    param_types.insert(name.clone(), params.iter().map(|p| p.ty.clone()).collect());
                    param_names.insert(name.clone(), params.iter().map(|p| p.name.clone()).collect());
                    fn_returns.insert(name.clone(), ret_ty.clone());

                    let final_name = compute_final_name(
                        &opts.module_name,
                        &opts.mangle_prefix,
                        name,
                        *exported,
                    );
                    fn_final_names.insert(name.clone(), final_name.clone());
                    if let Some(d) = depth_opt {
                        fn_max_fork_depth.insert(name.clone(), d);
                        fn_max_fork_depth.insert(final_name.clone(), d);
                    }

                    if params.iter().any(|p| p.expand) {
                        templates.insert(name.clone(), (params.clone(), (**body).clone()));
                        templates.insert(final_name, (params.clone(), (**body).clone()));
                    }
                }
                _ => {}
            }
        }

        let fn_mutates_shape_param =
            crate::compiler::analysis::concurrency::compute_mutated_shape_params(exprs);
        let fn_readonly_params =
            crate::compiler::analysis::readonly::compute_readonly_params(exprs, &fn_final_names);

        Self {
            filename: opts.filename.clone(),
            module_name: opts.module_name.clone(),
            mangle_prefix: opts.mangle_prefix.clone(),
            shapes,
            shape_types,
            functions,
            param_types,
            param_names,
            fn_returns,
            fn_final_names,
            fn_max_fork_depth,
            fn_mutates_shape_param,
            fn_readonly_params,
            imports,
            ffi_modules: opts.ffi_modules.clone(),
            db_helpers,
            templates,
            expr_lines: opts.expr_lines.clone(),
            fn_lines: opts.fn_lines.clone(),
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

    pub fn format_call_signature(&self, name: &str, final_name: &str) -> Option<String> {
        let types = self.lookup_param_types(name, final_name)?;
        if types.is_empty() {
            return None;
        }
        let names = self
            .param_names
            .get(name)
            .or_else(|| self.param_names.get(final_name));
        let parts: Vec<String> = match names {
            Some(ns) if ns.len() == types.len() => ns
                .iter()
                .zip(types.iter())
                .map(|(n, t)| format!("{}:{}", n, t.name()))
                .collect(),
            _ => types.iter().map(|t| t.name().into_owned()).collect(),
        };
        Some(parts.join(" "))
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

pub fn check_param_shapes(
    fn_name: &str,
    params: &[Param],
    ret_ty: &ParamType,
    shapes: &HashMap<String, Vec<String>>,
) -> Result<(), (&'static str, String)> {
    for p in params {
        if let Some(shape) = p.ty.referenced_shape() {
            if !shapes.contains_key(shape) {
                return Err((
                    "E006",
                    format!("parameter '{}:{}' of '{}': no shape named '{}'", p.name, p.ty.name(), fn_name, shape),
                ));
            }
        }
    }
    if let Some(shape) = ret_ty.referenced_shape() {
        if !shapes.contains_key(shape) {
            return Err((
                "E006",
                format!("return type '{}:{}': no shape named '{}'", fn_name, ret_ty.name(), shape),
            ));
        }
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn final_name_mangling_handles_main_exported_and_private() {
        assert_eq!(compute_final_name("billing", "billing_internal_", "main", false), "main");
        assert_eq!(compute_final_name("main", "main_internal_", "helper", true), "helper");
        assert_eq!(compute_final_name("billing", "billing_internal_", "charge", true), "billing_charge");
        assert_eq!(compute_final_name("billing", "billing_internal_", "helper", false), "billing_internal_helper");
    }

    #[test]
    fn check_param_shapes_validates_params_and_return_type() {
        let mut shapes = HashMap::new();
        shapes.insert("Invoice".to_string(), vec!["id".to_string()]);
        let good = vec![Param {
            name: "inv".to_string(),
            expand: false,
            ty: ParamType::Shape("Invoice".to_string()),
        }];
        assert!(check_param_shapes("ok", &good, &ParamType::Shape("Invoice".to_string()), &shapes).is_ok());

        let bad_param = vec![Param {
            name: "x".to_string(),
            expand: false,
            ty: ParamType::Shape("Missing".to_string()),
        }];
        assert_eq!(
            check_param_shapes("bad", &bad_param, &ParamType::Kind(FieldType::Int), &shapes).map_err(|(c, _)| c),
            Err("E006")
        );
        assert_eq!(
            check_param_shapes("bad_ret", &[], &ParamType::Shape("Missing".to_string()), &shapes).map_err(|(c, _)| c),
            Err("E006")
        );
    }

    #[test]
    fn typed_fields_csv_and_ffi_lookup_behave_as_expected() {
        let exprs = vec![
            Expr::Shape(Box::new((
                "Row".to_string(),
                vec!["id".to_string(), "raw".to_string()],
                false,
                vec![FieldType::Int, FieldType::Json],
            ))),
            Expr::Import(Box::new(("json".to_string(), "pack".to_string(), 2))),
        ];
        let mut opts = LowerOptions::default();
        opts.ffi_modules.insert("json".to_string());
        let env = ModuleLowerEnv::from_exprs(&exprs, &opts);

        assert_eq!(
            typed_fields_csv(&env.shapes, &env.shape_types, "Row").as_deref(),
            Some("id:int,raw:json")
        );
        assert!(typed_fields_csv(&env.shapes, &env.shape_types, "Nope").is_none());
        assert_eq!(env.resolve_func_name("pack"), "json_pack");
        assert!(env.is_ffi("pack"));
        assert!(!env.is_ffi("local_fn"));
    }
}
