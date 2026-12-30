//! Static structured-concurrency checks:
//! 1. Call-graph fork-cycle detection (`E031`) unless explicitly opted in with
//!    `M "max_fork_depth" N`.
//! 2. Interprocedural shape-parameter mutation inference (`E032`) to prevent
//!    concurrent tasks from mutating captured outer Shape instances via `S`.

use crate::compiler::ast::Expr;
use crate::compiler::error::CompileError;
use std::collections::{HashMap, HashSet, VecDeque};

fn unwrap_meta(expr: &Expr) -> &Expr {
    let mut cur = expr;
    while let Expr::Metadata(_, _, target) = cur {
        cur = target;
    }
    cur
}

#[derive(Clone)]
struct Edge {
    target: String,
    is_fork: bool,
}

fn collect_call_edges(expr: &Expr, in_fork: bool, out: &mut Vec<Edge>) {
    match expr {
        Expr::Identifier(name) => {
            out.push(Edge {
                target: name.clone(),
                is_fork: in_fork,
            });
        }
        Expr::Apply(func_expr, args) => {
            collect_call_edges(func_expr, in_fork, out);
            for arg in args {
                collect_call_edges(arg, in_fork, out);
            }
        }
        Expr::Par(limit, branches, join_body) => {
            collect_call_edges(limit, in_fork, out);
            for (_, b_expr) in branches {
                collect_call_edges(b_expr, true, out);
            }
            collect_call_edges(join_body, in_fork, out);
        }
        Expr::Fan(b) => {
            collect_call_edges(&b.limit, in_fork, out);
            collect_call_edges(&b.count, in_fork, out);
            collect_call_edges(&b.task_body, true, out);
            collect_call_edges(&b.init, in_fork, out);
            collect_call_edges(&b.reduce_body, in_fork, out);
        }
        Expr::ParMap(limit, inst, _, func) => {
            collect_call_edges(limit, in_fork, out);
            collect_call_edges(inst, in_fork, out);
            collect_call_edges(func, true, out);
        }
        Expr::Move(e)
        | Expr::Borrow(e)
        | Expr::MutBorrow(e)
        | Expr::Len(e)
        | Expr::Str(e)
        | Expr::Read(e)
        | Expr::Env(e)
        | Expr::Pack(e)
        | Expr::PackRows(e)
        | Expr::Unpack(e, _)
        | Expr::MoneyStr(e)
        | Expr::Panic(e)
        | Expr::Return(e)
        | Expr::New(_, e)
        | Expr::Append(e)
        | Expr::ChanNew(_, e)
        | Expr::ChanRecv(e)
        | Expr::ChanClose(e) => collect_call_edges(e, in_fork, out),
        Expr::BinaryOp(_, l, r)
        | Expr::Cat(l, r)
        | Expr::Loc(l, r)
        | Expr::Reg(l, r)
        | Expr::Write(l, r)
        | Expr::Seq(l, r)
        | Expr::MoneyOp(_, l, r)
        | Expr::TimeOp(_, l, r)
        | Expr::TimeGet(l, r)
        | Expr::Get(l, _, r)
        | Expr::PackRow(l, r)
        | Expr::Trap(l, r)
        | Expr::HttpServer(l, r)
        | Expr::HttpHeader(l, r)
        | Expr::FileOpen(l, r)
        | Expr::Map(l, _, r)
        | Expr::Filter(l, r)
        | Expr::ChanSend(l, r)
        | Expr::ChanRecvTimeout(l, r) => {
            collect_call_edges(l, in_fork, out);
            collect_call_edges(r, in_fork, out);
        }
        Expr::Sub(a, b, c)
        | Expr::Split(a, b, c)
        | Expr::If(a, b, c)
        | Expr::Set(a, _, b, c)
        | Expr::HttpClient(a, b, c)
        | Expr::Metadata(a, b, c)
        | Expr::ChanSendTimeout(a, b, c) => {
            collect_call_edges(a, in_fork, out);
            collect_call_edges(b, in_fork, out);
            collect_call_edges(c, in_fork, out);
        }
        Expr::OtelEmit(a, b, c, d) => {
            collect_call_edges(a, in_fork, out);
            collect_call_edges(b, in_fork, out);
            collect_call_edges(c, in_fork, out);
            collect_call_edges(d, in_fork, out);
        }
        Expr::TimeSet(y, m, d, h, mn, s) => {
            collect_call_edges(y, in_fork, out);
            collect_call_edges(m, in_fork, out);
            collect_call_edges(d, in_fork, out);
            collect_call_edges(h, in_fork, out);
            collect_call_edges(mn, in_fork, out);
            collect_call_edges(s, in_fork, out);
        }
        Expr::Let(_, val, body) => {
            collect_call_edges(val, in_fork, out);
            collect_call_edges(body, in_fork, out);
        }
        Expr::Join(b) => {
            collect_call_edges(&b.0, in_fork, out);
            collect_call_edges(&b.1, in_fork, out);
        }
        Expr::Match(scrut, arms, def) => {
            collect_call_edges(scrut, in_fork, out);
            for (p, b) in arms {
                collect_call_edges(p, in_fork, out);
                collect_call_edges(b, in_fork, out);
            }
            collect_call_edges(def, in_fork, out);
        }
        Expr::Define(b) => collect_call_edges(&b.2, in_fork, out),
        Expr::Integer(_)
        | Expr::Float(_)
        | Expr::DeBruijn(_)
        | Expr::Expand(_)
        | Expr::String(_)
        | Expr::TimeNow
        | Expr::TimeNano
        | Expr::TimeZone
        | Expr::Import(..)
        | Expr::Shape(..) => {}
    }
}

