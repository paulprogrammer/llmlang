use std::error::Error;
use std::fmt;
use std::ops::{Deref, DerefMut};

#[derive(Debug, Clone, PartialEq)]
pub struct CompileErrorInner {
    pub code: String,
    pub message: Option<String>,
    pub filename: String,
    pub line: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CompileError(Box<CompileErrorInner>);

impl Deref for CompileError {
    type Target = CompileErrorInner;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for CompileError {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl CompileError {
    pub fn new(code: &str, filename: &str, line: usize) -> Self {
        Self(Box::new(CompileErrorInner {
            code: code.to_string(),
            message: None,
            filename: filename.to_string(),
            line,
        }))
    }

    pub fn with_message(code: &str, message: impl Into<String>, filename: &str, line: usize) -> Self {
        Self(Box::new(CompileErrorInner {
            code: code.to_string(),
            message: Some(message.into()),
            filename: filename.to_string(),
            line,
        }))
    }
}

impl fmt::Display for CompileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0.message {
            Some(msg) => write!(f, "{} ({}:{}): {}", self.0.code, self.0.filename, self.0.line, msg),
            None => write!(f, "{} ({}:{})", self.0.code, self.0.filename, self.0.line),
        }
    }
}

impl Error for CompileError {}
