use crate::common::new_parser;
use inkwell::context::Context;
use inkwell::passes::PassBuilderOptions;
use inkwell::targets::{CodeModel, RelocMode};
use inkwell::OptimizationLevel;
use llmlang::compiler::analysis::compute::{analyze_module, eval_kernel_cpu, ComputeScalarTy, ReduceOp};
use llmlang::compiler::codegen::compute_ir::{emit_ptx, emit_spirv, validate_spirv};
use llmlang::compiler::codegen::CodeGen;
use llmlang::compiler::hir::{HirRvalue, HirStmt};
use llmlang::compiler::lexer::Lexer;

fn lower_and_emit(input: &str, with_lib: bool) -> (llmlang::compiler::hir::HirModule, String) {
    let mut parser = new_parser(Lexer::new(input), "compute_test.llm".to_string());
    if with_lib {
        parser.import_paths.push("lib".to_string());
    }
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
        "compute_test.llm",
        &imp_params,
        &imp_returns,
    )
    .unwrap();

    let context = Context::create();
    let codegen = CodeGen::new(&context, "compute_test.llm", llmlang::Config::default());
    codegen.register_component_imports(&parser.ffi_modules);
    codegen.register_imported_params(&parser.imported_params);
    codegen.register_imported_returns(&parser.imported_returns);
    let hir = llmlang::compiler::hir::lower::lower_module(
        &exprs,
        &codegen.lower_options(false, imp_params, imp_returns),
    )
    .unwrap();
    codegen.emit_hir_module(&hir).unwrap();
    let ir = codegen.module.print_to_string().to_string();
    (hir, ir)
}

fn find_first_map_kernel(
    hir: &llmlang::compiler::hir::HirModule,
) -> Option<llmlang::compiler::analysis::compute::ComputeKernelIr> {
    for f in &hir.functions {
        for s in &f.body.stmts {
            if let HirStmt::Let { rvalue: HirRvalue::SoaMap(b), .. } = s {
                if b.kernel.is_some() {
                    return b.kernel.clone();
                }
            }
        }
    }
    None
}

#[test]
fn pure_i64_and_f64_maps_emit_simd_noalias_without_gpu_bloat() {
    let src = "\
# Vec x:int y:f64 name:str
: helper:int v:int
    * $ v 2
: add_abs:int v:int
    L d @1 helper $ v
    ? lt $ d 0 - 0 $ d + $ d 1
: f_lin:f64 v:f64
    + * $ v 1.5 -0.25
: main:int
    L r N Vec 8
    L m1 map $ r \"x\" add_abs
    L m2 map > m1 \"y\" f_lin
    0
";
    let (hir, ir) = lower_and_emit(src, false);
    assert!(ir.contains("define internal void @__llm_simd_map_"), "{}", ir);
    assert!(ir.contains("noalias"), "expected noalias on SIMD helper params: {}", ir);
    assert!(ir.contains("llvm.loop.vectorize.enable"), "expected loop vectorize md: {}", ir);
    assert!(ir.contains("llvm.memcpy"), "expected memcpy for untouched scalar cols: {}", ir);
    // Programs without `I compute` must NEVER emit GPU descriptors or hooks.
    assert!(!ir.contains("llm_compute_try_map"), "unexpected hook without I compute: {}", ir);
    assert!(!ir.contains("__llm_ptx_"), "unexpected PTX without I compute");

    // Verify both kernels produce valid PTX + valid SPIR-V and exact CPU eval.
    let mut kernels = Vec::new();
    for s in &hir.functions.last().unwrap().body.stmts {
        if let HirStmt::Let { rvalue: HirRvalue::SoaMap(b), .. } = s {
            kernels.push(b.kernel.clone().expect("expected pure kernel"));
        }
    }
    assert_eq!(kernels.len(), 2);
    assert_eq!(kernels[0].elem_ty, ComputeScalarTy::I64);
    assert!(!kernels[0].may_trap);
    assert_eq!(eval_kernel_cpu(&kernels[0], (-5i64) as u64).unwrap(), 10);
    assert_eq!(eval_kernel_cpu(&kernels[0], 4).unwrap(), 9);

    assert_eq!(kernels[1].elem_ty, ComputeScalarTy::F64);
    let f_out = f64::from_bits(eval_kernel_cpu(&kernels[1], 2.0f64.to_bits()).unwrap());
    assert!((f_out - 2.75).abs() < 1e-12);

    for k in &kernels {
        let ptx = emit_ptx(k);
        assert!(ptx.contains(".version 7.0"));
        assert!(ptx.contains(&format!("llm_kernel_{:016x}", k.hash)));
        let spv = emit_spirv(k);
        validate_spirv(&spv).unwrap();
    }
}

