pub mod compiler {
    pub mod error;
    pub mod lexer;
    pub mod ast;
    pub mod parser;
    pub mod analysis;
    pub mod hir;
    // Code generation needs inkwell (LLVM); the `codegen` feature, which
    // every target-* feature enables, compiles it in. llm-mcp builds
    // without it (parser, AST, verifier and patching only).
    #[cfg(feature = "codegen")]
    pub mod codegen;
    #[cfg(feature = "codegen")]
    pub mod targets;
}

#[cfg(feature = "codegen")]
pub mod testing;
pub mod components;

use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Config {
    pub parallel_threshold: usize,
    pub max_threads: usize,
    pub queue_size: usize,
    /// Target triple for object emission (`--target`); None is the host.
    #[serde(default)]
    pub target: Option<String>,
    /// CPU to generate code for (`--cpu`, or LLM_CPU): "native" is the
    /// build machine's CPU and its features, any other name (x86-64-v2,
    /// x86-64-v3, neoverse-n1, ...) is passed to LLVM. None defaults to
    /// x86-64-v3 on x86_64 and generic on aarch64/riscv64.
    #[serde(default)]
    pub cpu: Option<String>,
    /// Instrument generated code with AddressSanitizer (`--sanitize`; set
    /// by llm-clang under LLM_SANITIZE=1, which also builds the runtime with
    /// ASan and UBSan and links their runtimes).
    #[serde(default)]
    pub sanitize: bool,
    /// Emit `raw_path:` / `path:` / `method:` stdout trace lines in generated
    /// HTTP router dispatchers (`--debug-router` or `LLM_DEBUG_ROUTER=1`).
    #[serde(default)]
    pub debug_router: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            parallel_threshold: 50,
            max_threads: 8,
            queue_size: 64,
            target: None,
            cpu: None,
            sanitize: false,
            debug_router: false,
        }
    }
}
