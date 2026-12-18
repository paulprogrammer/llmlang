pub mod db_helpers;
pub mod sql_params;
pub mod verify;

/// Linear-ownership state of a binding, shared by the verifier and codegen.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum VariableState {
    Available,
    Moved,
    Borrowed,
    MutBorrowed,
}

use std::collections::HashMap;
use crate::compiler::ast::{Expr, FieldType, ParamType};
use crate::compiler::lexer::Token;

impl Expr {
    pub fn returns_ptr_with_stack(&self, stack_ptrs: &[bool], fn_returns_ptr: &HashMap<String, bool>) -> bool {
        match self {
            Expr::String(_) | Expr::New(_, _) | Expr::Unpack(_, _) | Expr::Join(_, _, _, _) | Expr::Map(_, _, _) | Expr::Filter(_, _) => true,
            Expr::Cat(_, _) | Expr::Sub(_, _, _) | Expr::Read(_) | Expr::Str(_) | Expr::Split(_, _, _) | Expr::Pack(_) | Expr::Env(_) | Expr::MoneyStr(_) | Expr::TimeZone | Expr::FileOpen(_, _) => true,
            Expr::Metadata(_, _, t) => t.returns_ptr_with_stack(stack_ptrs, fn_returns_ptr),
            Expr::HttpClient(_, _, _) => true,
            Expr::HttpServer(op, _) => match &**op {
                Expr::Integer(0) | Expr::Integer(1) | Expr::Integer(2) | Expr::Integer(3) => true,
                _ => false,
            },
            Expr::HttpHeader(_, _) => true,
            Expr::Let(_, val_expr, body_expr) => {
                let val_ptr = val_expr.returns_ptr_with_stack(stack_ptrs, fn_returns_ptr);
                let mut new_stack = stack_ptrs.to_vec();
                new_stack.push(val_ptr);
                body_expr.returns_ptr_with_stack(&new_stack, fn_returns_ptr)
            }
            Expr::Seq(_, body) => body.returns_ptr_with_stack(stack_ptrs, fn_returns_ptr),
            Expr::Move(e) | Expr::Borrow(e) | Expr::MutBorrow(e) => e.returns_ptr_with_stack(stack_ptrs, fn_returns_ptr),
            Expr::Trap(t, f) | Expr::If(_, t, f) => t.returns_ptr_with_stack(stack_ptrs, fn_returns_ptr) || f.returns_ptr_with_stack(stack_ptrs, fn_returns_ptr),
            Expr::Set(_, _, _, v) => v.returns_ptr_with_stack(stack_ptrs, fn_returns_ptr),
            Expr::DeBruijn(idx) => {
                if *idx < stack_ptrs.len() {
                    stack_ptrs[stack_ptrs.len() - 1 - idx]
                } else {
                    false
                }
            }
            Expr::Apply(f, _) => {
                if let Expr::Identifier(ref name) = **f {
                    if let Some(&ret) = fn_returns_ptr.get(name) {
                        return ret;
                    }
                    let is_ptr_fn = match name.as_str() {
                        "http_get" | "http_post" | "get" | "post" |
                        "json_parse" | "parse" |
                        "json_stringify" | "stringify" |
                        "json_get_str" | "get_str" |
                        "sign" | "encrypt" | "decrypt" | "unwrap" |
                        "serve" | "https_serve" | "accept" |
                        "decode" | "encode_b64url" | "decode_b64url" | "greet" |
                        "connect" | "connect_binding" | "query" | "error" |
                        "db_connect" | "db_connect_binding" | "db_query" | "db_error" => true,
                        _ => name.ends_with("_get") || name.ends_with("_post") ||
                             name.ends_with("_parse") || name.ends_with("_stringify") ||
                             name.ends_with("_get_str") || name.ends_with("_sign") ||
                             name.ends_with("_encrypt") || name.ends_with("_decrypt") ||
                             name.ends_with("_unwrap") || name.ends_with("_serve") ||
                             name.ends_with("_https_serve") || name.ends_with("_accept") ||
                             name.ends_with("_decode") || name.ends_with("_encode_b64url") ||
                             name.ends_with("_decode_b64url") || name.ends_with("_greet") ||
                             name.ends_with("_connect") || name.ends_with("_connect_binding") ||
                             name.ends_with("_query") || name.ends_with("_error")
                    };
                    if is_ptr_fn {
                        return true;
                    }
                }
                false
            }
            _ => false,
        }
    }

