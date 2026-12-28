use crate::compiler::parser::TopLevelSpan;
use serde_json::{json, Value};

fn extract_leading_region<'a>(
    source: &'a str,
    start_byte: usize,
    min_byte: usize,
) -> Option<&'a str> {
    if start_byte <= min_byte || start_byte > source.len() {
        return None;
    }
    let slice = &source[min_byte..start_byte];
    let region = if min_byte > 0 {
        match slice.find('\n') {
            Some(nl) => &slice[nl + 1..],
            None => return None,
        }
    } else {
        slice
    };
    let (before_def_line, indent_on_def_line) = match region.rfind('\n') {
        Some(nl) => (&region[..nl], &region[nl + 1..]),
        None => return None,
    };
    if !indent_on_def_line.trim().is_empty() {
        return None;
    }
    Some(before_def_line)
}

fn strip_doc_prefix<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(prefix)?;
    Some(rest.strip_prefix(' ').unwrap_or(rest).trim_end())
}

/// Extracts contiguous `///` doc comments immediately above a top-level
/// definition at `start_byte`, ignoring plain `//` notes.
pub fn extract_triple_slash_doc(
    source: &str,
    start_byte: usize,
    min_byte: usize,
) -> Option<String> {
    let before = extract_leading_region(source, start_byte, min_byte)?;
    let mut doc_lines = Vec::new();
    for raw_line in before.split('\n').rev() {
        let trimmed = raw_line.trim_end_matches('\r').trim_start();
        if let Some(text) = strip_doc_prefix(trimmed, "///") {
            doc_lines.push(text.to_string());
        } else {
            break;
        }
    }
    if doc_lines.is_empty() {
        return None;
    }
    doc_lines.reverse();
    let joined = doc_lines.join("\n").trim().to_string();
    if joined.is_empty() { None } else { Some(joined) }
}

/// Extracts leading documentation immediately above a top-level definition.
/// Prefers `///` lines when present in the contiguous comment block; otherwise
/// falls back to plain `//` comments for backward compatibility.
pub fn extract_leading_doc(
    source: &str,
    start_byte: usize,
    min_byte: usize,
) -> Option<String> {
    let before = extract_leading_region(source, start_byte, min_byte)?;
    let mut triple_lines = Vec::new();
    let mut plain_lines = Vec::new();
    for raw_line in before.split('\n').rev() {
        let trimmed = raw_line.trim_end_matches('\r').trim_start();
        if let Some(text) = strip_doc_prefix(trimmed, "///") {
            triple_lines.push(text.to_string());
            plain_lines.push(text.to_string());
        } else if let Some(text) = strip_doc_prefix(trimmed, "//") {
            plain_lines.push(text.to_string());
        } else {
            break;
        }
    }
    let chosen = if !triple_lines.is_empty() {
        triple_lines
    } else {
        plain_lines
    };
    if chosen.is_empty() {
        return None;
    }
    let mut chosen = chosen;
    chosen.reverse();
    let joined = chosen.join("\n").trim().to_string();
    if joined.is_empty() { None } else { Some(joined) }
}

/// Extracts contiguous `///` file-level doc comments at the top of a file,
/// separated from the first definition/code line by at least one blank line.
pub fn extract_file_doc(source: &str) -> Option<String> {
    let mut lines = Vec::new();
    let mut saw_blank_after = false;
    for raw_line in source.lines() {
        let trimmed = raw_line.trim_start();
        if let Some(text) = strip_doc_prefix(trimmed, "///") {
            if !saw_blank_after {
                lines.push(text.to_string());
            } else {
                break;
            }
        } else if trimmed.is_empty() {
            if lines.is_empty() {
                continue;
            }
            saw_blank_after = true;
            break;
        } else {
            // Directly attached to the first declaration/comment, not a file doc.
            return None;
        }
    }
    if !saw_blank_after || lines.is_empty() {
        return None;
    }
    let joined = lines.join("\n").trim().to_string();
    if joined.is_empty() { None } else { Some(joined) }
}

/// Removes `///` doc comment lines while preserving all code and plain `//` notes.
pub fn strip_doc_comments(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let ends_with_nl = source.ends_with('\n');
    let mut first = true;
    for line in source.lines() {
        if line.trim_start().starts_with("///") {
            continue;
        }
        if !first {
            out.push('\n');
        }
        out.push_str(line);
        first = false;
    }
    if ends_with_nl && !out.is_empty() {
        out.push('\n');
    }
    out
}

/// Builds structured JSON doc metadata for a parsed module.
pub fn extract_module_docs_json(path: &str, source: &str, spans: &[TopLevelSpan]) -> Value {
    let file_doc = extract_file_doc(source);
    let mut symbols = Vec::new();
    let mut prev_end = 0usize;
    for sp in spans {
        if sp.kind == "function" || sp.kind == "shape" {
            if let Some(ref name) = sp.name {
                let doc = extract_triple_slash_doc(source, sp.start_byte, prev_end);
                symbols.push(json!({
                    "kind": sp.kind,
                    "name": name,
                    "exported": sp.exported,
                    "line": sp.start_line,
                    "doc": doc,
                }));
            }
        }
        if sp.end_byte > prev_end {
            prev_end = sp.end_byte;
        }
    }
    json!({
        "file": path,
        "file_doc": file_doc,
        "symbols": symbols,
    })
}
