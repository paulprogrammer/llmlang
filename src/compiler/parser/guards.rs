//! `M "guard"`: route guards, desugared after parsing (SPEC-guards.md).
//!
//! ```text
//! M "guard" "a" M "guard" "b:x" : h req id
//!     BODY
//! ```
//! becomes
//! ```text
//! : h__guarded req id
//!     BODY
//! : h req id
//!     ? . @0 guard_reset @1 a $ req
//!         ? . @0 guard_reset @2 b $ req "x"
//!             @2 h__guarded > req $ id
//!             @1 guard_deny > req
//!         @1 guard_deny > req
//! ```
//! Other metadata on the handler (`M "otel"`) stays on the outer function.

use crate::compiler::ast::Expr;
use crate::compiler::error::CompileError;
use std::collections::HashMap;

/// A guard as written: `name` or `name:arg`.
#[derive(Debug, Clone, PartialEq)]
pub struct GuardSpec {
    pub name: String,
    pub arg: Option<String>,
}

/// Returns true when `s` is a valid llmlang identifier.
pub fn is_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let first_ok = chars.next().map(|c| c.is_ascii_alphabetic() || c == '_').unwrap_or(false);
    first_ok && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Parses the metadata value. None when malformed.
pub fn parse_spec(s: &str) -> Option<GuardSpec> {
    let (name, arg) = match s.split_once(':') {
        Some((n, a)) => (n, Some(a.to_string())),
        None => (s, None),
    };
    if !is_ident(name) {
        return None;
    }
    Some(GuardSpec { name: name.to_string(), arg })
}

/// Guard or deny metadata recorded while parsing, for line numbers in diagnostics.
pub struct GuardSite {
    pub handler: String,
    pub spec: String,
    pub line: usize,
}

fn deny(deny_fn: &str, req: usize) -> Expr {
    Expr::Apply(
        Box::new(Expr::Identifier(deny_fn.to_string())),
        vec![Expr::Move(Box::new(Expr::DeBruijn(req)))],
    )
}

