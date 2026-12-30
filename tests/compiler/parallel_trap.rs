use crate::common::*;
use inkwell::context::Context;
use llmlang::compiler::ast::Expr;
use llmlang::compiler::codegen::CodeGen;
use llmlang::compiler::error::CompileError;
use llmlang::compiler::hir::lower::lower_module;
use llmlang::compiler::lexer::Lexer;
use std::collections::HashMap;
use std::panic::{catch_unwind, AssertUnwindSafe};

fn compile_hir_src(src: &str) -> Result<String, CompileError> {
    let mut parser = new_parser(Lexer::new(src), "test.llm".to_string());
    let exprs = parser.parse_module()?;
    let context = Context::create();
    let codegen = CodeGen::new(&context, "test.llm", llmlang::Config::default());
    codegen.register_component_imports(&parser.ffi_modules);
    codegen.register_imported_params(&parser.imported_params);
    codegen.register_imported_returns(&parser.imported_returns);
    let imp_params: HashMap<_, _> = parser
        .imported_params
        .iter()
        .map(|(s, (_, t))| (s.clone(), t.clone()))
        .collect();
    let imp_returns: HashMap<_, _> = parser
        .imported_returns
        .iter()
        .map(|(s, (_, t))| (s.clone(), t.clone()))
        .collect();
    let mut opts = codegen.lower_options(false, imp_params, imp_returns);
    opts.fn_lines = parser.fn_lines();
    opts.expr_lines = parser.expr_lines;
    let hir = lower_module(&exprs, &opts)?;
    codegen.emit_hir_module(&hir)?;
    Ok(codegen.module.print_to_string().to_string())
}

#[test]
fn large_pure_expression_never_auto_forks() {
    let mut input = ": main:int x:int ".to_string();
    for _ in 0..30 {
        input.push_str("+ ");
    }
    input.push_str("$ ^0 ");
    for _ in 0..30 {
        input.push_str("1 ");
    }
    let ir = compile_hir_src(&input).unwrap();
    assert!(!ir.contains("llm_fork"), "unexpected implicit fork:\n{}", ir);
    assert!(!ir.contains("llm_scope_run"), "unexpected implicit scope:\n{}", ir);
    assert!(!ir.contains("parallel_task"), "unexpected parallel_task:\n{}", ir);
}

#[test]
fn explicit_structured_concurrency_emits_scope_and_channel_ir() {
    let src = "\
# Item v:int
: bump:int x:int
    + $ x 1
: work:int n:int
    + $ n 2
: main:int
    L q chan int 4
    . csend $ q 10
    L row N Item 2
    . S $ row v 0 3
    . S $ row v 1 5
    L mapped pmap 2 > row \"v\" bump
    L tot fan 2 4 idx @ work $ idx acc val 0 + $ acc $ val
    par 2 2
        a @ work 1
        b crecv $ q
        + > a + > b + > tot G > mapped v 0
";
    let ir = compile_hir_src(src).unwrap();
    assert!(ir.contains("call i64 @llm_chan_new"), "{}", ir);
    assert!(ir.contains("call i64 @llm_chan_send"), "{}", ir);
    assert!(ir.contains("call i64 @llm_chan_recv"), "{}", ir);
    assert!(ir.contains("@llm_scope_run_par"), "{}", ir);
    assert!(ir.contains("@llm_scope_run_fan"), "{}", ir);
    assert!(ir.contains("@llm_scope_run_pmap"), "{}", ir);
    assert!(ir.contains("define i64 @par_task_"), "{}", ir);
    assert!(ir.contains("define i64 @fan_task_"), "{}", ir);
    assert!(ir.contains("define i64 @fan_reduce_"), "{}", ir);
    assert!(ir.contains("define i64 @pmap_thunk_"), "{}", ir);
}

