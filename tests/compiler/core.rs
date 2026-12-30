use crate::common::*;
use inkwell::context::Context;
use llmlang::compiler::ast::Expr;
use llmlang::compiler::codegen::CodeGen;
use llmlang::compiler::lexer::{Lexer, Token};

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
fn test_positive_rem() {
    let context = Context::create();
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    if let Expr::Define(b) =
        parse_module("X : main:int x:int y:int % $ x $ y")[0].clone()
    {
        let (name, params, body, exported, rt) = *b;
        codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap();
    }
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("srem i64 %0, %1"), "{}", ir);
    assert!(ir.contains("div_bad"), "missing zero/overflow guard: {}", ir);
}

#[test]
fn test_percent_money_vs_modulo_lexing() {
    let first = |src: &str| Lexer::new(src).next_token().unwrap();
    for src in ["💰5", "💰 5", "💰12.50", "💰+ a b", "💰 + a b", "💰- a b", "💰* a b", "💰/ a b", "💰str m"] {
        assert_eq!(first(src), Token::Money, "{}", src);
    }
    for src in ["% 10 3", "% $ a $ b", "%$ a $ b", "% + a b 3", "% -7 3", "% strength 3", "%// c\n 7 3", "%"] {
        assert_eq!(first(src), Token::Rem, "{}", src);
    }
}

#[test]
fn test_legacy_money_syntax_names_replacement() {
    for (src, new, hint) in [
        ("%12.50", "'💰12.50'", None),
        ("%10 3", "'💰10'", Some("'% 10'")),
        ("%+ $ a $ b", "'💰+'", Some("'% +'")),
        ("%-7 3", "'💰-'", Some("'% -'")),
        ("%* a b", "'💰*'", Some("'% *'")),
        ("%/ a b", "'💰/'", Some("'% /'")),
        ("%str m", "'💰str'", None),
        ("% str m", "'💰str'", None),
    ] {
        let err = Lexer::new(src).next_token().unwrap_err();
        let msg = err.to_string();
        assert_eq!(err.code, "E033", "{}: {}", src, msg);
        assert!(msg.contains(new), "{}: {}", src, msg);
        assert_eq!(msg.contains("for modulo"), hint.is_some(), "{}: {}", src, msg);
        assert!(hint.is_none_or(|h| msg.contains(h)), "{}: {}", src, msg);
    }
}

#[test]
fn test_positive_comparisons() {
    let context = Context::create();
    let input = "X : main:int x:int y:int < $ ^1 $ ^0";
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    if let Expr::Define(b) = parse_module(input)[0].clone() {
        let (name, params, body, exported, rt) = *b;
        codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap();
    }
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("icmp slt i64 %0, %1"));
    assert!(ir.contains("zext i1") || ir.contains("zext i1 %lt to i64"));
}

#[test]
fn test_positive_bitwise() {
    let context = Context::create();
    let input = "X : main:int x:int y:int | & $ ^1 $ ^0 xor $ ^1 $ ^0";
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    if let Expr::Define(b) = parse_module(input)[0].clone() {
        let (name, params, body, exported, rt) = *b;
        codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap();
    }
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
    if let Expr::Define(b) = ast {
        let (name, params, body, exported, rt) = *b;
        codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap();
    }
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("define i64 @add_one(i64 %0)"));
}

#[test]
fn test_positive_let() {
    let context = Context::create();
    let input = "X : test:int x:int L y + ^0 1 > ^0";
    let ast = parse_expr(input);
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    if let Expr::Define(b) = ast {
        let (name, params, body, exported, rt) = *b;
        codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap();
    }
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("add i64 %0, 1"));
}

#[test]
fn test_positive_recursion() {
    let context = Context::create();
    let input = "X : fact:int n:int ? ^0 * $ ^0 @ fact - > ^0 1 > ^0";
    let ast = parse_expr(input);
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    if let Expr::Define(b) = ast {
        let (name, params, body, exported, rt) = *b;
        codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap();
    }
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
    if let Expr::Define(b) = ast {
        let (name, params, body, exported, rt) = *b;
        codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap();
    }
    let call_input = "@ poly N Point 1";
    let call_ast = parse_expr(call_input);
    codegen.gen_function("wrapper", vec![], &call_ast, false, None).unwrap();
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("call ptr @llm_soa_alloc"));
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
        if let Expr::Define(b) = expr {
            let (name, params, body, exported, rt) = *b;
            codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap();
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
        if let Expr::Define(b) = expr {
            let (name, params, body, exported, rt) = *b;
            codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap();
        }
    }
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("define i64 @f(i64 %0, i64 %1, i64 %2)"));
    assert!(ir.contains("call i64 @f(i64 1, i64 2, i64 3)"));
}