#[test]
fn compute_import_emits_ptx_spirv_descriptors_and_guarded_div_trap() {
    let src = "\
I compute enabled
# Row v:int
: inv:int x:int
    / 100 $ x
: main:int
    L r N Row 4
    L m map $ r \"v\" inv
    0
";
    let (hir, ir) = lower_and_emit(src, true);
    assert!(ir.contains("llm_compute_try_map"), "{}", ir);
    assert!(ir.contains("__llm_ptx_"), "{}", ir);
    assert!(ir.contains("__llm_spv_"), "{}", ir);
    assert!(ir.contains("__llm_kdesc_"), "{}", ir);
    // Because div may trap, CPU fallback keeps the unwinding loop (no SIMD helper).
    assert!(!ir.contains("define internal void @__llm_simd_map_"), "{}", ir);

    let k = find_first_map_kernel(&hir).expect("div kernel should still hoist with guard");
    assert!(k.may_trap);
    assert!(eval_kernel_cpu(&k, 0).is_err());
    assert_eq!(eval_kernel_cpu(&k, 4).unwrap(), 25);

    let ptx = emit_ptx(&k);
    assert!(ptx.contains("$L_trap:"), "{}", ptx);
    assert!(ptx.contains("div.s64"), "{}", ptx);
    let spv = emit_spirv(&k);
    validate_spirv(&spv).unwrap();
}

#[test]
fn impure_or_conditional_div_callbacks_are_not_hoisted() {
    let src = "\
# Rec x:int name:str m:money
: bad_str:str s:str
    $ s
: bad_panic:int x:int
    ? = $ x 0 ! \"boom\" $ x
: bad_branch_div:int x:int
    ? = $ x 0 0 / 10 $ x
: bad_money:money v:money
    💰+ $ v 💰1.00
: main:int
    L r N Rec 2
    L a map $ r \"name\" bad_str
    L b map $ r \"x\" bad_panic
    L c map $ r \"x\" bad_branch_div
    L d map $ r \"m\" bad_money
    0
";
    let (hir, ir) = lower_and_emit(src, false);
    assert!(!ir.contains("define internal void @__llm_simd_map_"), "{}", ir);
    for s in &hir.functions.last().unwrap().body.stmts {
        if let HirStmt::Let { rvalue: HirRvalue::SoaMap(b), .. } = s {
            assert!(b.kernel.is_none(), "callback {:?} must not be hoisted", b.func_name);
        }
    }
}

#[test]
fn fan_pure_reduction_detection_and_o3_llvm_vectorization() {
    let src = "\
# Data v:int
: work:int i:int
    * $ i 3
: add1:int x:int
    + $ x 1
: main:int
    L r N Data 64
    L m map $ r \"v\" add1
    L tot fan 2 8 idx @1 work $ idx acc val 0 + $ acc $ val
    $ tot
";
    let mut parser = new_parser(Lexer::new(src), "vec_o3.llm".to_string());
    let exprs = parser.parse_module().unwrap();
    let imp_params = Default::default();
    let imp_returns = Default::default();
    let context = Context::create();
    let codegen = CodeGen::new(&context, "vec_o3.llm", llmlang::Config::default());
    let mut hir = llmlang::compiler::hir::lower::lower_module(
        &exprs,
        &codegen.lower_options(false, imp_params, imp_returns),
    )
    .unwrap();
    analyze_module(&mut hir);

    let mut found_fan_add = false;
    for s in &hir.functions.last().unwrap().body.stmts {
        if let HirStmt::Let { rvalue: HirRvalue::FanScope(f), .. } = s {
            if let Some(red) = f.pure_reduction {
                assert_eq!(red.op, ReduceOp::Add);
                assert_eq!(red.elem_ty, ComputeScalarTy::I64);
                found_fan_add = true;
            }
        }
    }
    assert!(found_fan_add, "expected pure fan Add reduction");

    // Run `-O3` LLVM pass pipeline and verify vectorization transforms the SIMD map helper into vector ops.
    codegen.emit_hir_module(&hir).unwrap();
    let sel = llmlang::compiler::targets::select(None, None).unwrap();
    let tm = sel
        .target
        .create_target_machine(
            &sel.triple,
            &sel.cpu,
            &sel.features,
            OptimizationLevel::Aggressive,
            RelocMode::PIC,
            CodeModel::Default,
        )
        .unwrap();
    codegen.module.set_triple(&sel.triple);
    codegen.module.set_data_layout(&tm.get_target_data().get_data_layout());
    let opts = PassBuilderOptions::create();
    opts.set_loop_vectorization(true);
    opts.set_loop_slp_vectorization(true);
    codegen.module.run_passes("default<O3>", &tm, opts).unwrap();
    let opt_ir = codegen.module.print_to_string().to_string();
    assert!(
        opt_ir.contains("<2 x i64>") || opt_ir.contains("<4 x i64>") || opt_ir.contains("vector.body"),
        "expected vectorized IR after O3:\n{}",
        opt_ir
    );
}