/// Rejects unbounded recursive or mutually recursive call cycles that cross a
/// concurrent fork (`par`, `fan`, `pmap`), unless the cycling function carries
/// an explicit `M "max_fork_depth" N` annotation (`E031`).
pub fn check_fork_cycles(
    exprs: &[Expr],
    filename: &str,
    fn_lines: &HashMap<String, usize>,
) -> Result<(), CompileError> {
    let mut adj: HashMap<String, Vec<Edge>> = HashMap::new();
    let mut max_fork_depths: HashMap<String, usize> = HashMap::new();
    let mut defined: HashSet<String> = HashSet::new();

    for expr in exprs {
        let depth_opt = expr.max_fork_depth();
        if let Expr::Define(b) = unwrap_meta(expr) {
            let (name, _params, body, _, _) = b.as_ref();
            defined.insert(name.clone());
            if let Some(d) = depth_opt {
                max_fork_depths.insert(name.clone(), d);
            }
            let mut edges = Vec::new();
            collect_call_edges(body, false, &mut edges);
            adj.insert(name.clone(), edges);
        }
    }

    // Re-filter against final defined set to ignore local/stdlib names that aren't defined fns.
    for edges in adj.values_mut() {
        edges.retain(|e| defined.contains(&e.target));
    }

    let mut sorted_names: Vec<&String> = defined.iter().collect();
    sorted_names.sort();

    for u in sorted_names {
        if max_fork_depths.contains_key(u) {
            continue;
        }
        let Some(edges) = adj.get(u) else {
            continue;
        };
        for edge in edges {
            if !edge.is_fork {
                continue;
            }
            // BFS from edge.target over all call edges to see if `u` is reachable.
            let mut parent: HashMap<String, String> = HashMap::new();
            let mut queue = VecDeque::new();
            if edge.target == *u {
                let line = fn_lines.get(u).copied().unwrap_or(1);
                return Err(CompileError::with_message(
                    "E031",
                    format!(
                        "unbounded recursive fork cycle '{} -> {}' inside par/fan/pmap; extract sequential loop or annotate '{}' with M \"max_fork_depth\" N",
                        u, u, u
                    ),
                    filename,
                    line,
                ));
            }
            parent.insert(edge.target.clone(), u.clone());
            queue.push_back(edge.target.clone());
            while let Some(cur) = queue.pop_front() {
                let Some(nexts) = adj.get(&cur) else {
                    continue;
                };
                for ne in nexts {
                    if ne.target == *u {
                        let mut cycle = vec![u.clone()];
                        let mut walk = cur.clone();
                        let mut rev_tail = Vec::new();
                        while walk != *u {
                            rev_tail.push(walk.clone());
                            walk = parent[&walk].clone();
                        }
                        rev_tail.reverse();
                        cycle.extend(rev_tail);
                        cycle.push(u.clone());
                        let line = fn_lines.get(u).copied().unwrap_or(1);
                        return Err(CompileError::with_message(
                            "E031",
                            format!(
                                "unbounded loop/recursive fork cycle ({}) crossing par/fan/pmap; move loop outside concurrent scope or annotate '{}' with M \"max_fork_depth\" N",
                                cycle.join(" -> "),
                                u
                            ),
                            filename,
                            line,
                        ));
                    }
                    if !parent.contains_key(&ne.target) {
                        parent.insert(ne.target.clone(), cur.clone());
                        queue.push_back(ne.target.clone());
                    }
                }
            }
        }
    }
    Ok(())
}