    pub fn is_pure(&self) -> bool {
        match self {
            Expr::Integer(_) | Expr::Float(_) | Expr::String(_) | Expr::Identifier(_) | Expr::DeBruijn(_) | Expr::Expand(_) => true,
            Expr::Move(e) | Expr::Borrow(e) | Expr::MutBorrow(e) | Expr::Len(e) | Expr::Str(e) => e.is_pure(),
            Expr::Cat(l, r) | Expr::Loc(l, r) | Expr::Reg(l, r) | Expr::Seq(l, r) | Expr::BinaryOp(_, l, r) => l.is_pure() && r.is_pure(),
            Expr::Sub(s, b, l) | Expr::Split(s, b, l) => s.is_pure() && b.is_pure() && l.is_pure(),
            Expr::If(c, t, f) => c.is_pure() && t.is_pure() && f.is_pure(),
            Expr::Let(_, v, b) => v.is_pure() && b.is_pure(),
            Expr::New(_, c) => c.is_pure(),
            Expr::Get(i, _, idx) => i.is_pure() && idx.is_pure(),
            Expr::Set(_, _, _, _) | Expr::Write(_, _) | Expr::Read(_) | Expr::TimeNow | Expr::TimeNano | Expr::Env(_) | Expr::Panic(_) | Expr::Trap(_, _) | Expr::HttpClient(_, _, _) | Expr::HttpServer(_, _) | Expr::HttpHeader(_, _) | Expr::FileOpen(_, _) => false,
            Expr::TimeGet(t, i) => t.is_pure() && i.is_pure(),
            Expr::TimeSet(y, m, d, h, mn, s) => y.is_pure() && m.is_pure() && d.is_pure() && h.is_pure() && mn.is_pure() && s.is_pure(),
            Expr::Pack(e) => e.is_pure(),
            Expr::Join(_, _, _, _) => false,
            Expr::Metadata(_, _, t) => t.is_pure(),
            Expr::OtelEmit(_, _, _, _) => false,
            Expr::Unpack(e, _) => e.is_pure(),
            Expr::Map(e, _, f) => e.is_pure() && f.is_pure(),
            Expr::Filter(e, f) => e.is_pure() && f.is_pure(),
            Expr::MoneyOp(_, l, r) => l.is_pure() && r.is_pure(),
            Expr::MoneyStr(e) => e.is_pure(),
            Expr::TimeOp(_, l, r) => l.is_pure() && r.is_pure(),
            Expr::TimeZone => true,
            Expr::Define(_, _, body, _, _) => body.is_pure(),
            Expr::Apply(f, args) => {
                if !f.is_pure() { return false; }
                for arg in args { if !arg.is_pure() { return false; } }
                true
            }
            Expr::Import(..) => false,
            Expr::Shape(..) => true,
        }
    }

