use super::{merge_types, Binding, FnLowerer, LoweredVal};
use crate::compiler::analysis::VariableState;
use crate::compiler::ast::Expr;
use crate::compiler::error::CompileError;
use crate::compiler::hir::{
    Capture, HirBlock, HirRvalue, HirStmt, HirType, LocalId, Ownership,
};

impl<'a> FnLowerer<'a> {
    pub(super) fn lower_sub_fn(
        &mut self,
        expr: &Expr,
        captures: &[Capture],
        captured_meta: &[(VariableState, Ownership, bool)],
        parallel_depth: usize,
    ) -> Result<(u32, HirBlock, LoweredVal), CompileError> {
        let mut sub = FnLowerer::new(self.env);
        sub.current_line = self.current_line;
        sub.in_sub_fn = true;
        sub.parallel_depth = parallel_depth;
        sub.expand_map = self.expand_map.clone();
        for (cap, (state, own, _null)) in captures.iter().zip(captured_meta.iter()) {
            let id = sub.alloc_local();
            debug_assert_eq!(id, cap.inner);
            sub.bindings.push(Binding {
                id,
                ty: cap.ty.clone(),
                own: *own,
                state: *state,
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
            meta.push((inner_state, inner_own, false));
        }
        (captures, meta)
    }

    pub(super) fn lower_parallel_fork(
        &mut self,
        expr: &Expr,
    ) -> Result<(LocalId, HirType, Ownership, bool), CompileError> {
        let fork_line = self.current_line;
        let (captures, meta) = self.prepare_captures();
        let next_depth = self.parallel_depth + 1;
        let (num_locals, mut block, mut val) = self.lower_sub_fn(expr, &captures, &meta, next_depth)?;
        if val.ty != HirType::Never
            && val.own == Ownership::Borrowed
            && val.ty.is_refcounted()
            && !val.is_null_sentinel
        {
            let dup_id = LocalId(num_locals);
            block.stmts.push(HirStmt::Let {
                id: dup_id,
                ty: val.ty.clone(),
                rvalue: HirRvalue::Dup(val.id),
                line: fork_line,
            });
            block.result = dup_id;
            val.id = dup_id;
            val.own = Ownership::Owned;
            let fork_id = self.emit_let(
                HirType::Int,
                HirRvalue::ParallelFork {
                    captures,
                    num_locals: num_locals + 1,
                    body: block,
                    result_is_f64: val.ty.is_f64(),
                },
            );
            return Ok((fork_id, val.ty, val.own, val.is_null_sentinel));
        }
        let fork_id = self.emit_let(
            HirType::Int,
            HirRvalue::ParallelFork {
                captures,
                num_locals,
                body: block,
                result_is_f64: val.ty.is_f64(),
            },
        );
        Ok((fork_id, val.ty, val.own, val.is_null_sentinel))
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
