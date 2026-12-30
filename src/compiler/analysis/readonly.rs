//! Read-only parameter analysis (#77).
//!
//! For private (non-exported, non-`main`, non-address-taken) functions, any
//! refcounted parameter (`str`, `bytes`, `json`, `handle`, `chan:<T>`) that is
//! never moved (`>`) inside the function body can be passed as a borrow without
//! `llm_dup` at the call site or `llm_drop` in the callee. Exported functions,
//! `main`, and callback functions keep the standard callee-owned ABI.

use crate::compiler::ast::{Expr, ParamType};
use std::collections::{HashMap, HashSet};

fn unwrap_metadata(mut expr: &Expr) -> &Expr {
    while let Expr::Metadata(_, _, t) = expr {
        expr = t;
    }
    expr
}

fn collect_address_taken(expr: &Expr, known_fns: &HashSet<String>, out: &mut HashSet<String>) {
    match expr {
        Expr::Identifier(name) => {
            if known_fns.contains(name) {
                out.insert(name.clone());
            }
        }
        Expr::Apply(callee, args) => {
            if !matches!(&**callee, Expr::Identifier(_)) {
                collect_address_taken(callee, known_fns, out);
            }
            for a in args {
                collect_address_taken(a, known_fns, out);
            }
        }
        Expr::Map(e, _, f) | Expr::Filter(e, f) => {
            collect_address_taken(e, known_fns, out);
            collect_address_taken(f, known_fns, out);
        }
        Expr::ParMap(lim, e, _, f) => {
            collect_address_taken(lim, known_fns, out);
            collect_address_taken(e, known_fns, out);
            collect_address_taken(f, known_fns, out);
        }
        Expr::Metadata(tag, val, target) => {
            if let (Expr::String(t), Expr::String(v)) = (&**tag, &**val) {
                if t == "guard" {
                    let fn_name = v.split(':').next().unwrap_or(v);
                    out.insert(fn_name.to_string());
                } else if t == "deny" {
                    out.insert(v.clone());
                }
            }
            collect_address_taken(target, known_fns, out);
        }
        Expr::Define(b) => collect_address_taken(&b.2, known_fns, out),
        Expr::Let(_, val, body) => {
            collect_address_taken(val, known_fns, out);
            collect_address_taken(body, known_fns, out);
        }
        Expr::If(c, t, f) => {
            collect_address_taken(c, known_fns, out);
            collect_address_taken(t, known_fns, out);
            collect_address_taken(f, known_fns, out);
        }
        Expr::Match(s, arms, d) => {
            collect_address_taken(s, known_fns, out);
            for (p, b) in arms {
                collect_address_taken(p, known_fns, out);
                collect_address_taken(b, known_fns, out);
            }
            collect_address_taken(d, known_fns, out);
        }
        Expr::Par(lim, branches, join_body) => {
            collect_address_taken(lim, known_fns, out);
            for (_, b) in branches {
                collect_address_taken(b, known_fns, out);
            }
            collect_address_taken(join_body, known_fns, out);
        }
        Expr::Fan(b) => {
            collect_address_taken(&b.limit, known_fns, out);
            collect_address_taken(&b.count, known_fns, out);
            collect_address_taken(&b.task_body, known_fns, out);
            collect_address_taken(&b.init, known_fns, out);
            collect_address_taken(&b.reduce_body, known_fns, out);
        }
        Expr::BinaryOp(_, l, r)
        | Expr::Seq(l, r)
        | Expr::TimeOp(_, l, r)
        | Expr::Loc(l, r)
        | Expr::Reg(l, r)
        | Expr::Write(l, r)
        | Expr::MoneyOp(_, l, r)
        | Expr::Cat(l, r)
        | Expr::Trap(l, r)
        | Expr::FileOpen(l, r)
        | Expr::HttpServer(l, r)
        | Expr::HttpHeader(l, r)
        | Expr::TimeGet(l, r)
        | Expr::Get(l, _, r)
        | Expr::PackRow(l, r)
        | Expr::ChanSend(l, r)
        | Expr::ChanRecvTimeout(l, r) => {
            collect_address_taken(l, known_fns, out);
            collect_address_taken(r, known_fns, out);
        }
        Expr::Join(b) => {
            collect_address_taken(&b.0, known_fns, out);
            collect_address_taken(&b.1, known_fns, out);
        }
        Expr::Sub(a, b, c)
        | Expr::Split(a, b, c)
        | Expr::HttpClient(a, b, c)
        | Expr::Set(a, _, b, c)
        | Expr::ChanSendTimeout(a, b, c) => {
            collect_address_taken(a, known_fns, out);
            collect_address_taken(b, known_fns, out);
            collect_address_taken(c, known_fns, out);
        }
        Expr::OtelEmit(a, b, c, d) => {
            collect_address_taken(a, known_fns, out);
            collect_address_taken(b, known_fns, out);
            collect_address_taken(c, known_fns, out);
            collect_address_taken(d, known_fns, out);
        }
        Expr::TimeSet(a, b, c, d, e, f) => {
            for x in [a, b, c, d, e, f] {
                collect_address_taken(x, known_fns, out);
            }
        }
        Expr::Move(e)
        | Expr::Borrow(e)
        | Expr::MutBorrow(e)
        | Expr::Len(e)
        | Expr::Append(e)
        | Expr::Str(e)
        | Expr::Read(e)
        | Expr::Env(e)
        | Expr::Pack(e)
        | Expr::PackRows(e)
        | Expr::Unpack(e, _)
        | Expr::New(_, e)
        | Expr::MoneyStr(e)
        | Expr::Panic(e)
        | Expr::Return(e)
        | Expr::ChanNew(_, e)
        | Expr::ChanRecv(e)
        | Expr::ChanClose(e) => collect_address_taken(e, known_fns, out),
        Expr::Integer(_)
        | Expr::Float(_)
        | Expr::String(_)
        | Expr::DeBruijn(_)
        | Expr::Expand(_)
        | Expr::Import(..)
        | Expr::Shape(..)
        | Expr::TimeNow
        | Expr::TimeNano
        | Expr::TimeZone => {}
    }
}

