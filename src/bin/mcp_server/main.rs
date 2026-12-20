mod includes;
mod index;
mod patch;
mod tools;
mod transport;

use std::io::{BufReader, BufWriter};
use tools::MCPServerState;
use transport::serve_stdio;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let reader = BufReader::new(stdin.lock());
    let writer = BufWriter::new(stdout.lock());
    let mut state = MCPServerState::new();
    serve_stdio(&mut state, reader, writer)?;
    Ok(())
}

#[cfg(test)]
pub(crate) fn temp_test_dir(name: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "llmlang_mcp_test_{}_{}_{}",
        name,
        std::process::id(),
        nanos
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}