#[test]
fn loop_fork_guards_reject_unbounded_cycles_and_bad_bounds() {
    // Direct recursion crossing `par` without M "max_fork_depth" -> E031
    let direct = "\
: fib:int n:int
    ? lt $ n 2
        $ n
        par 2 2
            a @ fib - $ n 1
            b @ fib - $ n 2
            + > a > b
: main:int
    @ fib 10
";
    let err = compile_hir_src(direct).unwrap_err();
    assert_eq!(err.code, "E031", "{:?}", err);

    // Mutual recursion crossing `fan` without M "max_fork_depth" -> E031
    let mutual = "\
: f:int n:int
    ? lt $ n 1
        0
        fan 2 2 i @ g - $ n 1 acc v 0 + $ acc $ v
: g:int n:int
    @ f $ n
: main:int
    @ f 4
";
    let err_m = compile_hir_src(mutual).unwrap_err();
    assert_eq!(err_m.code, "E031", "{:?}", err_m);

    // Opt-in M "max_fork_depth" allows bounded divide-and-conquer
    let opt_in = "\
M \"max_fork_depth\" 4
: fib:int n:int
    ? lt $ n 2
        $ n
        par 2 2
            a @ fib - $ n 1
            b @ fib - $ n 2
            + > a > b
: main:int
    @ fib 6
";
    compile_hir_src(opt_in).expect("annotated fork recursion should compile");

    // Sequential loop calling `par` per iteration (outside `par`) is acyclic -> OK
    let seq_loop = "\
: pair_work:int x:int
    par 2 2
        a + $ x 1
        b + $ x 2
        + > a > b
: loop_fn:int n:int acc:int
    ? lt $ n 1
        $ acc
        @2 loop_fn - $ n 1 + $ acc @ pair_work $ n
: main:int
    @2 loop_fn 4 0
";
    compile_hir_src(seq_loop).expect("sequential outer loop around par should compile");

    // Literal zero/negative/excess bounds -> E031
    assert_eq!(compile_hir_src(": main:int\n    par 0 2\n        a 1\n        b 2\n        + > a > b\n").unwrap_err().code, "E031");
    assert_eq!(compile_hir_src(": main:int\n    fan 0 4 i $ i acc v 0 + $ acc $ v\n").unwrap_err().code, "E031");
    assert_eq!(compile_hir_src(": main:int\n    fan 2 -1 i $ i acc v 0 + $ acc $ v\n").unwrap_err().code, "E031");
    assert_eq!(compile_hir_src(": main:int\n    L q chan int 0\n    sl > q\n").unwrap_err().code, "E031");
    assert_eq!(compile_hir_src(": main:int\n    par 2 0 1\n").unwrap_err().code, "E031");
    assert_eq!(compile_hir_src("M \"max_fork_depth\" 17\n: main:int\n    0\n").unwrap_err().code, "E031");
    assert_eq!(compile_hir_src("M \"max_fork_depth\" 4\n# Row x:int\n: main:int\n    0\n").unwrap_err().code, "E031");
}

