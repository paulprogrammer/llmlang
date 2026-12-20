#![cfg(feature = "codegen")]
use llmlang::compiler::lexer::{Lexer, Token};
use llmlang::compiler::parser::{Parser};
use llmlang::compiler::ast::{Expr};
use llmlang::compiler::codegen::{CodeGen};
use inkwell::context::Context;
use std::panic::{catch_unwind, AssertUnwindSafe};


fn new_parser(lexer: Lexer, filename: String) -> Parser {
    let constructor = llmlang::compiler::parser::Parser::new;
    constructor(lexer, filename).unwrap()
}

fn parse_expr(input: &str) -> Expr {
    new_parser(Lexer::new(input), "test.llm".to_string()).parse_expr().unwrap()
}

fn parse_module(input: &str) -> Vec<Expr> {
    new_parser(Lexer::new(input), "test.llm".to_string()).parse_module().unwrap()
}

#[test]
fn test_positive_math() {
    let context = Context::create();
    let input = "+ 1 2";
    let ast = parse_expr(input);
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    codegen.gen_function("main", vec![], &ast, false, None).unwrap();
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("add i64 1, 2") || ir.contains("ret i64 3"));
}

#[test]
fn test_positive_div() {
    let context = Context::create();
    let input = "/ 10 2";
    let ast = parse_expr(input);
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    codegen.gen_function("main", vec![], &ast, false, None).unwrap();
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("sdiv i64 10, 2") || ir.contains("ret i64 5"));
}

#[test]
fn test_positive_comparisons() {
    let context = Context::create();
    let input = "X : main:int x:int y:int < $ ^1 $ ^0";
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    if let Expr::Define(name, params, body, exported, rt) = parse_module(input)[0].clone() { codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap(); }
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("icmp slt i64 %0, %1"));
    assert!(ir.contains("zext i1") || ir.contains("zext i1 %lt to i64"));
}

#[test]
fn test_positive_bitwise() {
    let context = Context::create();
    let input = "X : main:int x:int y:int | & $ ^1 $ ^0 xor $ ^1 $ ^0";
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    if let Expr::Define(name, params, body, exported, rt) = parse_module(input)[0].clone() { codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap(); }
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("and i64 %0, %1"));
    assert!(ir.contains("xor i64 %0, %1"));
    assert!(ir.contains("or i64") || ir.contains("or i64 %and, %xor"));
}

#[test]
fn test_positive_debruijn() {
    let context = Context::create();
    let input = "X : add_one:int x:int + ^0 1";
    let ast = parse_expr(input);
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    if let Expr::Define(name, params, body, exported, rt) = ast { codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap(); }
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("define i64 @add_one(i64 %0)"));
}

#[test]
fn test_typed_shape_fields_parse_and_round_trip() {
    use llmlang::compiler::ast::FieldType;
    let src = "# Bill number:str vendor:str cents:money qty:int paid:bool fx:f64 scan:bytes";
    let expr = parse_expr(src);
    match &expr {
        Expr::Shape(name, fields, exported, types) => {
            assert_eq!(name, "Bill");
            assert_eq!(fields, &vec!["number", "vendor", "cents", "qty", "paid", "fx", "scan"]);
            assert!(!exported);
            assert_eq!(
                types,
                &vec![
                    FieldType::Str, FieldType::Str, FieldType::Money, FieldType::Int,
                    FieldType::Bool, FieldType::F64, FieldType::Bytes,
                ]
            );
        }
        other => panic!("expected a shape, got {:?}", other),
    }
    // The pretty printer writes the annotations back (semantic patching
    // re-parses its output).
    assert_eq!(format!("{}", llmlang::compiler::ast::display::PrettyExpr::new(&expr, 0)), src);
    // Untyped shape fields are rejected with E022.
    assert_eq!(module_error("# Point x y\n: main:int 0\n").as_deref(), Some("E022"));
}

#[test]
fn test_typed_shape_definition_still_follows() {
    // `y:int` then a newline and `: main:int`: the colon on `: main:int` starts the definition.
    let module = parse_module("# Point x:int y:int\n: main:int\n    0\n");
    assert!(matches!(&module[0], Expr::Shape(_, f, _, t) if f.len() == 2 && t.len() == 2));
    assert!(matches!(&module[1], Expr::Define(n, _, _, _, _) if n == "main"));
}

#[test]
fn test_typed_shape_interface_signature() {
    use llmlang::compiler::ast::FieldType;
    let sig = llmlang::compiler::parser::parse_signature("@ffi\n# Row id:int label:str\n: enabled 0 -> int\n").unwrap();
    assert_eq!(sig.shapes[0].0, "Row");
    assert_eq!(sig.shapes[0].1, vec!["id", "label"]);
    assert_eq!(sig.shapes[0].2, vec![FieldType::Int, FieldType::Str]);
    // Untyped or unknown field types in `.llmi` are rejected with E022.
    assert_eq!(llmlang::compiler::parser::parse_signature("# Bad x:decimal\n").err().as_deref(), Some("E022"));
    assert_eq!(llmlang::compiler::parser::parse_signature("# Bad x\n").err().as_deref(), Some("E022"));
}

#[test]
fn test_typed_params_parse_and_round_trip() {
    use llmlang::compiler::ast::{FieldType, ParamType};
    let module = parse_module("# Bill number:str cents:money\n: late_fee:int b:Bill days:int memo:str note:str\n    0\n");
    match &module[1] {
        Expr::Define(name, params, _, _, _) => {
            assert_eq!(name, "late_fee");
            let types: Vec<ParamType> = params.iter().map(|p| p.ty.clone()).collect();
            assert_eq!(
                types,
                vec![
                    ParamType::Shape("Bill".to_string()),
                    ParamType::Kind(FieldType::Int),
                    ParamType::Kind(FieldType::Str),
                    ParamType::Kind(FieldType::Str),
                ]
            );
            assert_eq!(params[0].shape(), Some("Bill"));
            assert_eq!(params[2].kind(), Some(FieldType::Str));
            assert!(params[2].ty.callee_drops());
            assert!(!params[1].ty.callee_drops());
            assert!(!params[0].ty.callee_drops());
        }
        other => panic!("expected a definition, got {:?}", other),
    }
    // Semantic patching re-parses the pretty printer's output.
    let printed = format!("{}", llmlang::compiler::ast::display::PrettyExpr::new(&module[1], 0));
    assert!(printed.starts_with(": late_fee:int b:Bill days:int memo:str note:str"), "{}", printed);
    // Typed and expanded together: the type comes first, then the backtick.
    let module = parse_module(": twice:int n:int`\n    + $ n $ n\n");
    match &module[0] {
        Expr::Define(_, params, _, _, _) => {
            assert!(params[0].expand);
            assert_eq!(params[0].kind(), Some(FieldType::Int));
        }
        other => panic!("expected a definition, got {:?}", other),
    }
}

