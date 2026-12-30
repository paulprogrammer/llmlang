use crate::common::new_parser;
use llmlang::compiler::ast::Expr;
use llmlang::compiler::hir::lower::lower_module;
use llmlang::compiler::hir::LowerOptions;
use llmlang::compiler::lexer::Lexer;
use llmlang::compiler::parser::{FsSignatureResolver, SignatureResolver};
use std::collections::HashMap;
use std::fs;
use std::path::Path;

#[test]
fn driver_sdk_c_abi_header_is_frozen() {
    let hdr = fs::read_to_string("include/llmlang_driver.h")
        .expect("include/llmlang_driver.h must exist");
    for token in [
        "LLM_DRIVER_ABI_MAGIC   0x4C445256u",
        "LLM_DRIVER_ABI_VERSION 1u",
        "llm_db_driver_init_v1",
        "typedef struct LlmHostApiV1",
        "typedef struct LlmDriverV1",
        "params_row_count",
        "params_col_type",
        "rows_new",
        "rows_finish",
        "rows_abort",
    ] {
        assert!(hdr.contains(token), "missing C ABI contract symbol '{}'", token);
    }
}

#[test]
fn builtin_and_core_component_llmi_signatures_are_stable() {
    let resolver = FsSignatureResolver;
    let required_builtins: &[(&str, &[&str])] = &[
        ("io", &[": stdin 0 -> handle", ": stdout 0 -> handle", ": stderr 0 -> handle"]),
        ("err", &[": code 0 -> int", ": msg 0 -> str", ": clear 0 -> int", ": fail 2 -> int"]),
        ("num", &[": int 1 -> int", ": float 1 -> f64", ": money 1 -> money", ": to_money 1 -> money", ": to_float 1 -> f64"]),
        ("file", &[": open 2 -> handle", ": close 1 -> int"]),
        ("http", &[
            ": serve 1 -> handle",
            ": encode 1 -> str",
            ": cookie 2 -> str",
            ": query_param 2 -> str",
            ": form_param 2 -> str",
            ": bearer_token 1 -> str",
            ": reply 4 -> int",
            ": reply_bytes 4 -> int",
            ": problem 4 -> int",
            ": ctx_str 2 -> str",
            ": set_ctx_str 3 -> int",
        ]),
        ("db", &[": connect 2 -> handle", ": query 4 -> any_shape", ": exec 3 -> int", ": insert 3 -> int", ": get 4 -> any_shape", ": load_driver 1 -> int"]),
        ("json", &[": parse 1 -> handle", ": stringify 1 -> str", ": get_float 2 -> f64", ": arr_contains_str 2 -> bool"]),
        ("bytes", &[": from_str 1 -> bytes", ": to_str 1 -> str", ": eq 2 -> bool"]),
        ("env", &[": get 1 -> str", ": get_or 2 -> str", ": get_int_or 3 -> int", ": get_bool_or 2 -> bool"]),
        ("crypto", &[
            ": sign 2 -> str",
            ": verify 3 -> int",
            ": encrypt 2 -> str",
            ": decrypt 2 -> str",
            ": random_bytes 1 -> bytes",
            ": sha256 1 -> bytes",
            ": hmac_sha256 2 -> bytes",
            ": ct_eq 2 -> bool",
            ": ct_eq_bytes 2 -> bool",
        ]),
        ("cms", &[": unwrap 2 -> str"]),
        ("str", &[": eq 2 -> bool", ": eq_ci 2 -> bool", ": eq_flat 2 -> bool", ": eq_opts 3 -> bool", ": fold 2 -> str", ": starts_with 2 -> bool", ": ends_with 2 -> bool", ": contains 2 -> bool", ": regex_cache_config 2 -> int", ": regex_cache_clear 0 -> int", ": regex_cache_stats 0 -> str"]),
    ];

    for (module, expected) in required_builtins {
        let content = resolver
            .resolve(module, &["lib".to_string()], "stability.llm")
            .unwrap_or_else(|e| panic!("failed to resolve built-in '{}': {}", module, e));
        for sig in *expected {
            assert!(
                content.contains(sig),
                "built-in module '{}' missing frozen signature '{}'",
                module,
                sig
            );
        }
    }

    for lib_mod in ["store", "multipart", "jose", "oauth", "pg", "sqlite", "duckdb", "redis", "mongodb", "compute", "spool", "store_gcs"] {
        let llmi = Path::new("lib").join(lib_mod).join(format!("{}.llmi", lib_mod));
        assert!(llmi.is_file(), "missing core component interface {}", llmi.display());
    }
    assert!(Path::new("lib/otel.llmi").is_file(), "missing lib/otel.llmi");
    assert!(Path::new("lib/bignum.llmi").is_file(), "missing lib/bignum.llmi");

    for comp in [
        "tls", "crypto", "compute", "fetch", "store", "multipart", "jose", "oauth", "pg", "sqlite", "duckdb",
        "redis", "mongodb", "spool", "store_gcs",
    ] {
        let toml = Path::new("lib").join(comp).join("component.toml");
        assert!(toml.is_file(), "missing component manifest {}", toml.display());
    }
}

