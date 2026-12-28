use llmlang::compiler::lexer::Lexer;
use llmlang::compiler::parser::Parser;
use llmlang::compiler::codegen::CodeGen;
use inkwell::context::Context;
use std::env;
use std::fs;
use std::process;

fn print_help() {
    println!("\
llmlang v{}
The Turing-complete, polymorphic language optimized for LLM token usage and execution speed.

USAGE:
    llmlang <INPUT> [OPTIONS]
    llmlang test <PATH> [--test-data-dir <DIR>] [--format <text|json>] [-I <PATH>]
    llmlang docs <INPUT> [-I <PATH>]
    llmlang strip-docs <INPUT>

ARGS:
    <INPUT>             Path to the .llm source file

SUBCOMMANDS:
    test                Discover and run functions tagged with M \"test\".
                        <PATH> is a .llm file or a directory scanned recursively.
                        --test-data-dir sets the sandbox TEST_DATA_DIR (default ./tests/data).
                        --format selects text (default) or json output.
    docs                Extract /// doc comments for a .llm file as JSON.
    strip-docs          Print a .llm file with /// doc comment lines removed.

OPTIONS:
    -o <OUTPUT>         Path to the output file (object file by default)
    -S, --emit-ir       Emit LLVM IR to stdout or to the file specified by -o
    --emit-sig          Emit structural interface/signature file (.llmi) for indexing
    -c, --config <FILE> Path to a JSON configuration file
    -I <PATH>           Add a directory to the module search path
    --threads <NUM>     Set the number of worker threads (default: 8)
    --queue <NUM>       Set the thread pool queue size (default: 64)
    --target <TRIPLE>   Emit code for another target (e.g. aarch64-unknown-linux-gnu;
                        default: host). See --version for the built-in backends.
    --cpu <NAME>        CPU to generate code for: defaults to x86-64-v3 on x86_64
                        (portable datacenter baseline: AVX2/FMA/BMI2) and generic
                        on aarch64/riscv64. Pass native to tune for the build
                        machine, or an LLVM CPU name (x86-64-v2, neoverse-n1...).
                        Also read from LLM_CPU.
    --sanitize          Instrument the generated code with AddressSanitizer
                        (link with llm-clang under LLM_SANITIZE=1).
    --debug-router      Log incoming request method/path/raw_path to stdout in
                        generated HTTP routers (also read from LLM_DEBUG_ROUTER=1).
    -h, --help          Print help information
    -V, --version       Print version information
", env!("CARGO_PKG_VERSION"));
}

fn print_version() {
    let llvm_version = inkwell::support::get_llvm_version();
    println!("llmlang {}", env!("CARGO_PKG_VERSION"));
    println!("Build Options:");
    println!("  LLVM Version: {}.{}.{}", llvm_version.0, llvm_version.1, llvm_version.2);
    println!("  Targets: {} (64-bit; select with --target <triple>)", llmlang::compiler::targets::built().join(", "));
    println!("  Ownership: linear state checking enabled");
    println!("  Optimization: monomorphization expansion enabled");
}

/// `llmlang components <file.llm>... [-I <path>]...`: prints the build plan
/// for the component libraries the given sources import (see components.rs).
fn run_components_command(args: &[String]) -> ! {
    let mut files = Vec::new();
    let mut import_paths = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "-I" {
            i += 1;
            if i < args.len() {
                import_paths.push(args[i].clone());
            }
        } else {
            files.push(args[i].clone());
        }
        i += 1;
    }
    let mut modules = Vec::new();
    let mut implied: Vec<String> = Vec::new();
    for f in &files {
        let src = fs::read_to_string(f).unwrap_or_else(|e| {
            eprintln!("E999: Could not read {}: {}", f, e);
            process::exit(1);
        });
        for m in llmlang::components::imported_modules(&src) {
            if !modules.contains(&m) {
                modules.push(m);
            }
        }
        for m in llmlang::components::discover_implied_components(&src, &import_paths) {
            if !modules.contains(&m) {
                modules.push(m.clone());
            }
            if !implied.contains(&m) {
                implied.push(m);
            }
        }
    }
    match llmlang::components::resolve(&modules, &import_paths) {
        Ok(plan) => {
            // Implied components back builtin functions: without them the
            // program would link and then fail at runtime.
            for m in &implied {
                if !plan.iter().any(|c| &c.name == m) {
                    eprintln!("E019: component '{}' (needed by this program's imports) not found in import paths; pass -I <llmlang>/lib", m);
                    process::exit(1);
                }
            }
            print!("{}", llmlang::components::render_plan(&plan));
            process::exit(0);
        }
        Err(e) => {
            eprintln!("E019: {}", e);
            process::exit(1);
        }
    }
}