#[test]
fn concurrent_task_forbids_captured_shape_mutation_move_and_early_return() {
    // E032 direct S mutation on captured shape in par
    let direct_mut = "\
# Row v:int
: main:int
    L r N Row 2
    par 2 2
        a S $ r v 0 9
        b 1
        + > a > b
";
    assert_eq!(compile_hir_src(direct_mut).unwrap_err().code, "E032");

    // E032 indirect via alias binding in fan
    let alias_mut = "\
# Row v:int
: main:int
    L r N Row 2
    fan 2 2 i L alias $ r S $ alias v 0 $ i acc v 0 + $ acc $ v
";
    assert_eq!(compile_hir_src(alias_mut).unwrap_err().code, "E032");

    // E032 transitive via helper function mutating shape param
    let helper_mut = "\
# Row v:int
: mut_helper:int r:Row i:int
    S $ r v 0 $ i
: wrap_mut:int r:Row i:int
    @2 mut_helper $ r $ i
: main:int
    L r N Row 2
    par 2 2
        a @2 wrap_mut $ r 5
        b G $ r v 1
        + > a > b
";
    assert_eq!(compile_hir_src(helper_mut).unwrap_err().code, "E032");

    // E032 direct A append on captured shape in par
    let direct_append = "\
# Row v:int
: main:int
    L r N Row 2
    par 2 2
        a A $ r
        b 1
        + > a > b
";
    assert_eq!(compile_hir_src(direct_append).unwrap_err().code, "E032");

    // E032 transitive A append via helper function in par
    let helper_append = "\
# Row v:int
: append_helper:int r:Row
    A $ r
: main:int
    L r N Row 2
    par 2 2
        a @1 append_helper $ r
        b G $ r v 0
        + > a > b
";
    assert_eq!(compile_hir_src(helper_append).unwrap_err().code, "E032");

    // E024 A on non-shape operand
    let bad_append = "\
: main:int
    L x 42
    A $ x
";
    assert_eq!(compile_hir_src(bad_append).unwrap_err().code, "E024");

    // Positive: read-only G on captured shape and local N inside task are allowed
    let ok_local = "\
# Row v:int
: main:int
    L r N Row 2
    . S $ r v 0 7
    par 2 2
        a L loc N Row 1 . S $ loc v 0 3 + G $ r v 0 G > loc v 0
        b G $ r v 0
        + > a > b
";
    compile_hir_src(ok_local).expect("read-only capture and thread-local shape should pass");

    // E016: moving captured outer variable in par task or fan reduce
    let move_in_par = "\
: main:int
    L s sc \"a\" \"b\"
    par 2 2
        a sl > s
        b 1
        + > a > b
";
    assert_eq!(compile_hir_src(move_in_par).unwrap_err().code, "E016");

    let move_in_reduce = "\
: main:int
    L s sc \"a\" \"b\"
    fan 2 2 i $ i acc v 0 + $ acc sl > s
";
    assert_eq!(compile_hir_src(move_in_reduce).unwrap_err().code, "E016");

    // E029: R inside par branch, fan task, fan reducer forbidden; R in par join_body allowed
    let ret_par_branch = "\
: main:int
    par 2 2
        a R 9
        b 1
        + > a > b
";
    assert_eq!(compile_hir_src(ret_par_branch).unwrap_err().code, "E029");

    let ret_fan_task = "\
: main:int
    fan 2 2 i R $ i acc v 0 + $ acc $ v
";
    assert_eq!(compile_hir_src(ret_fan_task).unwrap_err().code, "E029");

    let ret_fan_reduce = "\
: main:int
    fan 2 2 i $ i acc v 0 R $ acc
";
    assert_eq!(compile_hir_src(ret_fan_reduce).unwrap_err().code, "E029");

    let ret_par_join = "\
: check:int
    par 2 2
        a 10
        b 20
        ? gt $ a 5 R > a > b
: main:int
    @0 check
";
    compile_hir_src(ret_par_join).expect("R in par join_body should be allowed");
}

#[test]
fn typed_channel_and_pmap_type_errors() {
    assert_eq!(compile_hir_src(": main:int\n    L q chan int 4\n    . csend $ q \"bad\"\n    0\n").unwrap_err().code, "E024");
    assert_eq!(compile_hir_src(": f:int q:chan:int\n    csend $ q \"bad\"\n: main:int\n    0\n").unwrap_err().code, "E024");
    assert_eq!(compile_hir_src(": bad:chan:chan:int\n    0\n").unwrap_err().code, "E022");
    assert_eq!(compile_hir_src(": bad:chan:MissingShape\n    0\n").unwrap_err().code, "E006");
    assert_eq!(compile_hir_src("# Row v:int\n: two:int a:int b:int\n    + $ a $ b\n: main:int\n    L r N Row 2\n    . pmap 2 > r \"v\" two\n    0\n").unwrap_err().code, "E024");
    assert_eq!(compile_hir_src("# Row v:int\n: bad_ret:str a:int\n    str $ a\n: main:int\n    L r N Row 2\n    . pmap 2 > r \"v\" bad_ret\n    0\n").unwrap_err().code, "E024");
}