    pub fn complexity(&self) -> usize {
        match self {
            Expr::Integer(_) | Expr::Float(_) | Expr::String(_) | Expr::Identifier(_) | Expr::DeBruijn(_) | Expr::Expand(_) => 1,
            Expr::Move(e) | Expr::Borrow(e) | Expr::MutBorrow(e) | Expr::Len(e) | Expr::Str(e) => 1 + e.complexity(),
            Expr::Cat(l, r) | Expr::Loc(l, r) | Expr::Reg(l, r) | Expr::Seq(l, r) | Expr::BinaryOp(_, l, r) => 5 + l.complexity() + r.complexity(),
            Expr::Sub(s, b, l) | Expr::Split(s, b, l) => 5 + s.complexity() + b.complexity() + l.complexity(),
            Expr::If(c, t, f) => 1 + c.complexity() + t.complexity() + f.complexity(),
            Expr::Let(_, v, b) => 1 + v.complexity() + b.complexity(),
            Expr::New(_, c) => 10 + c.complexity(),
            Expr::Get(i, _, idx) => 2 + i.complexity() + idx.complexity(),
            Expr::Set(i, _, idx, v) => 2 + i.complexity() + idx.complexity() + v.complexity(),
            Expr::Define(_, _, body, _, _) => body.complexity(),
            Expr::Read(h) => 1 + h.complexity(),
            Expr::Write(h, s) => 1 + h.complexity() + s.complexity(),
            Expr::Apply(f, args) => {
                let mut sum = f.complexity();
                for arg in args { sum += arg.complexity(); }
                sum + 5
            }
            Expr::TimeNow | Expr::TimeNano | Expr::Env(_) => 5,
            Expr::TimeGet(t, i) => 5 + t.complexity() + i.complexity(),
            Expr::TimeSet(y, m, d, h, mn, s) => 10 + y.complexity() + m.complexity() + d.complexity() + h.complexity() + mn.complexity() + s.complexity(),
            Expr::Pack(e) => 10 + e.complexity(),
            Expr::Metadata(tag, val, t) => tag.complexity() + val.complexity() + t.complexity(),
            Expr::OtelEmit(t, a1, a2, a3) => 10 + t.complexity() + a1.complexity() + a2.complexity() + a3.complexity(),
            Expr::Unpack(e, _) => 10 + e.complexity(),
            Expr::Join(l, r, _, _) => 20 + l.complexity() + r.complexity(),
            Expr::Map(e, _, f) => 20 + e.complexity() + f.complexity(),
            Expr::Filter(e, f) => 20 + e.complexity() + f.complexity(),
            Expr::MoneyOp(_, l, r) => 5 + l.complexity() + r.complexity(),
            Expr::MoneyStr(e) => 10 + e.complexity(),
            Expr::TimeOp(_, l, r) => 5 + l.complexity() + r.complexity(),
            Expr::TimeZone => 5,
            Expr::Panic(e) => 10 + e.complexity(),
            Expr::Trap(t, f) => 20 + t.complexity() + f.complexity(),
            Expr::HttpClient(method, url, body) => 10 + method.complexity() + url.complexity() + body.complexity(),
            Expr::HttpServer(op, arg) => 10 + op.complexity() + arg.complexity(),
            Expr::HttpHeader(req, name) => 10 + req.complexity() + name.complexity(),
            Expr::FileOpen(path, mode) => 10 + path.complexity() + mode.complexity(),
            Expr::Import(..) | Expr::Shape(..) => 1,
        }
    }

    pub fn get_calls(&self) -> Vec<String> {
        let mut calls = Vec::new();
        self.collect_calls(&mut calls);
        calls
    }

