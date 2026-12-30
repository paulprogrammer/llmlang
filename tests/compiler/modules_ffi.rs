use crate::common::*;
use inkwell::context::Context;
use llmlang::compiler::ast::Expr;
use llmlang::compiler::codegen::CodeGen;
use llmlang::compiler::lexer::Lexer;
use llmlang::compiler::parser::Parser;
use std::panic::{catch_unwind, AssertUnwindSafe};

#[test]
fn test_positive_export_sig() {
    let context = Context::create();
    let input = "X # Point x:int y:int\nX : add_x:int obj:Point` G $ ` obj x 0";
    let mut parser = new_parser(Lexer::new(input), "test.llm".to_string());
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    let exprs = parser.parse_module().unwrap();
    for expr in &exprs {
        if let Expr::Shape(b) = expr {
            codegen.gen_shape(&b.0, &b.1, &b.3, b.2);
        }
    }
    codegen.analyze_module_types(&exprs);
    for expr in exprs {
        if let Expr::Define(b) = expr {
            let (n, p, b, exported, rt) = *b;
            codegen.gen_function_typed(&n, p, &b, exported, rt, None).unwrap();
        }
    }
    let sig = codegen.emit_signature_file();
    assert!(sig.contains("# Point x:int y:int"), "{}", sig);
    assert!(sig.contains(": add_x 1 -> int obj:Point"), "{}", sig);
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
            Expr::Import(b) => codegen.gen_import(&b.0, &b.1, b.2),
            Expr::Define(b) => {
                let (n, p, b, exported, rt) = *b;
                codegen.gen_function_typed(&n, p, &b, exported, rt, None).unwrap();
            }
            _ => {}
        }
    }

    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("declare i64 @math_sin(i64)"));
    assert!(ir.contains("call i64 @math_sin(i64 %0)"));

    let _ = std::fs::remove_file("math.llmi");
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
            Expr::Import(b) => codegen.gen_import(&b.0, &b.1, b.2),
            Expr::Define(b) => {
                let (name, params, body, exported, rt) = *b;
                codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap();
            }
            _ => {}
        }
    }
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("call i64 @llm_read"));
    assert!(ir.contains("call void @llm_drop"));
}

#[test]
fn test_negative_import_missing_module() {
    let input = "I non_existent_module some_symbol";
    let mut parser = new_parser(Lexer::new(input), "test.llm".to_string());
    let result = catch_unwind(AssertUnwindSafe(|| parser.parse_module().unwrap()));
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
    let result = catch_unwind(AssertUnwindSafe(|| parser.parse_module().unwrap()));

    let _ = std::fs::remove_file(sig_path);
    assert!(result.is_err());
}

