use super::{merge_types, Binding, FnLowerer, LoweredVal};
use crate::compiler::analysis::VariableState;
use crate::compiler::ast::{Expr, FieldType, ParamType};
use crate::compiler::error::CompileError;
use crate::compiler::hir::{
    field_type_to_soa_col, Capture, HirBlock, HirFanScope, HirParMap, HirParScope, HirParTask,
    HirRvalue, HirStmt, HirType, LocalId, Ownership,
};

impl<'a> FnLowerer<'a> {
    pub(super) fn lower_sub_fn(
        &mut self,
        expr: &Expr,
        captures: &[Capture],
        captured_meta: &[(VariableState, Ownership, bool)],
        in_concurrent_task: bool,
        line_override: Option<usize>,
    ) -> Result<(u32, HirBlock, LoweredVal), CompileError> {
        let mut sub = FnLowerer::new(self.env);
        sub.current_line = line_override.unwrap_or(self.current_line);
        sub.in_sub_fn = true;
        sub.in_concurrent_task = in_concurrent_task;
        sub.max_fork_depth = self.max_fork_depth;
        sub.expand_map = self.expand_map.clone();
        for (cap, (state, own, is_captured)) in captures.iter().zip(captured_meta.iter()) {
            let id = sub.alloc_local();
            debug_assert_eq!(id, cap.inner);
            sub.bindings.push(Binding {
                id,
                name: None,
                ty: cap.ty.clone(),
                own: *own,
                state: *state,
                is_captured: *is_captured,
            });
        }
        let val = sub.lower_expr(expr)?;
        Ok((
            sub.next_local,
            HirBlock {
                stmts: sub.stmts,
                result: val.id,
                result_ty: val.ty.clone(),
            },
            val,
        ))
    }

    pub(super) fn prepare_captures(&self) -> (Vec<Capture>, Vec<(VariableState, Ownership, bool)>) {
        let mut captures = Vec::with_capacity(self.bindings.len());
        let mut meta = Vec::with_capacity(self.bindings.len());
        for (i, b) in self.bindings.iter().enumerate() {
            let live = b.state == VariableState::Available || b.state == VariableState::Borrowed;
            captures.push(Capture {
                outer: b.id,
                inner: LocalId(i as u32),
                ty: b.ty.clone(),
                live,
            });
            let inner_state = if live {
                VariableState::Borrowed
            } else {
                VariableState::Moved
            };
            let inner_own = if b.own == Ownership::Owned {
                Ownership::Borrowed
            } else {
                b.own
            };
            meta.push((inner_state, inner_own, live));
        }
        (captures, meta)
    }

    fn lower_limit_expr(&mut self, limit_expr: &Expr, what: &str) -> Result<LoweredVal, CompileError> {
        if let Expr::Integer(n) = limit_expr {
            if !(1..=1024).contains(n) {
                return Err(self.err_msg(
                    "E031",
                    format!("{} worker bound must be in 1..=1024, got {}", what, n),
                ));
            }
        }
        let limit = self.lower_expr(limit_expr)?;
        if limit.ty != HirType::Never && (limit.ty.is_f64() || !HirType::Int.accepts(&limit.ty)) {
            return Err(self.err_msg(
                "E024",
                format!("{} worker bound expects int, got {}", what, limit.ty.name()),
            ));
        }
        Ok(limit)
    }