    fn collect_calls(&self, calls: &mut Vec<String>) {
        match self {
            Expr::Identifier(name) | Expr::Expand(name) => {
                calls.push(name.clone());
            }
            Expr::Apply(func_expr, args) => {
                func_expr.collect_calls(calls);
                // `db query conn sql "Shape" params` names its result shape
                // with a string; count it as a use, or pruning drops the
                // shape and every G on the result fails with E007.
                if let (Expr::Identifier(name), Some(Expr::String(shape))) = (&**func_expr, args.get(2)) {
                    if name == "query" || (name == "get" && args.len() == 4) {
                        calls.push(shape.clone());
                    }
                }
                for arg in args {
                    arg.collect_calls(calls);
                }
            }
            Expr::Move(expr) | Expr::Borrow(expr) | Expr::MutBorrow(expr) | Expr::Len(expr) | Expr::Str(expr) | Expr::Read(expr) | Expr::Env(expr) | Expr::Pack(expr) | Expr::MoneyStr(expr) | Expr::Panic(expr) => {
                expr.collect_calls(calls);
            }
            Expr::Metadata(tag, val, t) => {
                tag.collect_calls(calls);
                val.collect_calls(calls);
                t.collect_calls(calls);
            }
            Expr::OtelEmit(t, a1, a2, a3) => {
                t.collect_calls(calls);
                a1.collect_calls(calls);
                a2.collect_calls(calls);
                a3.collect_calls(calls);
            }
            Expr::Unpack(expr, shape) => {
                calls.push(shape.clone());
                expr.collect_calls(calls);
            }
            Expr::Join(l, r, _, out) => {
                calls.push(out.clone());
                l.collect_calls(calls);
                r.collect_calls(calls);
            }
            Expr::New(shape, count) => {
                calls.push(shape.clone());
                count.collect_calls(calls);
            }
            Expr::Trap(t, f) => { t.collect_calls(calls); f.collect_calls(calls); }
            Expr::Get(inst, _, idx) => {
                inst.collect_calls(calls);
                idx.collect_calls(calls);
            }
            Expr::Set(inst, _, idx, val) => {
                inst.collect_calls(calls);
                idx.collect_calls(calls);
                val.collect_calls(calls);
            }
            Expr::Sub(s, b, l) | Expr::Split(s, b, l) => { s.collect_calls(calls); b.collect_calls(calls); l.collect_calls(calls); }
            Expr::HttpClient(method, url, body) => { method.collect_calls(calls); url.collect_calls(calls); body.collect_calls(calls); }
            Expr::HttpServer(op, arg) => { op.collect_calls(calls); arg.collect_calls(calls); }
            Expr::HttpHeader(req, name) => { req.collect_calls(calls); name.collect_calls(calls); }
            Expr::FileOpen(path, mode) => { path.collect_calls(calls); mode.collect_calls(calls); }
            Expr::BinaryOp(_, l, r) | Expr::Seq(l, r) | Expr::TimeOp(_, l, r) | Expr::Loc(l, r) | Expr::Reg(l, r) | Expr::Write(l, r) | Expr::MoneyOp(_, l, r) | Expr::Cat(l, r) => {
                l.collect_calls(calls); r.collect_calls(calls);
            }
            Expr::If(cond, t, f) => {
                cond.collect_calls(calls);
                t.collect_calls(calls);
                f.collect_calls(calls);
            }
            Expr::Let(_, val, body) => {
                val.collect_calls(calls);
                body.collect_calls(calls);
            }
            Expr::Define(_, _, body, _, _) => {
                body.collect_calls(calls);
            }
            Expr::Map(e, _, f) => { e.collect_calls(calls); f.collect_calls(calls); }
            Expr::Filter(e, f) => { e.collect_calls(calls); f.collect_calls(calls); }
            Expr::TimeGet(t, i) => { t.collect_calls(calls); i.collect_calls(calls); }
            Expr::TimeSet(y, m, d, h, mn, s) => { 
                y.collect_calls(calls); m.collect_calls(calls); d.collect_calls(calls); 
                h.collect_calls(calls); mn.collect_calls(calls); s.collect_calls(calls); 
            }
            // Leaves. No wildcard: a new variant with sub-expressions must be
            // traversed here, or dead-code pruning drops functions it calls.
            Expr::DeBruijn(_) | Expr::Float(_) | Expr::Import(..) | Expr::Integer(_) | Expr::Shape(..)
            | Expr::String(_) | Expr::TimeNano | Expr::TimeNow | Expr::TimeZone => {}
        }
    }

    pub fn structural_fingerprint(&self) -> String {
        let mut s = String::new();
        self.collect_fingerprint(&mut s);
        s
    }