/// Computes which parameter indices of each module function mutate a Shape
/// instance via `S` (either directly or transitively through another call).
/// Used to enforce `E032` (no mutating captured Shapes in concurrent tasks).
pub fn compute_mutated_shape_params(exprs: &[Expr]) -> HashMap<String, Vec<bool>> {
    struct FnBody<'a> {
        name: String,
        num_params: usize,
        body: &'a Expr,
    }

    let mut fns = Vec::new();
    let mut mutated: HashMap<String, Vec<bool>> = HashMap::new();

    for expr in exprs {
        if let Expr::Define(b) = unwrap_meta(expr) {
            let (name, params, body, _, _) = b.as_ref();
            if params.iter().any(|p| p.expand) {
                continue;
            }
            mutated.insert(name.clone(), vec![false; params.len()]);
            fns.push(FnBody {
                name: name.clone(),
                num_params: params.len(),
                body,
            });
        }
    }

    // Track per-local origins: parameter indices a value may alias.
    fn expr_param_origins(expr: &Expr, env: &mut Vec<Vec<usize>>) -> Vec<usize> {
        let mut out = Vec::new();
        let mut push_unique = |v: Vec<usize>| {
            for idx in v {
                if !out.contains(&idx) {
                    out.push(idx);
                }
            }
        };
        match expr {
            Expr::DeBruijn(idx) => {
                if let Some(pos) = env.len().checked_sub(1 + *idx) {
                    return env[pos].clone();
                }
            }
            Expr::Borrow(e) | Expr::Move(e) | Expr::MutBorrow(e) | Expr::Metadata(_, _, e) => {
                return expr_param_origins(e, env);
            }
            Expr::Seq(_, r) | Expr::Return(r) => return expr_param_origins(r, env),
            Expr::If(_, t, f) => {
                push_unique(expr_param_origins(t, env));
                push_unique(expr_param_origins(f, env));
            }
            Expr::Match(_, arms, def) => {
                for (_, b) in arms {
                    push_unique(expr_param_origins(b, env));
                }
                push_unique(expr_param_origins(def, env));
            }
            Expr::Trap(t, f) => {
                push_unique(expr_param_origins(t, env));
                push_unique(expr_param_origins(f, env));
            }
            Expr::Let(_, val, body) => {
                let val_orig = expr_param_origins(val, env);
                env.push(val_orig);
                out = expr_param_origins(body, env);
                env.pop();
            }
            _ => {}
        }
        out
    }

    fn walk_mutations(
        expr: &Expr,
        env: &mut Vec<Vec<usize>>,
        cur_muts: &HashMap<String, Vec<bool>>,
        fn_flags: &mut [bool],
    ) -> bool {
        let mut changed = false;
        match expr {
            Expr::Set(inst, _, idx, val) => {
                for p_idx in expr_param_origins(inst, env) {
                    if !fn_flags[p_idx] {
                        fn_flags[p_idx] = true;
                        changed = true;
                    }
                }
                changed |= walk_mutations(inst, env, cur_muts, fn_flags);
                changed |= walk_mutations(idx, env, cur_muts, fn_flags);
                changed |= walk_mutations(val, env, cur_muts, fn_flags);
            }
            Expr::Append(inst) => {
                for p_idx in expr_param_origins(inst, env) {
                    if !fn_flags[p_idx] {
                        fn_flags[p_idx] = true;
                        changed = true;
                    }
                }
                changed |= walk_mutations(inst, env, cur_muts, fn_flags);
            }
            Expr::Apply(f, args) => {
                changed |= walk_mutations(f, env, cur_muts, fn_flags);
                if let Expr::Identifier(callee) = &**f {
                    if let Some(callee_flags) = cur_muts.get(callee) {
                        for (i, arg) in args.iter().enumerate() {
                            if callee_flags.get(i).copied().unwrap_or(false) {
                                for p_idx in expr_param_origins(arg, env) {
                                    if !fn_flags[p_idx] {
                                        fn_flags[p_idx] = true;
                                        changed = true;
                                    }
                                }
                            }
                        }
                    }
                }
                for arg in args {
                    changed |= walk_mutations(arg, env, cur_muts, fn_flags);
                }
            }
            Expr::Let(_, val, body) => {
                changed |= walk_mutations(val, env, cur_muts, fn_flags);
                let origin = expr_param_origins(val, env);
                env.push(origin);
                changed |= walk_mutations(body, env, cur_muts, fn_flags);
                env.pop();
            }
            Expr::Par(limit, branches, join_body) => {
                changed |= walk_mutations(limit, env, cur_muts, fn_flags);
                for (_, b) in branches {
                    changed |= walk_mutations(b, env, cur_muts, fn_flags);
                }
                for _ in 0..branches.len() {
                    env.push(Vec::new());
                }
                changed |= walk_mutations(join_body, env, cur_muts, fn_flags);
                for _ in 0..branches.len() {
                    env.pop();
                }
            }
            Expr::Fan(b) => {
                changed |= walk_mutations(&b.limit, env, cur_muts, fn_flags);
                changed |= walk_mutations(&b.count, env, cur_muts, fn_flags);
                env.push(Vec::new());
                changed |= walk_mutations(&b.task_body, env, cur_muts, fn_flags);
                env.pop();
                changed |= walk_mutations(&b.init, env, cur_muts, fn_flags);
                env.push(Vec::new());
                env.push(Vec::new());
                env.push(Vec::new());
                changed |= walk_mutations(&b.reduce_body, env, cur_muts, fn_flags);
                env.pop();
                env.pop();
                env.pop();
            }
            Expr::ParMap(limit, inst, _, func) => {
                changed |= walk_mutations(limit, env, cur_muts, fn_flags);
                changed |= walk_mutations(inst, env, cur_muts, fn_flags);
                changed |= walk_mutations(func, env, cur_muts, fn_flags);
            }
            Expr::Join(b) => {
                changed |= walk_mutations(&b.0, env, cur_muts, fn_flags);
                changed |= walk_mutations(&b.1, env, cur_muts, fn_flags);
            }
            Expr::Match(s, arms, def) => {
                changed |= walk_mutations(s, env, cur_muts, fn_flags);
                for (p, b) in arms {
                    changed |= walk_mutations(p, env, cur_muts, fn_flags);
                    changed |= walk_mutations(b, env, cur_muts, fn_flags);
                }
                changed |= walk_mutations(def, env, cur_muts, fn_flags);
            }
            Expr::If(c, t, f) => {
                changed |= walk_mutations(c, env, cur_muts, fn_flags);
                changed |= walk_mutations(t, env, cur_muts, fn_flags);
                changed |= walk_mutations(f, env, cur_muts, fn_flags);
            }
            Expr::Move(e)
            | Expr::Borrow(e)
            | Expr::MutBorrow(e)
            | Expr::Len(e)
            | Expr::Str(e)
            | Expr::Read(e)
            | Expr::Env(e)
            | Expr::Pack(e)
            | Expr::PackRows(e)
            | Expr::Unpack(e, _)
            | Expr::MoneyStr(e)
            | Expr::Panic(e)
            | Expr::Return(e)
            | Expr::New(_, e)
            | Expr::ChanNew(_, e)
            | Expr::ChanRecv(e)
            | Expr::ChanClose(e) => {
                changed |= walk_mutations(e, env, cur_muts, fn_flags);
            }
            Expr::BinaryOp(_, l, r)
            | Expr::Cat(l, r)
            | Expr::Loc(l, r)
            | Expr::Reg(l, r)
            | Expr::Write(l, r)
            | Expr::Seq(l, r)
            | Expr::MoneyOp(_, l, r)
            | Expr::TimeOp(_, l, r)
            | Expr::TimeGet(l, r)
            | Expr::Get(l, _, r)
            | Expr::PackRow(l, r)
            | Expr::Trap(l, r)
            | Expr::HttpServer(l, r)
            | Expr::HttpHeader(l, r)
            | Expr::FileOpen(l, r)
            | Expr::Map(l, _, r)
            | Expr::Filter(l, r)
            | Expr::ChanSend(l, r)
            | Expr::ChanRecvTimeout(l, r) => {
                changed |= walk_mutations(l, env, cur_muts, fn_flags);
                changed |= walk_mutations(r, env, cur_muts, fn_flags);
            }
            Expr::Sub(a, b, c)
            | Expr::Split(a, b, c)
            | Expr::HttpClient(a, b, c)
            | Expr::Metadata(a, b, c)
            | Expr::ChanSendTimeout(a, b, c) => {
                changed |= walk_mutations(a, env, cur_muts, fn_flags);
                changed |= walk_mutations(b, env, cur_muts, fn_flags);
                changed |= walk_mutations(c, env, cur_muts, fn_flags);
            }
            Expr::OtelEmit(a, b, c, d) => {
                changed |= walk_mutations(a, env, cur_muts, fn_flags);
                changed |= walk_mutations(b, env, cur_muts, fn_flags);
                changed |= walk_mutations(c, env, cur_muts, fn_flags);
                changed |= walk_mutations(d, env, cur_muts, fn_flags);
            }
            Expr::TimeSet(y, m, d, h, mn, s) => {
                changed |= walk_mutations(y, env, cur_muts, fn_flags);
                changed |= walk_mutations(m, env, cur_muts, fn_flags);
                changed |= walk_mutations(d, env, cur_muts, fn_flags);
                changed |= walk_mutations(h, env, cur_muts, fn_flags);
                changed |= walk_mutations(mn, env, cur_muts, fn_flags);
                changed |= walk_mutations(s, env, cur_muts, fn_flags);
            }
            _ => {}
        }
        changed
    }

    loop {
        let mut any_changed = false;
        let snapshot = mutated.clone();
        for f in &fns {
            let mut flags = mutated[&f.name].clone();
            let mut env: Vec<Vec<usize>> = (0..f.num_params).map(|i| vec![i]).collect();
            if walk_mutations(f.body, &mut env, &snapshot, &mut flags) {
                mutated.insert(f.name.clone(), flags);
                any_changed = true;
            }
        }
        if !any_changed {
            break;
        }
    }

    mutated
}