#[test]
fn test_positive_import_search_path() {
    use std::fs::{create_dir_all, remove_dir_all, File};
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
    if let Expr::Import(b) = &exprs[0] {
        let (module, symbol, arity) = b.as_ref();
        assert_eq!(module, "temp_lib2");
        assert_eq!(symbol, "existing_symbol");
        assert_eq!(*arity, 2);
    } else {
        panic!("Expected Expr::Import");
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
        if let Expr::Define(b) = expr {
            let (name, params, body, exported, rt) = *b;
            codegen.gen_function_typed(&name, params, &body, exported, rt, None).unwrap();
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
    if let Expr::Import(b) = &exprs[0] {
        let (module, symbol, arity) = b.as_ref();
        assert_eq!(module, "math");
        assert_eq!(symbol, "sin");
        assert_eq!(*arity, 1);
    } else {
        panic!("Expected Expr::Import");
    }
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
                            Expr::Shape(b) => {
                                let (name, fields, exported, types) = *b;
                                codegen.gen_shape(&name, &fields, &types, exported);
                            }
                            Expr::Define(b) => {
                                let (name, params, body, exported, ret_ty) = *b;
                                if codegen.gen_function_typed(&name, params, &body, exported, ret_ty, None).is_err() {
                                    compiles = false;
                                    break;
                                }
                            }
                            Expr::Import(b) => {
                                codegen.gen_import(&b.0, &b.1, b.2);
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

#[test]
fn test_cpu_selection() {
    use inkwell::targets::TargetMachine;
    use llmlang::compiler::targets::select;
    let default = select(None, None).unwrap();
    let expected_default = if cfg!(target_arch = "x86_64") { "x86-64-v3" } else { "generic" };
    assert_eq!(default.cpu, expected_default);
    assert_eq!(default.features, "");
    let explicit_native = select(None, Some("native")).unwrap();
    assert_eq!(explicit_native.cpu, TargetMachine::get_host_cpu_name().to_str().unwrap_or("generic"));
    assert_eq!(explicit_native.features, TargetMachine::get_host_cpu_features().to_str().unwrap_or(""));
    let v2 = select(None, Some("x86-64-v2")).unwrap();
    assert_eq!(v2.cpu, "x86-64-v2");
    assert_eq!(v2.features, "");
    let cross_target = if cfg!(all(target_arch = "aarch64", target_os = "linux")) {
        "x86_64-unknown-linux-gnu"
    } else {
        "aarch64-unknown-linux-gnu"
    };
    let err = select(Some(cross_target), Some("native")).err().unwrap();
    assert!(err.starts_with("E021"), "{}", err);
    assert_eq!(select(Some("aarch64-unknown-linux-gnu"), None).unwrap().cpu, "generic");
    assert_eq!(select(Some("aarch64-unknown-linux-gnu"), Some("neoverse-n1")).unwrap().cpu, "neoverse-n1");
    #[cfg(feature = "target-x86")]
    assert_eq!(select(Some("x86_64-unknown-linux-gnu"), None).unwrap().cpu, "x86-64-v3");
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
    L usd @2 fx_usd 💰100.00 $ r
    ? = $ usd 💰108.25 0 1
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
            Expr::Import(b) => codegen.gen_import(&b.0, &b.1, b.2),
            Expr::Define(b) => { let (n, p, b, ex, rt) = *b; codegen.gen_function_typed(&n, p, &b, ex, rt, None).unwrap(); }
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
fn test_router_debug_prints_gated() {
    let input = "\
: ok:int r:handle
    0
: main:int
    rt 8080 1 \"GET\" \"/ping\" ok ok
";
    let mut parser = new_parser(Lexer::new(input), "router.llm".to_string());
    let exprs = parser.parse_module().unwrap();
    let default_dump = format!("{:?}", exprs);
    assert!(!default_dump.contains("raw_path: "), "unexpected debug print by default: {}", default_dump);
    assert!(!default_dump.contains("method: "), "unexpected debug print by default: {}", default_dump);

    let mut debug_parser = new_parser(Lexer::new(input), "router.llm".to_string());
    debug_parser.debug_router = true;
    let debug_exprs = debug_parser.parse_module().unwrap();
    let debug_dump = format!("{:?}", debug_exprs);
    assert!(debug_dump.contains("raw_path: "), "missing raw_path debug print: {}", debug_dump);
    assert!(debug_dump.contains("path: "), "missing path debug print: {}", debug_dump);
    assert!(debug_dump.contains("method: "), "missing method debug print: {}", debug_dump);
}

#[test]
fn test_cli_help_and_emit_sig_llmi() {
    use std::process::Command;

    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let help = Command::new(env!("CARGO_BIN_EXE_llmlang"))
        .arg("--help")
        .output()
        .unwrap();
    assert_eq!(help.status.code(), Some(0));
    let help_out = String::from_utf8_lossy(&help.stdout);
    assert!(help_out.contains("--emit-sig"), "missing --emit-sig in help:\n{}", help_out);
    assert!(help_out.contains(".llmi"), "missing .llmi in help:\n{}", help_out);
    assert!(!help_out.contains(".llms"), "stale .llms in help:\n{}", help_out);
    assert!(!help_out.contains("--parallel"), "stale --parallel in help:\n{}", help_out);

    let dir = std::env::temp_dir().join(format!("llmlang-emit-sig-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _cleanup = Cleanup(dir.clone());

    let src = dir.join("sample.llm");
    std::fs::write(&src, "X : inc:int x:int\n    + $ x 1\n").unwrap();

    // Standalone `--emit-sig` writes `<input>.llmi`
    let sig_only = Command::new(env!("CARGO_BIN_EXE_llmlang"))
        .arg(&src)
        .arg("--emit-sig")
        .output()
        .unwrap();
    assert_eq!(sig_only.status.code(), Some(0), "{}", String::from_utf8_lossy(&sig_only.stderr));
    let src_llmi = dir.join("sample.llm.llmi");
    assert!(src_llmi.exists(), "expected {:?} to be created", src_llmi);
    assert!(!dir.join("sample.llm.llms").exists());
    let sig_text = std::fs::read_to_string(&src_llmi).unwrap();
    assert!(sig_text.contains(": inc 1 -> int x:int"), "unexpected sig:\n{}", sig_text);

    // `-o <dir>/out.o --emit-sig` writes `<dir>/out.llmi`
    let obj_out = dir.join("out.o");
    let obj_run = Command::new(env!("CARGO_BIN_EXE_llmlang"))
        .arg(&src)
        .arg("--emit-sig")
        .arg("-o")
        .arg(&obj_out)
        .output()
        .unwrap();
    assert_eq!(obj_run.status.code(), Some(0), "{}", String::from_utf8_lossy(&obj_run.stderr));
    let out_llmi = dir.join("out.llmi");
    assert!(out_llmi.exists(), "expected {:?} to be created", out_llmi);
    assert!(!dir.join("out.llms").exists());
    let out_sig_text = std::fs::read_to_string(&out_llmi).unwrap();
    assert!(out_sig_text.contains(": inc 1 -> int x:int"), "unexpected sig:\n{}", out_sig_text);
}

#[test]
fn test_main_emits_argc_argv_and_args_init() {
    let context = Context::create();
    let input = r#"
I args count

X : helper:int
    @0 count

: main:int
    @0 helper
"#;
    let mut parser = new_parser(Lexer::new(input), "cli_main.llm".to_string());
    let exprs = parser.parse_module().unwrap();
    let codegen = CodeGen::new(&context, "cli_main.llm", llmlang::Config::default());
    codegen.register_component_imports(&parser.ffi_modules);
    codegen.register_imported_params(&parser.imported_params);
    codegen.register_imported_returns(&parser.imported_returns);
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
    let hir = llmlang::compiler::hir::lower::lower_module(
        &exprs,
        &codegen.lower_options(false, imp_params, imp_returns),
    )
    .unwrap();
    codegen.emit_hir_module(&hir).unwrap();
    let ir = codegen.module.print_to_string().to_string();

    assert!(
        ir.contains("define i64 @main(i32 %0, ptr %1)"),
        "expected main(i32, ptr) signature in IR:\n{}",
        ir
    );
    assert!(
        ir.contains("call void @llm_args_init(i32 %0, ptr %1)"),
        "expected llm_args_init call in main:\n{}",
        ir
    );
    assert!(
        ir.contains("define i64 @cli_main_helper()"),
        "non-main 0-arg helper should not take (i32, ptr):\n{}",
        ir
    );
    assert_eq!(
        ir.matches("call void @llm_args_init").count(),
        1,
        "only main should call llm_args_init:\n{}",
        ir
    );
}

#[test]
fn test_readonly_param_elision_and_inline_bytes_at() {
    let context = Context::create();
    let input = r#"
I bytes from_str at len

: sum_bytes:int b:bytes i:int n:int acc:int
    ? < $ i $ n
        @4 sum_bytes $ b + $ i 1 $ n + $ acc @2 at $ b $ i
        $ acc

: main:int
    L b @1 from_str "abc"
    @4 sum_bytes $ b 0 @1 len $ b 0
"#;
    let mut parser = new_parser(Lexer::new(input), "ro_scan.llm".to_string());
    let exprs = parser.parse_module().unwrap();
    let codegen = CodeGen::new(&context, "ro_scan.llm", llmlang::Config::default());
    codegen.register_component_imports(&parser.ffi_modules);
    codegen.register_imported_params(&parser.imported_params);
    codegen.register_imported_returns(&parser.imported_returns);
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
    let hir = llmlang::compiler::hir::lower::lower_module(
        &exprs,
        &codegen.lower_options(false, imp_params, imp_returns),
    )
    .unwrap();
    codegen.emit_hir_module(&hir).unwrap();
    let ir = codegen.module.print_to_string().to_string();

    // Extract the IR body of sum_bytes
    let start = ir.find("sum_bytes(").expect("sum_bytes missing from IR");
    let end = ir[start..].find("\n}\n").expect("sum_bytes closing brace missing");
    let fn_ir = &ir[start..start + end];

    assert!(
        !fn_ir.contains("@llm_dup"),
        "read-only recursive loop must not call llm_dup:\n{}",
        fn_ir
    );
    assert!(
        !fn_ir.contains("@llm_drop"),
        "read-only recursive loop must not call llm_drop:\n{}",
        fn_ir
    );
    assert!(
        !fn_ir.contains("@bytes_at"),
        "bytes at on statically typed bytes should be inlined:\n{}",
        fn_ir
    );
}
