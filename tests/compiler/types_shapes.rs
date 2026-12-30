use crate::common::*;
use llmlang::compiler::ast::Expr;
use llmlang::compiler::lexer::Lexer;

#[test]
fn test_typed_shape_fields_parse_and_round_trip() {
    use llmlang::compiler::ast::FieldType;
    let src = "# Bill number:str vendor:str cents:money qty:int paid:bool fx:f64 scan:bytes";
    let expr = parse_expr(src);
    match &expr {
        Expr::Shape(b) => {
            let (name, fields, exported, types) = b.as_ref();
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
    assert!(matches!(&module[0], Expr::Shape(b) if b.1.len() == 2 && b.3.len() == 2));
    assert!(matches!(&module[1], Expr::Define(b) if b.0 == "main"));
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
        Expr::Define(b) => {
            let (name, params, _, _, _) = b.as_ref();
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
        Expr::Define(b) => {
            let params = &b.1;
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
        exprs.insert(0, Expr::Import(Box::new(("lib_ap".into(), "memo_len".into(), 1))));
        exprs.insert(0, Expr::Import(Box::new(("lib_ap".into(), "bill_total".into(), 2))));
        exprs.insert(0, Expr::Shape(Box::new(("lib_ap_Bill".into(), vec!["number".into()], false, vec![FieldType::Str]))));
        llmlang::compiler::analysis::verify::verify_module_with(&exprs, "test.llm", &imported, &imported_returns).err().map(|e| e.code.clone())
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
    let module = parse_module("# Bill cents:money\nX : fee:money b:Bill rate:f64\n    💰0.00\n");
    match &module[1] {
        Expr::Define(b) => {
            let (name, params, _, exported, ret_ty) = b.as_ref();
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
fn test_fn_callback_type_checking() {
    // Valid handler (handle) -> int and sentinel 0 reset pass for set_guard_deny.
    assert_eq!(
        module_error("I http set_guard_deny\n: my_deny:int req:handle\n    0\n: main:int\n    . @1 set_guard_deny my_deny\n    @1 set_guard_deny 0\n"),
        None
    );
    // Rejects non-zero int, wrong-signature callback, and int in serve_rt.
    assert_eq!(
        module_error("I http set_guard_deny\n: main:int\n    @1 set_guard_deny 42\n").as_deref(),
        Some("E024")
    );
    assert_eq!(
        module_error("I http set_guard_deny\n: bad:int x:int\n    $ x\n: main:int\n    @1 set_guard_deny bad\n").as_deref(),
        Some("E024")
    );
    assert_eq!(
        module_error("I http serve_rt\n: main:int\n    L s srv 0 \"0\"\n    @2 serve_rt > s 0\n").as_deref(),
        Some("E024")
    );
}

#[test]
fn test_uncalled_function_is_verified() {
    let src = "# Bill cents:money\n\n: late_fee:money b:Bill\n    G $ b amount 0\n\n: main:int\n    0\n";
    assert_eq!(module_error(src), Some("E007".to_string()));
    let src = ": twice:int x:int\n    . > x > x\n\n: main:int\n    0\n";
    assert_eq!(module_error(src), Some("E005".to_string()));
}
