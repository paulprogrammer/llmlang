use std::error::Error;
use std::fmt;

#[derive(Debug, Clone, PartialEq)]
pub struct CompileError {
    pub code: String,
    pub message: Option<String>,
    pub filename: String,
    pub line: usize,
}

impl CompileError {
    pub fn new(code: &str, filename: &str, line: usize) -> Self {
        Self {
            code: code.to_string(),
            message: None,
            filename: filename.to_string(),
            line,
        }
    }

    pub fn with_message(code: &str, message: impl Into<String>, filename: &str, line: usize) -> Self {
        Self {
            code: code.to_string(),
            message: Some(message.into()),
            filename: filename.to_string(),
            line,
        }
    }
}

impl fmt::Display for CompileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.message {
            Some(msg) => write!(f, "{} ({}:{}): {}", self.code, self.filename, self.line, msg),
            None => write!(f, "{} ({}:{})", self.code, self.filename, self.line),
        }
    }
}

impl Error for CompileError {}