/// Rewrites every guarded definition in the module. Fails with E026 when a
/// guard or deny function is missing, misattached, or has the wrong arity.
pub fn desugar(
    exprs: Vec<Expr>,
    filename: &str,
    sites: &[GuardSite],
    deny_sites: &[GuardSite],
) -> Result<Vec<Expr>, CompileError> {
    if sites.is_empty() && deny_sites.is_empty() {
        return Ok(exprs);
    }
    // Arity and import origin of everything callable: local definitions and imports.
    let mut arity: HashMap<String, usize> = HashMap::new();
    let mut import_origin: HashMap<String, String> = HashMap::new();
    for e in &exprs {
        let mut inner = e;
        while let Expr::Metadata(_, _, t) = inner {
            inner = t;
        }
        match inner {
            Expr::Define(name, params, _, _, _) => {
                arity.insert(name.clone(), params.len());
            }
            Expr::Import(module, symbol, a) => {
                arity.insert(symbol.clone(), *a);
                import_origin.insert(symbol.clone(), module.clone());
            }
            _ => {}
        }
    }
    let line_of = |handler: &str, spec: &str| {
        sites.iter().find(|s| s.handler == handler && s.spec == spec).map(|s| s.line).unwrap_or(1)
    };
    let deny_line_of = |handler: &str, spec: &str| {
        deny_sites.iter().find(|s| s.handler == handler && s.spec == spec).map(|s| s.line).unwrap_or(1)
    };

    let mut out = Vec::with_capacity(exprs.len() + sites.len() + 2);
    let mut used_reset = false;
    let mut used_default_deny = false;
    for e in exprs {
        // Peel the metadata chain: guards in order (outermost first), optional
        // deny override, and the rest kept to re-wrap the outer function.
        let mut guards: Vec<(GuardSpec, String)> = Vec::new();
        let mut denies: Vec<String> = Vec::new();
        let mut others: Vec<(Expr, Expr)> = Vec::new();
        let mut cur = e;
        loop {
            match cur {
                Expr::Metadata(tag, val, target) => {
                    match (&*tag, &*val) {
                        (Expr::String(t), Expr::String(v)) if t == "guard" => {
                            // Validated at parse time.
                            guards.push((parse_spec(v).expect("guard spec checked by the parser"), v.clone()));
                        }
                        (Expr::String(t), Expr::String(v)) if t == "deny" => {
                            denies.push(v.clone());
                        }
                        _ => others.push((*tag, *val)),
                    }
                    cur = *target;
                }
                other => {
                    cur = other;
                    break;
                }
            }
        }
        if guards.is_empty() && denies.is_empty() {
            let mut rebuilt = cur;
            for (tag, val) in others.into_iter().rev() {
                rebuilt = Expr::Metadata(Box::new(tag), Box::new(val), Box::new(rebuilt));
            }
            out.push(rebuilt);
            continue;
        }
        let (name, params, body, exported, ret_ty) = match cur {
            Expr::Define(n, p, b, x, r) => (n, p, b, x, r),
            _ => unreachable!("guard/deny target checked by the parser"),
        };
        if guards.is_empty() {
            let raw = &denies[0];
            return Err(CompileError::with_message(
                "E026",
                format!("M \"deny\" \"{}\" on '{}' requires at least one M \"guard\"", raw, name),
                filename,
                deny_line_of(&name, raw),
            ));
        }
        if denies.len() > 1 {
            let raw = &denies[1];
            return Err(CompileError::with_message(
                "E026",
                format!("'{}' has more than one M \"deny\" (saw '{}' and '{}')", name, denies[0], raw),
                filename,
                deny_line_of(&name, raw),
            ));
        }
        if let Some(deny_fn) = denies.first() {
            match arity.get(deny_fn) {
                None => {
                    return Err(CompileError::with_message(
                        "E026",
                        format!("deny handler '{}' on '{}' is not defined or imported in this module", deny_fn, name),
                        filename,
                        deny_line_of(&name, deny_fn),
                    ));
                }
                Some(&a) if a != 1 => {
                    return Err(CompileError::with_message(
                        "E026",
                        format!("deny handler '{}' on '{}' takes {} parameter(s); expected 1 (req)", deny_fn, name, a),
                        filename,
                        deny_line_of(&name, deny_fn),
                    ));
                }
                _ => {}
            }
        }
        for (g, raw) in &guards {
            let want = if g.arg.is_some() { 2 } else { 1 };
            match arity.get(&g.name) {
                None => {
                    return Err(CompileError::with_message(
                        "E026",
                        format!("guard '{}' on '{}' is not defined or imported in this module", g.name, name),
                        filename,
                        line_of(&name, raw),
                    ));
                }
                Some(&a) if a != want => {
                    return Err(CompileError::with_message(
                        "E026",
                        format!(
                            "guard '{}' on '{}' takes {} parameter(s); \"{}\" calls it with {} (req{})",
                            g.name,
                            name,
                            a,
                            raw,
                            want,
                            if want == 2 { " and the text after ':'" } else { "" }
                        ),
                        filename,
                        line_of(&name, raw),
                    ));
                }
                _ => {}
            }
        }
        used_reset = true;
        let deny_fn = match denies.first() {
            Some(f) => f.as_str(),
            None => {
                used_default_deny = true;
                "guard_deny"
            }
        };
        let n = params.len();
        let req = n - 1; // De Bruijn index of the first parameter
        let inner_name = format!("{}__guarded", name);
        if arity.contains_key(&inner_name) {
            return Err(CompileError::with_message(
                "E026",
                format!(
                    "guarded handler '{}' conflicts with existing symbol '{}'",
                    name, inner_name
                ),
                filename,
                sites.iter().find(|s| s.handler == name).map(|s| s.line).unwrap_or(1),
            ));
        }
        let mut call_args = vec![Expr::Move(Box::new(Expr::DeBruijn(req)))];
        for i in 1..n {
            call_args.push(Expr::Borrow(Box::new(Expr::DeBruijn(n - 1 - i))));
        }
        let mut wrapper = Expr::Apply(Box::new(Expr::Identifier(inner_name.clone())), call_args);
        for (g, _) in guards.iter().rev() {
            let mut args = vec![Expr::Borrow(Box::new(Expr::DeBruijn(req)))];
            if let Some(a) = &g.arg {
                args.push(Expr::String(a.clone()));
            }
            let check = Expr::Seq(
                Box::new(Expr::Apply(Box::new(Expr::Identifier("guard_reset".to_string())), vec![])),
                Box::new(Expr::Apply(Box::new(Expr::Identifier(g.name.clone())), args)),
            );
            wrapper = Expr::If(Box::new(check), Box::new(wrapper), Box::new(deny(deny_fn, req)));
        }
        out.push(Expr::Define(inner_name, params.clone(), body, false, ret_ty.clone()));
        let mut outer = Expr::Define(name, params, Box::new(wrapper), exported, ret_ty);
        for (tag, val) in others.into_iter().rev() {
            outer = Expr::Metadata(Box::new(tag), Box::new(val), Box::new(outer));
        }
        out.push(outer);
    }
    if used_reset {
        if let Some(&a) = arity.get("guard_reset") {
            let bad_origin = import_origin
                .get("guard_reset")
                .is_some_and(|m| m != "http");
            if a != 0 || bad_origin {
                return Err(CompileError::with_message(
                    "E026",
                    format!(
                        "M \"guard\" requires 'http.guard_reset' (0 args), which conflicts with existing symbol 'guard_reset' ({} args)",
                        a
                    ),
                    filename,
                    sites.first().map(|s| s.line).unwrap_or(1),
                ));
            }
        } else {
            out.insert(0, Expr::Import("http".to_string(), "guard_reset".to_string(), 0));
        }
    }
    if used_default_deny {
        if let Some(&a) = arity.get("guard_deny") {
            let bad_origin = import_origin
                .get("guard_deny")
                .is_some_and(|m| m != "http");
            if a != 1 || bad_origin {
                return Err(CompileError::with_message(
                    "E026",
                    format!(
                        "M \"guard\" requires 'http.guard_deny' (1 arg), which conflicts with existing symbol 'guard_deny' ({} args)",
                        a
                    ),
                    filename,
                    sites.first().map(|s| s.line).unwrap_or(1),
                ));
            }
        } else {
            out.insert(0, Expr::Import("http".to_string(), "guard_deny".to_string(), 1));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_specs() {
        assert_eq!(parse_spec("iap"), Some(GuardSpec { name: "iap".into(), arg: None }));
        assert_eq!(parse_spec("role:approver"), Some(GuardSpec { name: "role".into(), arg: Some("approver".into()) }));
        assert_eq!(parse_spec("role:a,b"), Some(GuardSpec { name: "role".into(), arg: Some("a,b".into()) }));
        assert_eq!(parse_spec(""), None);
        assert_eq!(parse_spec(":x"), None);
        assert_eq!(parse_spec("9lives"), None);
        assert_eq!(parse_spec("has space"), None);
        assert!(is_ident("custom_deny"));
        assert!(!is_ident(""));
        assert!(!is_ident("custom:arg"));
        assert!(!is_ident("1bad"));
    }
}
