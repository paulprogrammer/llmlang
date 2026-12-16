pub mod compiler {
    pub mod error;
    pub mod lexer;
    pub mod ast;
    pub mod parser;
    pub mod codegen;
    pub mod analysis;
    pub mod targets;
}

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