#[test]
fn test_positive_fingerprint() {
    let input1 = "X : f1:int x:int + > ^0 1";
    let input2 = "X : f2:int y:int + > ^0 1";
    let input3 = "X : f3:int x:int * > ^0 2";
    let ast1 = parse_expr(input1);
    let ast2 = parse_expr(input2);
    let ast3 = parse_expr(input3);
    assert_eq!(ast1.structural_fingerprint(), ast2.structural_fingerprint());
    assert_ne!(ast1.structural_fingerprint(), ast3.structural_fingerprint());
}

#[test]
fn test_positive_fingerprint_arity() {
    let ast1 = parse_expr(": f1:int x:int @ g ^0");
    let ast2 = parse_expr(": f2:int x:int y:int @2 g ^1 ^0");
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
    let ast = parse_expr("\"hello world\"");
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    codegen.gen_function_typed("main", vec![], &ast, false, ParamType::Kind(FieldType::Str), None).unwrap();
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("str_const"));
}

#[test]
fn test_positive_string_ops() {
    let context = Context::create();
    let input = "X : main:str sc \"a\" \"b\"";
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    if let Expr::Define(b) = parse_module(input)[0].clone() {
        let (name, params, body, exported, rt) = *b;
        codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap();
    }
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("call i64 @llm_cat"));
}

#[test]
fn test_positive_regex() {
    let context = Context::create();
    let input = "X : main:bool sr \"hello\" \"h.*o\"";
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    if let Expr::Define(b) = parse_module(input)[0].clone() {
        let (name, params, body, exported, rt) = *b;
        codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap();
    }
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("call i64 @llm_reg"));
}

#[test]
fn test_positive_split_op() {
    let context = Context::create();
    let input = "X : main:str sp \"a,b,c\" \",\" 1";
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    if let Expr::Define(b) = parse_module(input)[0].clone() {
        let (name, params, body, exported, rt) = *b;
        codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap();
    }
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("call i64 @llm_split"));
}

#[test]
fn test_positive_temporal() {
    let context = Context::create();
    let input = "X : main:int L t tn L y tg $ ^0 0 ts > ^0 1 1 0 0 0";
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    if let Expr::Define(b) = parse_module(input)[0].clone() {
        let (name, params, body, exported, rt) = *b;
        codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap();
    }
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("call i64 @llm_tai_now"));
    assert!(ir.contains("call i64 @llm_tai_get"));
    assert!(ir.contains("call i64 @llm_tai_set"));
}

#[test]
fn test_positive_env() {
    let context = Context::create();
    let input = "X : main:str env \"HOME\"";
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    if let Expr::Define(b) = parse_module(input)[0].clone() {
        let (name, params, body, exported, rt) = *b;
        codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap();
    }
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("call i64 @llm_getenv"));
}

#[test]
fn test_positive_money() {
    let context = Context::create();
    let input = "X : main:str x:money y:money 💰str 💰+ $ ^1 $ ^0";
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    if let Expr::Define(b) = parse_module(input)[0].clone() {
        let (name, params, body, exported, rt) = *b;
        codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap();
    }
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("call i64 @llm_money_format"));
    assert!(ir.contains("add i64") || ir.contains("add i64 %0, %1"));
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
    assert_eq!(
        module_error(": f:int n:int\n    ? = $ n -1\n        7\n        9\n\n: main:int\n    0\n"),
        None
    );
}