fn mark_moved_params(expr: &Expr, num_params: usize, depth: usize, moved: &mut [bool]) {
    match expr {
        Expr::Move(inner) => {
            if let Expr::DeBruijn(idx) = &**inner {
                if *idx >= depth {
                    let rel = *idx - depth;
                    if rel < num_params {
                        moved[num_params - 1 - rel] = true;
                    }
                }
            }
            mark_moved_params(inner, num_params, depth, moved);
        }
        Expr::Let(_, val, body) => {
            mark_moved_params(val, num_params, depth, moved);
            mark_moved_params(body, num_params, depth + 1, moved);
        }
        Expr::Par(lim, branches, join_body) => {
            mark_moved_params(lim, num_params, depth, moved);
            for (_, b) in branches {
                mark_moved_params(b, num_params, depth, moved);
            }
            mark_moved_params(join_body, num_params, depth + branches.len(), moved);
        }
        Expr::Fan(b) => {
            mark_moved_params(&b.limit, num_params, depth, moved);
            mark_moved_params(&b.count, num_params, depth, moved);
            mark_moved_params(&b.task_body, num_params, depth + 1, moved);
            mark_moved_params(&b.init, num_params, depth, moved);
            mark_moved_params(&b.reduce_body, num_params, depth + 3, moved);
        }
        Expr::Apply(callee, args) => {
            mark_moved_params(callee, num_params, depth, moved);
            for a in args {
                mark_moved_params(a, num_params, depth, moved);
            }
        }
        Expr::If(c, t, f) => {
            mark_moved_params(c, num_params, depth, moved);
            mark_moved_params(t, num_params, depth, moved);
            mark_moved_params(f, num_params, depth, moved);
        }
        Expr::Match(s, arms, d) => {
            mark_moved_params(s, num_params, depth, moved);
            for (p, b) in arms {
                mark_moved_params(p, num_params, depth, moved);
                mark_moved_params(b, num_params, depth, moved);
            }
            mark_moved_params(d, num_params, depth, moved);
        }
        Expr::BinaryOp(_, l, r)
        | Expr::Seq(l, r)
        | Expr::TimeOp(_, l, r)
        | Expr::Loc(l, r)
        | Expr::Reg(l, r)
        | Expr::Write(l, r)
        | Expr::MoneyOp(_, l, r)
        | Expr::Cat(l, r)
        | Expr::Trap(l, r)
        | Expr::FileOpen(l, r)
        | Expr::HttpServer(l, r)
        | Expr::HttpHeader(l, r)
        | Expr::TimeGet(l, r)
        | Expr::Get(l, _, r)
        | Expr::PackRow(l, r)
        | Expr::Map(l, _, r)
        | Expr::Filter(l, r)
        | Expr::ChanSend(l, r)
        | Expr::ChanRecvTimeout(l, r) => {
            mark_moved_params(l, num_params, depth, moved);
            mark_moved_params(r, num_params, depth, moved);
        }
        Expr::Join(b) => {
            mark_moved_params(&b.0, num_params, depth, moved);
            mark_moved_params(&b.1, num_params, depth, moved);
        }
        Expr::Sub(a, b, c)
        | Expr::Split(a, b, c)
        | Expr::HttpClient(a, b, c)
        | Expr::Set(a, _, b, c)
        | Expr::ParMap(a, b, _, c)
        | Expr::ChanSendTimeout(a, b, c) => {
            mark_moved_params(a, num_params, depth, moved);
            mark_moved_params(b, num_params, depth, moved);
            mark_moved_params(c, num_params, depth, moved);
        }
        Expr::OtelEmit(a, b, c, d) => {
            mark_moved_params(a, num_params, depth, moved);
            mark_moved_params(b, num_params, depth, moved);
            mark_moved_params(c, num_params, depth, moved);
            mark_moved_params(d, num_params, depth, moved);
        }
        Expr::TimeSet(a, b, c, d, e, f) => {
            for x in [a, b, c, d, e, f] {
                mark_moved_params(x, num_params, depth, moved);
            }
        }
        Expr::Borrow(e)
        | Expr::MutBorrow(e)
        | Expr::Len(e)
        | Expr::Append(e)
        | Expr::Str(e)
        | Expr::Read(e)
        | Expr::Env(e)
        | Expr::Pack(e)
        | Expr::PackRows(e)
        | Expr::Unpack(e, _)
        | Expr::New(_, e)
        | Expr::MoneyStr(e)
        | Expr::Panic(e)
        | Expr::Return(e)
        | Expr::ChanNew(_, e)
        | Expr::ChanRecv(e)
        | Expr::ChanClose(e)
        | Expr::Metadata(_, _, e) => mark_moved_params(e, num_params, depth, moved),
        Expr::Define(..)
        | Expr::Integer(_)
        | Expr::Float(_)
        | Expr::String(_)
        | Expr::Identifier(_)
        | Expr::DeBruijn(_)
        | Expr::Expand(_)
        | Expr::Import(..)
        | Expr::Shape(..)
        | Expr::TimeNow
        | Expr::TimeNano
        | Expr::TimeZone => {}
    }
}