    pub(super) fn lower_par(
        &mut self,
        limit_expr: &Expr,
        branches: &[(String, Expr)],
        join_body: &Expr,
    ) -> Result<LoweredVal, CompileError> {
        if !(1..=64).contains(&branches.len()) {
            return Err(self.err_msg(
                "E031",
                format!("par branch count must be in 1..=64, got {}", branches.len()),
            ));
        }
        let limit = self.lower_limit_expr(limit_expr, "par")?;
        if limit.ty == HirType::Never {
            return Ok(limit);
        }

        let (captures, meta) = self.prepare_captures();
        let mut tasks = Vec::with_capacity(branches.len());
        let mut branch_vals = Vec::with_capacity(branches.len());

        for (_, b_expr) in branches {
            let b_line = self
                .env
                .expr_lines
                .get(&(b_expr as *const Expr as usize))
                .copied()
                .unwrap_or(self.current_line);
            let (mut num_locals, mut block, mut val) =
                self.lower_sub_fn(b_expr, &captures, &meta, true, Some(b_line))?;
            if val.ty != HirType::Never
                && val.own == Ownership::Borrowed
                && val.ty.is_refcounted()
                && !val.is_null_sentinel
            {
                let dup_id = LocalId(num_locals);
                num_locals += 1;
                block.stmts.push(HirStmt::Let {
                    id: dup_id,
                    ty: val.ty.clone(),
                    rvalue: HirRvalue::Dup(val.id),
                    line: b_line,
                });
                block.result = dup_id;
                val.id = dup_id;
                val.own = Ownership::Owned;
            }
            let result_is_f64 = val.ty.is_f64();
            let result_is_ref = val.ty != HirType::Never && val.ty.is_refcounted();
            tasks.push(HirParTask {
                num_locals,
                body: block,
                result_ty: val.ty.clone(),
                result_is_f64,
                result_is_ref,
            });
            branch_vals.push(val);
        }

        let result_locals: Vec<LocalId> = (0..branches.len()).map(|_| self.alloc_local()).collect();
        let unwind_drops = self.live_owned.clone();
        self.emit_let(
            HirType::Int,
            HirRvalue::ParScope(Box::new(HirParScope {
                limit: limit.id,
                max_fork_depth: self.max_fork_depth,
                captures,
                tasks: tasks.clone(),
                result_locals: result_locals.clone(),
                unwind_drops,
            })),
        );

        for (i, val) in branch_vals.iter().enumerate() {
            let own = if val.ty != HirType::Never && val.ty.is_refcounted() {
                if val.is_null_sentinel || val.own == Ownership::Static {
                    val.own
                } else {
                    Ownership::Owned
                }
            } else {
                val.own
            };
            if own == Ownership::Owned && val.ty.is_refcounted() {
                self.push_live_owned(result_locals[i]);
            }
            self.bindings.push(Binding {
                id: result_locals[i],
                name: None,
                ty: val.ty.clone(),
                own,
                state: VariableState::Available,
                is_captured: false,
            });
        }

        let mut body = self.lower_expr(join_body)?;
        let mut popped = Vec::with_capacity(branches.len());
        for _ in 0..branches.len() {
            popped.push(self.bindings.pop().unwrap());
        }
        if body.ty != HirType::Never
            && body.own == Ownership::Borrowed
            && body.ty.is_refcounted()
            && popped.iter().any(|b| {
                b.own == Ownership::Owned
                    && b.state == VariableState::Available
                    && b.ty.is_refcounted()
            })
        {
            body = self.coerce_to_owned(body);
        }
        for b in popped {
            if b.own == Ownership::Owned
                && b.state == VariableState::Available
                && b.ty.is_refcounted()
            {
                self.remove_live_owned(b.id);
                if body.ty != HirType::Never {
                    self.emit_drop(b.id);
                }
            }
        }
        Ok(body)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn lower_fan(
        &mut self,
        limit_expr: &Expr,
        count_expr: &Expr,
        task_body: &Expr,
        init_expr: &Expr,
        reduce_body: &Expr,
    ) -> Result<LoweredVal, CompileError> {
        let limit = self.lower_limit_expr(limit_expr, "fan")?;
        if limit.ty == HirType::Never {
            return Ok(limit);
        }
        if let Expr::Integer(n) = count_expr {
            if *n < 0 {
                return Err(self.err_msg(
                    "E031",
                    format!("fan task count must be non-negative, got {}", n),
                ));
            }
        }
        let count = self.lower_expr(count_expr)?;
        if count.ty != HirType::Never && (count.ty.is_f64() || !HirType::Int.accepts(&count.ty)) {
            return Err(self.err_msg(
                "E024",
                format!("fan task count expects int, got {}", count.ty.name()),
            ));
        }
        if count.ty == HirType::Never {
            return Ok(count);
        }

        let mut init = self.lower_expr(init_expr)?;
        if init.ty == HirType::Never {
            return Ok(init);
        }

        let (captures, meta) = self.prepare_captures();

        // Lower concurrent task body: outer captures + idx: int
        let task_line = self
            .env
            .expr_lines
            .get(&(task_body as *const Expr as usize))
            .copied()
            .unwrap_or(self.current_line);
        let mut tsub = FnLowerer::new(self.env);
        tsub.current_line = task_line;
        tsub.in_sub_fn = true;
        tsub.in_concurrent_task = true;
        tsub.max_fork_depth = self.max_fork_depth;
        tsub.expand_map = self.expand_map.clone();
        for (cap, (state, own, is_captured)) in captures.iter().zip(meta.iter()) {
            let id = tsub.alloc_local();
            debug_assert_eq!(id, cap.inner);
            tsub.bindings.push(Binding {
                id,
                name: None,
                ty: cap.ty.clone(),
                own: *own,
                state: *state,
                is_captured: *is_captured,
            });
        }
        let t_idx_id = tsub.alloc_local();
        tsub.bindings.push(Binding {
            id: t_idx_id,
            name: None,
            ty: HirType::Int,
            own: Ownership::Scalar,
            state: VariableState::Available,
            is_captured: false,
        });
        let mut task_val = tsub.lower_expr(task_body)?;
        if task_val.ty != HirType::Never
            && task_val.own == Ownership::Borrowed
            && task_val.ty.is_refcounted()
            && !task_val.is_null_sentinel
        {
            let dup_id = tsub.alloc_local();
            tsub.stmts.push(HirStmt::Let {
                id: dup_id,
                ty: task_val.ty.clone(),
                rvalue: HirRvalue::Dup(task_val.id),
                line: task_line,
            });
            task_val.id = dup_id;
            task_val.own = Ownership::Owned;
        }
        let task_num_locals = tsub.next_local;
        let task_block = HirBlock {
            stmts: tsub.stmts,
            result: task_val.id,
            result_ty: task_val.ty.clone(),
        };

        // Lower deterministic sequential reducer: outer captures + idx:int + acc + val
        let reduce_line = self
            .env
            .expr_lines
            .get(&(reduce_body as *const Expr as usize))
            .copied()
            .unwrap_or(self.current_line);
        let mut rsub = FnLowerer::new(self.env);
        rsub.current_line = reduce_line;
        rsub.in_sub_fn = true;
        rsub.in_concurrent_task = false;
        rsub.max_fork_depth = self.max_fork_depth;
        rsub.expand_map = self.expand_map.clone();
        for (cap, (state, own, is_captured)) in captures.iter().zip(meta.iter()) {
            let id = rsub.alloc_local();
            debug_assert_eq!(id, cap.inner);
            rsub.bindings.push(Binding {
                id,
                name: None,
                ty: cap.ty.clone(),
                own: *own,
                state: *state,
                is_captured: *is_captured,
            });
        }
        let r_idx_id = rsub.alloc_local();
        rsub.bindings.push(Binding {
            id: r_idx_id,
            name: None,
            ty: HirType::Int,
            own: Ownership::Scalar,
            state: VariableState::Available,
            is_captured: false,
        });

        let acc_is_ref = init.ty.is_refcounted();
        let acc_id = rsub.alloc_local();
        let acc_own = if acc_is_ref { Ownership::Owned } else { Ownership::Scalar };
        if acc_is_ref {
            rsub.push_live_owned(acc_id);
        }
        rsub.bindings.push(Binding {
            id: acc_id,
            name: None,
            ty: init.ty.clone(),
            own: acc_own,
            state: VariableState::Available,
            is_captured: false,
        });

        let val_is_ref = task_val.ty != HirType::Never && task_val.ty.is_refcounted();
        let val_id = rsub.alloc_local();
        let val_own = if val_is_ref { Ownership::Owned } else { Ownership::Scalar };
        if val_is_ref {
            rsub.push_live_owned(val_id);
        }
        rsub.bindings.push(Binding {
            id: val_id,
            name: None,
            ty: task_val.ty.clone(),
            own: val_own,
            state: VariableState::Available,
            is_captured: false,
        });

        let mut red_val = rsub.lower_expr(reduce_body)?;
        if red_val.ty != HirType::Never
            && !(red_val.is_null_sentinel && init.ty.is_pointer_like())
            && !init.ty.accepts(&red_val.ty)
            && !(init.ty.is_f64() && matches!(red_val.ty, HirType::Int | HirType::Money | HirType::Bool))
        {
            return Err(self.err_msg(
                "E024",
                format!(
                    "fan reducer must return {}, got {}",
                    init.ty.name(),
                    red_val.ty.name()
                ),
            ));
        }

        if red_val.ty != HirType::Never {
            if init.ty.is_f64() && !red_val.ty.is_f64() {
                let conv = rsub.alloc_local();
                rsub.stmts.push(HirStmt::Let {
                    id: conv,
                    ty: HirType::F64,
                    rvalue: HirRvalue::IntToFloat(red_val.id),
                    line: reduce_line,
                });
                red_val.id = conv;
                red_val.ty = HirType::F64;
            }
            if acc_is_ref && !red_val.is_null_sentinel {
                red_val = rsub.coerce_to_owned(red_val);
            }
            if red_val.own == Ownership::Owned {
                rsub.remove_live_owned(red_val.id);
            }
            let val_b = &rsub.bindings[captures.len() + 2];
            if val_is_ref && val_b.state == VariableState::Available {
                rsub.remove_live_owned(val_id);
                rsub.emit_drop(val_id);
            }
            let acc_b = &rsub.bindings[captures.len() + 1];
            if acc_is_ref && acc_b.state == VariableState::Available {
                rsub.remove_live_owned(acc_id);
                rsub.emit_drop(acc_id);
            }
        }
        let reduce_num_locals = rsub.next_local;
        let reduce_block = HirBlock {
            stmts: rsub.stmts,
            result: red_val.id,
            result_ty: red_val.ty.clone(),
        };

        // Transfer ownership of `init` into `llm_scope_run_fan` before snapshotting `unwind_drops`.
        if acc_is_ref && !init.is_null_sentinel && init.own != Ownership::Static {
            init = self.coerce_to_owned(init);
            self.remove_live_owned(init.id);
        } else if init.own == Ownership::Owned {
            self.remove_live_owned(init.id);
        }

        let unwind_drops = self.live_owned.clone();
        let res_id = self.emit_let(
            init.ty.clone(),
            HirRvalue::FanScope(Box::new(HirFanScope {
                limit: limit.id,
                count: count.id,
                init: init.id,
                max_fork_depth: self.max_fork_depth,
                captures,
                task_num_locals,
                task_body: task_block,
                val_is_f64: task_val.ty.is_f64(),
                val_is_ref,
                reduce_num_locals,
                reduce_body: reduce_block,
                acc_is_f64: init.ty.is_f64(),
                acc_is_ref,
                unwind_drops,
                pure_reduction: None,
            })),
        );

        let res = LoweredVal {
            id: res_id,
            ty: init.ty,
            own: if acc_is_ref {
                Ownership::Owned
            } else {
                Ownership::Scalar
            },
            is_null_sentinel: false,
            is_shared_borrow: false,
        };
        self.push_live_owned_if_needed(&res);
        Ok(res)
    }

    pub(super) fn lower_par_map(
        &mut self,
        limit_expr: &Expr,
        inst_expr: &Expr,
        field_name: &str,
        func_expr: &Expr,
    ) -> Result<LoweredVal, CompileError> {
        let limit = self.lower_limit_expr(limit_expr, "pmap")?;
        if limit.ty == HirType::Never {
            return Ok(limit);
        }
        let inst = self.lower_expr(inst_expr)?;
        let HirType::Shape(ref shape_name) = inst.ty else {
            return Err(self.err_msg(
                "E006",
                format!("pmap requires a shape instance, got {}", inst.ty.name()),
            ));
        };
        let fields = self
            .env
            .shapes
            .get(shape_name)
            .ok_or_else(|| self.err_msg("E006", format!("unknown shape '{}'", shape_name)))?;
        let Some(pos) = fields.iter().position(|f| f == field_name) else {
            return Err(self.err_msg(
                "E007",
                format!("shape '{}' has no field '{}'", shape_name, field_name),
            ));
        };
        let field_idx = pos + 1;
        let field_ty = self
            .env
            .shape_types
            .get(shape_name)
            .and_then(|ts| ts.get(pos))
            .copied()
            .unwrap_or(FieldType::Int);
        let col_types: Vec<u8> = self
            .env
            .shape_types
            .get(shape_name)
            .map(|ts| ts.iter().copied().map(field_type_to_soa_col).collect())
            .unwrap_or_else(|| vec![crate::compiler::hir::SOA_COL_INT; fields.len()]);

        let Expr::Identifier(fn_name) = func_expr else {
            return Err(self.err_msg("E012", "pmap expects a named function identifier"));
        };
        let Some(&arity) = self.env.functions.get(fn_name) else {
            return Err(self.err_msg("E010", format!("unknown function '{}' in pmap", fn_name)));
        };
        if arity != 1 {
            return Err(self.err_msg(
                "E024",
                format!("pmap callback '{}' must take 1 parameter, takes {}", fn_name, arity),
            ));
        }
        let resolved = self.env.resolve_func_name(fn_name);
        let col_param_ty = ParamType::Kind(field_ty);
        if let Some(ptys) = self.env.lookup_param_types(fn_name, &resolved) {
            if let Some(want) = ptys.first() {
                if !want.accepts(&col_param_ty) {
                    return Err(self.err_msg(
                        "E024",
                        format!(
                            "pmap callback '{}' expects {}; column '{}.{}' is {}",
                            fn_name,
                            want.name(),
                            shape_name,
                            field_name,
                            field_ty.name()
                        ),
                    ));
                }
            }
        }
        if let Some(ret_ty) = self.env.lookup_return_type(fn_name, &resolved) {
            if !col_param_ty.accepts(ret_ty) {
                return Err(self.err_msg(
                    "E024",
                    format!(
                        "pmap callback '{}' returns {}; column '{}.{}' requires {}",
                        fn_name,
                        ret_ty.name(),
                        shape_name,
                        field_name,
                        field_ty.name()
                    ),
                ));
            }
        }
        if self.env.templates.contains_key(&resolved) {
            return Err(self.err_msg(
                "E024",
                format!("pmap callback '{}' cannot be an expand template", fn_name),
            ));
        }

        let unwind_drops = self.live_owned.clone();
        let res_id = self.emit_let(
            inst.ty.clone(),
            HirRvalue::ParMap(Box::new(HirParMap {
                limit: limit.id,
                max_fork_depth: self.max_fork_depth,
                inst: inst.id,
                col_types,
                field_idx,
                func_name: resolved,
                unwind_drops,
            })),
        );
        self.consume_or_drop_temp(&inst);
        let res = LoweredVal {
            id: res_id,
            ty: inst.ty.clone(),
            own: Ownership::Owned,
            is_null_sentinel: false,
            is_shared_borrow: false,
        };
        self.push_live_owned_if_needed(&res);
        Ok(res)
    }
}

pub(super) fn unify_sub_fn_blocks(
    try_val: &LoweredVal,
    try_block: &mut HirBlock,
    try_num_locals: &mut u32,
    fb_val: &LoweredVal,
    fb_block: &mut HirBlock,
    fb_num_locals: &mut u32,
    line: usize,
) -> (HirType, Ownership, bool) {
    if try_val.ty == HirType::Never && fb_val.ty == HirType::Never {
        return (HirType::Never, Ownership::Scalar, false);
    }
    if try_val.ty == HirType::Never {
        return (fb_val.ty.clone(), fb_val.own, fb_val.is_null_sentinel);
    }
    if fb_val.ty == HirType::Never {
        return (try_val.ty.clone(), try_val.own, try_val.is_null_sentinel);
    }

    let (res_ty, res_null, try_is_null, fb_is_null) = merge_types(try_val, fb_val);

    if res_ty.is_f64() {
        if !try_val.ty.is_f64() {
            let new_id = LocalId(*try_num_locals);
            *try_num_locals += 1;
            try_block.stmts.push(HirStmt::Let {
                id: new_id,
                ty: HirType::F64,
                rvalue: HirRvalue::IntToFloat(try_block.result),
                line,
            });
            try_block.result = new_id;
            try_block.result_ty = HirType::F64;
        }
        if !fb_val.ty.is_f64() {
            let new_id = LocalId(*fb_num_locals);
            *fb_num_locals += 1;
            fb_block.stmts.push(HirStmt::Let {
                id: new_id,
                ty: HirType::F64,
                rvalue: HirRvalue::IntToFloat(fb_block.result),
                line,
            });
            fb_block.result = new_id;
            fb_block.result_ty = HirType::F64;
        }
    }

    let t_own = if try_is_null {
        Ownership::Static
    } else {
        try_val.own
    };
    let f_own = if fb_is_null {
        Ownership::Static
    } else {
        fb_val.own
    };

    let res_own = if res_ty.is_refcounted() {
        if t_own == Ownership::Owned || f_own == Ownership::Owned {
            if t_own == Ownership::Borrowed {
                let new_id = LocalId(*try_num_locals);
                *try_num_locals += 1;
                try_block.stmts.push(HirStmt::Let {
                    id: new_id,
                    ty: res_ty.clone(),
                    rvalue: HirRvalue::Dup(try_block.result),
                    line,
                });
                try_block.result = new_id;
            }
            if f_own == Ownership::Borrowed {
                let new_id = LocalId(*fb_num_locals);
                *fb_num_locals += 1;
                fb_block.stmts.push(HirStmt::Let {
                    id: new_id,
                    ty: res_ty.clone(),
                    rvalue: HirRvalue::Dup(fb_block.result),
                    line,
                });
                fb_block.result = new_id;
            }
            Ownership::Owned
        } else if t_own == Ownership::Borrowed || f_own == Ownership::Borrowed {
            Ownership::Borrowed
        } else {
            Ownership::Static
        }
    } else {
        Ownership::Scalar
    };

    (res_ty, res_own, res_null)
}