fn run_test_command(args: &[String]) -> ! {
    let mut path: Option<String> = None;
    let mut test_data_dir: Option<String> = None;
    let mut format = "text".to_string();
    let mut import_paths = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--test-data-dir" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("--test-data-dir requires a value");
                    process::exit(1);
                }
                test_data_dir = Some(args[i].clone());
            }
            "--format" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("--format requires a value (text or json)");
                    process::exit(1);
                }
                format = args[i].clone();
            }
            arg if arg.starts_with("--test-data-dir=") => {
                test_data_dir = Some(arg["--test-data-dir=".len()..].to_string());
            }
            arg if arg.starts_with("--format=") => {
                format = arg["--format=".len()..].to_string();
            }
            "-I" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("-I requires a path");
                    process::exit(1);
                }
                import_paths.push(args[i].clone());
            }
            arg if !arg.starts_with('-') => {
                path = Some(arg.to_string());
            }
            other => {
                eprintln!("Unknown argument: {}", other);
                process::exit(1);
            }
        }
        i += 1;
    }

    if format != "text" && format != "json" {
        eprintln!("Unknown format '{}' (expected text or json)", format);
        process::exit(1);
    }
    let path = path.unwrap_or_else(|| {
        eprintln!("E998: No input file specified");
        process::exit(1);
    });

    // Collect target files: a single .llm file or all .llm files under a directory.
    let mut files = Vec::new();
    let meta = std::fs::metadata(&path).unwrap_or_else(|e| {
        eprintln!("E999: Could not read {}: {}", path, e);
        process::exit(1);
    });
    if meta.is_dir() {
        for entry in walkdir::WalkDir::new(&path).into_iter().filter_map(|e| e.ok()) {
            if entry.path().extension().and_then(|s| s.to_str()) == Some("llm") {
                files.push(entry.path().display().to_string());
            }
        }
        files.sort();
    } else {
        files.push(path.clone());
    }

    let mut reports = Vec::new();
    for file in &files {
        match llmlang::testing::run_tests(file, test_data_dir.as_deref(), &import_paths) {
            Ok(report) => reports.push(report),
            Err(err) => {
                eprintln!("{}", err);
                process::exit(1);
            }
        }
    }

    let total: usize = reports.iter().map(|r| r.total).sum();
    let passed: usize = reports.iter().map(|r| r.passed).sum();
    let failed: usize = reports.iter().map(|r| r.failed).sum();

    if format == "json" {
        let payload = serde_json::json!({
            "total": total,
            "passed": passed,
            "failed": failed,
            "files": reports,
        });
        println!("{}", serde_json::to_string_pretty(&payload).unwrap());
    } else {
        for report in &reports {
            if report.total == 0 {
                continue;
            }
            println!("Running {} tests from {}", report.total, report.file);
            for r in &report.results {
                if r.passed {
                    println!("  PASS {} ({} ns)", r.name, r.duration_ns);
                } else {
                    println!(
                        "  FAIL {} ({} ns): {}",
                        r.name,
                        r.duration_ns,
                        r.panic_message.as_deref().unwrap_or("test failed")
                    );
                }
            }
        }
        if total == 0 {
            println!("0 tests found");
        } else {
            println!("Summary: {} passed, {} failed, {} total", passed, failed, total);
        }
    }

    process::exit(if failed > 0 { 1 } else { 0 });
}