#[test]
fn diagnostics_e000_through_e033_are_documented() {
    let diag = fs::read_to_string("docs/diagnostics.md").expect("docs/diagnostics.md must exist");
    for code in 0..=33 {
        let tag = format!("E{:03}", code);
        assert!(
            diag.contains(&tag),
            "docs/diagnostics.md is missing documentation for {}",
            tag
        );
    }
}

#[test]
fn core_2_0_grammar_and_docs_remain_valid() {
    let src = "\
I db load_driver\n\
I str regex_cache_config\n\
I str regex_cache_stats\n\
# Row id:int name:str payload:json\n\
: allow:int r:handle\n\
    1\n\
: cents:money m:money\n\
    💰+ $ m 💰12.50\n\
: rem3:int x:int\n\
    % $ x 3\n\
: deny_std:int r:handle\n\
    0\n\
: inc:int x:int\n\
    + $ x 1\n\
: chan_echo:int q:chan:str\n\
    csend $ q \"ok\"\n\
M \"guard\" \"allow\"\n\
M \"deny\" \"deny_std\"\n\
X : handler:int req:handle\n\
    0\n\
: main:int\n\
    . @2 regex_cache_config 64 \"lru\"\n\
    L st @0 regex_cache_stats\n\
    L q chan str 2\n\
    . @ chan_echo $ q\n\
    L got crecv > q\n\
    L r N Row 1\n\
    . S $ r id 0 1\n\
    L mapped pmap 2 > r \"id\" inc\n\
    L sum fan 2 2 idx + $ idx 1 acc v 0 + $ acc $ v\n\
    L pv par 2 2\n\
        a + G $ mapped id 0 $ sum\n\
        b sl $ got\n\
        + > a > b\n\
    L s \"\"\"raw\nmultiline\n\"quoted\"\n\"\"\"\n\
    . ? = $ s \"\" R -1 0\n\
    match $ s 1\n\
        \"x\" 1\n\
        0\n";
    let mut parser = new_parser(Lexer::new(src), "contract.llm".to_string());
    let exprs = parser.parse_module().expect("contract grammar must parse");
    assert!(exprs.iter().any(|e| matches!(e, Expr::Import(b) if b.0 == "db" && b.1 == "load_driver")));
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
    let mut opts = LowerOptions::default();
    opts.imported_params = imp_params;
    opts.imported_returns = imp_returns;
    lower_module(&exprs, &opts).expect("contract grammar must typecheck and lower");

    for doc in [
        "STABILITY.md",
        "LLM_SPEC.md",
        "LLM_SPEC.txt",
        "docs/spec/http.md",
        "docs/spec/http.txt",
        "docs/spec/databases.md",
        "docs/spec/databases.txt",
        "docs/spec/concurrency.md",
        "docs/spec/concurrency.txt",
        "docs/runtime-internals.md",
        "docs/driver-sdk.md",
        "docs/design/release-and-soak.md",
        "docs/databases.md",
        "docs/components.md",
        "docs/design/architecture.md",
    ] {
        let meta = fs::metadata(doc).unwrap_or_else(|e| panic!("missing {}: {}", doc, e));
        assert!(meta.len() > 200, "doc {} unexpectedly empty", doc);
    }
}

#[test]
fn plain_text_specs_are_up_to_date() {
    let status = std::process::Command::new("python3")
        .args(["scripts/gen-plain-spec.py", "--check"])
        .status()
        .expect("failed to invoke python3 scripts/gen-plain-spec.py --check");
    assert!(
        status.success(),
        "plain-text spec copies are out of date; run `python3 scripts/gen-plain-spec.py`"
    );
}
