//! Code generation targets compiled into this llmlang binary.
//!
//! LLVM is linked statically, and every backend that is initialized drags
//! its whole code generator into the binary. Backends are therefore chosen
//! at build time with Cargo features (`target-x86`, `target-aarch64`,
//! `target-riscv`; default x86 + aarch64), and `--target <triple>` picks one
//! of them per compilation.
//!
//! Only 64-bit architectures are accepted: the C runtime and the generated
//! code assume 64-bit `long` and pointers. WebAssembly is not offered: the
//! runtime needs pthreads and sockets.

use inkwell::targets::{InitializationConfig, Target, TargetMachine, TargetTriple};

#[cfg(not(any(feature = "target-x86", feature = "target-aarch64", feature = "target-riscv")))]
compile_error!("llmlang needs at least one code generation target: enable target-x86, target-aarch64 or target-riscv");

/// (backend name, Cargo feature, triple architectures it serves).
const BACKENDS: &[(&str, &str, &[&str])] = &[
    ("x86", "target-x86", &["x86_64", "amd64"]),
    ("aarch64", "target-aarch64", &["aarch64", "arm64"]),
    ("riscv", "target-riscv", &["riscv64", "riscv64gc"]),
];

fn backend_built(name: &str) -> bool {
    match name {
        "x86" => cfg!(feature = "target-x86"),
        "aarch64" => cfg!(feature = "target-aarch64"),
        "riscv" => cfg!(feature = "target-riscv"),
        _ => false,
    }
}

/// Backends compiled into this binary, for `--version` and error messages.
pub fn built() -> Vec<&'static str> {
    BACKENDS.iter().map(|b| b.0).filter(|n| backend_built(n)).collect()
}

/// Registers the compiled-in backends with LLVM.
pub fn initialize() {
    let config = InitializationConfig::default();
    #[cfg(feature = "target-x86")]
    Target::initialize_x86(&config);
    #[cfg(feature = "target-aarch64")]
    Target::initialize_aarch64(&config);
    #[cfg(feature = "target-riscv")]
    Target::initialize_riscv(&config);
    let _ = &config;
}

/// A resolved target: triple, CPU and feature string for the target machine.
pub struct Selected {
    pub triple: TargetTriple,
    pub cpu: String,
    pub features: String,
    pub target: Target,
}

/// Resolves `--target` (None or "host" means the machine llmlang runs on)
/// and `--cpu`.
///
/// Unless `--cpu` (or `LLM_CPU`) overrides it, x86_64 builds default to the
/// `x86-64-v3` datacenter baseline (AVX2, FMA, BMI1/2; RHEL 10, AWS/GCP/Azure
/// standard fleets, and avoids AVX-512 SIGILL on servers without AVX-512),
/// and aarch64/riscv64 builds default to `generic`. Pass `--cpu native` on a
/// host build to tune specifically for the build machine.
pub fn select(requested: Option<&str>, cpu: Option<&str>) -> Result<Selected, String> {
    initialize();
    let host = TargetMachine::get_default_triple();
    let host_str = host.as_str().to_string_lossy().into_owned();
    let (triple_str, is_host) = match requested {
        None | Some("host") => (host_str.clone(), true),
        Some(t) => {
            let t = t.trim();
            (t.to_string(), t == host_str)
        }
    };
    let arch = triple_str.split('-').next().unwrap_or("");
    if triple_str.split('-').count() < 2 || arch.is_empty() {
        return Err(format!("E021: '{}' is not a target triple (expected arch-vendor-os, e.g. aarch64-unknown-linux-gnu)", triple_str));
    }
    let backend = BACKENDS.iter().find(|b| b.2.contains(&arch));
    let backend = match backend {
        Some(b) => b,
        None => {
            return Err(format!(
                "E021: target '{}' is not supported: llmlang generates code for 64-bit x86_64, aarch64 and riscv64 only",
                triple_str
            ))
        }
    };
    if !backend_built(backend.0) {
        return Err(format!(
            "E021: target '{}' needs the {} backend, which this llmlang was built without (built: {}); rebuild with `cargo build --release --features {}`",
            triple_str,
            backend.0,
            built().join(", "),
            backend.1
        ));
    }
    let triple = TargetTriple::create(&triple_str);
    let target = Target::from_triple(&triple).map_err(|e| format!("E021: target '{}': {}", triple_str, e))?;
    let cpu = cpu.map(str::trim).filter(|c| !c.is_empty());
    let native = matches!(cpu, Some("native"));
    if native && !is_host {
        return Err(format!(
            "E021: --cpu native describes the build machine and cannot be used with --target {}; name a CPU for that target (e.g. generic)",
            triple_str
        ));
    }
    let default_cpu = if backend.0 == "x86" { "x86-64-v3" } else { "generic" };
    let (cpu, features) = if native {
        (
            TargetMachine::get_host_cpu_name().to_str().unwrap_or("generic").to_string(),
            TargetMachine::get_host_cpu_features().to_str().unwrap_or("").to_string(),
        )
    } else {
        (cpu.unwrap_or(default_cpu).to_string(), String::new())
    };
    Ok(Selected { triple, cpu, features, target })
}