fn main() {
    let args: Vec<String> = env::args().collect();

    if args.len() < 2 {
        print_help();
        process::exit(1);
    }

    if args[1] == "test" {
        run_test_command(&args[2..]);
    }
    if args[1] == "components" {
        run_components_command(&args[2..]);
    }
    if args[1] == "docs" {
        let mut path: Option<String> = None;
        let mut import_paths = Vec::new();
        let mut i = 2;
        while i < args.len() {
            if args[i] == "-I" {
                i += 1;
                if i < args.len() {
                    import_paths.push(args[i].clone());
                }
            } else if !args[i].starts_with('-') {
                path = Some(args[i].clone());
            }
            i += 1;
        }
        let Some(input_path) = path else {
            eprintln!("Usage: llmlang docs <INPUT> [-I <PATH>]");
            process::exit(1);
        };
        let src = fs::read_to_string(&input_path).unwrap_or_else(|e| {
            eprintln!("E999: Could not read {}: {}", input_path, e);
            process::exit(1);
        });
        let mut parser = match Parser::new(Lexer::new(&src), input_path.clone()) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("{}", e);
                process::exit(1);
            }
        };
        parser.import_paths = import_paths;
        if let Err(e) = parser.parse_module() {
            eprintln!("{}", e);
            process::exit(1);
        }
        let val = llmlang::compiler::docs::extract_module_docs_json(
            &input_path,
            &src,
            &parser.top_level_spans,
        );
        println!("{}", serde_json::to_string_pretty(&val).unwrap());
        process::exit(0);
    }
    if args[1] == "strip-docs" {
        let Some(input_path) = args.get(2) else {
            eprintln!("Usage: llmlang strip-docs <INPUT>");
            process::exit(1);
        };
        let src = fs::read_to_string(input_path).unwrap_or_else(|e| {
            eprintln!("E999: Could not read {}: {}", input_path, e);
            process::exit(1);
        });
        print!("{}", llmlang::compiler::docs::strip_doc_comments(&src));
        process::exit(0);
    }

    let mut input_path = None;
    let mut output_path = None;
    let mut emit_ir = false;
    let mut emit_sig = false;
    let mut config = llmlang::Config::default();
    let mut import_paths = Vec::new();

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_help();
                process::exit(0);
            }
            "-V" | "--version" => {
                print_version();
                process::exit(0);
            }
            "-o" => {
                i += 1;
                if i < args.len() {
                    output_path = Some(&args[i]);
                }
            }
            "-c" | "--config" => {
                i += 1;
                if i < args.len() {
                    let config_str = fs::read_to_string(&args[i]).unwrap_or_else(|_| {
                        eprintln!("Could not read config file {}", args[i]);
                        process::exit(1);
                    });
                    config = serde_json::from_str(&config_str).unwrap_or_else(|e| {
                        eprintln!("Could not parse config file {}: {}", args[i], e);
                        process::exit(1);
                    });
                }
            }
            "-I" => {
                i += 1;
                if i < args.len() {
                    import_paths.push(args[i].clone());
                }
            }
            "--threads" => {
                i += 1;
                if i < args.len() {
                    config.max_threads = args[i].parse().unwrap_or(8);
                }
            }
            "--queue" => {
                i += 1;
                if i < args.len() {
                    config.queue_size = args[i].parse().unwrap_or(64);
                }
            }
            "--target" => {
                i += 1;
                match args.get(i) {
                    Some(t) if !t.starts_with('-') => config.target = Some(t.clone()),
                    _ => {
                        eprintln!("E021: --target requires a triple (e.g. aarch64-unknown-linux-gnu)");
                        process::exit(1);
                    }
                }
            }
            arg if arg.starts_with("--target=") => {
                config.target = Some(arg["--target=".len()..].to_string());
            }
            "--cpu" => {
                i += 1;
                match args.get(i) {
                    Some(c) if !c.starts_with('-') => config.cpu = Some(c.clone()),
                    _ => {
                        eprintln!("E021: --cpu requires a CPU name (native, x86-64-v2, neoverse-n1, ...)");
                        process::exit(1);
                    }
                }
            }
            arg if arg.starts_with("--cpu=") => {
                config.cpu = Some(arg["--cpu=".len()..].to_string());
            }
            "--sanitize" => {
                config.sanitize = true;
            }
            "--debug-router" => {
                config.debug_router = true;
            }
            "--emit-ir" | "-S" => {
                emit_ir = true;
            }
            "--emit-sig" => {
                emit_sig = true;
            }
            path if !path.starts_with('-') => {
                input_path = Some(path);
            }
            _ => {
                eprintln!("Unknown argument: {}", args[i]);
                process::exit(1);
            }
        }
        i += 1;
    }

    if config.cpu.is_none() {
        config.cpu = std::env::var("LLM_CPU").ok().filter(|c| !c.trim().is_empty());
    }
    if config.target.is_some() || config.cpu.is_some() {
        if let Err(e) = llmlang::compiler::targets::select(config.target.as_deref(), config.cpu.as_deref()) {
            eprintln!("{}", e);
            process::exit(1);
        }
    }

    let input_path_str = input_path.expect("E998: No input file specified");
    let input = fs::read_to_string(input_path_str).unwrap_or_else(|_| {
        eprintln!("E999: Could not read file {}", input_path_str);
        process::exit(1);
    });

    if !config.debug_router
        && matches!(std::env::var("LLM_DEBUG_ROUTER").as_deref(), Ok("1") | Ok("true"))
    {
        config.debug_router = true;
    }
    let debug_router = config.debug_router;

    let context = Context::create();
    let codegen = CodeGen::new(&context, input_path_str, config);

    let lexer = Lexer::new(&input);
    let mut parser = match Parser::new(lexer, input_path_str.to_string()) {
        Ok(p) => p,
        Err(err) => {
            eprintln!("{}", err);
            process::exit(1);
        }
    };
    parser.import_paths = import_paths;
    parser.debug_router = debug_router;
    
    let expressions = match parser.parse_module() {
        Ok(exprs) => exprs,
        Err(err) => {
            eprintln!("{}", err);
            process::exit(1);
        }
    };

    codegen.register_component_imports(&parser.ffi_modules);
    codegen.register_imported_params(&parser.imported_params);
    codegen.register_imported_returns(&parser.imported_returns);
    let imported_params: std::collections::HashMap<_, _> =
        parser.imported_params.iter().map(|(sym, (_, types))| (sym.clone(), types.clone())).collect();
    let imported_returns: std::collections::HashMap<_, _> =
        parser.imported_returns.iter().map(|(sym, (_, ty))| (sym.clone(), ty.clone())).collect();

    // 1. Semantic Verification Pass, over every function: a function that
    //    nothing calls yet is still checked, so its errors surface now
    //    instead of when a caller is added.
    let fn_lines = parser.fn_lines();
    if let Err(err_code) = llmlang::compiler::analysis::verify::verify_module_with_spans(
        &expressions,
        input_path_str,
        &imported_params,
        &imported_returns,
        &parser.expr_lines,
        &fn_lines,
    ) {
        eprintln!("{}", err_code);
        process::exit(1);
    }

    // 2. Dead Function Elimination (DFE)
    let expressions = llmlang::compiler::analysis::prune_dead_code(expressions);

    let mut lower_opts = codegen.lower_options(true, imported_params, imported_returns);
    lower_opts.expr_lines = parser.expr_lines;
    lower_opts.fn_lines = fn_lines;
    let hir = match llmlang::compiler::hir::lower::lower_module(&expressions, &lower_opts) {
        Ok(hir) => hir,
        Err(err) => {
            eprintln!("{}", err);
            process::exit(1);
        }
    };
    if let Err(err) = codegen.emit_hir_module(&hir) {
        eprintln!("{}", err);
        process::exit(1);
    }

    if emit_sig || (output_path.is_some() && codegen.has_exports.get()) {
        let mut docs_map = std::collections::HashMap::new();
        let mut prev_end = 0usize;
        for sp in &parser.top_level_spans {
            if sp.kind == "function" || sp.kind == "shape" {
                if let Some(ref name) = sp.name {
                    if let Some(doc) =
                        llmlang::compiler::docs::extract_triple_slash_doc(&input, sp.start_byte, prev_end)
                    {
                        docs_map.insert(name.clone(), doc);
                    }
                }
            }
            if sp.end_byte > prev_end {
                prev_end = sp.end_byte;
            }
        }
        let file_doc = llmlang::compiler::docs::extract_file_doc(&input);
        let sig = codegen.emit_signature_file_with_docs(&docs_map, file_doc.as_deref());
        let sig_path = match output_path {
            Some(p) => {
                if p.ends_with(".o") {
                    format!("{}.llmi", &p[..p.len()-2])
                } else {
                    format!("{}.llmi", p)
                }
            },
            None => format!("{}.llmi", input_path_str),
        };
        fs::write(sig_path, sig).expect("Could not write signature file");
    }

    if emit_ir || (!emit_sig && output_path.is_none()) {
        let ir = codegen.module.print_to_string().to_string();
        if let Some(out) = output_path {
            fs::write(out, ir).expect("Could not write IR to file");
        } else {
            println!("{}", ir);
        }
    } else if let Some(out) = output_path {
        if let Err(e) = codegen.emit_to_file(out) {
            eprintln!("{}", e);
            process::exit(1);
        }
    }
}