#[test]
fn test_definition_inside_body_is_rejected() {
    // `- 1` swallows the 7; the if then reads `: main` as its else branch.
    assert_eq!(
        module_error(": f:int n:int\n    ? = $ n - 1\n        7\n        9\n\n: main:int\n    0\n"),
        Some("E001".to_string())
    );
    // So does a call that declares more arguments than are written.
    assert_eq!(
        module_error(": g:int a:int b:int c:int\n    + $ a $ b\n\n: f:int n:int\n    @3 g $ n 1\n\n: main:int\n    0\n"),
        Some("E001".to_string())
    );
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
fn test_analysis_dfe() {
    let input = ": used:int x:int + $ x 1\n: unused:int y:int * $ y 2\n: main:int @ used 10";
    let mut parser = new_parser(Lexer::new(input), "test.llm".to_string());
    let mut exprs = parser.parse_module().unwrap();

    use llmlang::compiler::analysis::prune_dead_code;
    exprs = prune_dead_code(exprs);

    // Check that 'unused' was removed
    let names: Vec<String> = exprs
        .iter()
        .filter_map(|e| {
            if let Expr::Define(b) = e {
                Some(b.0.clone())
            } else {
                None
            }
        })
        .collect();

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

    let names: Vec<String> = exprs
        .iter()
        .filter_map(|e| {
            if let Expr::Define(b) = e {
                Some(b.0.clone())
            } else {
                None
            }
        })
        .collect();

    assert!(names.contains(&"add_one".to_string()), "add_one should be kept");
    assert!(names.contains(&"keep_even".to_string()), "keep_even should be kept");
    assert!(names.contains(&"main".to_string()));
}

#[test]
fn test_money_literal_exact_decimal_parsing() {
    let cases: &[(&str, i64)] = &[
        ("💰19.99", 199_900),
        ("💰0.57", 5_700),
        ("💰1.13", 11_300),
        ("💰-19.99", -199_900),
        ("💰-0.57", -5_700),
        ("💰-1.13", -11_300),
        ("💰 19.99", 199_900),
        ("💰0.00", 0),
        ("💰-0.00", 0),
        ("💰1.", 10_000),
        ("💰1.5", 15_000),
        ("💰1.50", 15_000),
        ("💰1.500", 15_000),
        ("💰1.5000", 15_000),
        ("💰0.0001", 1),
        ("💰-0.0001", -1),
        ("💰922337203685477.5807", i64::MAX),
        ("💰-922337203685477.5808", i64::MIN),
    ];
    for (src, want) in cases {
        assert_eq!(parse_expr(src), Expr::Integer(*want), "{}", src);
    }

    // Exhaustively verify every dollars-and-cents amount from 0.00 to 99.99.
    for dollars in 0..100i64 {
        for cents in 0..100i64 {
            let src = format!("💰{}.{:02}", dollars, cents);
            let want = dollars * 10_000 + cents * 100;
            assert_eq!(parse_expr(&src), Expr::Integer(want), "{}", src);
        }
    }

    // Reject >4 decimal places and i64 overflows with E001.
    for bad in [
        "💰1.23456",
        "💰0.00001",
        "💰-0.00005",
        "💰922337203685477.5808",
        "💰-922337203685477.5809",
        "💰99999999999999999999.00",
        "💰922337203685478",
    ] {
        let mut parser = new_parser(Lexer::new(bad), "test.llm".to_string());
        let err = parser.parse_expr().unwrap_err();
        assert_eq!(err.code, "E001", "{}: {}", bad, err);
    }
}

#[test]
fn test_e012_names_shadowed_local() {
    let src = ": foo:int\n    1\n: main:int\n    L foo 42\n    @0 foo\n";
    let exprs = parse_module(src);
    let context = Context::create();
    let codegen = CodeGen::new(&context, "test.llm", llmlang::Config::default());
    let opts = codegen.lower_options(false, Default::default(), Default::default());
    let err = llmlang::compiler::hir::lower::lower_module(&exprs, &opts).unwrap_err();
    let msg = err.to_string();
    assert_eq!(err.code, "E012", "{}", msg);
    assert!(msg.contains("'foo'") && msg.contains("local value"), "{}", msg);
}

#[test]
fn test_call_arity_mismatch_reports_signature() {
    let check_err = |src: &str, needle: &str| {
        let mut parser = new_parser(Lexer::new(src), "test.llm".to_string());
        let exprs = parser.parse_module().unwrap();
        let context = Context::create();
        let codegen = CodeGen::new(&context, "test.llm", llmlang::Config::default());
        let imp_p: std::collections::HashMap<_, _> = parser
            .imported_params
            .iter()
            .map(|(s, (_, t))| (s.clone(), t.clone()))
            .collect();
        let imp_r: std::collections::HashMap<_, _> = parser
            .imported_returns
            .iter()
            .map(|(s, (_, t))| (s.clone(), t.clone()))
            .collect();
        let opts = codegen.lower_options(false, imp_p, imp_r);
        let err = llmlang::compiler::hir::lower::lower_module(&exprs, &opts).unwrap_err();
        let msg = err.to_string();
        assert_eq!(err.code, "E024", "{}: {}", src, msg);
        assert!(msg.contains(needle), "expected '{}' in '{}'", needle, msg);
    };

    check_err(
        ": add:int a:int b:int\n    + $ a $ b\n: main:int\n    @1 add 3\n",
        "'add' takes 2 arguments (a:int b:int); called with @1",
    );
    check_err(
        ": add:int a:int b:int\n    + $ a $ b\n: main:int\n    @3 add 3 4 5\n",
        "'add' takes 2 arguments (a:int b:int); called with @3",
    );
    check_err(
        ": zero:int\n    0\n: main:int\n    @1 zero 1\n",
        "'zero' takes 0 arguments; called with @1",
    );
    check_err(
        "I str fold\n: main:int\n    L s @1 fold \"AbC\"\n    0\n",
        "'fold' takes 2 arguments (str int); called with @1",
    );
    check_err(
        "I str fold\n: main:int\n    L s @3 fold \"AbC\" 1 9\n    0\n",
        "'fold' takes 2 arguments (str int); called with @3",
    );
}

#[test]
fn test_duplicate_function_and_shape_definitions_rejected() {
    let lower = |src: &str| {
        let exprs = parse_module(src);
        let context = Context::create();
        let codegen = CodeGen::new(&context, "test.llm", llmlang::Config::default());
        let opts = codegen.lower_options(false, Default::default(), Default::default());
        llmlang::compiler::hir::lower::lower_module(&exprs, &opts)
    };

    let err1 = lower(": foo:int a:int\n    $ a\n: foo:int a:int b:int\n    + $ a $ b\n").unwrap_err();
    assert_eq!(err1.code, "E023", "{}", err1);

    let err2 = lower("# Row a:int\n# Row b:str\n: main:int\n    0\n").unwrap_err();
    assert_eq!(err2.code, "E023", "{}", err2);
}

#[test]
fn test_main_f64_return_rejected() {
    let exprs = parse_module(": main:f64\n    + 1.0 @0 main\n");
    let context = Context::create();
    let codegen = CodeGen::new(&context, "test.llm", llmlang::Config::default());
    let opts = codegen.lower_options(false, Default::default(), Default::default());
    let err = llmlang::compiler::hir::lower::lower_module(&exprs, &opts).unwrap_err();
    assert_eq!(err.code, "E024", "{}", err);
}

#[test]
fn test_exported_runtime_symbol_collision_rejected() {
    let exprs = parse_module("# Row x:int\nX : llm_soa_alloc:int\n    0\n: main:int\n    L r N Row 1\n    0\n");
    let context = Context::create();
    let codegen = CodeGen::new(&context, "main.llm", llmlang::Config::default());
    let opts = codegen.lower_options(false, Default::default(), Default::default());
    let err = llmlang::compiler::hir::lower::lower_module(&exprs, &opts).unwrap_err();
    assert_eq!(err.code, "E002", "{}", err);
}

#[test]
fn test_hir_soundness_criticals_39_to_42() {
    let lower_err = |src: &str| {
        let exprs = parse_module(src);
        let context = Context::create();
        let codegen = CodeGen::new(&context, "test.llm", llmlang::Config::default());
        let opts = codegen.lower_options(false, Default::default(), Default::default());
        llmlang::compiler::hir::lower::lower_module(&exprs, &opts)
            .expect_err(&format!("expected error for:\n{}", src))
    };

    // #39: missing operand type checks in builtins & expect_not
    for src in [
        ": main:int\n    sl 42\n",
        ": main:int\n    . env 42\n    0\n",
        ": main:int\n    . fo 1 2\n    0\n",
        ": main:int\n    . sp \"a,b\" 42 0\n    0\n",
        "# Row x:int\n: main:int\n    . ju 42 \"Row\"\n    0\n",
        ": main:bool\n    lt \"abc\" 1\n",
        "# Row x:int\n: main:int\n    . sc N Row 1 \"x\"\n    0\n",
    ] {
        let err = lower_err(src);
        assert_eq!(err.code, "E024", "{}: {}", src, err);
    }

    // #40: lower_soa_set rejects non-Kind values (Shape, Handle, etc.)
    let err40a = lower_err("# Row price:f64\n# Other x:int\n: leak:f64 r:Row\n    S $ r price 0 N Other 1\n");
    assert_eq!(err40a.code, "E024", "{}", err40a);
    let err40b = lower_err("# Row name:str\n# Other x:int\n: bad:int r:Row o:Other\n    . S $ r name 0 $ o\n    sl G $ r name 0\n");
    assert_eq!(err40b.code, "E024", "{}", err40b);

    // #41: jn checks output field types against input field types
    let err41 = lower_err("# Left id:int val:int\n# Right id:int\n# Out id:int val:str\n: bad:Out l:Left r:Right\n    jn $ l $ r \"id\" \"Out\"\n");
    assert_eq!(err41.code, "E027", "{}", err41);

    // #42: DynRef branch unification must narrow instead of allowing str <-> handle cast
    let err42a = lower_err(": str_as_handle:handle h:handle c:int\n    ? $ c\n        ( $ h\n        \"not a handle\"\n");
    assert_eq!(err42a.code, "E024", "{}", err42a);
    let err42b = lower_err(": handle_as_str:str h:handle c:int\n    ? $ c\n        ( $ h\n        $ h\n");
    assert_eq!(err42b.code, "E024", "{}", err42b);
}

#[test]
fn test_lexer_router_guards_highs_47_48_50_51() {
    // #51: unterminated double-quoted string must fail with E000
    let err51a = Lexer::new(": main:str\n    \"unterminated").next_token();
    assert!(err51a.is_ok()); // ':'
    let mut p51 = new_parser(Lexer::new(": main:str\n    \"unterminated"), "test.llm".to_string());
    let e51 = p51.parse_module().unwrap_err();
    assert_eq!(e51.code, "E000", "{}", e51);

    let mut p51b = new_parser(Lexer::new(": main:str\n    \"trailing\\"), "test.llm".to_string());
    let e51b = p51b.parse_module().unwrap_err();
    assert_eq!(e51b.code, "E000", "{}", e51b);

    // #47: multiple rt routers in separate functions must get distinct dispatcher names
    let src47 = ": nf:int r:handle\n    0\n: api:int\n    rt \"8080\" 0 nf\n: admin:int\n    rt \"8081\" 0 nf\n";
    let exprs47 = parse_module(src47);
    let context = Context::create();
    let codegen = CodeGen::new(&context, "test.llm", llmlang::Config::default());
    let opts = codegen.lower_options(false, Default::default(), Default::default());
    let hir47 = llmlang::compiler::hir::lower::lower_module(&exprs47, &opts).unwrap();
    let dispatchers: Vec<&str> = hir47
        .functions
        .iter()
        .map(|f| f.name.as_str())
        .filter(|n| n.starts_with("_rt_dispatch_"))
        .collect();
    assert_eq!(dispatchers, vec!["_rt_dispatch_1", "_rt_dispatch_2"]);

    // #48: rt must reject local variable / non-identifier handler or fallback
    let mut p48 = new_parser(
        Lexer::new(": start:int h:int\n    rt \"8080\" 0 h\n"),
        "test.llm".to_string(),
    );
    let e48 = p48.parse_module().unwrap_err();
    assert_eq!(e48.code, "E012", "{}", e48);

    // #50: guards.rs collisions with h__guarded and guard_reset
    let mut p50a = new_parser(
        Lexer::new(": allow:int r:handle\n    1\n: h__guarded:int r:handle\n    99\nM \"guard\" \"allow\" : h:int r:handle\n    0\n"),
        "test.llm".to_string(),
    );
    let e50a = p50a.parse_module().unwrap_err();
    assert_eq!(e50a.code, "E026", "{}", e50a);

    let mut p50b = new_parser(
        Lexer::new(": allow:int r:handle\n    1\n: guard_reset:int x:int\n    $ x\nM \"guard\" \"allow\" : h:int r:handle\n    0\n"),
        "test.llm".to_string(),
    );
    let e50b = p50b.parse_module().unwrap_err();
    assert_eq!(e50b.code, "E026", "{}", e50b);
}

#[test]
fn test_tn_disambiguation_and_map_flt_callbacks_49_52() {
    // #49: spaced `tn` before sibling `+` / `-` must not steal the sibling expression
    let exprs = parse_module(": main:int\n    . tn\n    + 1 2\n");
    assert_eq!(exprs.len(), 1);
    let exprs2 = parse_module(": main:int\n    + tn + 1 2\n");
    assert_eq!(exprs2.len(), 1);
    // Glued `tn+` / `tn-` still parses as TimeOp
    assert!(matches!(parse_expr("tn+ tn 5"), Expr::TimeOp(Token::Add, _, _)));
    assert!(matches!(parse_expr("tn- tn 5"), Expr::TimeOp(Token::Sub, _, _)));

    // #52: map / flt must reject non-identifier callbacks (E012) and expand templates (E024)
    let lower_err = |src: &str| {
        let exprs = parse_module(src);
        let context = Context::create();
        let codegen = CodeGen::new(&context, "test.llm", llmlang::Config::default());
        let opts = codegen.lower_options(false, Default::default(), Default::default());
        llmlang::compiler::hir::lower::lower_module(&exprs, &opts)
            .expect_err(&format!("expected error for:\n{}", src))
    };

    let e52a = lower_err("# Row x:int\n: main:Row r:Row\n    flt $ r 42\n");
    assert_eq!(e52a.code, "E012", "{}", e52a);
    let e52b = lower_err("# Row x:int\n: main:Row r:Row\n    map $ r \"x\" 42\n");
    assert_eq!(e52b.code, "E012", "{}", e52b);
    let e52c = lower_err("# Row x:int\n: tmpl:int a:int`\n    $ a\n: main:Row r:Row\n    map $ r \"x\" tmpl\n");
    assert_eq!(e52c.code, "E024", "{}", e52c);
}

#[test]
fn test_issue_81_common_mistake_wrong_forms_fail_to_compile() {
    // 1. Extra trailing token after function body (missing `.`) -> E001
    let mut p1 = new_parser(
        Lexer::new(": h_404:int r:handle\n    0\n: main:int\n    rt \"8080\" 0 h_404\n    0\n"),
        "test.llm".to_string(),
    );
    let e1 = p1.parse_module().unwrap_err();
    assert_eq!(e1.code, "E001", "{}", e1);

    // 2. Two sequential steps without `.` -> E001
    let mut p2 = new_parser(
        Lexer::new(": noop:int x:int\n    $ x\n: main:int\n    @1 noop 1\n    0\n"),
        "test.llm".to_string(),
    );
    let e2 = p2.parse_module().unwrap_err();
    assert_eq!(e2.code, "E001", "{}", e2);

    // 3. `?` with only two operands (missing else branch) -> E001
    let mut p3 = new_parser(
        Lexer::new(": f:int x:int\n    ? = $ x 0 1\n"),
        "test.llm".to_string(),
    );
    let e3 = p3.parse_module().unwrap_err();
    assert_eq!(e3.code, "E001", "{}", e3);

    // 4. `!=` / `! =` is not negation (`!` is panic expecting str) -> E024 in HIR
    for bad_not_eq in [
        ": f:int x:int y:int\n    != $ x $ y\n",
        ": f:int x:int y:int\n    ! = $ x $ y\n",
    ] {
        let exprs = parse_module(bad_not_eq);
        let context = Context::create();
        let codegen = CodeGen::new(&context, "test.llm", llmlang::Config::default());
        let opts = codegen.lower_options(false, Default::default(), Default::default());
        let err = llmlang::compiler::hir::lower::lower_module(&exprs, &opts)
            .expect_err("expected E024 for `!` applied to bool comparison");
        assert_eq!(err.code, "E024", "{}", err);
    }
}

#[test]
fn test_p1_issues_57_58_59_63() {
    use llmlang::compiler::ast::{FieldType, Param, ParamType};
    use llmlang::compiler::ast::display::PrettyExpr;
    use llmlang::compiler::parser::signature::parse_signature_detailed;

    // #59: .llmi `#Name field:type` without space + duplicate field rejection
    let sig = parse_signature_detailed("#Item id:int label:str\n").expect("#Item without space");
    assert_eq!(sig.shapes.len(), 1);
    assert_eq!(sig.shapes[0].0, "Item");
    assert_eq!(sig.shapes[0].1, vec!["id", "label"]);
    assert_eq!(sig.shapes[0].2, vec![FieldType::Int, FieldType::Str]);
    let dup_sig = match parse_signature_detailed("# Item id:int id:str\n") {
        Err(e) => e,
        Ok(_) => panic!("expected E023 for duplicate .llmi field"),
    };
    assert_eq!(dup_sig.0, "E023");

    // #58: PrettyExpr unmangles mod_Shape, escapes strings in ju/jn/map/pmap, and parser rejects lowercase shapes
    let def_mod_shape = Expr::Define(Box::new((
        "f".to_string(),
        vec![Param {
            name: "j".to_string(),
            expand: false,
            ty: ParamType::Shape("jobs_Job".to_string()),
        }],
        Box::new(Expr::Borrow(Box::new(Expr::DeBruijn(0)))),
        false,
        ParamType::Shape("jobs_Job".to_string()),
    )));
    let rendered = format!("{}", PrettyExpr::new(&def_mod_shape, 0));
    assert!(rendered.contains(": f:Job j:Job"), "{}", rendered);
    let map_escaped = Expr::Map(
        Box::new(Expr::Integer(0)),
        "a\"b\\c".to_string(),
        Box::new(Expr::Identifier("f".to_string())),
    );
    let map_rendered = format!("{}", PrettyExpr::new(&map_escaped, 0));
    assert!(map_rendered.contains("\"a\\\"b\\\\c\""), "{}", map_rendered);

    let mut p_lower = new_parser(Lexer::new("# badShape id:int\n: main:int 0\n"), "t.llm".to_string());
    assert_eq!(p_lower.parse_module().unwrap_err().code, "E022");

    // #57: duplicate params, float overflow to inf, reserved keywords with :type
    let mut p_dup = new_parser(Lexer::new(": f:int x:int x:str\n    0\n"), "t.llm".to_string());
    assert_eq!(p_dup.parse_module().unwrap_err().code, "E023");

    let huge_float = format!(": main:f64\n    {}.0\n", "9".repeat(315));
    let mut p_inf = new_parser(Lexer::new(&huge_float), "t.llm".to_string());
    assert_eq!(p_inf.parse_module().unwrap_err().code, "E001");

    for kw_src in [
        "# Box N:int\n: main:int 0\n",
        ": R:int\n    0\n",
        ": f:int G:int\n    0\n",
    ] {
        let mut p_kw = new_parser(Lexer::new(kw_src), "t.llm".to_string());
        assert_eq!(p_kw.parse_module().unwrap_err().code, "E002", "for {}", kw_src);
    }

    // #63: f64 bitwise, f64 ? condition, Never propagation in ?, expand template return type check
    let lower_res = |src: &str| {
        let exprs = parse_module(src);
        let context = Context::create();
        let codegen = CodeGen::new(&context, "t.llm", llmlang::Config::default());
        let opts = codegen.lower_options(false, Default::default(), Default::default());
        llmlang::compiler::hir::lower::lower_module(&exprs, &opts)
    };
    assert_eq!(lower_res(": main:int\n    & 1.5 2.5\n").unwrap_err().code, "E024");
    assert_eq!(lower_res(": main:int\n    ? 0.5 1 2\n").unwrap_err().code, "E024");
    assert!(
        lower_res(": main:int\n    ? ! \"boom\" 1 \"dead\"\n").is_ok(),
        "diverging ? condition should propagate Never"
    );
    assert_eq!(
        lower_res(": tmpl:int x:int`\n    \"not-an-int\"\n: main:int\n    @1 tmpl 1\n")
            .unwrap_err()
            .code,
        "E024"
    );
}

#[test]
fn test_p2_features_64_66_68_69_71_82() {
    use llmlang::compiler::docs::{extract_file_doc, extract_triple_slash_doc, strip_doc_comments};
    use llmlang::compiler::parser::signature::parse_signature_detailed;

    let lower_res = |src: &str| {
        let mut parser = new_parser(Lexer::new(src), "p2.llm".to_string());
        let exprs = parser.parse_module()?;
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
        let context = Context::create();
        let codegen = CodeGen::new(&context, "p2.llm", llmlang::Config::default());
        let opts = codegen.lower_options(false, imp_params, imp_returns);
        llmlang::compiler::hir::lower::lower_module(&exprs, &opts)
    };

    // #64: ge, le, ne on int, money, f64, str, bytes; E024 on ge/le with str
    assert!(lower_res(
        "I bytes from_str\n\
         : main:int\n\
             L a ge 5 5\n\
             L b le 💰1.00 💰2.00\n\
             L c ge 1.5 1.0\n\
             L d ne \"a\" \"b\"\n\
             L e ne from_str \"x\" from_str \"y\"\n\
             + a + b + c + d e\n"
    ).is_ok());
    assert_eq!(lower_res(": main:int\n    ge \"a\" \"b\"\n").unwrap_err().code, "E024");
    assert_eq!(lower_res(": main:int\n    le \"a\" \"b\"\n").unwrap_err().code, "E024");
    assert_eq!(lower_res(": main:int\n    ne \"a\" 5\n").unwrap_err().code, "E024");

    // #71: ?! 2-operand guard without dummy else 0; existing 3-operand ? unchanged
    assert!(lower_res(
        ": check:int n:int\n\
             . ?! = n 0 R -1\n\
             . ?! lt n 0 ! \"neg\"\n\
             + n 1\n\
         : old_check:int n:int\n\
             . ? = n 0 R -1 0\n\
             + n 1\n\
         : main:int\n\
             + check 3 old_check 4\n"
    ).is_ok());

    // #82: optional [...] grouping localizes miscounts at the group
    assert!(lower_res(": f:int x:int\n    [ ? = x 0 [ + x 1 ] [ - x 1 ] ]\n").is_ok());
    let e_empty = lower_res(": main:int\n    []\n").unwrap_err();
    assert_eq!(e_empty.code, "E001");
    assert!(e_empty.to_string().contains("empty '[]'"), "{}", e_empty);
    let e_short = lower_res(": main:int\n    [ + 1 ]\n").unwrap_err();
    assert_eq!(e_short.code, "E001");
    assert!(e_short.to_string().contains("']'"), "{}", e_short);
    let e_extra = lower_res(": main:int\n    [ + 1 2 3 ]\n").unwrap_err();
    assert_eq!(e_extra.code, "E001");
    assert!(e_extra.to_string().contains("']'"), "{}", e_extra);

    // #69: x.f and S x.f v type-check identically to G/S row 0 (E007, E024, E032)
    assert!(lower_res(
        "# Box val:int name:str\n\
         : main:int\n\
             L b N Box 1\n\
             . S b.val 42\n\
             . S b.name \"ok\"\n\
             + b.val sl b.name\n"
    ).is_ok());
    assert_eq!(
        lower_res("# Box val:int\n: main:int\n    L b N Box 1\n    b.missing\n")
            .unwrap_err()
            .code,
        "E007"
    );
    assert_eq!(
        lower_res("# Box val:int\n: main:int\n    L b N Box 1\n    S b.val \"bad\"\n")
            .unwrap_err()
            .code,
        "E024"
    );
    assert_eq!(
        lower_res("# Box val:int\n: main:int\n    L b N Box 1\n    par 2 2\n        a S b.val 1\n        b 2\n        + > a > b\n")
            .unwrap_err()
            .code,
        "E032"
    );

    // #68: bare calls (forward, 0-arg), callback refs stay refs, @N mismatch still E024, local shadows fn
    assert!(lower_res(
        "I err code\n\
         I http set_guard_deny\n\
         # Row v:int\n\
         : main:int\n\
             L r N Row 1\n\
             . S r.v forward_add 2 3\n\
             L m map r \"v\" double\n\
             L f flt m is_pos\n\
             . set_guard_deny deny_fn\n\
             + code + f.v shadow_test 7\n\
         : forward_add:int a:int b:int\n\
             + a b\n\
         : double:int x:int\n\
             * x 2\n\
         : is_pos:int x:int\n\
             gt x 0\n\
         : deny_fn:int req:handle\n\
             0\n\
         : shadow_test:int double:int\n\
             + double 1\n"
    ).is_ok());
    assert_eq!(
        lower_res(": add:int a:int b:int\n    + a b\n: main:int\n    @1 add 1\n")
            .unwrap_err()
            .code,
        "E024"
    );

    // #66: /// doc extraction, .llmi emission with docs (re-parseable), strip_doc_comments
    let doc_src = "\
/// File-level module docs.

/// Row shape doc.
X # Item id:int

// Plain maintenance note (not in .llmi)
/// Computes doubled id.
X : dbl:int x:int
    * x 2

: main:int
    @1 dbl 3
";
    let mut parser = new_parser(Lexer::new(doc_src), "docsmod.llm".to_string());
    let exprs = parser.parse_module().unwrap();
    let file_doc = extract_file_doc(doc_src);
    assert_eq!(file_doc.as_deref(), Some("File-level module docs."));
    let mut docs_map = std::collections::HashMap::new();
    let mut prev_end = 0usize;
    for sp in &parser.top_level_spans {
        if let Some(ref name) = sp.name {
            if let Some(d) = extract_triple_slash_doc(doc_src, sp.start_byte, prev_end) {
                docs_map.insert(name.clone(), d);
            }
        }
        prev_end = sp.end_byte.max(prev_end);
    }
    assert_eq!(docs_map.get("Item").map(String::as_str), Some("Row shape doc."));
    assert_eq!(docs_map.get("dbl").map(String::as_str), Some("Computes doubled id."));

    let context = Context::create();
    let codegen = CodeGen::new(&context, "docsmod.llm", llmlang::Config::default());
    let opts = codegen.lower_options(false, Default::default(), Default::default());
    let hir = llmlang::compiler::hir::lower::lower_module(&exprs, &opts).unwrap();
    codegen.emit_hir_module(&hir).unwrap();
    let llmi = codegen.emit_signature_file_with_docs(&docs_map, file_doc.as_deref());
    assert!(llmi.contains("// File-level module docs."), "{}", llmi);
    assert!(llmi.contains("// Row shape doc."), "{}", llmi);
    assert!(llmi.contains("// Computes doubled id."), "{}", llmi);
    assert!(!llmi.contains("Plain maintenance note"), "{}", llmi);
    assert!(parse_signature_detailed(&llmi).is_ok(), "emitted .llmi must re-parse:\n{}", llmi);

    let stripped = strip_doc_comments(doc_src);
    assert!(!stripped.contains("///"));
    assert!(stripped.contains("// Plain maintenance note"));
    assert!(stripped.contains("X : dbl:int x:int"));
}