#[test]
fn test_typed_params_errors() {
    // Unknown type name: E022 (lowercase names are not shapes).
    assert_eq!(module_error(": fx:money cents:money rate:float\n    0\n").as_deref(), Some("E022"));
    // Missing parameter or return type: E022.
    assert_eq!(module_error(": post:int cents\n    $ cents\n").as_deref(), Some("E022"));
    assert_eq!(module_error(": post cents:int\n    $ cents\n").as_deref(), Some("E022"));
    // Unknown shape: E006.
    assert_eq!(module_error(": f:int r:Reciept\n    0\n").as_deref(), Some("E006"));
    // A str argument to a money parameter: E024.
    assert_eq!(module_error(": post:money cents:money\n    $ cents\n: main:int\n    @1 post \"12.50\"\n").as_deref(), Some("E024"));
}

#[test]
fn test_typed_params_interface_signature() {
    use llmlang::compiler::ast::{FieldType, ParamType};
    let sig = llmlang::compiler::parser::parse_signature(
        "# Bill number:str cents:money\n: bill_total 2 -> money b:Bill n:int\n: memo_len 1 -> int memo:str\n",
    ).unwrap();
    assert_eq!(sig.params.get("bill_total"), Some(&vec![ParamType::Shape("Bill".into()), ParamType::Kind(FieldType::Int)]));
    assert_eq!(sig.params.get("memo_len"), Some(&vec![ParamType::Kind(FieldType::Str)]));
    assert_eq!(sig.returns.get("bill_total"), Some(&ParamType::Kind(FieldType::Money)));
    assert_eq!(sig.returns.get("memo_len"), Some(&ParamType::Kind(FieldType::Int)));
    // Missing return type, missing parameter types, or partial parameter lists are rejected with E022.
    assert_eq!(llmlang::compiler::parser::parse_signature(": legacy 2\n").err().as_deref(), Some("E022"));
    assert_eq!(llmlang::compiler::parser::parse_signature(": partial 2 -> int a:int\n").err().as_deref(), Some("E022"));
    assert_eq!(llmlang::compiler::parser::parse_signature(": old 1 -> str a:_\n").err().as_deref(), Some("E022"));
}

#[test]
fn test_typed_params_checked_across_modules() {
    use llmlang::compiler::ast::{FieldType, ParamType};
    use std::collections::HashMap;
    // What the parser records for `I lib_ap memo_len` / `I lib_ap bill_total`.
    let mut imported: HashMap<String, Vec<ParamType>> = HashMap::new();
    imported.insert("memo_len".into(), vec![ParamType::Kind(FieldType::Str)]);
    imported.insert("bill_total".into(), vec![ParamType::Shape("lib_ap_Bill".into()), ParamType::Kind(FieldType::Int)]);
    let mut imported_returns: HashMap<String, ParamType> = HashMap::new();
    imported_returns.insert("memo_len".into(), ParamType::Kind(FieldType::Int));
    imported_returns.insert("bill_total".into(), ParamType::Kind(FieldType::Money));
    let check = |src: &str| {
        let mut parser = new_parser(Lexer::new(src), "test.llm".to_string());
        let mut exprs = parser.parse_module().expect("parses");
        exprs.insert(0, Expr::Import("lib_ap".into(), "memo_len".into(), 1));
        exprs.insert(0, Expr::Import("lib_ap".into(), "bill_total".into(), 2));
        exprs.insert(0, Expr::Shape("lib_ap_Bill".into(), vec!["number".into()], false, vec![FieldType::Str]));
        llmlang::compiler::analysis::verify::verify_module_with(&exprs, "test.llm", &imported, &imported_returns).err().map(|e| e.code)
    };
    assert_eq!(check(": main:int\n    @1 memo_len \"remit INV-7731\"\n"), None);
    assert_eq!(check(": main:int\n    @1 memo_len 99000000000\n").as_deref(), Some("E024"));
    assert_eq!(check("# Vendor id:int\n: main:int\n    @2 bill_total N Vendor 1 1\n").as_deref(), Some("E024"));
    assert_eq!(check(": main:int\n    . @2 bill_total N lib_ap_Bill 1 1\n    0\n"), None);
}

#[test]
fn test_field_type_compatibility() {
    use llmlang::compiler::ast::FieldType::*;
    assert!(Money.accepts(Int) && Int.accepts(Money));
    assert!(Bool.accepts(Int) && Int.accepts(Bool));
    assert!(!Str.accepts(Int) && !Int.accepts(Str));
    assert!(!Int.accepts(F64) && !F64.accepts(Int));
    assert!(!Bytes.accepts(Str) && !Str.accepts(Bytes));
    assert!(!Money.accepts(Str));
}

#[test]
fn test_positive_soa_shape() {
    use llmlang::compiler::ast::FieldType;
    let context = Context::create();
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    codegen.gen_shape("Point", &["x".to_string(), "y".to_string()], &[FieldType::Int, FieldType::Int], false);
    let body = Expr::Get(
        Box::new(Expr::New("Point".to_string(), Box::new(Expr::Integer(10)))),
        "x".to_string(),
        Box::new(Expr::Integer(0))
    );
    codegen.gen_function("get_x", vec![], &body, false, None).unwrap();
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("call ptr @llm_soa_alloc"));
}

#[test]
fn test_positive_move_borrow() {
    let context = Context::create();
    let input = "X : test:int x:int + $ ^0 > ^0"; 
    let ast = parse_expr(input);
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    if let Expr::Define(name, params, body, exported, rt) = ast { codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap(); }
}

#[test]
fn test_negative_double_move() {
    let context = Context::create();
    let input = "X : test:int x:int + > ^0 > ^0";
    let ast = parse_expr(input);
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    if let Expr::Define(name, params, body, _, rt) = ast {
        let result = catch_unwind(AssertUnwindSafe(|| {
            codegen.gen_function_typed(&name, params, &body, false, rt, None).unwrap();
        }));
        assert!(result.is_err());
    }
}

#[test]
fn test_positive_let() {
    let context = Context::create();
    let input = "X : test:int x:int L y + ^0 1 > ^0"; 
    let ast = parse_expr(input);
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    if let Expr::Define(name, params, body, exported, rt) = ast { codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap(); }
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("add i64 %0, 1"));
}

#[test]
fn test_positive_recursion() {
    let context = Context::create();
    let input = "X : fact:int n:int ? ^0 * $ ^0 @ fact - > ^0 1 > ^0";
    let ast = parse_expr(input);
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    if let Expr::Define(name, params, body, exported, rt) = ast { codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap(); }
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("call i64 @fact"));
}

