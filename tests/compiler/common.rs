use inkwell::context::Context;
use llmlang::compiler::ast::Expr;
use llmlang::compiler::codegen::CodeGen;
use llmlang::compiler::lexer::Lexer;
use llmlang::compiler::parser::Parser;

pub fn new_parser(lexer: Lexer, filename: String) -> Parser {
    Parser::new(lexer, filename).unwrap()
}

pub fn parse_expr(input: &str) -> Expr {
    new_parser(Lexer::new(input), "test.llm".to_string())
        .parse_expr()
        .unwrap()
}

pub fn parse_module(input: &str) -> Vec<Expr> {
    new_parser(Lexer::new(input), "test.llm".to_string())
        .parse_module()
        .unwrap()
}

pub fn module_error(input: &str) -> Option<String> {
    let mut parser = new_parser(Lexer::new(input), "test.llm".to_string());
    match parser.parse_module() {
        Err(e) => Some(e.code.clone()),
        Ok(exprs) => {
            let imp_params: std::collections::HashMap<_, _> = parser
                .imported_params
                .iter()
                .map(|(s, (_, t))| (s.clone(), t.clone()))
                .collect();
            let imp_returns: std::collections::HashMap<_, _> = parser
                .imported_returns
                .iter()
                .map(|(s, (_, t))| (s.clone(), t.clone()))
                .collect();
            llmlang::compiler::analysis::verify::verify_module_with(
                &exprs,
                "test.llm",
                &imp_params,
                &imp_returns,
            )
            .err()
            .map(|e| e.code.clone())
        }
    }
}

pub fn compile_ir_module(input: &str) -> String {
    let context = Context::create();
    let mut parser = new_parser(Lexer::new(input), "issue18.llm".to_string());
    let exprs = parser.parse_module().unwrap();
    let imp_params: std::collections::HashMap<_, _> = parser
        .imported_params
        .iter()
        .map(|(s, (_, t))| (s.clone(), t.clone()))
        .collect();
    let imp_returns: std::collections::HashMap<_, _> = parser
        .imported_returns
        .iter()
        .map(|(s, (_, t))| (s.clone(), t.clone()))
        .collect();
    llmlang::compiler::analysis::verify::verify_module_with(
        &exprs,
        "issue18.llm",
        &imp_params,
        &imp_returns,
    )
    .unwrap();
    let codegen = CodeGen::new(&context, "issue18.llm", llmlang::Config::default());
    codegen.register_component_imports(&parser.ffi_modules);
    codegen.register_imported_params(&parser.imported_params);
    codegen.register_imported_returns(&parser.imported_returns);
    let hir = llmlang::compiler::hir::lower::lower_module(
        &exprs,
        &codegen.lower_options(false, imp_params, imp_returns),
    )
    .unwrap();
    codegen.emit_hir_module(&hir).unwrap();
    codegen.module.print_to_string().to_string()
}

pub fn extract_fn_ir<'a>(ir: &'a str, fn_name: &str) -> &'a str {
    let needle = format!("{}(", fn_name);
    let mut offset = 0;
    let start = loop {
        let pos = ir[offset..]
            .find(&needle)
            .unwrap_or_else(|| panic!("missing fn {}: {}", fn_name, ir));
        let abs = offset + pos;
        let prev = ir[..abs].chars().next_back();
        if prev == Some('@') || prev == Some('_') {
            break abs;
        }
        offset = abs + needle.len();
    };
    let tail = &ir[start..];
    let end = tail.find("\n}").map(|i| i + 2).unwrap_or(tail.len());
    &tail[..end]
}
