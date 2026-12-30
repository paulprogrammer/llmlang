use crate::common::*;
use inkwell::context::Context;
use llmlang::compiler::ast::Expr;
use llmlang::compiler::codegen::CodeGen;
use llmlang::compiler::lexer::Lexer;
use std::panic::{catch_unwind, AssertUnwindSafe};

#[test]
fn test_positive_soa_shape() {
    use llmlang::compiler::ast::FieldType;
    let context = Context::create();
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    codegen.gen_shape("Point", &["x".to_string(), "y".to_string()], &[FieldType::Int, FieldType::Int], false);
    let body = Expr::Get(
        Box::new(Expr::New("Point".to_string(), Box::new(Expr::Integer(10)))),
        "x".to_string(),
        Box::new(Expr::Integer(0)),
    );
    codegen.gen_function("get_x", vec![], &body, false, None).unwrap();
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("call ptr @llm_soa_alloc"));
}

#[test]
fn test_negative_shape_field_mismatch() {
    let context = Context::create();
    let input = "# Point x:int y:int\n: main:int\n  L p N Point 1\n  G $ p z 0\n";
    let mut parser = new_parser(Lexer::new(input), "test.llm".to_string());
    let codegen = CodeGen::new(&context, "test.llm", llmlang::Config::default());
    let exprs = parser.parse_module().unwrap();

    for expr in exprs {
        match expr {
            Expr::Shape(b) => {
                let (name, fields, exported, types) = *b;
                codegen.gen_shape(&name, &fields, &types, exported);
            }
            Expr::Define(b) => {
                let (name, params, body, exported, rt) = *b;
                let result = catch_unwind(AssertUnwindSafe(|| {
                    codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap();
                }));
                assert!(result.is_err());
            }
            _ => {}
        }
    }
}

#[test]
fn test_positive_json() {
    use llmlang::compiler::ast::FieldType;
    let context = Context::create();
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    codegen.gen_shape("User", &["id".to_string(), "age".to_string()], &[FieldType::Int, FieldType::Int], false);
    let input = "X : main:User L u N User 1 . jp $ ^0 ju \"{}\" \"User\"";
    let mut parser = new_parser(Lexer::new(input), "test.llm".to_string());
    if let Expr::Define(b) = parser.parse_module().unwrap()[0].clone() {
        let (name, params, body, exported, rt) = *b;
        codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap();
    }
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("call i64 @llm_pack"));
    assert!(ir.contains("call i64 @llm_unpack"));
}

#[test]
fn test_integration_json_filter() {
    use llmlang::compiler::ast::FieldType;
    let context = Context::create();
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    codegen.gen_shape("User", &["id".to_string(), "active".to_string()], &[FieldType::Int, FieldType::Int], false);
    let input = "X : is_active:int id:int active:int $ active\nX : main:User L u ju \"[]\" \"User\" flt > u is_active";
    let mut parser = new_parser(Lexer::new(input), "test.llm".to_string());
    let exprs = parser.parse_module().unwrap();
    codegen.analyze_module_types(&exprs);
    for expr in exprs {
        if let Expr::Define(b) = expr {
            let (n, p, b, exported, rt) = *b;
            codegen.gen_function_typed(&n, p, &b, exported, rt, None).unwrap();
        }
    }
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("call i64 @llm_unpack"));
    assert!(ir.contains("filter_copy_loop"));
    // The predicate runs while the frame owns the moved-in instance and the
    // result under construction, so a panic in it must release both: the
    // call is an invoke with a cleanup block (SPEC-panic-unwinding.md).
    assert!(ir.contains("invoke i64 @is_active"));
    assert!(ir.contains("landingpad"));
    assert!(ir.contains("personality ptr @__gcc_personality_v0"));
}

#[test]
fn test_soa_map_and_filter_errors() {
    let ir = compile_ir_module(
        "# Row v:f64\n: bump:f64 x:f64\n    + $ x 1.0\n: main:Row\n    L r N Row 2\n    map > r \"v\" bump\n",
    );
    assert!(
        (ir.contains("cpu_map") && ir.contains("sitofp"))
            || ir.contains("map_loop")
            || ir.contains("__llm_simd_map_"),
        "{}",
        ir
    );

    assert_eq!(
        module_error("# Row v:int\n: bump:int x:int\n    + $ x 1\n: main:Row\n    L r N Row 1\n    map > r \"missing\" bump\n").as_deref(),
        Some("E007")
    );
    assert_eq!(
        module_error("# Row v:int\n: main:Row\n    L r N Row 1\n    flt > r nope_pred\n").as_deref(),
        Some("E010")
    );
}

#[test]
fn test_json_field_llmi_roundtrip() {
    let lib_src = "\
X # Envelope id:str payload:json
X : wrap_meta:json raw:json
    $ raw
";
    let tmp = std::env::temp_dir().join(format!("llm_json_llmi_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let lib_llmi = tmp.join("envlib.llmi");

    let mut lib_parser = new_parser(Lexer::new(lib_src), "envlib.llm".to_string());
    let lib_exprs = lib_parser.parse_module().unwrap();
    llmlang::compiler::analysis::verify::verify_module(&lib_exprs, "envlib.llm").unwrap();

    let ctx = Context::create();
    let cg = CodeGen::new(&ctx, "envlib.llm", llmlang::Config::default());
    for e in &lib_exprs {
        if let Expr::Shape(b) = e {
            cg.gen_shape(&b.0, &b.1, &b.3, b.2);
        }
    }
    cg.analyze_module_types(&lib_exprs);
    for e in lib_exprs {
        if let Expr::Define(b) = e {
            let (n, p, b, ex, rt) = *b;
            cg.gen_function_typed(&n, p, &b, ex, rt, None).unwrap();
        }
    }
    let sig = cg.emit_signature_file();
    assert!(sig.contains("# Envelope id:str payload:json"), "missing :json field in .llmi:\n{}", sig);
    assert!(sig.contains(": wrap_meta 1 -> json raw:json"), "missing :json fn sig in .llmi:\n{}", sig);
    std::fs::write(&lib_llmi, &sig).unwrap();

    let client_src = "\
I envlib Envelope
I envlib wrap_meta
: main:int
    L e N envlib_Envelope 1
    . S $ e id 0 \"1\"
    . S $ e payload 0 @1 wrap_meta \"{\\\"k\\\":1}\"
    L out jpo > e 0
    sl > out
";
    let mut client_parser = new_parser(Lexer::new(client_src), "client.llm".to_string());
    client_parser.import_paths.push(tmp.to_string_lossy().into_owned());
    let client_exprs = client_parser.parse_module().unwrap();
    let imp_p: std::collections::HashMap<_, _> = client_parser.imported_params.iter().map(|(s, (_, t))| (s.clone(), t.clone())).collect();
    let imp_r: std::collections::HashMap<_, _> = client_parser.imported_returns.iter().map(|(s, (_, t))| (s.clone(), t.clone())).collect();
    llmlang::compiler::analysis::verify::verify_module_with(&client_exprs, "client.llm", &imp_p, &imp_r).unwrap();
    let _ = std::fs::remove_dir_all(&tmp);
}
