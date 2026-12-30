use crate::common::*;
use inkwell::context::Context;
use llmlang::compiler::ast::Expr;
use llmlang::compiler::codegen::CodeGen;
use llmlang::compiler::lexer::Lexer;
use std::panic::{catch_unwind, AssertUnwindSafe};

#[test]
fn test_positive_move_borrow() {
    let context = Context::create();
    let input = "X : test:int x:int + $ ^0 > ^0";
    let ast = parse_expr(input);
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    if let Expr::Define(b) = ast {
        let (name, params, body, exported, rt) = *b;
        codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap();
    }
}

#[test]
fn test_negative_double_move() {
    let context = Context::create();
    let input = "X : test:int x:int + > ^0 > ^0";
    let ast = parse_expr(input);
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    if let Expr::Define(b) = ast {
        let (name, params, body, _, rt) = *b;
        let result = catch_unwind(AssertUnwindSafe(|| {
            codegen.gen_function_typed(&name, params, &body, false, rt, None).unwrap();
        }));
        assert!(result.is_err());
    }
}

#[test]
fn test_verification_use_after_move() {
    let input = "L x 42 . > ^0 ^0";
    let ast = parse_expr(input);
    let mut verify_ctx = llmlang::compiler::analysis::verify::VerificationContext {
        shapes: std::collections::HashMap::new(),
        functions: std::collections::HashMap::new(),
        stack: vec![],
        stack_shapes: vec![],
        expand_map: std::collections::HashMap::new(),
        fn_shapes: std::collections::HashMap::new(),
        shape_types: std::collections::HashMap::new(),
        stack_types: vec![],
        db_helpers: Default::default(),
        param_types: Default::default(),
        fn_returns: Default::default(),
    };
    let result = llmlang::compiler::analysis::verify::verify_expr(&ast, &mut verify_ctx);
    assert_eq!(result, Err("E004".to_string()));
}

#[test]
fn test_verification_double_move() {
    let input = "L x 42 . > ^0 > ^0";
    let ast = parse_expr(input);
    let mut verify_ctx = llmlang::compiler::analysis::verify::VerificationContext {
        shapes: std::collections::HashMap::new(),
        functions: std::collections::HashMap::new(),
        stack: vec![],
        stack_shapes: vec![],
        expand_map: std::collections::HashMap::new(),
        fn_shapes: std::collections::HashMap::new(),
        shape_types: std::collections::HashMap::new(),
        stack_types: vec![],
        db_helpers: Default::default(),
        param_types: Default::default(),
        fn_returns: Default::default(),
    };
    let result = llmlang::compiler::analysis::verify::verify_expr(&ast, &mut verify_ctx);
    assert_eq!(result, Err("E005".to_string()));
}

#[test]
fn test_verification_if_stack_mismatch() {
    let input = "L x 42 ? 1 > ^0 ^0";
    let ast = parse_expr(input);
    let mut verify_ctx = llmlang::compiler::analysis::verify::VerificationContext {
        shapes: std::collections::HashMap::new(),
        functions: std::collections::HashMap::new(),
        stack: vec![],
        stack_shapes: vec![],
        expand_map: std::collections::HashMap::new(),
        fn_shapes: std::collections::HashMap::new(),
        shape_types: std::collections::HashMap::new(),
        stack_types: vec![],
        db_helpers: Default::default(),
        param_types: Default::default(),
        fn_returns: Default::default(),
    };
    let result = llmlang::compiler::analysis::verify::verify_expr(&ast, &mut verify_ctx);
    assert_eq!(result, Err("E009".to_string()));
}

#[test]
fn test_user_fn_suffix_not_misclassified_as_ptr() {
    use llmlang::compiler::hir::{lower::lower_module, HirStmt, LowerOptions};
    // A user function ending in `_get` returning `int` must not be treated as returning a pointer.
    let input = ": total_get:int x:int\n    + $ x 1\n: main:int\n    @1 total_get 41\n";
    let mut parser = new_parser(Lexer::new(input), "suffix.llm".to_string());
    let exprs = parser.parse_module().unwrap();
    let hir = lower_module(&exprs, &LowerOptions::default()).unwrap();
    let main_fn = hir.functions.iter().find(|f| f.name == "main").unwrap();
    assert!(!main_fn.body.stmts.iter().any(|s| matches!(s, HirStmt::Drop { .. })));
    let ir = compile_ir_module(input);
    let main_ir = extract_fn_ir(&ir, "main");
    assert!(!main_ir.contains("llm_drop"), "unexpected llm_drop on scalar return:\n{}", main_ir);
    assert!(!main_ir.contains("llm_dup"), "unexpected llm_dup on scalar return:\n{}", main_ir);
}

#[test]
fn test_issue_18_http_ctx_to_typed_str_emits_dup_and_drop() {
    let input = r#"
I http reply
I http ctx_str
I http set_ctx_str

: guard_set:int req:handle
    @3 set_ctx_str $ req "user_id" sc "u-" "alice"

X : helper:int uid:str
    sl $ uid

M "guard" "guard_set"
: h_test:int req:handle
    L uid @2 ctx_str $ req "user_id"
    L n @1 helper $ uid
    @4 reply > req 200 "Content-Type: text/plain" $ uid
"#;
    let ir = compile_ir_module(input);
    let body = extract_fn_ir(&ir, "h_test__guarded");
    assert!(body.contains("call i64 @llm_dup("), "missing llm_dup at helper call site:\n{}", body);
    assert!(body.contains("call void @llm_drop("), "missing llm_drop on owned ctx local:\n{}", body);
}