#[test]
fn test_positive_expansion() {
    use llmlang::compiler::ast::FieldType;
    let context = Context::create();
    let input = "X : poly:int obj:Point` G $ ` obj x 0";
    let ast = parse_expr(input);
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    codegen.gen_shape("Point", &["x".to_string()], &[FieldType::Int], false);
    if let Expr::Define(name, params, body, exported, rt) = ast { codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap(); }
    let call_input = "@ poly N Point 1";
    let call_ast = parse_expr(call_input);
    codegen.gen_function("wrapper", vec![], &call_ast, false, None).unwrap();
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("call ptr @llm_soa_alloc"));
}

#[test]
fn test_positive_export_sig() {
    let context = Context::create();
    let input = "X # Point x:int y:int\nX : add_x:int obj:Point` G $ ` obj x 0";
    let mut parser = new_parser(Lexer::new(input), "test.llm".to_string());
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    let exprs = parser.parse_module().unwrap();
    for expr in &exprs {
        if let Expr::Shape(n, f, exported, t) = expr {
            codegen.gen_shape(n, f, t, *exported);
        }
    }
    codegen.analyze_module_types(&exprs);
    for expr in exprs {
        match expr {
            Expr::Define(n, p, b, exported, rt) => { codegen.gen_function_typed(&n, p, &b, exported, rt, None).unwrap(); },
            _ => {}
        }
    }
    let sig = codegen.emit_signature_file();
    assert!(sig.contains("# Point x:int y:int"), "{}", sig);
    assert!(sig.contains(": add_x 1 -> int obj:Point"), "{}", sig);
}

#[test]
fn test_positive_fingerprint() {
    let input1 = "X : f1:int x:int + > ^0 1";
    let input2 = "X : f2:int y:int + > ^0 1";
    let input3 = "X : f3:int x:int * > ^0 2";

    let mut parser1 = new_parser(Lexer::new(input1), "test1.llm".to_string());
    let ast1 = parser1.parse_expr().unwrap();
    let mut parser2 = new_parser(Lexer::new(input2), "test2.llm".to_string());
    let ast2 = parser2.parse_expr().unwrap();
    let mut parser3 = new_parser(Lexer::new(input3), "test3.llm".to_string());
    let ast3 = parser3.parse_expr().unwrap();

    let fp1 = ast1.structural_fingerprint();
    let fp2 = ast2.structural_fingerprint();
    let fp3 = ast3.structural_fingerprint();

    assert_eq!(fp1, fp2);
    assert_ne!(fp1, fp3);
}

#[test]
fn test_positive_import() {
    let context = Context::create();
    let input = "I math sin\nX : test:int x:int @ sin ^0";
    
    // Create a dummy .llmi file for the test
    let _ = std::fs::write("math.llmi", "@ffi\n: sin 1 -> int x:int\n");
    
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
            Expr::Define(n, p, b, exported, rt) => { codegen.gen_function_typed(&n, p, &b, exported, rt, None).unwrap(); },
            _ => {}
        }
    }
    
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("declare i64 @math_sin(i64)"));
    assert!(ir.contains("call i64 @math_sin(i64 %0)"));
    
    // Cleanup
    let _ = std::fs::remove_file("math.llmi");
}

#[test]
fn test_positive_multi_arity_parsing() {
    let input = "@2 add2 1 2";
    let mut parser = new_parser(Lexer::new(input), "test.llm".to_string());
    let ast = parser.parse_expr().unwrap();
    if let Expr::Apply(func, args) = ast {
        if let Expr::Identifier(name) = *func {
            assert_eq!(name, "add2");
        } else {
            panic!("Expected identifier");
        }
        assert_eq!(args.len(), 2);
    } else {
        panic!("Expected Apply");
    }
}

#[test]
fn test_positive_multi_arity_codegen() {
    let context = Context::create();
    let input = "X : add2:int x:int y:int + ^1 ^0\nX : main:int @2 add2 10 20";
    let mut parser = new_parser(Lexer::new(input), "test.llm".to_string());
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    
    let exprs = parser.parse_module().unwrap();
    codegen.analyze_module_types(&exprs);
    for expr in exprs {
        match expr {
            Expr::Define(name, params, body, exported, rt) => { codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap(); }
            _ => {}
        }
    }
    
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("define i64 @add2(i64 %0, i64 %1)"));
    assert!(ir.contains("call i64 @add2(i64 10, i64 20)"));
}

#[test]
fn test_positive_nested_multi_arity() {
    let context = Context::create();
    let input = "X : f:int x:int y:int z:int + ^2 * ^1 ^0\nX : main:int @3 f 1 2 3";
    let mut parser = new_parser(Lexer::new(input), "test.llm".to_string());
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    
    let exprs = parser.parse_module().unwrap();
    codegen.analyze_module_types(&exprs);
    for expr in exprs {
        match expr {
            Expr::Define(name, params, body, exported, rt) => { codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap(); }
            _ => {}
        }
    }
    
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("define i64 @f(i64 %0, i64 %1, i64 %2)"));
    assert!(ir.contains("call i64 @f(i64 1, i64 2, i64 3)"));
}

#[test]
fn test_positive_fingerprint_arity() {
    let input1 = ": f1:int x:int @ g ^0";
    let input2 = ": f2:int x:int y:int @2 g ^1 ^0";

    let mut parser1 = new_parser(Lexer::new(input1), "test1.llm".to_string());
    let ast1 = parser1.parse_expr().unwrap();
    let mut parser2 = new_parser(Lexer::new(input2), "test2.llm".to_string());
    let ast2 = parser2.parse_expr().unwrap();

    let fp1 = ast1.structural_fingerprint();
    let fp2 = ast2.structural_fingerprint();

    assert_ne!(fp1, fp2);
    assert!(fp1.contains("@1"));
    assert!(fp2.contains("@2"));
}

#[test]
fn test_positive_string_literals() {
    use llmlang::compiler::ast::{FieldType, ParamType};
    let context = Context::create();
    let input = "\"hello world\"";
    let mut parser = new_parser(Lexer::new(input), "test.llm".to_string());
    let ast = parser.parse_expr().unwrap();
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    codegen.gen_function_typed("main", vec![], &ast, false, ParamType::Kind(FieldType::Str), None).unwrap();
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("str_const"));
}

#[test]
fn test_positive_string_ops() {
    let context = Context::create();
    let input = "X : main:str sc \"a\" \"b\"";
    let mut parser = new_parser(Lexer::new(input), "test.llm".to_string());
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    if let Expr::Define(name, params, body, exported, rt) = parser.parse_module().unwrap()[0].clone() { codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap(); }
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("call i64 @llm_cat"));
}

