pub mod compiler {
    pub mod error;
    pub mod lexer;
    pub mod ast;
    pub mod parser;
    pub mod analysis;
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
}

impl Default for Config {
    fn default() -> Self {
        Self {
            parallel_threshold: 50,
            max_threads: 8,
            queue_size: 64,
            target: None,
        }
    }
}
