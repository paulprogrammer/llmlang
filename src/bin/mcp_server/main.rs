mod includes;
mod index;
mod patch;
mod tools;
mod transport;

use std::io::{BufReader, BufWriter};
use std::path::PathBuf;
use tools::MCPServerState;
use transport::serve_stdio;

fn env_is_truthy(name: &str) -> bool {
    std::env::var(name)
        .ok()
        .map(|v| {
            let t = v.trim();
            t == "1" || t.eq_ignore_ascii_case("true")
        })
        .unwrap_or(false)
}

fn parse_root_args_from<I>(args: I, env_root: Option<String>, env_unconfined: bool) -> Result<Option<PathBuf>, String>
where
    I: IntoIterator<Item = String>,
{
    let mut iter = args.into_iter();
    let mut raw: Option<String> = None;
    let mut allow_unconfined = false;
    while let Some(arg) = iter.next() {
        if arg == "--root" {
            let val = iter
                .next()
                .ok_or_else(|| "--root requires a directory argument".to_string())?;
            raw = Some(val);
        } else if let Some(val) = arg.strip_prefix("--root=") {
            raw = Some(val.to_string());
        } else if arg == "--allow-unconfined" {
            allow_unconfined = true;
        } else {
            return Err(format!("unknown argument: {}", arg));
        }
    }
    if raw.is_some() && allow_unconfined {
        return Err("--root cannot be combined with --allow-unconfined".to_string());
    }
    if raw.is_none() && !allow_unconfined {
        raw = env_root.filter(|s| !s.trim().is_empty());
    }
    if raw.is_none() && (allow_unconfined || env_unconfined) {
        return Ok(None);
    }
    let dir = match raw {
        Some(dir) => PathBuf::from(dir),
        None => std::env::current_dir()
            .map_err(|e| format!("cannot determine current directory for --root: {}", e))?,
    };
    let canon = std::fs::canonicalize(&dir)
        .map_err(|e| format!("invalid --root '{}': {}", dir.display(), e))?;
    if !canon.is_dir() {
        return Err(format!("--root '{}' is not a directory", dir.display()));
    }
    Ok(Some(canon))
}

fn parse_root_arg() -> Result<Option<PathBuf>, String> {
    parse_root_args_from(
        std::env::args().skip(1),
        std::env::var("LLM_MCP_ROOT").ok(),
        env_is_truthy("LLM_MCP_ALLOW_UNCONFINED"),
    )
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = parse_root_arg()?;
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let reader = BufReader::new(stdin.lock());
    let writer = BufWriter::new(stdout.lock());
    let mut state = MCPServerState::with_root(root);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_to_cwd_confinement_and_supports_opt_out() {
        let cwd = std::fs::canonicalize(std::env::current_dir().unwrap()).unwrap();
        let def = parse_root_args_from(Vec::<String>::new(), None, false).unwrap();
        assert_eq!(def, Some(cwd.clone()));

        let unconfined =
            parse_root_args_from(vec!["--allow-unconfined".to_string()], None, false).unwrap();
        assert_eq!(unconfined, None);

        let env_unconfined = parse_root_args_from(Vec::<String>::new(), None, true).unwrap();
        assert_eq!(env_unconfined, None);

        let explicit = parse_root_args_from(
            vec!["--root".to_string(), cwd.display().to_string()],
            None,
            true,
        )
        .unwrap();
        assert_eq!(explicit, Some(cwd));

        assert!(parse_root_args_from(
            vec!["--root".to_string(), ".".to_string(), "--allow-unconfined".to_string()],
            None,
            false
        )
        .is_err());
    }
}