#[test]
fn test_positive_regex() {
    let context = Context::create();
    let input = "X : main:bool sr \"hello\" \"h.*o\"";
    let mut parser = new_parser(Lexer::new(input), "test.llm".to_string());
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    if let Expr::Define(name, params, body, exported, rt) = parser.parse_module().unwrap()[0].clone() { codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap(); }
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("call i64 @llm_reg"));
}

#[test]
fn test_positive_system_ops() {
    let context = Context::create();
    let input = "I io stdin\nX : main:int L s ( @0 stdin 0";
    let mut parser = new_parser(Lexer::new(input), "test.llm".to_string());
    let exprs = parser.parse_module().unwrap();
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    codegen.register_component_imports(&parser.ffi_modules);
    codegen.register_imported_params(&parser.imported_params);
    codegen.register_imported_returns(&parser.imported_returns);
    codegen.analyze_module_types(&exprs);
    for expr in exprs {
        match expr {
            Expr::Import(m, s, a) => codegen.gen_import(&m, &s, a),
            Expr::Define(name, params, body, exported, rt) => { codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap(); }
            _ => {}
        }
    }
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("call i64 @llm_read"));
    assert!(ir.contains("call void @llm_drop"));
}

#[test]
fn test_positive_split_op() {
    let context = Context::create();
    let input = "X : main:str sp \"a,b,c\" \",\" 1";
    let mut parser = new_parser(Lexer::new(input), "test.llm".to_string());
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    if let Expr::Define(name, params, body, exported, rt) = parser.parse_module().unwrap()[0].clone() { codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap(); }
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("call i64 @llm_split"));
}

#[test]
fn test_positive_auto_parallelism() {
    std::thread::Builder::new().stack_size(8 * 1024 * 1024).spawn(|| {
        let context = Context::create();
        // Threshold is 10. Each '+' adds 5 complexity. 30 nested '+' will be > 10.
        let mut input = "X : main:int x:int ".to_string();
        for _ in 0..30 { input.push_str("+ "); }
        input.push_str("$ ^0 ");
        for _ in 0..30 { input.push_str("1 "); }
        let mut parser = new_parser(Lexer::new(&input), "test.llm".to_string());
        let codegen = CodeGen::new(&context, "test", llmlang::Config { parallel_threshold: 10, ..llmlang::Config::default() });
        if let Expr::Define(name, params, body, exported, rt) = parser.parse_module().unwrap()[0].clone() { codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap(); }
        let ir = codegen.module.print_to_string().to_string();
        assert!(ir.contains("define i64 @parallel_task") || ir.contains("llm_fork"));
    }).unwrap().join().unwrap();
}

#[test]
fn test_positive_temporal() {
    let context = Context::create();
    let input = "X : main:int L t tn L y tg $ ^0 0 ts > ^0 1 1 0 0 0";
    let mut parser = new_parser(Lexer::new(input), "test.llm".to_string());
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    if let Expr::Define(name, params, body, exported, rt) = parser.parse_module().unwrap()[0].clone() { codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap(); }
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("call i64 @llm_tai_now"));
    assert!(ir.contains("call i64 @llm_tai_get"));
    assert!(ir.contains("call i64 @llm_tai_set"));
}

#[test]
fn test_positive_env() {
    let context = Context::create();
    let input = "X : main:str env \"HOME\"";
    let mut parser = new_parser(Lexer::new(input), "test.llm".to_string());
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    if let Expr::Define(name, params, body, exported, rt) = parser.parse_module().unwrap()[0].clone() { codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap(); }
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("call i64 @llm_getenv"));
}

#[test]
fn test_positive_json() {
    use llmlang::compiler::ast::FieldType;
    let context = Context::create();
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    codegen.gen_shape("User", &["id".to_string(), "age".to_string()], &[FieldType::Int, FieldType::Int], false);
    let input = "X : main:User L u N User 1 . jp $ ^0 ju \"{}\" \"User\"";
    let mut parser = new_parser(Lexer::new(input), "test.llm".to_string());
    if let Expr::Define(name, params, body, exported, rt) = parser.parse_module().unwrap()[0].clone() { codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap(); }
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("call i64 @llm_pack"));
    assert!(ir.contains("call i64 @llm_unpack"));
}

#[test]
fn test_positive_money() {
    let context = Context::create();
    let input = "X : main:str x:money y:money %str %+ $ ^1 $ ^0";
    let mut parser = new_parser(Lexer::new(input), "test.llm".to_string());
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    let exprs = parser.parse_module().unwrap();
    if let Expr::Define(name, params, body, exported, rt) = exprs[0].clone() { codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap(); }
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("call i64 @llm_money_format"));
    assert!(ir.contains("add i64") || ir.contains("add i64 %0, %1"));
}