    fn collect_fingerprint(&self, s: &mut String) {
        match self {
            Expr::Integer(_) => s.push_str("i"),
            Expr::Float(_) => s.push_str("f"),
            Expr::String(_) => s.push_str("s"),
            Expr::Identifier(_) => s.push_str("v"),
            Expr::DeBruijn(i) => s.push_str(&format!("^{}", i)),
            Expr::Expand(_) => s.push_str("!"),
            Expr::BinaryOp(op, l, r) => {
                s.push_str(&format!("{:?}", op));
                l.collect_fingerprint(s);
                r.collect_fingerprint(s);
            }
            Expr::Move(e) => { s.push_str(">"); e.collect_fingerprint(s); }
            Expr::Borrow(e) => { s.push_str("$"); e.collect_fingerprint(s); }
            Expr::MutBorrow(e) => { s.push_str("~"); e.collect_fingerprint(s); }
            Expr::If(c, t, f) => {
                s.push_str("?");
                c.collect_fingerprint(s);
                t.collect_fingerprint(s);
                f.collect_fingerprint(s);
            }
            Expr::Apply(_, args) => {
                s.push_str(&format!("@{}", args.len()));
                for arg in args { arg.collect_fingerprint(s); }
            }
            Expr::Let(_, val, body) => {
                s.push_str("L");
                val.collect_fingerprint(s);
                body.collect_fingerprint(s);
            }
            Expr::Import(..) => s.push_str("I"),
            Expr::Seq(e1, e2) => { s.push_str("."); e1.collect_fingerprint(s); e2.collect_fingerprint(s); }
            Expr::Pack(e) => { s.push_str("jp"); e.collect_fingerprint(s); }
            Expr::OtelEmit(t, a1, a2, a3) => { s.push_str("oe"); t.collect_fingerprint(s); a1.collect_fingerprint(s); a2.collect_fingerprint(s); a3.collect_fingerprint(s); }
            Expr::Unpack(e, shape) => { s.push_str("ju"); s.push_str(shape); e.collect_fingerprint(s); }
            Expr::Join(l, r, key, out) => { s.push_str("jn"); s.push_str(key); s.push_str(out); l.collect_fingerprint(s); r.collect_fingerprint(s); }
            Expr::Map(e, _, f) => { s.push_str("map"); e.collect_fingerprint(s); f.collect_fingerprint(s); }
            Expr::Filter(e, f) => { s.push_str("flt"); e.collect_fingerprint(s); f.collect_fingerprint(s); }
            Expr::Shape(_, fields, _, types) => {
                s.push_str("#");
                for i in 0..fields.len() {
                    s.push_str("t");
                    if let Some(Some(t)) = types.get(i) {
                        s.push_str(t.name());
                    }
                }
            }
            Expr::New(_, count) => {
                s.push_str("N");
                count.collect_fingerprint(s);
            }
            Expr::Get(inst, _, idx) => {
                s.push_str("G");
                inst.collect_fingerprint(s);
                idx.collect_fingerprint(s);
            }
            Expr::Set(inst, _, idx, val) => {
                s.push_str("S");
                inst.collect_fingerprint(s);
                idx.collect_fingerprint(s);
                val.collect_fingerprint(s);
            }
            Expr::Define(_, params, body, _, _) => {
                s.push_str(":");
                for _ in params { s.push_str("p"); }
                body.collect_fingerprint(s);
            }
            Expr::HttpClient(method, url, body) => {
                s.push_str("http");
                method.collect_fingerprint(s);
                url.collect_fingerprint(s);
                body.collect_fingerprint(s);
            }
            Expr::HttpServer(op, arg) => {
                s.push_str("srv");
                op.collect_fingerprint(s);
                arg.collect_fingerprint(s);
            }
            Expr::HttpHeader(req, name) => {
                s.push_str("hdr");
                req.collect_fingerprint(s);
                name.collect_fingerprint(s);
            }
            _ => s.push_str("?"),
        }
    }
}

use std::collections::HashSet;

/// Whether `expr` always terminates via `!` (panic), so its type does not
/// constrain a sibling branch in `?` or a declared return type.
pub fn expr_diverges(expr: &Expr) -> bool {
    match expr {
        Expr::Panic(_) => true,
        Expr::Seq(_, r) => expr_diverges(r),
        Expr::Let(_, _, body) => expr_diverges(body),
        Expr::Metadata(_, _, t) => expr_diverges(t),
        Expr::If(_, t, f) => expr_diverges(t) && expr_diverges(f),
        _ => false,
    }
}

/// Whether `expr` is a literal `0` (used across llmlang as the null/absent
/// sentinel for shapes, handles, strings and bytes).
pub fn is_null_sentinel(expr: &Expr) -> bool {
    match expr {
        Expr::Integer(0) => true,
        Expr::Seq(_, r) => is_null_sentinel(r),
        Expr::Let(_, _, body) => is_null_sentinel(body),
        Expr::Metadata(_, _, t) => is_null_sentinel(t),
        _ => false,
    }
}