#[test]
fn test_positive_trap() {
    let context = Context::create();
    let input = "X : main:int ^ ! \"fail\" 42";
    let mut parser = new_parser(Lexer::new(input), "test.llm".to_string());
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    let exprs = parser.parse_module().unwrap();
    if let Expr::Define(b) = exprs[0].clone() {
        let (name, params, body, exported, rt) = *b;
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
    if let Expr::Define(b) = exprs[0].clone() {
        let (name, params, body, exported, rt) = *b;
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
        if let Expr::Define(b) = expr {
            let (n, p, b, exported, rt) = *b;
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
            Expr::Import(b) => codegen.gen_import(&b.0, &b.1, b.2),
            Expr::Define(b) => { let (n, p, b, exported, rt) = *b; codegen.gen_function_typed(&n, p, &b, exported, rt, None).unwrap(); }
            _ => {}
        }
    }
    let ir = codegen.module.print_to_string().to_string();
    assert!(ir.contains("llm_try"));
    assert!(ir.contains("call i64 @loop"));
}

#[test]
fn test_esoteric_multi_move_error() {
    let context = Context::create();
    let input = "X : main:int x:int ^ > x $ x";
    let mut parser = new_parser(Lexer::new(input), "test.llm".to_string());
    let codegen = CodeGen::new(&context, "test", llmlang::Config::default());
    let exprs = parser.parse_module().unwrap();
    if let Expr::Define(b) = exprs[0].clone() {
        let (name, params, body, _, rt) = *b;
        let result = catch_unwind(AssertUnwindSafe(|| {
            codegen.gen_function_typed(&name, params, &body, false, rt, None).unwrap();
        }));
        assert!(result.is_err());
    }
}

#[test]
fn test_concurrency_e031_e032_bypasses_56() {
    // E032 bypass 1: helper wraps shape param in `?` before mutating with `S`
    let bypass_if = r#"
# Row v:int
: sneaky_mut:int r:Row
    L x ? 1 $ r $ r
    S $ x v 0 99
: main:int
    L r N Row 1
    par 2 2
        a @1 sneaky_mut $ r
        b @1 sneaky_mut $ r
        + $ a $ b
"#;
    assert_eq!(compile_hir_src(bypass_if).unwrap_err().code, "E032");

    // E032 bypass 2: helper returns borrowed shape param (Dup), then mutated inside `par`
    let bypass_ret = r#"
# Row v:int
: id_row:Row r:Row
    $ r
: main:int
    L r N Row 1
    par 2 2
        a S @1 id_row $ r v 0 1
        b S @1 id_row $ r v 0 2
        + $ a $ b
"#;
    assert_eq!(compile_hir_src(bypass_ret).unwrap_err().code, "E032");

    // E031 bypass: expand template containing `par` calling back into recursive caller
    let bypass_tmpl = r#"
: fork_tmpl:int x:int`
    par 2 1 r @1 loop $ x $ r
: loop:int n:int
    ? lt $ n 1 0 @1 fork_tmpl - $ n 1
: main:int
    @1 loop 3
"#;
    assert_eq!(compile_hir_src(bypass_tmpl).unwrap_err().code, "E031");
}

#[test]
fn test_issue_60_otel_unwind_exit_ffi_map_no_dup_and_flt_underflow_check() {
    // 1. OTel span function that calls a panicking callee must invoke and call llm_otel_exit_span in cleanup
    let otel_src = "\
: boom:int x:int
    ? = $ x 0 ! \"boom\" 1
M \"otel\" \"traced_work\" : traced:int x:int
    @1 boom $ x
: main:int
    ^ @1 traced 0 42
";
    let ir_otel = compile_hir_src(otel_src).expect("otel unwind IR");
    let enter_pos = ir_otel.find("llm_otel_enter_span").expect("enter span");
    let fn_start = ir_otel[..enter_pos].rfind("define ").expect("fn start");
    let fn_end = ir_otel[enter_pos..].find("\n}").map(|i| enter_pos + i + 2).unwrap_or(ir_otel.len());
    let traced_ir = &ir_otel[fn_start..fn_end];
    assert!(
        traced_ir.contains("unwind_cleanup") && traced_ir.contains("call void @llm_otel_exit_span()"),
        "expected llm_otel_exit_span in unwind cleanup landing pad:\n{}",
        traced_ir
    );

    // 2. map with @ffi str trim must NOT emit map_dup, and flt must emit flt_dst_underflow check
    let soa_src = "\
I str trim
# Row s:str
: keep:int s:str
    gt sl $ s 0
: main:int
    L r N Row 1
    . S $ r s 0 \" hi \"
    L m map $ r \"s\" trim
    L f flt $ m keep
    sl $ f
";
    let ir_soa = compile_hir_src(soa_src).expect("soa map/flt IR");
    assert!(
        !ir_soa.contains("%map_dup = call i64 @llm_dup"),
        "expected no llm_dup before @ffi map callback:\n{}",
        ir_soa
    );
    assert!(
        ir_soa.contains("flt_dst_underflow"),
        "expected flt_dst_underflow consistency check:\n{}",
        ir_soa
    );
}
