use llmlang::compiler::ast::{Expr, Param, ParamType};
use llmlang::compiler::parser::TopLevelSpan;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::Path;

#[derive(Debug, Clone)]
pub struct SymbolMetadata {
    pub path: String,
    pub start_line: usize,
    pub end_line: usize,
    pub signature: String,
    pub source: String,
    pub doc: Option<String>,
    pub calls: Vec<String>,
    pub fingerprint: String,
}

#[derive(Debug, Clone)]
pub struct ShapeMetadata {
    pub path: String,
    pub start_line: usize,
    pub end_line: usize,
    pub fields: Vec<String>,
    pub source: String,
    pub doc: Option<String>,
}

pub enum ResolvedSymbol {
    Function(SymbolMetadata),
    Shape(ShapeMetadata),
}

impl ResolvedSymbol {
    pub fn path(&self) -> &str {
        match self {
            ResolvedSymbol::Function(m) => &m.path,
            ResolvedSymbol::Shape(m) => &m.path,
        }
    }

    pub fn is_shape(&self) -> bool {
        matches!(self, ResolvedSymbol::Shape(_))
    }
}

pub struct CodebaseIndex {
    // A name can be defined in several files, so each name maps to one
    // entry per defining file. Calls and fingerprints live on the entry
    // itself: re-indexing a file replaces its entries wholesale, so the
    // index cannot accumulate stale or duplicate data.
    pub functions: HashMap<String, Vec<SymbolMetadata>>,
    pub shapes: HashMap<String, Vec<ShapeMetadata>>,
    pub extra_includes: Vec<String>,
}