#[test]
fn test_borrowed_values_emit_dup_for_owned_params() {
    let tmp = std::env::temp_dir().join("llmlang_issue18_ffi_test");
    let _ = std::fs::create_dir_all(&tmp);
    let _ = std::fs::write(tmp.join("ext.llmi"), "@ffi\n: peek 1 -> str x:int\n: peek_h 1 -> handle x:int\n");

    let input = r#"
I ext peek
I ext peek_h
I bytes from_str
# Row name:str
: take_str:int s:str
    sl $ s
: take_bytes:int b:bytes
    0
: take_handle:int h:handle
    0
: caller:int r:Row arg:int
    L s G $ r name 0
    L b @1 from_str G $ r name 0
    L f @1 peek_h $ arg
    . @1 take_str $ s
    . @1 take_str G $ r name 0
    . @1 take_bytes $ b
    . @1 take_handle > f
    @1 take_str @1 peek $ arg
"#;
    let context = Context::create();
    let mut parser = new_parser(Lexer::new(input), "borrow_test.llm".to_string());
    parser.import_paths.push(tmp.to_string_lossy().into_owned());
    let exprs = parser.parse_module().unwrap();
    let imp_params: std::collections::HashMap<_, _> = parser.imported_params.iter().map(|(s, (_, t))| (s.clone(), t.clone())).collect();
    let imp_returns: std::collections::HashMap<_, _> = parser.imported_returns.iter().map(|(s, (_, t))| (s.clone(), t.clone())).collect();
    llmlang::compiler::analysis::verify::verify_module_with(&exprs, "borrow_test.llm", &imp_params, &imp_returns).unwrap();
    let codegen = CodeGen::new(&context, "borrow_test.llm", llmlang::Config::default());
    codegen.register_component_imports(&parser.ffi_modules);
    codegen.register_imported_params(&parser.imported_params);
    codegen.register_imported_returns(&parser.imported_returns);
    for expr in &exprs {
        if let Expr::Shape(b) = expr {
            codegen.gen_shape(&b.0, &b.1, &b.3, b.2);
        }
    }
    codegen.analyze_module_types(&exprs);
    for expr in exprs {
        match expr {
            Expr::Import(b) => codegen.gen_import(&b.0, &b.1, b.2),
            Expr::Define(b) => { let (n, p, b, ex, rt) = *b; codegen.gen_function_typed(&n, p, &b, ex, rt, None).unwrap(); }
            _ => {}
        }
    }
    let _ = std::fs::remove_dir_all(&tmp);
    let ir = codegen.module.print_to_string().to_string();
    let caller_ir = extract_fn_ir(&ir, "caller");
    let dup_count = caller_ir.matches("call i64 @llm_dup(").count();
    assert_eq!(dup_count, 4, "expected 4 llm_dup calls in caller (1 for let-bound cell + 3 for borrowed args), got {}:\n{}", dup_count, caller_ir);
}

#[test]
fn test_scalars_skip_llm_dup_for_owned_params() {
    let input = r#"
: drop_str:int s:str
    0
: drop_handle:int h:handle
    0
: drop_int:int x:int
    ? = $ x 0 0 1
: ret_int:int
    7
: caller:int n:int
    . @1 drop_str 0
    . @1 drop_handle 0
    . @1 drop_int 42
    . @1 drop_int $ n
    . @1 drop_int + $ n 1
    @1 drop_int @0 ret_int
"#;
    let ir = compile_ir_module(input);
    let caller_ir = extract_fn_ir(&ir, "caller");
    assert!(!caller_ir.contains("llm_dup"), "unexpected llm_dup for provably scalar or null args:\n{}", caller_ir);
}

#[test]
fn test_soa_store_borrowed_cell_emits_dup_and_drop() {
    let input = r#"
# Box name:str
: copy_cells:int src:Box dst:Box
    L cell G $ src name 0
    . S $ dst name 0 $ cell
    . S $ dst name 0 G $ src name 0
    0
"#;
    let ir = compile_ir_module(input);
    let fn_ir = extract_fn_ir(&ir, "copy_cells");
    let dup_count = fn_ir.matches("call i64 @llm_dup(").count();
    let normal_drop_count: usize = fn_ir
        .split("\n\n")
        .filter(|bb| !bb.trim_start().starts_with("unwind_cleanup"))
        .map(|bb| bb.matches("call void @llm_drop(").count())
        .sum();
    assert_eq!(dup_count, 3, "expected 3 llm_dup calls (1 for let-bound cell + 2 for stores):\n{}", fn_ir);
    assert_eq!(normal_drop_count, 3, "expected 3 normal-path llm_drop calls (2 overwritten cells + 1 let drop):\n{}", fn_ir);
    assert!(!fn_ir.contains("llm_soa_adopt"), "unexpected llm_soa_adopt:\n{}", fn_ir);
}

#[test]
fn test_let_bound_borrow_emits_dup_and_drop() {
    let input = r#"
: uaf_move:int
    L s sc "a" "b"
    L t $ s
    . > s
    sl $ t
"#;
    let ir = compile_ir_module(input);
    let fn_ir = extract_fn_ir(&ir, "uaf_move");
    assert!(
        fn_ir.contains("call i64 @llm_dup("),
        "expected llm_dup when let-binding a borrowed value:\n{}",
        fn_ir
    );
}