#[test]
fn test_positive_trap() {
    let context = Context::create();
    let input = "X : main:int ^ ! \"fail\" 42";
    let mut parser = new_parser(Lexer::new(input), "test.llm".to_string());
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    let exprs = parser.parse_module().unwrap();
    if let Expr::Define(name, params, body, exported, rt) = exprs[0].clone() { codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap(); }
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
    if let Expr::Define(name, params, body, exported, rt) = exprs[0].clone() { codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap(); }
    let ir = codegen.module.print_to_string().to_string();
    // Should have multiple trap sub-functions
    assert!(ir.contains("trap_try_") && ir.contains("trap_fallback_"));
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
        match expr {
            Expr::Define(n, p, b, exported, rt) => { codegen.gen_function_typed(&n, p, &b, exported, rt, None).unwrap(); },
            _ => {}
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
fn test_unwinding_calls_only_where_the_frame_owns_something() {
    let context = Context::create();
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    // check: owns nothing when it calls verify, so a plain call.
    // post: owns memo (a fresh string) across the call to verify, so an
    // invoke whose cleanup releases memo and resumes the unwind.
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
    // verify panics while it owns nothing: llm_panic stays a plain call.
    let verify = body("verify");
    assert!(verify.contains("call void @llm_panic") && !verify.contains("invoke"), "verify: {}", verify);
}

#[test]
fn test_analysis_dfe() {
    let input = ": used:int x:int + $ x 1\n: unused:int y:int * $ y 2\n: main:int @ used 10";
    let mut parser = new_parser(Lexer::new(input), "test.llm".to_string());
    let mut exprs = parser.parse_module().unwrap();
    
    use llmlang::compiler::analysis::prune_dead_code;
    exprs = prune_dead_code(exprs);
    
    // Check that 'unused' was removed
    let names: Vec<String> = exprs.iter().filter_map(|e| {
        if let Expr::Define(n, _, _, _, _) = e { Some(n.clone()) } else { None }
    }).collect();
    
    assert!(names.contains(&"used".to_string()));
    assert!(names.contains(&"main".to_string()));
    assert!(!names.contains(&"unused".to_string()));
}

#[test]
fn test_analysis_dfe_map_filter() {
    let input = "X # Data val:int\n: add_one:int x:int + $ x 1\n: keep_even:int x:int gt $ x 2\n: main:int L data N Data 10 L mapped map $ data \"val\" add_one L filtered flt $ mapped keep_even 0";
    let mut parser = new_parser(Lexer::new(input), "test.llm".to_string());
    let mut exprs = parser.parse_module().unwrap();
    
    use llmlang::compiler::analysis::prune_dead_code;
    exprs = prune_dead_code(exprs);
    
    let names: Vec<String> = exprs.iter().filter_map(|e| {
        if let Expr::Define(n, _, _, _, _) = e { Some(n.clone()) } else { None }
    }).collect();
    
    assert!(names.contains(&"add_one".to_string()), "add_one should be kept");
    assert!(names.contains(&"keep_even".to_string()), "keep_even should be kept");
    assert!(names.contains(&"main".to_string()));
}




#[test]
fn test_integration_complex_fault_tolerance() {
    let context = Context::create();
    // Recursive loop with nested traps and parallelism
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
            Expr::Define(n, p, b, exported, rt) => { codegen.gen_function_typed(&n, p, &b, exported, rt, None).unwrap(); },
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
    // Function that parallelizes its recursive call using a borrow
    let input = "X : main:int x:int ? $ x + 1 @ main - $ x 1 0";
    let mut parser = new_parser(Lexer::new(input), "test.llm".to_string());
    let codegen = CodeGen::new(&context, "test", llmlang::Config { parallel_threshold: 1, ..llmlang::Config::default() });
    let exprs = parser.parse_module().unwrap();
    codegen.analyze_module_types(&exprs);
    if let Expr::Define(name, params, body, exported, rt) = exprs[0].clone() { codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap(); }
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("call i64 @llm_fork"));
}

#[test]
fn test_esoteric_parallel_inside_trap() {
    let context = Context::create();
    // A trap containing a heavy pure expression (which should fork)
    let mut input = "X : main:int ^ ".to_string();
    for _ in 0..10 { input.push_str("+ "); }
    input.push_str("1 ");
    for _ in 0..10 { input.push_str("1 "); }
    input.push_str("42");
    
    let mut parser = new_parser(Lexer::new(&input), "test.llm".to_string());
    let codegen = CodeGen::new(&context, "test", llmlang::Config { parallel_threshold: 1, ..llmlang::Config::default() });
    let exprs = parser.parse_module().unwrap();
    codegen.analyze_module_types(&exprs);
    if let Expr::Define(name, params, body, exported, rt) = exprs[0].clone() { codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap(); }
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("define i64 @trap_try_"));
    assert!(ir.contains("define i64 @parallel_task_"));
}


#[test]
fn test_esoteric_multi_move_error() {
    let context = Context::create();
    // Attempting to move a borrowed variable inside a trap (E016)
    let input = "X : main:int x:int ^ > x $ x";
    let mut parser = new_parser(Lexer::new(input), "test.llm".to_string());
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    let exprs = parser.parse_module().unwrap();
    if let Expr::Define(name, params, body, _, rt) = exprs[0].clone() {
        let result = catch_unwind(AssertUnwindSafe(|| {
            codegen.gen_function_typed(&name, params, &body, false, rt, None).unwrap();
        }));
        assert!(result.is_err());
        // Verify it was E016 if possible (catch_unwind doesn't give the panic message easily but we know it panics)
    }
}


#[test]
fn test_negative_import_missing_module() {
    let input = "I non_existent_module some_symbol";
    let mut parser = new_parser(Lexer::new(input), "test.llm".to_string());
    let result = catch_unwind(AssertUnwindSafe(|| {
        parser.parse_module().unwrap()
    }));
    assert!(result.is_err());
}

#[test]
fn test_negative_import_missing_symbol() {
    use std::fs::File;
    use std::io::Write;
    let sig_content = ": existing_symbol 1 -> int x:int\n";
    let sig_path = "temp_lib.llmi";
    let mut file = File::create(sig_path).unwrap();
    file.write_all(sig_content.as_bytes()).unwrap();

    let input = "I temp_lib missing_symbol";
    let mut parser = new_parser(Lexer::new(input), "test.llm".to_string());
    let result = catch_unwind(AssertUnwindSafe(|| {
        parser.parse_module().unwrap()
    }));
    
    let _ = std::fs::remove_file(sig_path);
    assert!(result.is_err());
}

