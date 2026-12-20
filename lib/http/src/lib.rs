//! core-http-server: HTTP/1.1 server on core-tasks, request parser, route
//! guards, request context, and percent decoding.
//!
//! `rt` programs call `http serve_rt`: an acceptor task hands each accepted
//! connection to its own task (round-robin over carriers), which serves
//! keep-alive requests one after another and calls the generated dispatcher
//! for each. Request heads, bodies, idle keep-alive gaps and writes each have
//! their own deadline, request bodies are read lazily (streamed by components,
//! or buffered by `srv 3`), and bodies above `max_body` are refused with 413
//! before any handler runs. The legacy `( server` accept path uses the same
//! parser and limits but serves one request per connection.

mod body;
mod conn;
mod ctx;
mod ffi;
mod parse;
mod server;

#[cfg(test)]
extern crate llm_db;
#[cfg(test)]
extern crate llm_memory;

pub use body::BodyReader;
pub use conn::{llm_tls_ops, LlmTlsOps};
pub use ffi::*;