pub fn paths_match(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    match (Path::new(a).canonicalize(), Path::new(b).canonicalize()) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

/// Extracts contiguous `//` doc comments immediately above a top-level
/// definition at `start_byte`, never crossing before `min_byte` or past blank lines.
pub fn extract_leading_doc(source: &str, start_byte: usize, min_byte: usize) -> Option<String> {
    if start_byte <= min_byte || start_byte > source.len() {
        return None;
    }
    let slice = &source[min_byte..start_byte];
    // If min_byte sits at the end of a previous definition's last line, any
    // text before its newline is a trailing comment on that line, not ours.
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

    let mut doc_lines = Vec::new();
    for raw_line in before_def_line.split('\n').rev() {
        let trimmed = raw_line.trim_end_matches('\r').trim_start();
        if let Some(after_slashes) = trimmed.strip_prefix("//") {
            let text = after_slashes
                .strip_prefix(' ')
                .unwrap_or(after_slashes)
                .trim_end();
            doc_lines.push(text.to_string());
        } else {
            break;
        }
    }

    if doc_lines.is_empty() {
        None
    } else {
        doc_lines.reverse();
        let joined = doc_lines.join("\n").trim().to_string();
        if joined.is_empty() {
            None
        } else {
            Some(joined)
        }
    }
}

pub fn format_fn_signature(
    name: &str,
    params: &[Param],
    exported: bool,
    ret_ty: &ParamType,
) -> String {
    let mut parts = Vec::new();
    if exported {
        parts.push("X".to_string());
    }
    parts.push(":".to_string());
    parts.push(format!("{}:{}", name, ret_ty.name()));
    for p in params {
        let mut s = format!("{}:{}", p.name, p.ty.name());
        if p.expand {
            s.push('!');
        }
        parts.push(s);
    }
    parts.join(" ")
}

pub fn fingerprint_expr(body: &Expr) -> String {
    let fp = body.structural_fingerprint();
    let mut hasher = Sha256::new();
    hasher.update(&fp);
    hex::encode(hasher.finalize())
}

impl CodebaseIndex {
    pub fn new() -> Self {
        Self {
            functions: HashMap::new(),
            shapes: HashMap::new(),
            extra_includes: Vec::new(),
        }
    }

    /// Drop everything previously indexed from `path` so re-analysis
    /// replaces a file's entries instead of appending to them.
    pub fn purge_file(&mut self, path: &str) {
        for metas in self.functions.values_mut() {
            metas.retain(|m| !paths_match(&m.path, path));
        }
        self.functions.retain(|_, metas| !metas.is_empty());
        for metas in self.shapes.values_mut() {
            metas.retain(|m| !paths_match(&m.path, path));
        }
        self.shapes.retain(|_, metas| !metas.is_empty());
    }

    pub fn index_parsed(
        &mut self,
        path: &str,
        source: &str,
        expressions: &[Expr],
        spans: &[TopLevelSpan],
    ) -> (usize, usize) {
        self.purge_file(path);

        // Map top-level spans by (kind, name) so compiler-generated helpers
        // (`_rt_dispatch_*`, `<handler>__guarded`) and imported shapes are not
        // treated as user definitions in this file.
        let mut fn_spans: HashMap<&str, (&TopLevelSpan, usize)> = HashMap::new();
        let mut shape_spans: HashMap<&str, (&TopLevelSpan, usize)> = HashMap::new();
        let mut prev_ends = Vec::with_capacity(spans.len());
        let mut last_end = 0usize;
        for sp in spans {
            prev_ends.push(last_end);
            last_end = sp.end_byte;
        }
        for (idx, sp) in spans.iter().enumerate() {
            if let Some(name) = sp.name.as_deref() {
                match sp.kind {
                    "function" => {
                        fn_spans.entry(name).or_insert((sp, prev_ends[idx]));
                    }
                    "shape" => {
                        shape_spans.entry(name).or_insert((sp, prev_ends[idx]));
                    }
                    _ => {}
                }
            }
        }

        // For guarded functions, `<name>__guarded` holds the user's actual body
        // after `guards::desugar`; use it for `calls` and `fingerprint` so
        // guard boilerplate does not skew structural search or caller graphs.
        let mut guarded_bodies: HashMap<&str, &Expr> = HashMap::new();
        for expr in expressions {
            let (_, inner) = expr.metadata_chain();
            if let Expr::Define(name, _, body, _, _) = inner {
                if let Some(orig_name) = name.strip_suffix("__guarded") {
                    guarded_bodies.insert(orig_name, body);
                }
            }
        }

        let mut fn_count = 0;
        let mut shape_count = 0;
        for expr in expressions {
            let (_, inner) = expr.metadata_chain();
            match inner {
                Expr::Define(name, params, body, exported, ret_ty) => {
                    let Some(&(sp, min_byte)) = fn_spans.get(name.as_str()) else {
                        continue;
                    };
                    let effective_body = guarded_bodies.get(name.as_str()).copied().unwrap_or(body);
                    let calls = effective_body.get_calls();
                    let fingerprint = fingerprint_expr(effective_body);
                    let def_source = source
                        .get(sp.start_byte..sp.end_byte)
                        .unwrap_or("")
                        .to_string();
                    let doc = extract_leading_doc(source, sp.start_byte, min_byte);
                    let signature = format_fn_signature(name, params, *exported, ret_ty);

                    self.functions
                        .entry(name.clone())
                        .or_default()
                        .push(SymbolMetadata {
                            path: path.to_string(),
                            start_line: sp.start_line,
                            end_line: sp.end_line,
                            signature,
                            source: def_source,
                            doc,
                            calls,
                            fingerprint,
                        });
                    fn_count += 1;
                }
                Expr::Shape(name, fields, _, types) => {
                    let Some(&(sp, min_byte)) = shape_spans.get(name.as_str()) else {
                        continue;
                    };
                    let shown = fields
                        .iter()
                        .enumerate()
                        .map(|(i, f)| format!("{}:{}", f, types[i].name()))
                        .collect();
                    let def_source = source
                        .get(sp.start_byte..sp.end_byte)
                        .unwrap_or("")
                        .to_string();
                    let doc = extract_leading_doc(source, sp.start_byte, min_byte);

                    self.shapes
                        .entry(name.clone())
                        .or_default()
                        .push(ShapeMetadata {
                            path: path.to_string(),
                            start_line: sp.start_line,
                            end_line: sp.end_line,
                            fields: shown,
                            source: def_source,
                            doc,
                        });
                    shape_count += 1;
                }
                _ => {}
            }
        }
        (fn_count, shape_count)
    }

    pub fn total_shapes(&self) -> usize {
        self.shapes.values().map(|v| v.len()).sum()
    }

    /// Resolves a symbol (function or shape) to a single definition. `path`
    /// disambiguates when the same name is defined in more than one file.
    pub fn resolve_symbol(&self, name: &str, path: Option<&str>) -> Result<ResolvedSymbol, String> {
        let mut candidates: Vec<ResolvedSymbol> = Vec::new();
        if let Some(fns) = self.functions.get(name) {
            for m in fns {
                candidates.push(ResolvedSymbol::Function(m.clone()));
            }
        }
        if let Some(shs) = self.shapes.get(name) {
            for m in shs {
                candidates.push(ResolvedSymbol::Shape(m.clone()));
            }
        }
        if candidates.is_empty() {
            return Err(format!("Symbol not found: {}", name));
        }

        let known_paths: Vec<String> = candidates.iter().map(|c| c.path().to_string()).collect();
        match path {
            Some(p) => candidates
                .into_iter()
                .find(|c| paths_match(c.path(), p))
                .ok_or_else(|| {
                    format!(
                        "Symbol '{}' is not defined in '{}'; known locations: {:?}",
                        name, p, known_paths
                    )
                }),
            None if candidates.len() == 1 => Ok(candidates.into_iter().next().unwrap()),
            None => Err(format!(
                "Symbol '{}' is defined in multiple files: {:?}; pass 'path' to disambiguate",
                name, known_paths
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use llmlang::compiler::lexer::Lexer;
    use llmlang::compiler::parser::Parser;

    fn index_source(index: &mut CodebaseIndex, path: &str, src: &str) -> usize {
        let mut parser = Parser::new(Lexer::new(src), path.to_string()).unwrap();
        let exprs = parser.parse_module().unwrap();
        index.index_parsed(path, src, &exprs, &parser.top_level_spans).0
    }

    #[test]
    fn reindexing_a_file_does_not_duplicate_entries() {
        let mut index = CodebaseIndex::new();
        let src = "# Point x:int y:int\n: main:int x:int y:int\n    + $ x $ y";
        for _ in 0..3 {
            index_source(&mut index, "a.llm", src);
        }
        assert_eq!(index.functions.get("main").map(|m| m.len()), Some(1));
        assert_eq!(index.shapes.get("Point").map(|m| m.len()), Some(1));
    }

    #[test]
    fn reindexing_drops_renamed_and_deleted_symbols() {
        let mut index = CodebaseIndex::new();
        index_source(
            &mut index,
            "a.llm",
            ": old_name:int x:int\n    $ x\n: gone:int x:int\n    $ x",
        );
        index_source(&mut index, "a.llm", ": new_name:int x:int\n    $ x");
        assert!(index.functions.get("old_name").is_none());
        assert!(index.functions.get("gone").is_none());
        assert!(index.functions.get("new_name").is_some());
    }

    #[test]
    fn purge_only_affects_the_reindexed_file() {
        let mut index = CodebaseIndex::new();
        index_source(&mut index, "a.llm", ": main:int\n    1");
        index_source(&mut index, "b.llm", ": main:int\n    2");
        index_source(&mut index, "a.llm", ": main:int\n    3");
        let paths: Vec<&str> = index.functions["main"]
            .iter()
            .map(|m| m.path.as_str())
            .collect();
        assert_eq!(paths.len(), 2);
        assert!(paths.contains(&"a.llm") && paths.contains(&"b.llm"));
    }

    #[test]
    fn resolve_symbol_disambiguates_by_path() {
        let mut index = CodebaseIndex::new();
        index_source(
            &mut index,
            "a.llm",
            ": main:int\n    1\n: only_here:int\n    1",
        );
        index_source(&mut index, "b.llm", ": main:int\n    2");

        assert_eq!(index.resolve_symbol("only_here", None).unwrap().path(), "a.llm");
        let err = match index.resolve_symbol("main", None) {
            Ok(_) => panic!("expected ambiguity error"),
            Err(e) => e,
        };
        assert!(
            err.contains("multiple files") && err.contains("a.llm") && err.contains("b.llm"),
            "{}",
            err
        );
        assert_eq!(
            index.resolve_symbol("main", Some("b.llm")).unwrap().path(),
            "b.llm"
        );
        assert!(index.resolve_symbol("main", Some("c.llm")).is_err());
        assert!(index.resolve_symbol("missing", None).is_err());
    }

    #[test]
    fn doc_comments_and_comment_invariant_fingerprints() {
        let src1 = "// Top file header\n\n// Trailing should stay on prev\n: helper:int\n    1 // trailing on helper\n\n// Adds one to x.\n// Second doc line.\n: inc:int x:int\n    + $ x 1\n";
        let src2 = ": inc:int x:int\n    + $ x 1 // completely different comment\n";

        let mut i1 = CodebaseIndex::new();
        index_source(&mut i1, "a.llm", src1);
        let inc1 = &i1.functions["inc"][0];
        assert_eq!(
            inc1.doc.as_deref(),
            Some("Adds one to x.\nSecond doc line.")
        );
        assert_eq!(
            i1.functions["helper"][0].doc.as_deref(),
            Some("Trailing should stay on prev")
        );

        let mut i2 = CodebaseIndex::new();
        index_source(&mut i2, "b.llm", src2);
        assert_eq!(inc1.fingerprint, i2.functions["inc"][0].fingerprint);
        assert!(i2.functions["inc"][0].doc.is_none());

        let mut i3 = CodebaseIndex::new();
        index_source(&mut i3, "c.llm", "// File header only\n\n: lonely:int\n    1\n");
        assert!(i3.functions["lonely"][0].doc.is_none());

        // Guarded functions index the user handler without exposing synthetic __guarded helpers.
        let mut i4 = CodebaseIndex::new();
        index_source(
            &mut i4,
            "g.llm",
            ": allow:int r:handle\n    1\n: guard_deny:int r:handle\n    0\n: guard_reset:int\n    0\n: work:int 7\n// Guarded endpoint\nM \"guard\" \"allow\" : handler:int req:handle\n    @0 work\n",
        );
        assert!(i4.functions.get("handler__guarded").is_none());
        assert_eq!(i4.functions["handler"][0].doc.as_deref(), Some("Guarded endpoint"));
        assert_eq!(i4.functions["handler"][0].calls, vec!["work".to_string()]);
    }
}