/// Combines the inferred types of two branches (`?` or `^`).
pub fn merge_branch_types(
    a_expr: &Expr,
    b_expr: &Expr,
    a: Option<ParamType>,
    b: Option<ParamType>,
) -> Option<ParamType> {
    if expr_diverges(a_expr) {
        return b;
    }
    if expr_diverges(b_expr) {
        return a;
    }
    use FieldType::*;
    use ParamType::*;
    match (a, b) {
        (Some(x), Some(y)) if x == y => Some(x),
        (Some(Kind(Money)), Some(Kind(Int))) | (Some(Kind(Int)), Some(Kind(Money))) => {
            Some(Kind(Money))
        }
        (Some(Kind(Bool)), Some(Kind(Int))) | (Some(Kind(Int)), Some(Kind(Bool))) => {
            Some(Kind(Int))
        }
        (Some(Kind(F64)), Some(Kind(Int))) | (Some(Kind(Int)), Some(Kind(F64))) => Some(Kind(F64)),
        (Some(Handle), Some(Kind(Int))) | (Some(Kind(Int)), Some(Handle)) => Some(Handle),
        (Some(x @ (Shape(_) | Handle | Kind(Str) | Kind(Bytes))), _)
            if is_null_sentinel(b_expr) =>
        {
            Some(x)
        }
        (_, Some(y @ (Shape(_) | Handle | Kind(Str) | Kind(Bytes))))
            if is_null_sentinel(a_expr) =>
        {
            Some(y)
        }
        (Some(Shape(s)), None) | (None, Some(Shape(s))) => Some(Shape(s)),
        _ => None,
    }
}

/// Infers the type (`FieldType`, `Handle`, or `Shape`) of `expr` from literals,
/// operators, typed shape fields, parameter types, and known function returns.
pub fn infer_expr_type(
    expr: &Expr,
    stack_types: &mut Vec<Option<ParamType>>,
    shapes: &HashMap<String, Vec<String>>,
    shape_types: &HashMap<String, Vec<Option<FieldType>>>,
    fn_returns: &HashMap<String, ParamType>,
) -> Option<ParamType> {
    use FieldType::*;
    use ParamType::*;
    match expr {
        Expr::Integer(_)
        | Expr::Len(_)
        | Expr::Loc(_, _)
        | Expr::TimeNow
        | Expr::TimeNano
        | Expr::TimeGet(_, _)
        | Expr::TimeSet(_, _, _, _, _, _)
        | Expr::TimeOp(_, _, _) => Some(Kind(Int)),
        Expr::Float(_) => Some(Kind(F64)),
        Expr::String(_)
        | Expr::Cat(_, _)
        | Expr::Sub(_, _, _)
        | Expr::Split(_, _, _)
        | Expr::Str(_)
        | Expr::MoneyStr(_)
        | Expr::Env(_)
        | Expr::Pack(_)
        | Expr::TimeZone
        | Expr::HttpClient(_, _, _)
        | Expr::HttpHeader(_, _) => Some(Kind(Str)),
        Expr::Reg(_, _) => Some(Kind(Bool)),
        Expr::MoneyOp(_, _, _) => Some(Kind(Money)),
        Expr::New(name, _) | Expr::Unpack(_, name) | Expr::Join(_, _, _, name) => {
            Some(Shape(name.clone()))
        }
        Expr::Map(e, _, _) | Expr::Filter(e, _) => {
            infer_expr_type(e, stack_types, shapes, shape_types, fn_returns)
        }
        Expr::FileOpen(_, _) => Some(Handle),
        Expr::HttpServer(op, _) => match &**op {
            Expr::Integer(0) | Expr::Integer(3) => Some(Handle),
            Expr::Integer(1) | Expr::Integer(2) => Some(Kind(Str)),
            Expr::Integer(4) => Some(Kind(Int)),
            _ => None,
        },
        Expr::BinaryOp(op, l, r) => match op {
            Token::Eq | Token::Lt | Token::Gt => Some(Kind(Bool)),
            _ => {
                let lk = infer_expr_type(l, stack_types, shapes, shape_types, fn_returns);
                let rk = infer_expr_type(r, stack_types, shapes, shape_types, fn_returns);
                if lk == Some(Kind(F64)) || rk == Some(Kind(F64)) {
                    Some(Kind(F64))
                } else if lk == Some(Kind(Money)) || rk == Some(Kind(Money)) {
                    Some(Kind(Money))
                } else {
                    Some(Kind(Int))
                }
            }
        },
        Expr::Get(inst, field, _) => {
            let inst_ty = infer_expr_type(inst, stack_types, shapes, shape_types, fn_returns)?;
            let Shape(shape_name) = inst_ty else { return None };
            let fields = shapes.get(&shape_name)?;
            let pos = fields.iter().position(|f| f == field)?;
            shape_types.get(&shape_name)?.get(pos).copied().flatten().map(Kind)
        }
        Expr::Set(_, _, _, val) => {
            infer_expr_type(val, stack_types, shapes, shape_types, fn_returns)
        }
        Expr::DeBruijn(idx) => {
            if *idx < stack_types.len() {
                stack_types[stack_types.len() - 1 - idx].clone()
            } else {
                None
            }
        }
        Expr::Move(e) | Expr::Borrow(e) | Expr::MutBorrow(e) | Expr::Metadata(_, _, e) => {
            infer_expr_type(e, stack_types, shapes, shape_types, fn_returns)
        }
        Expr::Seq(_, e) => infer_expr_type(e, stack_types, shapes, shape_types, fn_returns),
        Expr::Let(_, v, body) => {
            let vt = infer_expr_type(v, stack_types, shapes, shape_types, fn_returns);
            stack_types.push(vt);
            let rt = infer_expr_type(body, stack_types, shapes, shape_types, fn_returns);
            stack_types.pop();
            rt
        }
        Expr::If(_, t, f) | Expr::Trap(t, f) => {
            let tk = infer_expr_type(t, stack_types, shapes, shape_types, fn_returns);
            let fk = infer_expr_type(f, stack_types, shapes, shape_types, fn_returns);
            merge_branch_types(t, f, tk, fk)
        }
        Expr::Apply(f, args) => match &**f {
            Expr::Identifier(n) if n == "query" || (n == "get" && args.len() == 4) => {
                match args.get(2) {
                    Some(Expr::String(s)) => Some(Shape(s.clone())),
                    _ => None,
                }
            }
            Expr::Identifier(n) => fn_returns.get(n).cloned(),
            _ => None,
        },
        _ => None,
    }
}

