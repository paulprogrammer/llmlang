pub mod concurrency;
pub mod db_helpers;
pub mod readonly;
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
use crate::compiler::ast::{Expr, ParamType};

impl Expr {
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
            Expr::Move(expr) | Expr::Borrow(expr) | Expr::MutBorrow(expr) | Expr::Len(expr) | Expr::Str(expr) | Expr::Read(expr) | Expr::Env(expr) | Expr::Pack(expr) | Expr::PackRows(expr) | Expr::MoneyStr(expr) | Expr::Panic(expr) | Expr::ChanRecv(expr) | Expr::ChanClose(expr) => {
                expr.collect_calls(calls);
            }
            Expr::ChanNew(ty, cap) => {
                if let Some(shape) = ty.referenced_shape() {
                    calls.push(shape.to_string());
                }
                cap.collect_calls(calls);
            }
            Expr::ChanSend(ch, val) | Expr::ChanRecvTimeout(ch, val) => {
                ch.collect_calls(calls);
                val.collect_calls(calls);
            }
            Expr::ChanSendTimeout(ch, val, ms) => {
                ch.collect_calls(calls);
                val.collect_calls(calls);
                ms.collect_calls(calls);
            }
            Expr::Par(limit, branches, join_body) => {
                limit.collect_calls(calls);
                for (_, expr) in branches {
                    expr.collect_calls(calls);
                }
                join_body.collect_calls(calls);
            }
            Expr::Fan {
                limit,
                count,
                task_body,
                init,
                reduce_body,
                ..
            } => {
                limit.collect_calls(calls);
                count.collect_calls(calls);
                task_body.collect_calls(calls);
                init.collect_calls(calls);
                reduce_body.collect_calls(calls);
            }
            Expr::ParMap(limit, inst, _, func) => {
                limit.collect_calls(calls);
                inst.collect_calls(calls);
                func.collect_calls(calls);
            }
            Expr::PackRow(e, i) => {
                e.collect_calls(calls);
                i.collect_calls(calls);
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
            Expr::Return(e) => e.collect_calls(calls),
            Expr::Match(s, arms, d) => {
                s.collect_calls(calls);
                for (p, b) in arms {
                    p.collect_calls(calls);
                    b.collect_calls(calls);
                }
                d.collect_calls(calls);
            }
            Expr::Get(inst, _, idx) => {
                inst.collect_calls(calls);
                idx.collect_calls(calls);
            }
            Expr::Set(inst, _, idx, val) => {
                inst.collect_calls(calls);
                idx.collect_calls(calls);
                val.collect_calls(calls);
            }
            Expr::Append(inst) => inst.collect_calls(calls),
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
            Expr::Define(_, params, body, _, ret_ty) => {
                for p in params {
                    if let Some(s) = p.ty.referenced_shape() {
                        calls.push(s.to_string());
                    }
                }
                if let Some(s) = ret_ty.referenced_shape() {
                    calls.push(s.to_string());
                }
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
            Expr::Return(e) => {
                s.push_str("R");
                e.collect_fingerprint(s);
            }
            Expr::Match(scrut, arms, d) => {
                s.push_str("match");
                scrut.collect_fingerprint(s);
                for (p, b) in arms {
                    p.collect_fingerprint(s);
                    b.collect_fingerprint(s);
                }
                d.collect_fingerprint(s);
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
            Expr::PackRow(e, i) => { s.push_str("jpo"); e.collect_fingerprint(s); i.collect_fingerprint(s); }
            Expr::PackRows(e) => { s.push_str("jpa"); e.collect_fingerprint(s); }
            Expr::OtelEmit(t, a1, a2, a3) => { s.push_str("oe"); t.collect_fingerprint(s); a1.collect_fingerprint(s); a2.collect_fingerprint(s); a3.collect_fingerprint(s); }
            Expr::Unpack(e, shape) => { s.push_str("ju"); s.push_str(shape); e.collect_fingerprint(s); }
            Expr::Join(l, r, key, out) => { s.push_str("jn"); s.push_str(key); s.push_str(out); l.collect_fingerprint(s); r.collect_fingerprint(s); }
            Expr::Map(e, _, f) => { s.push_str("map"); e.collect_fingerprint(s); f.collect_fingerprint(s); }
            Expr::Filter(e, f) => { s.push_str("flt"); e.collect_fingerprint(s); f.collect_fingerprint(s); }
            Expr::Shape(_, fields, _, types) => {
                s.push_str("#");
                for i in 0..fields.len() {
                    s.push_str("t");
                    if let Some(t) = types.get(i) {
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
            Expr::Append(inst) => {
                s.push_str("A");
                inst.collect_fingerprint(s);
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
            Expr::Par(limit, branches, join_body) => {
                s.push_str(&format!("par{}", branches.len()));
                limit.collect_fingerprint(s);
                for (_, e) in branches {
                    e.collect_fingerprint(s);
                }
                join_body.collect_fingerprint(s);
            }
            Expr::Fan { limit, count, task_body, init, reduce_body, .. } => {
                s.push_str("fan");
                limit.collect_fingerprint(s);
                count.collect_fingerprint(s);
                task_body.collect_fingerprint(s);
                init.collect_fingerprint(s);
                reduce_body.collect_fingerprint(s);
            }
            Expr::ParMap(limit, inst, _, func) => {
                s.push_str("pmap");
                limit.collect_fingerprint(s);
                inst.collect_fingerprint(s);
                func.collect_fingerprint(s);
            }
            Expr::ChanNew(ty, cap) => {
                s.push_str(&format!("chan:{}", ty.name()));
                cap.collect_fingerprint(s);
            }
            Expr::ChanSend(ch, val) => { s.push_str("csend"); ch.collect_fingerprint(s); val.collect_fingerprint(s); }
            Expr::ChanSendTimeout(ch, val, ms) => { s.push_str("csend_to"); ch.collect_fingerprint(s); val.collect_fingerprint(s); ms.collect_fingerprint(s); }
            Expr::ChanRecv(ch) => { s.push_str("crecv"); ch.collect_fingerprint(s); }
            Expr::ChanRecvTimeout(ch, ms) => { s.push_str("crecv_to"); ch.collect_fingerprint(s); ms.collect_fingerprint(s); }
            Expr::ChanClose(ch) => { s.push_str("cclose"); ch.collect_fingerprint(s); }
            _ => s.push_str("?"),
        }
    }
}

use std::collections::HashSet;

/// Computes the return type (`ParamType`) of every user and imported function
/// in `exprs`: every user definition declares `: fn:type`, and imports carry
/// their `.llmi` `-> type` declaration.
pub fn function_result_types(
    exprs: &[Expr],
    imported_returns: &HashMap<String, ParamType>,
) -> HashMap<String, ParamType> {
    let mut out = imported_returns.clone();
    for e in exprs {
        let actual = match e {
            Expr::Metadata(_, _, t) => &**t,
            _ => e,
        };
        if let Expr::Define(name, _, _, _, ret_ty) = actual {
            out.insert(name.clone(), ret_ty.clone());
        }
    }
    out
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

