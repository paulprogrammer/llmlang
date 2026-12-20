use crate::common::*;
use inkwell::context::Context;
use llmlang::compiler::ast::Expr;
use llmlang::compiler::codegen::CodeGen;
use llmlang::compiler::lexer::Lexer;
use std::panic::{catch_unwind, AssertUnwindSafe};

#[test]
fn test_positive_auto_parallelism() {
    std::thread::Builder::new().stack_size(8 * 1024 * 1024).spawn(|| {
        let context = Context::create();
        let mut input = "X : main:int x:int ".to_string();
        for _ in 0..30 { input.push_str("+ "); }
        input.push_str("$ ^0 ");
        for _ in 0..30 { input.push_str("1 "); }
        let mut parser = new_parser(Lexer::new(&input), "test.llm".to_string());
        let codegen = CodeGen::new(&context, "test", llmlang::Config { parallel_threshold: 10, ..llmlang::Config::default() });
        if let Expr::Define(name, params, body, exported, rt) = parser.parse_module().unwrap()[0].clone() {
            codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap();
        }
        let ir = codegen.module.print_to_string().to_string();
        assert!(ir.contains("define i64 @parallel_task") || ir.contains("llm_fork"));
    }).unwrap().join().unwrap();
}

#[test]
fn test_positive_trap() {
    let context = Context::create();
    let input = "X : main:int ^ ! \"fail\" 42";
    let mut parser = new_parser(Lexer::new(input), "test.llm".to_string());
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    let exprs = parser.parse_module().unwrap();
    if let Expr::Define(name, params, body, exported, rt) = exprs[0].clone() {
        codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap();
    }
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("call i64 @llm_try"));
    assert!(ir.contains("define i64 @trap_try") || ir.contains("define i64 @trap_try_"));
    assert!(ir.contains("define i64 @trap_fallback") || ir.contains("define i64 @trap_fallback_"));
}

#[test]
fn test_integration_nested_traps() {
    let context = Context::create();
    let input = "X : main:int ^ ^ ! \"inner\" 1 2";
    let mut parser = new_parser(Lexer::new(input), "test.llm".to_string());
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    let exprs = parser.parse_module().unwrap();
    if let Expr::Define(name, params, body, exported, rt) = exprs[0].clone() {
        codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap();
    }
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("trap_try_") && ir.contains("trap_fallback_"));
}

#[test]
fn test_unwinding_calls_only_where_the_frame_owns_something() {
    let context = Context::create();
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    let input = ": verify:int cents:int ? lt $ cents 0 ! \"negative amount\" $ cents\n\
                 : check:int cents:int @1 verify $ cents\n\
                 : post:int cents:int L memo sc \"AP memo \" str $ cents + @1 verify $ cents sl $ memo\n\
                 : main:int @1 post 5";
    let mut parser = new_parser(Lexer::new(input), "test.llm".to_string());
    let exprs = parser.parse_module().unwrap();
    codegen.analyze_module_types(&exprs);
    for expr in exprs {
        if let Expr::Define(n, p, b, exported, rt) = expr {
            codegen.gen_function_typed(&n, p, &b, exported, rt, None).unwrap();
        }
    }
    let ir = codegen.module.print_to_string().to_string();
    let body = |name: &str| -> String {
        let start = ir.find(&format!("_{}(", name)).expect(name);
        let start = ir[..start].rfind("define").unwrap();
        let end = start + ir[start..].find("\n}\n").unwrap();
        ir[start..end].to_string()
    };
    let check = body("check");
    assert!(check.contains("call i64 @") && !check.contains("invoke"), "check: {}", check);
    let post = body("post");
    assert!(post.contains("invoke i64 @"), "post: {}", post);
    let cleanup = &post[post.find("landingpad").unwrap()..];
    assert!(cleanup.contains("call void @llm_drop"), "cleanup releases memo: {}", cleanup);
    assert!(cleanup.contains("resume"), "cleanup resumes: {}", cleanup);
    let verify = body("verify");
    assert!(verify.contains("call void @llm_panic") && !verify.contains("invoke"), "verify: {}", verify);
}

#[test]
fn test_integration_complex_fault_tolerance() {
    let context = Context::create();
    let input = "I io stdout\nX : risky:int i:int ? = $ i 3 ! \"fail\" $ i\nX : loop:int i:int ? < $ i 5 L res ^ @ risky $ i 0 . ) @0 stdout sc str > res \"\\n\" @ loop + $ i 1 0\nX : main:int @ loop 0";
    let mut parser = new_parser(Lexer::new(input), "test.llm".to_string());
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    let exprs = parser.parse_module().unwrap();
    codegen.register_component_imports(&parser.ffi_modules);
    codegen.register_imported_params(&parser.imported_params);
    codegen.register_imported_returns(&parser.imported_returns);
    codegen.analyze_module_types(&exprs);
    for expr in exprs {
        match expr {
            Expr::Import(m, s, a) => codegen.gen_import(&m, &s, a),
            Expr::Define(n, p, b, exported, rt) => { codegen.gen_function_typed(&n, p, &b, exported, rt, None).unwrap(); }
            _ => {}
        }
    }
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("llm_try"));
    assert!(ir.contains("call i64 @loop"));
}

#[test]
fn test_esoteric_parallel_recursion() {
    let context = Context::create();
    let input = "X : main:int x:int ? $ x + 1 @ main - $ x 1 0";
    let mut parser = new_parser(Lexer::new(input), "test.llm".to_string());
    let codegen = CodeGen::new(&context, "test", llmlang::Config { parallel_threshold: 1, ..llmlang::Config::default() });
    let exprs = parser.parse_module().unwrap();
    codegen.analyze_module_types(&exprs);
    if let Expr::Define(name, params, body, exported, rt) = exprs[0].clone() {
        codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap();
    }
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("call i64 @llm_fork"));
}

#[test]
fn test_esoteric_parallel_inside_trap() {
    let context = Context::create();
    let mut input = "X : main:int ^ ".to_string();
    for _ in 0..10 { input.push_str("+ "); }
    input.push_str("1 ");
    for _ in 0..10 { input.push_str("1 "); }
    input.push_str("42");

    let mut parser = new_parser(Lexer::new(&input), "test.llm".to_string());
    let codegen = CodeGen::new(&context, "test", llmlang::Config { parallel_threshold: 1, ..llmlang::Config::default() });
    let exprs = parser.parse_module().unwrap();
    codegen.analyze_module_types(&exprs);
    if let Expr::Define(name, params, body, exported, rt) = exprs[0].clone() {
        codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap();
    }
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("define i64 @trap_try_"));
    assert!(ir.contains("define i64 @parallel_task_"));
}

#[test]
fn test_esoteric_multi_move_error() {
    let context = Context::create();
    let input = "X : main:int x:int ^ > x $ x";
    let mut parser = new_parser(Lexer::new(input), "test.llm".to_string());
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    let exprs = parser.parse_module().unwrap();
    if let Expr::Define(name, params, body, _, rt) = exprs[0].clone() {
        let result = catch_unwind(AssertUnwindSafe(|| {
            codegen.gen_function_typed(&name, params, &body, false, rt, None).unwrap();
        }));
        assert!(result.is_err());
    }
}