/// Computes the return type (`ParamType`) of every user and imported function
/// in `exprs`: declared return types (`: fn:type`) are fixed immediately, and
/// undeclared functions are inferred to a fixpoint from their bodies so a
/// function result is known at the next call.
pub fn function_result_types(
    exprs: &[Expr],
    imported_returns: &HashMap<String, ParamType>,
) -> HashMap<String, ParamType> {
    let mut shapes: HashMap<String, Vec<String>> = HashMap::new();
    let mut shape_types: HashMap<String, Vec<Option<FieldType>>> = HashMap::new();
    let mut defs = Vec::new();
    let mut out = imported_returns.clone();
    let mut declared = HashSet::new();

    for e in exprs {
        let actual = match e {
            Expr::Metadata(_, _, t) => &**t,
            _ => e,
        };
        match actual {
            Expr::Shape(name, fields, _, types) => {
                shapes.insert(name.clone(), fields.clone());
                shape_types.insert(name.clone(), types.clone());
            }
            Expr::Define(name, params, body, _, ret_ty) => {
                if let Some(rt) = ret_ty {
                    out.insert(name.clone(), rt.clone());
                    declared.insert(name.clone());
                } else {
                    let seed: Vec<Option<ParamType>> = params.iter().map(|p| p.ty.clone()).collect();
                    defs.push((name.clone(), seed, &**body));
                }
            }
            _ => {}
        }
    }

    for _ in 0..8 {
        let mut changed = false;
        for (name, seed, body) in &defs {
            if declared.contains(name) {
                continue;
            }
            let mut stack = seed.clone();
            if let Some(ty) = infer_expr_type(body, &mut stack, &shapes, &shape_types, &out) {
                if out.get(name) != Some(&ty) {
                    out.insert(name.clone(), ty);
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    out
}

/// The shape each user function returns, where the body determines one:
/// `N Shape`, `ju`, `db query ... "Shape"`, a declared `: fn:Shape` return
/// type, an imported `-> Shape`, or a call to another function with a known
/// result.
pub fn function_result_shapes_with(
    exprs: &[Expr],
    imported_returns: &HashMap<String, ParamType>,
) -> HashMap<String, String> {
    function_result_types(exprs, imported_returns)
        .into_iter()
        .filter_map(|(k, v)| match v {
            ParamType::Shape(s) => Some((k, s)),
            _ => None,
        })
        .collect()
}

pub fn function_result_shapes(exprs: &[Expr]) -> HashMap<String, String> {
    function_result_shapes_with(exprs, &HashMap::new())
}

/// Shape of the value `expr` evaluates to; `stack` holds the shapes of the
/// bindings in scope (innermost last).
pub fn result_shape(expr: &Expr, stack: &mut Vec<Option<String>>, fns: &HashMap<String, String>) -> Option<String> {
    match expr {
        Expr::New(name, _) | Expr::Unpack(_, name) | Expr::Join(_, _, _, name) => Some(name.clone()),
        Expr::Map(e, _, _) | Expr::Filter(e, _) | Expr::Move(e) | Expr::Borrow(e) | Expr::MutBorrow(e) => {
            result_shape(e, stack, fns)
        }
        Expr::Metadata(_, _, t) => result_shape(t, stack, fns),
        Expr::DeBruijn(i) => {
            if *i < stack.len() {
                stack[stack.len() - 1 - i].clone()
            } else {
                None
            }
        }
        Expr::Apply(f, args) => match &**f {
            Expr::Identifier(n) if n == "query" || (n == "get" && args.len() == 4) => match args.get(2) {
                Some(Expr::String(s)) => Some(s.clone()),
                _ => None,
            },
            Expr::Identifier(n) => fns.get(n).cloned(),
            _ => None,
        },
        Expr::Let(_, v, body) => {
            let s = result_shape(v, stack, fns);
            stack.push(s);
            let r = result_shape(body, stack, fns);
            stack.pop();
            r
        }
        Expr::Seq(_, b) => result_shape(b, stack, fns),
        Expr::If(_, t, f) => {
            let a = result_shape(t, stack, fns);
            let b = result_shape(f, stack, fns);
            match (a, b) {
                (Some(x), Some(y)) => {
                    if x == y {
                        Some(x)
                    } else {
                        None
                    }
                }
                (Some(x), None) | (None, Some(x)) => Some(x),
                _ => None,
            }
        }
        _ => None,
    }
}

pub fn prune_dead_code(expressions: Vec<Expr>) -> Vec<Expr> {
    let mut reachable = HashSet::new();
    let mut to_visit = Vec::new();

    // Helper: unwrap Metadata to get inner expression
    fn unwrap_metadata(expr: &Expr) -> &Expr {
        match expr {
            Expr::Metadata(_, _, t) => &**t,
            _ => expr,
        }
    }

    // 1. Identify roots (main and exported symbols)
    for expr in &expressions {
        let actual = unwrap_metadata(expr);
        match actual {
            Expr::Define(name, _, _, exported, _) => {
                if name == "main" || *exported {
                    reachable.insert(name.clone());
                    to_visit.push(expr);
                }
            }
            Expr::Shape(name, _, exported, _) => {
                if *exported {
                    reachable.insert(name.clone());
                }
            }
            _ => {}
        }
    }

    // 2. Transitive closure of call graph
    let mut visited = HashSet::new();
    while let Some(expr) = to_visit.pop() {
        let calls = expr.get_calls();
        for call in calls {
            if !reachable.contains(&call) {
                reachable.insert(call.clone());
            }
        }
        
        // Mark as visited so we don't process same definition twice
        if let Expr::Define(name, _, _, _, _) = unwrap_metadata(expr) {
            visited.insert(name.clone());
        }

        // Find any newly reachable definitions to visit
        for def in &expressions {
            if let Expr::Define(name, _, _, _, _) = unwrap_metadata(def) {
                if reachable.contains(name) && !visited.contains(name) {
                    to_visit.push(def);
                }
            }
        }
    }

    // 3. Filter expressions
    expressions.into_iter().filter(|expr| {
        let actual = unwrap_metadata(expr);
        match actual {
            Expr::Define(name, _, _, _, _) => reachable.contains(name),
            Expr::Import(_, symbol, _) => reachable.contains(symbol),
            Expr::Shape(name, _, exported, _) => reachable.contains(name) || *exported,
            _ => true, 
        }
    }).collect()
}

