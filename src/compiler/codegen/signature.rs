use crate::compiler::ast::ParamType;
use crate::compiler::codegen::CodeGen;
use std::borrow::Cow;

fn strip_type_prefix<'a>(ty: &'a ParamType, prefix: &str) -> Cow<'a, str> {
    match ty {
        ParamType::Shape(s) if !prefix.is_empty() && s.starts_with(prefix) => {
            Cow::Borrowed(&s[prefix.len()..])
        }
        ParamType::Chan(inner) => Cow::Owned(format!("chan:{}", strip_type_prefix(inner, prefix))),
        other => other.name(),
    }
}

impl<'ctx> CodeGen<'ctx> {
    pub fn emit_signature_file(&self) -> String {
        self.emit_signature_file_with_docs(&std::collections::HashMap::new(), None)
    }

    pub fn emit_signature_file_with_docs(
        &self,
        docs: &std::collections::HashMap<String, String>,
        file_doc: Option<&str>,
    ) -> String {
        let mut sig = String::new();
        if let Some(fd) = file_doc {
            for line in fd.lines() {
                sig.push_str(&format!("// {}\n", line));
            }
            sig.push('\n');
        }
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
                if let Some(doc) = docs.get(clean_name) {
                    for line in doc.lines() {
                        sig.push_str(&format!("// {}\n", line));
                    }
                }
                sig.push_str(&format!("# {} {}\n", clean_name, cols.join(" ")));
            }
        }
        for func in self.module.get_functions() {
            let full_name = func.get_name().to_str().unwrap();
            if full_name == "main"
                || full_name.starts_with("trap_")
                || full_name.starts_with("par_task_")
                || full_name.starts_with("fan_task_")
                || full_name.starts_with("fan_reduce_")
                || full_name.starts_with("pmap_thunk_")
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
                if let Some(doc) = docs.get(name) {
                    for line in doc.lines() {
                        sig.push_str(&format!("// {}\n", line));
                    }
                }
                let param_count = func.count_params();
                sig.push_str(&format!(": {} {}", name, param_count));
                if let Some(rt) = self.fn_return_types.borrow().get(name) {
                    let rt_name = strip_type_prefix(rt, &prefix);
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
                        let ty_name = strip_type_prefix(&decl[i], &prefix);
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
                if let Some(doc) = docs.get(clean_name) {
                    for line in doc.lines() {
                        sig.push_str(&format!("// {}\n", line));
                    }
                }
                sig.push_str(&format!(": {} {}", clean_name, params.len()));
                if let Some(rt) = self.fn_return_types.borrow().get(clean_name) {
                    let rt_name = strip_type_prefix(rt, &prefix);
                    sig.push_str(&format!(" -> {}", rt_name));
                }
                for p in params {
                    let ty_name = strip_type_prefix(&p.ty, &prefix);
                    sig.push_str(&format!(" {}:{}", p.name, ty_name));
                }
                sig.push('\n');
            }
        }
        sig
    }
}

#[cfg(test)]
mod tests {
    use crate::compiler::codegen::CodeGen;
    use crate::compiler::hir::lower::lower_module;
    use crate::compiler::lexer::Lexer;
    use crate::compiler::parser::Parser;
    use crate::Config;
    use inkwell::context::Context;
    use std::collections::HashMap;

    #[test]
    fn signature_emission_includes_exported_only_and_strips_module_prefix() {
        let src = "X # Row id:int name:str\n\
                   : secret:int 1\n\
                   X : pub_fn:Row r:Row\n    $ r\n\
                   : main:int 0\n";
        let mut parser = Parser::new(Lexer::new(src), "billing.llm".to_string()).unwrap();
        let exprs = parser.parse_module().unwrap();
        let ctx = Context::create();
        let cg = CodeGen::new(&ctx, "billing.llm", Config::default());
        let hir = lower_module(&exprs, &cg.lower_options(false, HashMap::new(), HashMap::new())).unwrap();
        cg.emit_hir_module(&hir).unwrap();
        let sig = cg.emit_signature_file();
        assert!(sig.contains("# Row id:int name:str"), "{}", sig);
        assert!(sig.contains(": pub_fn 1 -> Row r:Row"), "{}", sig);
        assert!(!sig.contains("secret"), "{}", sig);
        assert!(!sig.contains("main"), "{}", sig);
    }

    #[test]
    fn codegen_returns_compile_error_instead_of_panicking() {
        use crate::compiler::ast::ParamType;
        use crate::compiler::hir::{HirBlock, HirFunction, HirModule, HirRvalue, HirStmt, HirType, LocalId};

        let ctx = Context::create();
        let cg = CodeGen::new(&ctx, "err_unit.llm", Config::default());
        let bad_hir = HirModule {
            shapes: Vec::new(),
            imports: Vec::new(),
            exported_templates: Vec::new(),
            functions: vec![HirFunction {
                name: "broken".to_string(),
                final_name: "broken".to_string(),
                exported: false,
                is_main: false,
                line: 42,
                params: Vec::new(),
                return_type: ParamType::Kind(crate::compiler::ast::FieldType::Int),
                hir_return_type: HirType::Int,
                otel_span: None,
                num_locals: 1,
                body: HirBlock {
                    stmts: vec![HirStmt::Let {
                        id: LocalId(0),
                        ty: HirType::Int,
                        rvalue: HirRvalue::FnRef("nonexistent_fn".to_string()),
                        line: 45,
                    }],
                    result: LocalId(0),
                    result_ty: HirType::Int,
                },
            }],
        };
        let err = cg.emit_hir_module(&bad_hir).unwrap_err();
        assert!(err.code.starts_with("E013"), "{:?}", err);
        assert_eq!(err.line, 45);
        assert_eq!(err.filename, "err_unit.llm");
    }
}