/// Computes, for each private function in `exprs`, which of its `callee_drops`
/// parameters are never moved (`>`) and can be passed as borrowed values.
pub fn compute_readonly_params(
    exprs: &[Expr],
    fn_final_names: &HashMap<String, String>,
) -> HashMap<String, Vec<bool>> {
    let mut known_fns = HashSet::new();
    for expr in exprs {
        if let Expr::Define(b) = unwrap_metadata(expr) {
            known_fns.insert(b.0.clone());
        }
    }

    let mut address_taken = HashSet::new();
    for expr in exprs {
        collect_address_taken(expr, &known_fns, &mut address_taken);
    }

    let mut result = HashMap::new();
    for expr in exprs {
        let Expr::Define(b) = unwrap_metadata(expr) else {
            continue;
        };
        let (name, params, body, exported, _) = b.as_ref();
        if *exported
            || name == "main"
            || address_taken.contains(name)
            || params.iter().any(|p| p.expand)
        {
            continue;
        }
        let mut moved = vec![false; params.len()];
        mark_moved_params(body, params.len(), 0, &mut moved);
        let readonly: Vec<bool> = params
            .iter()
            .enumerate()
            .map(|(i, p)| p.ty.callee_drops() && !moved[i] && !matches!(p.ty, ParamType::Fn))
            .collect();
        if readonly.iter().any(|&b| b) {
            result.insert(name.clone(), readonly.clone());
            if let Some(final_name) = fn_final_names.get(name) {
                result.insert(final_name.clone(), readonly);
            }
        }
    }
    result
}