#[test]
fn test_positive_import_search_path() {
    use std::fs::{create_dir_all, File, remove_dir_all};
    use std::io::Write;
    
    let temp_dir = "temp_import_dir";
    create_dir_all(temp_dir).unwrap();
    
    let sig_content = ": existing_symbol 2 -> int a:int b:int\n";
    let sig_path = format!("{}/temp_lib2.llmi", temp_dir);
    let mut file = File::create(sig_path).unwrap();
    file.write_all(sig_content.as_bytes()).unwrap();

    let input = "I temp_lib2 existing_symbol";
    let mut parser = new_parser(Lexer::new(input), "test.llm".to_string());
    parser.import_paths.push(temp_dir.to_string());
    
    let exprs = parser.parse_module().unwrap();
    
    let _ = remove_dir_all(temp_dir);

    assert_eq!(exprs.len(), 1);
    if let Expr::Import(module, symbol, arity) = &exprs[0] {
        assert_eq!(module, "temp_lib2");
        assert_eq!(symbol, "existing_symbol");
        assert_eq!(*arity, 2);
    } else {
        panic!("Expected Expr::Import");
    }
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
            Expr::Shape(name, fields, exported, types) => {
                codegen.gen_shape(&name, &fields, &types, exported);
            }
            Expr::Define(name, params, body, exported, rt) => {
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
fn test_positive_namespaced_codegen() {
    let context = Context::create();
    let input = "X : area:int width:int height:int\n  * $ width $ height\n";
    let mut parser = new_parser(Lexer::new(input), "lib_geometry.llm".to_string());
    let codegen = CodeGen::new(&context, "lib_geometry.llm", llmlang::Config::default());
    let exprs = parser.parse_module().unwrap();
    codegen.analyze_module_types(&exprs);
    
    for expr in exprs {
        match expr {
            Expr::Define(name, params, body, exported, rt) => {
                codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap();
            }
            _ => {}
        }
    }
    
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("define i64 @lib_geometry_area"));
}

struct MockResolver;
impl llmlang::compiler::parser::SignatureResolver for MockResolver {
    fn resolve(&self, module: &str, _import_paths: &[String], _filename: &str) -> Result<String, String> {
        if module == "math" {
            Ok(": sin 1 -> f64 x:f64\n# Point x:int y:int\n".to_string())
        } else {
            Err("E017".to_string())
        }
    }
}

#[test]
fn test_custom_signature_resolver() {
    let input = "I math sin";
    let mut parser = new_parser(Lexer::new(input), "test.llm".to_string());
    parser.resolver = Box::new(MockResolver);
    let exprs = parser.parse_module().unwrap();
    assert_eq!(exprs.len(), 1);
    if let Expr::Import(module, symbol, arity) = &exprs[0] {
        assert_eq!(module, "math");
        assert_eq!(symbol, "sin");
        assert_eq!(*arity, 1);
    } else {
        panic!("Expected Expr::Import");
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
fn test_negative_self_hosted() {
    let negative_dir = "tests/lang/negative";
    let entries = std::fs::read_dir(negative_dir).unwrap();
    let context = Context::create();
    
    for entry in entries {
        let entry = entry.unwrap();
        let path = entry.path();
        let path_str = path.to_str().unwrap().to_string();
        let content = std::fs::read_to_string(&path).unwrap();
        
        let mut compiles = true;
        
        let lexer = Lexer::new(&content);
        if let Ok(mut parser) = Parser::new(lexer, path_str.clone()) {
            if let Ok(expressions) = parser.parse_module() {
                let imp_params: std::collections::HashMap<_, _> = parser.imported_params.iter().map(|(s, (_, t))| (s.clone(), t.clone())).collect();
                let imp_returns: std::collections::HashMap<_, _> = parser.imported_returns.iter().map(|(s, (_, t))| (s.clone(), t.clone())).collect();
                let verified = llmlang::compiler::analysis::verify::verify_module_with(&expressions, &path_str, &imp_params, &imp_returns).is_ok();
                let expressions = llmlang::compiler::analysis::prune_dead_code(expressions);
                if verified {
                    let codegen = CodeGen::new(&context, &path_str, llmlang::Config::default());
                    codegen.register_component_imports(&parser.ffi_modules);
                    codegen.register_imported_params(&parser.imported_params);
                    codegen.register_imported_returns(&parser.imported_returns);
                    codegen.analyze_module_types(&expressions);
                    for expr in expressions {
                        match expr {
                            Expr::Shape(name, fields, exported, types) => {
                                codegen.gen_shape(&name, &fields, &types, exported);
                            }
                            Expr::Define(name, params, body, exported, ret_ty) => {
                                if codegen.gen_function_typed(&name, params, &body, exported, ret_ty, None).is_err() {
                                    compiles = false;
                                    break;
                                }
                            }
                            Expr::Import(module, symbol, arity) => {
                                codegen.gen_import(&module, &symbol, arity);
                            }
                            _ => {}
                        }
                    }
                } else {
                    compiles = false;
                }
            } else {
                compiles = false;
            }
        } else {
            compiles = false;
        }
        
        assert!(!compiles, "Negative test {} compiled successfully, but was expected to fail", path_str);
    }
}




fn module_error(input: &str) -> Option<String> {
    let mut parser = new_parser(Lexer::new(input), "test.llm".to_string());
    match parser.parse_module() {
        Err(e) => Some(e.code),
        Ok(exprs) => {
            let imp_params: std::collections::HashMap<_, _> = parser.imported_params.iter().map(|(s, (_, t))| (s.clone(), t.clone())).collect();
            let imp_returns: std::collections::HashMap<_, _> = parser.imported_returns.iter().map(|(s, (_, t))| (s.clone(), t.clone())).collect();
            llmlang::compiler::analysis::verify::verify_module_with(&exprs, "test.llm", &imp_params, &imp_returns).err().map(|e| e.code)
        }
    }
}

#[test]
fn test_negative_literals_lex_as_numbers() {
    let mut lexer = Lexer::new("-1 -2.5 - 5 3 -0");
    assert_eq!(lexer.next_token().unwrap(), Token::Integer(-1));
    assert_eq!(lexer.next_token().unwrap(), Token::Float(-2.5));
    assert_eq!(lexer.next_token().unwrap(), Token::Sub);
    assert_eq!(lexer.next_token().unwrap(), Token::Integer(5));
    assert_eq!(lexer.next_token().unwrap(), Token::Integer(3));
    assert_eq!(lexer.next_token().unwrap(), Token::Integer(0));
}

#[test]
fn test_negative_literal_in_comparison_parses() {
    assert_eq!(module_error(": f:int n:int\n    ? = $ n -1\n        7\n        9\n\n: main:int\n    0\n"), None);
}

#[test]
fn test_definition_inside_body_is_rejected() {
    // `- 1` swallows the 7; the if then reads `: main` as its else branch.
    assert_eq!(module_error(": f:int n:int\n    ? = $ n - 1\n        7\n        9\n\n: main:int\n    0\n"), Some("E001".to_string()));
    // So does a call that declares more arguments than are written.
    assert_eq!(module_error(": g:int a:int b:int c:int\n    + $ a $ b\n\n: f:int n:int\n    @3 g $ n 1\n\n: main:int\n    0\n"), Some("E001".to_string()));
}

#[test]
fn test_uncalled_function_is_verified() {
    let src = "# Bill cents:money\n\n: late_fee:money b:Bill\n    G $ b amount 0\n\n: main:int\n    0\n";
    assert_eq!(module_error(src), Some("E007".to_string()));
    let src = ": twice:int x:int\n    . > x > x\n\n: main:int\n    0\n";
    assert_eq!(module_error(src), Some("E005".to_string()));
}

#[test]
fn test_cpu_selection() {
    use inkwell::targets::TargetMachine;
    use llmlang::compiler::targets::select;
    // Default baseline: x86-64-v3 on x86_64 (datacenter AVX2/FMA baseline),
    // generic on other architectures, with no host-specific feature flags.
    let default = select(None, None).unwrap();
    let expected_default = if cfg!(target_arch = "x86_64") { "x86-64-v3" } else { "generic" };
    assert_eq!(default.cpu, expected_default);
    assert_eq!(default.features, "");
    // Explicit `--cpu native` opts in to the build machine's CPU and features.
    // Virtualized arm64 runners can report "generic", so compare against LLVM directly.
    let explicit_native = select(None, Some("native")).unwrap();
    assert_eq!(explicit_native.cpu, TargetMachine::get_host_cpu_name().to_str().unwrap_or("generic"));
    assert_eq!(explicit_native.features, TargetMachine::get_host_cpu_features().to_str().unwrap_or(""));
    // A named baseline drops the host feature string, so the binary runs on
    // any CPU of that level (older pre-Haswell hosts, valgrind).
    let v2 = select(None, Some("x86-64-v2")).unwrap();
    assert_eq!(v2.cpu, "x86-64-v2");
    assert_eq!(v2.features, "");
    // "native" describes the build machine: meaningless for a cross build.
    let cross_target = if cfg!(all(target_arch = "aarch64", target_os = "linux")) {
        "x86_64-unknown-linux-gnu"
    } else {
        "aarch64-unknown-linux-gnu"
    };
    let err = select(Some(cross_target), Some("native")).err().unwrap();
    assert!(err.starts_with("E021"), "{}", err);
    // Cross builds default to x86-64-v3 on x86_64 and generic on aarch64.
    assert_eq!(select(Some("aarch64-unknown-linux-gnu"), None).unwrap().cpu, "generic");
    assert_eq!(select(Some("aarch64-unknown-linux-gnu"), Some("neoverse-n1")).unwrap().cpu, "neoverse-n1");
    #[cfg(feature = "target-x86")]
    assert_eq!(select(Some("x86_64-unknown-linux-gnu"), None).unwrap().cpu, "x86-64-v3");
}

#[test]
fn test_interface_ownership_markers() {
    // Legacy `owned`, `:_`, `:&`, and missing return types are rejected with E022.
    assert_eq!(
        llmlang::compiler::parser::parse_signature(": wire_ref 1 owned -> str ref:str\n").err().as_deref(),
        Some("E022")
    );
    assert_eq!(
        llmlang::compiler::parser::parse_signature(": stamp 1 -> str ref:_\n").err().as_deref(),
        Some("E022")
    );
    assert_eq!(
        llmlang::compiler::parser::parse_signature(": post 2 -> int memo:str key:&\n").err().as_deref(),
        Some("E022")
    );
    assert_eq!(
        llmlang::compiler::parser::parse_signature(": legacy 1\n").err().as_deref(),
        Some("E022")
    );
}

#[test]
fn test_return_types_declared_inferred_and_llmi() {
    use llmlang::compiler::ast::{FieldType, ParamType};
    // Declared return type parses and round-trips through PrettyExpr.
    let module = parse_module("# Bill cents:money\nX : fee:money b:Bill rate:f64\n    %0.00\n");
    match &module[1] {
        Expr::Define(name, params, _, exported, ret_ty) => {
            assert_eq!(name, "fee");
            assert!(*exported);
            assert_eq!(ret_ty, &ParamType::Kind(FieldType::Money));
            assert_eq!(params[0].ty, ParamType::Shape("Bill".into()));
            assert_eq!(params[1].ty, ParamType::Kind(FieldType::F64));
        }
        other => panic!("expected Define, got {:?}", other),
    }
    let printed = format!("{}", llmlang::compiler::ast::display::PrettyExpr::new(&module[1], 0));
    assert!(printed.starts_with("X : fee:money b:Bill rate:f64"), "{}", printed);

    // Unknown return type -> E022; unknown shape return type -> E006; body mismatch -> E024.
    assert_eq!(module_error(": f:decimal x:int\n    0\n").as_deref(), Some("E022"));
    assert_eq!(module_error(": f:MissingShape x:int\n    0\n").as_deref(), Some("E006"));
    assert_eq!(module_error(": f:money x:int\n    \"12.50\"\n").as_deref(), Some("E024"));
    assert_eq!(module_error(": f:f64 x:int\n    \"1.5\"\n").as_deref(), Some("E024"));

    // `.llmi` `-> type` parsing and emission.
    let sig = llmlang::compiler::parser::parse_signature(
        "# Bill cents:money\n: get_float 2 -> f64 doc:handle key:str\n: wire_ref 1 -> str ref:str\n: make_bill 1 -> Bill id:int\n: open_db 1 -> handle url:str\n",
    ).unwrap();
    assert_eq!(sig.returns.get("get_float"), Some(&ParamType::Kind(FieldType::F64)));
    assert_eq!(sig.returns.get("wire_ref"), Some(&ParamType::Kind(FieldType::Str)));
    assert_eq!(sig.returns.get("make_bill"), Some(&ParamType::Shape("Bill".into())));
    assert_eq!(sig.returns.get("open_db"), Some(&ParamType::Handle));
}

#[test]
fn test_float_ffi_ir_signatures() {
    let context = Context::create();
    let input = r#"
I json parse
I json get_float
I num to_money
I num to_float

X : fx_usd:money eur:money rate:f64
    @1 to_money * @1 to_float $ eur $ rate

X : read_fx:f64 doc:handle
    @2 get_float $ doc "fx"

: main:int
    L doc @1 parse "{\"fx\":1.0825}"
    L r @1 read_fx $ doc
    L usd @2 fx_usd %100.00 $ r
    ? = $ usd %108.25 0 1
"#;
    let mut parser = new_parser(Lexer::new(input), "fx.llm".to_string());
    let exprs = parser.parse_module().unwrap();
    let imp_params: std::collections::HashMap<_, _> = parser.imported_params.iter().map(|(s, (_, t))| (s.clone(), t.clone())).collect();
    let imp_returns: std::collections::HashMap<_, _> = parser.imported_returns.iter().map(|(s, (_, t))| (s.clone(), t.clone())).collect();
    llmlang::compiler::analysis::verify::verify_module_with(&exprs, "fx.llm", &imp_params, &imp_returns).unwrap();
    let codegen = CodeGen::new(&context, "fx.llm", llmlang::Config::default());
    codegen.register_component_imports(&parser.ffi_modules);
    codegen.register_imported_params(&parser.imported_params);
    codegen.register_imported_returns(&parser.imported_returns);
    codegen.analyze_module_types(&exprs);
    for expr in exprs {
        match expr {
            Expr::Import(m, s, a) => codegen.gen_import(&m, &s, a),
            Expr::Define(n, p, b, ex, rt) => { codegen.gen_function_typed(&n, p, &b, ex, rt, None).unwrap(); }
            _ => {}
        }
    }
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("declare double @json_get_float(i64, i64)"), "{}", ir);
    assert!(ir.contains("declare i64 @num_to_money(double)"), "{}", ir);
    assert!(ir.contains("declare double @num_to_float(i64)"), "{}", ir);
    assert!(ir.contains("define i64 @fx_fx_usd(i64 %0, double %1)"), "{}", ir);
    assert!(ir.contains("define double @fx_read_fx(i64 %0)"), "{}", ir);

    let sig = codegen.emit_signature_file();
    assert!(sig.contains(": fx_usd 2 -> money eur:money rate:f64"), "{}", sig);
    assert!(sig.contains(": read_fx 1 -> f64 doc:handle"), "{}", sig);
}

#[test]
fn test_handle_param_type_checking() {
    // Accepts a handle from json parse, io stdin/stdout/stderr, or null sentinel 0.
    assert_eq!(
        module_error("I json parse\nI io stdout\n: inspect:int h:handle\n    0\n: main:int\n    L d @1 parse \"{}\"\n    . @1 inspect $ d\n    . @1 inspect @0 stdout\n    @1 inspect 0\n"),
        None
    );
    // Rejects non-zero int, int variables, str, f64, and shapes, as well as raw fds in ) / (.
    assert_eq!(
        module_error(": inspect:int h:handle\n    0\n: main:int\n    @1 inspect 1\n").as_deref(),
        Some("E024")
    );
    assert_eq!(
        module_error(": inspect:int h:handle\n    0\n: f:int x:int\n    @1 inspect $ x\n").as_deref(),
        Some("E024")
    );
    assert_eq!(
        module_error(": inspect:int h:handle\n    0\n: main:int\n    @1 inspect \"not-a-handle\"\n").as_deref(),
        Some("E024")
    );
    assert_eq!(
        module_error(": inspect:int h:handle\n    0\n: main:int\n    @1 inspect 1.5\n").as_deref(),
        Some("E024")
    );
    assert_eq!(
        module_error("# Bill cents:money\n: inspect:int h:handle\n    0\n: main:int\n    @1 inspect N Bill 1\n").as_deref(),
        Some("E024")
    );
    assert_eq!(module_error(": main:int\n    . ) 1 \"hi\\n\"\n    0\n").as_deref(), Some("E024"));
    assert_eq!(module_error(": main:int\n    L s ( 0\n    0\n").as_deref(), Some("E024"));
    assert_eq!(module_error("I io stdout\n: main:int\n    . ) @0 stdout 42\n    0\n").as_deref(), Some("E024"));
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
fn test_router_debug_prints_gated() {
    let input = "\
: ok:int r:handle
    0
: main:int
    rt 8080 1 \"GET\" \"/ping\" ok ok
";
    // Default: no debug stdout writes emitted into _rt_dispatch_1.
    let mut parser = new_parser(Lexer::new(input), "router.llm".to_string());
    let exprs = parser.parse_module().unwrap();
    let default_dump = format!("{:?}", exprs);
    assert!(!default_dump.contains("raw_path: "), "unexpected debug print by default: {}", default_dump);
    assert!(!default_dump.contains("method: "), "unexpected debug print by default: {}", default_dump);

    // Enabled (--debug-router / LLM_DEBUG_ROUTER=1): trace writes are emitted.
    let mut debug_parser = new_parser(Lexer::new(input), "router.llm".to_string());
    debug_parser.debug_router = true;
    let debug_exprs = debug_parser.parse_module().unwrap();
    let debug_dump = format!("{:?}", debug_exprs);
    assert!(debug_dump.contains("raw_path: "), "missing raw_path debug print: {}", debug_dump);
    assert!(debug_dump.contains("path: "), "missing path debug print: {}", debug_dump);
    assert!(debug_dump.contains("method: "), "missing method debug print: {}", debug_dump);
}

fn compile_ir_module(input: &str) -> String {
    let context = Context::create();
    let mut parser = new_parser(Lexer::new(input), "issue18.llm".to_string());
    let exprs = parser.parse_module().unwrap();
    let imp_params: std::collections::HashMap<_, _> = parser.imported_params.iter().map(|(s, (_, t))| (s.clone(), t.clone())).collect();
    let imp_returns: std::collections::HashMap<_, _> = parser.imported_returns.iter().map(|(s, (_, t))| (s.clone(), t.clone())).collect();
    llmlang::compiler::analysis::verify::verify_module_with(&exprs, "issue18.llm", &imp_params, &imp_returns).unwrap();
    let codegen = CodeGen::new(&context, "issue18.llm", llmlang::Config::default());
    codegen.register_component_imports(&parser.ffi_modules);
    codegen.register_imported_params(&parser.imported_params);
    codegen.register_imported_returns(&parser.imported_returns);
    for expr in &exprs {
        if let Expr::Shape(n, f, exported, t) = expr {
            codegen.gen_shape(n, f, t, *exported);
        }
    }
    codegen.analyze_module_types(&exprs);
    for expr in exprs {
        match expr {
            Expr::Import(m, s, a) => codegen.gen_import(&m, &s, a),
            Expr::Define(n, p, b, ex, rt) => { codegen.gen_function_typed(&n, p, &b, ex, rt, None).unwrap(); }
            _ => {}
        }
    }
    codegen.module.print_to_string().to_string()
}

fn extract_fn_ir<'a>(ir: &'a str, fn_name: &str) -> &'a str {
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

#[test]
fn test_issue_18_http_ctx_to_typed_str_emits_dup_and_drop() {
    let input = r#"
I http reply
I http ctx_str
I http set_ctx_str

: guard_set:int req:handle
    @3 set_ctx_str $ req "user_id" sc "u-" "alice"

: helper:int uid:str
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
        if let Expr::Shape(n, f, exported, t) = expr {
            codegen.gen_shape(n, f, t, *exported);
        }
    }
    codegen.analyze_module_types(&exprs);
    for expr in exprs {
        match expr {
            Expr::Import(m, s, a) => codegen.gen_import(&m, &s, a),
            Expr::Define(n, p, b, ex, rt) => { codegen.gen_function_typed(&n, p, &b, ex, rt, None).unwrap(); }
            _ => {}
        }
    }
    let _ = std::fs::remove_dir_all(&tmp);
    let ir = codegen.module.print_to_string().to_string();
    let caller_ir = extract_fn_ir(&ir, "caller");
    let dup_count = caller_ir.matches("call i64 @llm_dup(").count();
    assert_eq!(dup_count, 3, "expected 3 llm_dup calls in caller, got {}:\n{}", dup_count, caller_ir);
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
    let drop_count = fn_ir.matches("call void @llm_drop(").count();
    assert_eq!(dup_count, 2, "expected 2 llm_dup calls for cell stores:\n{}", fn_ir);
    assert_eq!(drop_count, 2, "expected 2 llm_drop calls for overwritten cells:\n{}", fn_ir);
    assert!(!fn_ir.contains("llm_soa_adopt"), "unexpected llm_soa_adopt:\n{}", fn_ir);
}

#[test]
fn test_multiline_raw_string_line_numbers() {
    let input = ": main:int\n    L q \"\"\"\nSELECT 1\nFROM t\n\"\"\"\n    L bad:int 5\n    0\n";
    let mut parser = new_parser(Lexer::new(input), "ml_line.llm".to_string());
    let err = parser.parse_module().unwrap_err();
    assert_eq!(err.code, "E022");
    assert_eq!(err.line, 6, "expected error on line 6 after 4-line raw string, got {}", err.line);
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
        if let Expr::Shape(n, f, ex, t) = e {
            cg.gen_shape(n, f, t, *ex);
        }
    }
    cg.analyze_module_types(&lib_exprs);
    for e in lib_exprs {
        if let Expr::Define(n, p, b, ex, rt) = e {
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
