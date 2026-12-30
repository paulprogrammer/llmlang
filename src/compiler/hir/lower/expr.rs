use super::{
    env::typed_fields_csv,
    parallel::unify_sub_fn_blocks,
    Binding, FnLowerer, LoweredVal, NOT_MONEY, NUMERIC, TEXTUAL,
};
use crate::compiler::analysis::db_helpers::{get_sql, insert_sql, join_plan, valid_table};
use crate::compiler::analysis::{sql_params, VariableState};
use crate::compiler::ast::{Expr, FieldType, ParamType};
use crate::compiler::error::CompileError;
use crate::compiler::hir::{
    field_type_to_soa_col, HirCall, HirIf, HirMatch, HirRvalue, HirSoaFilter, HirSoaMap, HirStmt,
    HirTrap, HirType, LocalId, Ownership, RuntimeOp,
};
use crate::compiler::lexer::Token;

impl<'a> FnLowerer<'a> {
    pub(super) fn shape_fields_csv(&self, inst: &LoweredVal, op_name: &str) -> Result<String, CompileError> {
        let HirType::Shape(ref shape_name) = inst.ty else {
            return Err(self.err_msg("E006", format!("{} requires a value with a declared shape type", op_name)));
        };
        if shape_name.is_empty() {
            return Err(self.err_msg("E006", format!("{} requires a value with a declared shape type", op_name)));
        }
        typed_fields_csv(&self.env.shapes, &self.env.shape_types, shape_name)
            .ok_or_else(|| self.err("E006"))
    }

    /// Lightweight shape peek before lowering `Apply` arguments so DB helper SQL
    /// generation (`insert`, `get`) and SQL parameter rewriting (`query`, `exec`)
    /// can validate `E027`/`E025` and rewrite literal strings while preserving
    /// left-to-right operand evaluation.
    pub(super) fn peek_ast_shape(&self, expr: &Expr) -> Option<String> {
        self.peek_ast_shape_depth(expr, 0)
    }

    fn peek_ast_shape_depth(&self, expr: &Expr, depth: usize) -> Option<String> {
        if depth >= super::MAX_EXPR_DEPTH {
            return None;
        }
        let d = depth + 1;
        match expr {
            Expr::New(name, _) | Expr::Unpack(_, name) => Some(name.clone()),
            Expr::Join(b) => Some(b.3.clone()),
            Expr::Map(e, _, _)
            | Expr::Filter(e, _)
            | Expr::ParMap(_, e, _, _)
            | Expr::Move(e)
            | Expr::Borrow(e)
            | Expr::MutBorrow(e) => self.peek_ast_shape_depth(e, d),
            Expr::Metadata(_, _, t) | Expr::Seq(_, t) | Expr::Return(t) => self.peek_ast_shape_depth(t, d),
            Expr::Match(_, arms, def) => self
                .peek_ast_shape_depth(def, d)
                .or_else(|| arms.iter().find_map(|(_, b)| self.peek_ast_shape_depth(b, d))),
            Expr::Expand(name) => self
                .expand_map
                .get(name)
                .and_then(|&idx| self.bindings.get(idx))
                .and_then(|b| match &b.ty {
                    HirType::Shape(s) if !s.is_empty() => Some(s.clone()),
                    _ => None,
                }),
            Expr::DeBruijn(idx) => self
                .bindings
                .len()
                .checked_sub(1 + *idx)
                .and_then(|i| self.bindings.get(i))
                .and_then(|b| match &b.ty {
                    HirType::Shape(s) if !s.is_empty() => Some(s.clone()),
                    _ => None,
                }),
            Expr::Apply(f, args) => match (&**f, args.get(2)) {
                (Expr::Identifier(name), Some(Expr::String(shape)))
                    if name == "query" || (name == "get" && args.len() == 4) =>
                {
                    Some(shape.clone())
                }
                (Expr::Identifier(name), _) => match self.env.fn_returns.get(name) {
                    Some(ParamType::Shape(s)) => Some(s.clone()),
                    _ => None,
                },
                _ => None,
            },
            _ => None,
        }
    }

    pub(super) fn verify_db_helper(&self, name: &str, args: &[Expr]) -> Result<(), CompileError> {
        let fail = |msg: String| -> Result<(), CompileError> { Err(self.err_msg("E027", msg)) };
        match args.get(1) {
            Some(Expr::String(t)) if valid_table(t) => {}
            Some(Expr::String(t)) => {
                return fail(format!(
                    "db {}: '{}' is not a table name (letters, digits and _, optionally schema.table); use db query/exec for anything else",
                    name, t
                ))
            }
            _ => {
                return fail(format!(
                    "db {} takes the table as a string literal; for a computed table use db query/exec",
                    name
                ))
            }
        }
        let (value, what) = if name == "insert" {
            (args.get(2), "rows")
        } else {
            (args.get(3), "key")
        };
        let shape = value.and_then(|v| self.peek_ast_shape(v));
        match shape.as_ref().and_then(|s| self.env.shapes.get(s)) {
            Some(fields) if !fields.is_empty() => {}
            _ => {
                return fail(format!(
                    "db {}: cannot tell the shape of the {}; bind it from N, ju, db query, db get, jn or a function returning one",
                    name, what
                ))
            }
        }
        if name == "get" {
            match args.get(2) {
                Some(Expr::String(s)) if self.env.shapes.contains_key(s) => {}
                Some(Expr::String(s)) => return fail(format!("db get: result shape '{}' is not declared", s)),
                _ => return fail("db get takes the result shape as a string literal".to_string()),
            }
        }
        Ok(())
    }

    pub(super) fn lower_expr(&mut self, expr: &Expr) -> Result<LoweredVal, CompileError> {
        if self.expr_depth >= super::MAX_EXPR_DEPTH {
            return Err(self.err_msg(
                "E030",
                format!(
                    "expression nesting exceeds maximum depth ({})",
                    super::MAX_EXPR_DEPTH
                ),
            ));
        }
        let prev_line = self.current_line;
        if let Some(&line) = self.env.expr_lines.get(&(expr as *const Expr as usize)) {
            self.current_line = line;
        }
        self.expr_depth += 1;
        let res = self.lower_expr_inner(expr);
        self.expr_depth -= 1;
        self.current_line = prev_line;
        res
    }

    fn lower_expr_inner(&mut self, expr: &Expr) -> Result<LoweredVal, CompileError> {
        match expr {
            Expr::Integer(i) => {
                let id = self.emit_let(HirType::Int, HirRvalue::IntConst(*i));
                Ok(LoweredVal {
                    id,
                    ty: HirType::Int,
                    own: Ownership::Scalar,
                    is_null_sentinel: *i == 0,
                    is_shared_borrow: false,
                })
            }
            Expr::Float(f) => {
                let id = self.emit_let(HirType::F64, HirRvalue::FloatConst(*f));
                Ok(LoweredVal {
                    id,
                    ty: HirType::F64,
                    own: Ownership::Scalar,
                    is_null_sentinel: false,
                    is_shared_borrow: false,
                })
            }
            Expr::String(s) => {
                let id = self.emit_let(HirType::Str, HirRvalue::StrConst(s.clone()));
                Ok(LoweredVal {
                    id,
                    ty: HirType::Str,
                    own: Ownership::Static,
                    is_null_sentinel: false,
                    is_shared_borrow: false,
                })
            }
            Expr::Identifier(name) => {
                if !self.env.functions.contains_key(name) {
                    return Err(self.err_msg(
                        "E013",
                        format!(
                            "unknown identifier '{}' (use $ {} or > {} for a parameter/local, or define/import it)",
                            name, name, name
                        ),
                    ));
                }
                let resolved = self.env.resolve_func_name(name);
                let ty = HirType::FnRef(name.clone());
                let id = self.emit_let(ty.clone(), HirRvalue::FnRef(resolved));
                Ok(LoweredVal {
                    id,
                    ty,
                    own: Ownership::Scalar,
                    is_null_sentinel: false,
                    is_shared_borrow: false,
                })
            }
            Expr::DeBruijn(index) => self.lower_debruijn(*index),
            Expr::Expand(name) => self.lower_expand(name),
            Expr::Move(inner) => self.lower_move(inner),
            Expr::Borrow(inner) | Expr::MutBorrow(inner) => self.lower_expr(inner),
            Expr::BinaryOp(op, left, right) => self.lower_binary_op(op, left, right),
            Expr::Let(name, val_expr, body_expr) => self.lower_let(name, val_expr, body_expr),
            Expr::Seq(e1, e2) => self.lower_seq(e1, e2),
            Expr::If(cond_expr, then_expr, else_expr) => {
                self.lower_if(cond_expr, then_expr, else_expr)
            }
            Expr::Return(val_expr) => self.lower_return(val_expr),
            Expr::Match(scrut_expr, arms, default_expr) => {
                self.lower_match(scrut_expr, arms, default_expr)
            }
            Expr::New(shape_name, count_expr) => self.lower_soa_new(shape_name, count_expr),
            Expr::Get(inst_expr, field_name, index_expr) => {
                self.lower_soa_get(inst_expr, field_name, index_expr)
            }
            Expr::Set(inst_expr, field_name, index_expr, val_expr) => {
                self.lower_soa_set(inst_expr, field_name, index_expr, val_expr)
            }
            Expr::Append(inst_expr) => self.lower_soa_append(inst_expr),
            Expr::Pack(e) => self.lower_json_pack(e),
            Expr::PackRow(e, idx_expr) => self.lower_json_pack_row(e, idx_expr),
            Expr::PackRows(e) => self.lower_json_pack_rows(e),
            Expr::Unpack(e, shape_name) => self.lower_json_unpack(e, shape_name),
            Expr::Join(b) => self.lower_join(&b.0, &b.1, &b.2, &b.3),
            Expr::Map(inst_expr, field_name, func_expr) => {
                self.lower_soa_map(inst_expr, field_name, func_expr)
            }
            Expr::Filter(inst_expr, func_expr) => self.lower_soa_filter(inst_expr, func_expr),
            Expr::Apply(func_expr, args) => self.lower_apply(func_expr, args),
            Expr::Len(..)
            | Expr::Cat(..)
            | Expr::Sub(..)
            | Expr::Split(..)
            | Expr::Loc(..)
            | Expr::Reg(..)
            | Expr::Str(..) => self.lower_string_builtin(expr),
            Expr::Read(h) => self.lower_io_read(h),
            Expr::Write(h, s) => self.lower_io_write(h, s),
            Expr::MoneyOp(op, left, right) => self.lower_money_op(op, left, right),
            Expr::TimeOp(op, left, right) => self.lower_time_op(op, left, right),
            Expr::MoneyStr(..)
            | Expr::TimeNow
            | Expr::TimeNano
            | Expr::TimeZone
            | Expr::TimeGet(..)
            | Expr::TimeSet(..)
            | Expr::Env(..)
            | Expr::HttpClient(..)
            | Expr::HttpServer(..)
            | Expr::HttpHeader(..)
            | Expr::FileOpen(..)
            | Expr::OtelEmit(..) => self.lower_runtime_builtin(expr),
            Expr::Par(limit, branches, join_body) => self.lower_par(limit, branches, join_body),
            Expr::Fan(b) => self.lower_fan(&b.limit, &b.count, &b.task_body, &b.init, &b.reduce_body),
            Expr::ParMap(limit, inst, field, func) => self.lower_par_map(limit, inst, field, func),
            Expr::ChanNew(..)
            | Expr::ChanSend(..)
            | Expr::ChanSendTimeout(..)
            | Expr::ChanRecv(..)
            | Expr::ChanRecvTimeout(..)
            | Expr::ChanClose(..) => self.lower_channel_expr(expr),
            Expr::Panic(..) | Expr::Trap(..) | Expr::Metadata(..) => {
                self.lower_panic_or_trap(expr)
            }
            Expr::Shape(..) | Expr::Import(..) => {
                let id = self.emit_let(HirType::Int, HirRvalue::IntConst(0));
                Ok(LoweredVal {
                    id,
                    ty: HirType::Int,
                    own: Ownership::Scalar,
                    is_null_sentinel: false,
                    is_shared_borrow: false,
                })
            }
            Expr::Define(b) => self.lower_expr(&b.2),
        }
    }

    #[inline(never)]
    fn lower_string_builtin(&mut self, expr: &Expr) -> Result<LoweredVal, CompileError> {
        match expr {
            Expr::Len(e) => {
                let s = self.lower_expr(e)?;
                let res_id = if matches!(s.ty, HirType::Chan(_)) {
                    self.emit_let(
                        HirType::Int,
                        HirRvalue::RuntimeCall {
                            op: RuntimeOp::ChanLen,
                            args: vec![s.id],
                        },
                    )
                } else if s.ty.is_shape() {
                    self.emit_let(HirType::Int, HirRvalue::SoaLen { inst: s.id })
                } else {
                    self.expect_text(&s, "sl (length)", e)?;
                    self.emit_let(
                        HirType::Int,
                        HirRvalue::RuntimeCall {
                            op: RuntimeOp::StrLen,
                            args: vec![s.id],
                        },
                    )
                };
                self.consume_or_drop_temp(&s);
                Ok(LoweredVal {
                    id: res_id,
                    ty: HirType::Int,
                    own: Ownership::Scalar,
                    is_null_sentinel: false,
                    is_shared_borrow: false,
                })
            }
            Expr::Cat(l, r) => {
                let lv = self.lower_expr(l)?;
                self.expect_not(&lv, &NUMERIC, "sc (string concatenation)", l)?;
                let rv = self.lower_expr(r)?;
                self.expect_not(&rv, &NUMERIC, "sc (string concatenation)", r)?;
                self.emit_runtime_owned(RuntimeOp::StrCat, vec![lv, rv], HirType::Str)
            }
            Expr::Sub(s, b, l) => {
                let sv = self.lower_expr(s)?;
                self.expect_not(&sv, &NUMERIC, "ss/sp (substring)", s)?;
                let bv = self.lower_expr(b)?;
                self.expect_int_index(&bv, "ss start index", b)?;
                let lv = self.lower_expr(l)?;
                self.expect_int_index(&lv, "ss length", l)?;
                self.emit_runtime_owned(RuntimeOp::StrSub, vec![sv, bv, lv], HirType::Str)
            }
            Expr::Split(s, d, i) => {
                let sv = self.lower_expr(s)?;
                self.expect_not(&sv, &NUMERIC, "ss/sp (substring)", s)?;
                let dv = self.lower_expr(d)?;
                self.expect_text(&dv, "sp delimiter", d)?;
                let iv = self.lower_expr(i)?;
                self.expect_int_index(&iv, "sp index", i)?;
                self.emit_runtime_owned(RuntimeOp::StrSplit, vec![sv, dv, iv], HirType::Str)
            }
            Expr::Loc(s, p) => {
                let sv = self.lower_expr(s)?;
                self.expect_not(&sv, &NUMERIC, "a string search", s)?;
                let pv = self.lower_expr(p)?;
                self.expect_not(&pv, &NUMERIC, "a string search", p)?;
                self.emit_runtime_scalar(RuntimeOp::StrLoc, vec![sv, pv], HirType::Int)
            }
            Expr::Reg(s, r) => {
                let sv = self.lower_expr(s)?;
                self.expect_not(&sv, &NUMERIC, "a string search", s)?;
                let rv = self.lower_expr(r)?;
                self.expect_not(&rv, &NUMERIC, "a string search", r)?;
                self.emit_runtime_scalar(RuntimeOp::StrReg, vec![sv, rv], HirType::Bool)
            }
            Expr::Str(e) => {
                let v = self.lower_expr(e)?;
                self.expect_not(&v, &TEXTUAL, "str (number to text)", e)?;
                let op = if v.ty.is_f64() {
                    RuntimeOp::FloatToStr
                } else {
                    RuntimeOp::IntToStr
                };
                self.emit_runtime_owned(op, vec![v], HirType::Str)
            }
            _ => unreachable!(),
        }
    }

    #[inline(never)]
    fn lower_runtime_builtin(&mut self, expr: &Expr) -> Result<LoweredVal, CompileError> {
        match expr {
            Expr::MoneyStr(e) => {
                let v = self.lower_expr(e)?;
                self.expect_not(&v, &NOT_MONEY, "💰str (money to text)", e)?;
                self.emit_runtime_owned(RuntimeOp::MoneyToStr, vec![v], HirType::Str)
            }
            Expr::TimeNow => self.emit_runtime_scalar(RuntimeOp::TimeNow, vec![], HirType::Int),
            Expr::TimeNano => self.emit_runtime_scalar(RuntimeOp::TimeNano, vec![], HirType::Int),
            Expr::TimeZone => self.emit_runtime_owned(RuntimeOp::TimeZone, vec![], HirType::Str),
            Expr::TimeGet(t, i) => {
                let tv = self.lower_expr(t)?;
                let iv = self.lower_expr(i)?;
                self.emit_runtime_scalar(RuntimeOp::TimeGet, vec![tv, iv], HirType::Int)
            }
            Expr::TimeSet(y, m, d, h, mn, s) => {
                let vals = vec![
                    self.lower_expr(y)?,
                    self.lower_expr(m)?,
                    self.lower_expr(d)?,
                    self.lower_expr(h)?,
                    self.lower_expr(mn)?,
                    self.lower_expr(s)?,
                ];
                self.emit_runtime_scalar(RuntimeOp::TimeSet, vals, HirType::Int)
            }
            Expr::Env(k) => {
                let kv = self.lower_expr(k)?;
                self.expect_text(&kv, "env variable name", k)?;
                self.emit_runtime_owned(RuntimeOp::EnvGet, vec![kv], HirType::Str)
            }
            Expr::HttpClient(method, url, body) => {
                let mv = self.lower_expr(method)?;
                self.expect_text(&mv, "http method", method)?;
                let uv = self.lower_expr(url)?;
                self.expect_text(&uv, "http url", url)?;
                let bv = self.lower_expr(body)?;
                self.expect_text(&bv, "http body", body)?;
                self.emit_runtime_owned(RuntimeOp::HttpClient, vec![mv, uv, bv], HirType::Str)
            }
            Expr::HttpServer(op, arg) => {
                let ov = self.lower_expr(op)?;
                let av = self.lower_expr(arg)?;
                match &**op {
                    Expr::Integer(0) => {
                        self.emit_runtime_owned(RuntimeOp::HttpServer, vec![ov, av], HirType::Handle)
                    }
                    Expr::Integer(1) | Expr::Integer(2) | Expr::Integer(3) => {
                        self.emit_runtime_owned(RuntimeOp::HttpServer, vec![ov, av], HirType::Str)
                    }
                    _ => self.emit_runtime_scalar(RuntimeOp::HttpServer, vec![ov, av], HirType::Int),
                }
            }
            Expr::HttpHeader(req, name) => {
                let rv = self.lower_expr(req)?;
                let nv = self.lower_expr(name)?;
                self.expect_text(&nv, "hdr header name", name)?;
                self.emit_runtime_owned(RuntimeOp::HttpHeader, vec![rv, nv], HirType::Str)
            }
            Expr::FileOpen(path, mode) => {
                let pv = self.lower_expr(path)?;
                self.expect_text(&pv, "fo file path", path)?;
                let mv = self.lower_expr(mode)?;
                self.expect_text(&mv, "fo file mode", mode)?;
                self.emit_runtime_owned(RuntimeOp::FileOpen, vec![pv, mv], HirType::Handle)
            }
            Expr::OtelEmit(t, a1, a2, a3) => {
                let vals = vec![
                    self.lower_expr(t)?,
                    self.lower_expr(a1)?,
                    self.lower_expr(a2)?,
                    self.lower_expr(a3)?,
                ];
                self.emit_runtime_scalar(RuntimeOp::OtelEmit, vals, HirType::Int)
            }
            _ => unreachable!(),
        }
    }

    #[inline(never)]
    fn lower_panic_or_trap(&mut self, expr: &Expr) -> Result<LoweredVal, CompileError> {
        match expr {
            Expr::Panic(e) => {
                let msg = self.lower_expr(e)?;
                if msg.ty != HirType::Never && !HirType::Str.accepts(&msg.ty) {
                    return Err(self.err_msg(
                        "E024",
                        format!(
                            "! expects str message, got {} ({})",
                            msg.ty.name(),
                            crate::compiler::ast::display::PrettyExpr::new(e, 0)
                        ),
                    ));
                }
                let unwind_drops = self.live_owned.clone();
                let id = self.emit_let(
                    HirType::Never,
                    HirRvalue::Panic {
                        msg: msg.id,
                        unwind_drops,
                    },
                );
                Ok(LoweredVal {
                    id,
                    ty: HirType::Never,
                    own: Ownership::Scalar,
                    is_null_sentinel: false,
                    is_shared_borrow: false,
                })
            }
            Expr::Trap(try_expr, fallback_expr) => {
                let (captures, meta) = self.prepare_captures();
                let (mut try_num_locals, mut try_block, try_val) =
                    self.lower_sub_fn(try_expr, &captures, &meta, self.in_concurrent_task, None)?;
                let (mut fallback_num_locals, mut fallback_block, fallback_val) =
                    self.lower_sub_fn(fallback_expr, &captures, &meta, self.in_concurrent_task, None)?;

                let (res_ty, res_own, res_null) = unify_sub_fn_blocks(
                    &try_val,
                    &mut try_block,
                    &mut try_num_locals,
                    &fallback_val,
                    &mut fallback_block,
                    &mut fallback_num_locals,
                    self.current_line,
                );
                if try_val.ty != HirType::Never && fallback_val.ty != HirType::Never {
                    let compat = |v: &LoweredVal| {
                        (v.is_null_sentinel && res_ty.is_pointer_like())
                            || res_ty.accepts(&v.ty)
                            || v.ty.accepts(&res_ty)
                            || (res_ty.is_f64() && matches!(v.ty, HirType::Int | HirType::Money | HirType::Bool))
                    };
                    if !compat(&try_val) || !compat(&fallback_val) {
                        return Err(self.err_msg(
                            "E024",
                            format!(
                                "trap (^) branches produce incompatible types: {} vs {}",
                                try_val.ty.name(),
                                fallback_val.ty.name()
                            ),
                        ));
                    }
                }

                let unwind_drops = self.live_owned.clone();
                let id = self.emit_let(
                    res_ty.clone(),
                    HirRvalue::Trap(Box::new(HirTrap {
                        captures,
                        try_num_locals,
                        try_block,
                        fallback_num_locals,
                        fallback_block,
                        result_is_f64: res_ty.is_f64(),
                        unwind_drops,
                    })),
                );
                let res = LoweredVal {
                    id,
                    ty: res_ty,
                    own: res_own,
                    is_null_sentinel: res_null,
                    is_shared_borrow: try_val.is_shared_borrow || fallback_val.is_shared_borrow,
                };
                self.push_live_owned_if_needed(&res);
                Ok(res)
            }
            Expr::Metadata(tag, val, t) => {
                let tv = self.lower_expr(tag)?;
                self.consume_or_drop_temp(&tv);
                let vv = self.lower_expr(val)?;
                self.consume_or_drop_temp(&vv);
                self.lower_expr(t)
            }
            _ => unreachable!(),
        }
    }

    fn lower_debruijn(&self, index: usize) -> Result<LoweredVal, CompileError> {
        if index >= self.bindings.len() {
            return Err(self.err_msg("E003", format!("De Bruijn index ^{} out of scope (active bindings: {})", index, self.bindings.len())));
        }
        let actual = self.bindings.len() - 1 - index;
        let b = &self.bindings[actual];
        if b.state == VariableState::Moved {
            return Err(self.err_msg("E004", format!("use of moved binding ^{} of type {}", index, b.ty.name())));
        }
        let own = if b.own == Ownership::Owned {
            Ownership::Borrowed
        } else {
            b.own
        };
        Ok(LoweredVal {
            id: b.id,
            ty: b.ty.clone(),
            own,
            is_null_sentinel: false,
            is_shared_borrow: b.is_captured,
        })
    }

    fn lower_expand(&self, name: &str) -> Result<LoweredVal, CompileError> {
        let Some(&idx) = self.expand_map.get(name) else {
            return Err(self.err_msg("E013", format!("unknown expand parameter '`{}'", name)));
        };
        if idx >= self.bindings.len() {
            return Err(self.err_msg("E003", format!("expand parameter '`{}' out of scope", name)));
        }
        let b = &self.bindings[idx];
        if b.state == VariableState::Moved {
            return Err(self.err_msg("E004", format!("use of moved expand parameter '`{}'", name)));
        }
        let own = if b.own == Ownership::Owned {
            Ownership::Borrowed
        } else {
            b.own
        };
        Ok(LoweredVal {
            id: b.id,
            ty: b.ty.clone(),
            own,
            is_null_sentinel: false,
            is_shared_borrow: b.is_captured,
        })
    }

    fn lower_move(&mut self, inner: &Expr) -> Result<LoweredVal, CompileError> {
        match inner {
            Expr::DeBruijn(index) => {
                if *index >= self.bindings.len() {
                    return Err(self.err_msg("E003", format!("De Bruijn index ^{} out of scope", index)));
                }
                let actual = self.bindings.len() - 1 - *index;
                let b = &mut self.bindings[actual];
                if b.state == VariableState::Moved {
                    return Err(self.err_msg("E005", format!("double move of already-moved binding ^{}", index)));
                }
                if b.state == VariableState::Borrowed {
                    return Err(self.err_msg("E016", format!("cannot move binding ^{} while borrowed inside this scope", index)));
                }
                b.state = VariableState::Moved;
                Ok(LoweredVal {
                    id: b.id,
                    ty: b.ty.clone(),
                    own: b.own,
                    is_null_sentinel: false,
                    is_shared_borrow: b.is_captured,
                })
            }
            Expr::Expand(name) => {
                let Some(&idx) = self.expand_map.get(name) else {
                    return Err(self.err(&format!("E013: Unknown identifier {}", name)));
                };
                if idx >= self.bindings.len() {
                    return Err(self.err("E003"));
                }
                let b = &mut self.bindings[idx];
                if b.state == VariableState::Moved {
                    return Err(self.err("E005"));
                }
                if b.state == VariableState::Borrowed {
                    return Err(self.err("E016"));
                }
                b.state = VariableState::Moved;
                Ok(LoweredVal {
                    id: b.id,
                    ty: b.ty.clone(),
                    own: b.own,
                    is_null_sentinel: false,
                    is_shared_borrow: b.is_captured,
                })
            }
            _ => self.lower_expr(inner),
        }
    }

    fn lower_binary_op(&mut self, op: &Token, left: &Expr, right: &Expr) -> Result<LoweredVal, CompileError> {
        match op {
            Token::Add
            | Token::Sub
            | Token::Mul
            | Token::Div
            | Token::Rem
            | Token::BitAnd
            | Token::BitOr
            | Token::BitXor
            | Token::Eq
            | Token::Lt
            | Token::Gt
            | Token::Ge
            | Token::Le
            | Token::Ne => {}
            _ => return Err(self.err("E008")),
        }

        let lhs = self.lower_expr(left)?;
        let rhs = self.lower_expr(right)?;

        if matches!(
            op,
            Token::Add
                | Token::Sub
                | Token::Mul
                | Token::Div
                | Token::Rem
                | Token::BitAnd
                | Token::BitOr
                | Token::BitXor
                | Token::Lt
                | Token::Gt
                | Token::Ge
                | Token::Le
        ) {
            self.expect_not(&lhs, &TEXTUAL, "arithmetic/comparison", left)?;
            self.expect_not(&rhs, &TEXTUAL, "arithmetic/comparison", right)?;
        }
        if *op == Token::Rem {
            self.expect_not(&lhs, &[FieldType::F64], "modulo (money is 💰)", left)?;
            self.expect_not(&rhs, &[FieldType::F64], "modulo (money is 💰)", right)?;
        }

        if matches!(op, Token::Eq | Token::Ne) && !(lhs.is_null_sentinel || rhs.is_null_sentinel) {
            let lhs_str = matches!(lhs.ty, HirType::Str | HirType::Json);
            let rhs_str = matches!(rhs.ty, HirType::Str | HirType::Json);
            let is_str_eq = (lhs_str && (rhs_str || rhs.ty == HirType::DynRef))
                || (lhs.ty == HirType::DynRef && rhs_str);
            let is_bytes_eq = lhs.ty == HirType::Bytes && rhs.ty == HirType::Bytes;
            if is_str_eq || is_bytes_eq {
                let rt_op = if is_str_eq { RuntimeOp::StrEq } else { RuntimeOp::BytesEq };
                let eq_res = self.emit_runtime_scalar(rt_op, vec![lhs, rhs], HirType::Bool)?;
                if *op == Token::Ne {
                    let zero_id = self.emit_let(HirType::Int, HirRvalue::IntConst(0));
                    let ne_id = self.emit_let(
                        HirType::Bool,
                        HirRvalue::IntBinOp {
                            op: Token::Eq,
                            lhs: eq_res.id,
                            rhs: zero_id,
                            unwind_drops: Vec::new(),
                        },
                    );
                    return Ok(LoweredVal {
                        id: ne_id,
                        ty: HirType::Bool,
                        own: Ownership::Scalar,
                        is_null_sentinel: false,
                        is_shared_borrow: false,
                    });
                }
                return Ok(eq_res);
            }
            if lhs_str || rhs_str || lhs.ty == HirType::Bytes || rhs.ty == HirType::Bytes {
                let op_name = if *op == Token::Ne { "ne" } else { "=" };
                return Err(self.err_msg(
                    "E024",
                    format!(
                        "'{}' cannot compare {} and {} (use 0 for null check)",
                        op_name,
                        lhs.ty.name(),
                        rhs.ty.name()
                    ),
                ));
            }
        }

        if matches!(op, Token::BitAnd | Token::BitOr | Token::BitXor)
            && (lhs.ty.is_f64() || rhs.ty.is_f64())
        {
            return Err(self.err_msg(
                "E024",
                format!(
                    "bitwise operator requires integer operands, got {} and {}",
                    lhs.ty.name(),
                    rhs.ty.name()
                ),
            ));
        }

        let res_ty = match op {
            Token::Eq | Token::Lt | Token::Gt | Token::Ge | Token::Le | Token::Ne => HirType::Bool,
            _ if lhs.ty.is_f64() || rhs.ty.is_f64() => HirType::F64,
            _ if matches!(lhs.ty, HirType::Money) || matches!(rhs.ty, HirType::Money) => {
                HirType::Money
            }
            _ => HirType::Int,
        };

        let res_id = if lhs.ty.is_f64() || rhs.ty.is_f64() {
            let lf = self.coerce_to_f64(lhs.clone());
            let rf = self.coerce_to_f64(rhs.clone());
            self.emit_let(res_ty.clone(), HirRvalue::FloatBinOp { op: op.clone(), lhs: lf, rhs: rf })
        } else {
            let unwind_drops = if matches!(op, Token::Div | Token::Rem) {
                self.live_owned.clone()
            } else {
                Vec::new()
            };
            self.emit_let(
                res_ty.clone(),
                HirRvalue::IntBinOp {
                    op: op.clone(),
                    lhs: lhs.id,
                    rhs: rhs.id,
                    unwind_drops,
                },
            )
        };

        self.consume_or_drop_temp(&lhs);
        self.consume_or_drop_temp(&rhs);

        Ok(LoweredVal {
            id: res_id,
            ty: res_ty,
            own: Ownership::Scalar,
            is_null_sentinel: false,
            is_shared_borrow: false,
        })
    }

    fn lower_let(&mut self, name: &str, val_expr: &Expr, body_expr: &Expr) -> Result<LoweredVal, CompileError> {
        let mut val = self.lower_expr(val_expr)?;
        if val.ty == HirType::Never {
            return Ok(val);
        }
        if val.own == Ownership::Borrowed && val.ty.is_refcounted() && !val.is_null_sentinel {
            val = self.coerce_to_owned(val);
        }
        self.bindings.push(Binding {
            id: val.id,
            name: Some(name.to_string()),
            ty: val.ty.clone(),
            own: val.own,
            state: VariableState::Available,
            is_captured: val.is_shared_borrow,
        });
        let mut body = self.lower_expr(body_expr)?;
        let binding = self.bindings.pop().unwrap();
        if binding.own == Ownership::Owned
            && binding.state == VariableState::Available
            && binding.ty.is_refcounted()
        {
            if body.ty == HirType::Never {
                self.remove_live_owned(binding.id);
            } else {
                if body.own == Ownership::Borrowed && body.ty.is_refcounted() {
                    body = self.coerce_to_owned(body);
                }
                self.remove_live_owned(binding.id);
                self.emit_drop(binding.id);
            }
        }
        Ok(body)
    }

    fn lower_seq(&mut self, e1: &Expr, e2: &Expr) -> Result<LoweredVal, CompileError> {
        if let Expr::HttpClient(method, url, body) = e1 {
            let m_val = self.lower_expr(method)?;
            let u_val = self.lower_expr(url)?;
            let b_val = self.lower_expr(body)?;
            self.emit_let(
                HirType::Int,
                HirRvalue::RuntimeCall {
                    op: RuntimeOp::AsyncHttp,
                    args: vec![m_val.id, u_val.id, b_val.id],
                },
            );
            self.consume_or_drop_temp(&m_val);
            self.consume_or_drop_temp(&u_val);
            self.consume_or_drop_temp(&b_val);
            return self.lower_expr(e2);
        }
        let v1 = self.lower_expr(e1)?;
        if v1.ty == HirType::Never {
            return Ok(v1);
        }
        self.consume_or_drop_temp(&v1);
        self.lower_expr(e2)
    }

    fn lower_if(&mut self, cond_expr: &Expr, then_expr: &Expr, else_expr: &Expr) -> Result<LoweredVal, CompileError> {
        let cond = self.lower_expr(cond_expr)?;
        if cond.ty == HirType::Never {
            return Ok(cond);
        }
        if cond.ty.is_f64() {
            return Err(self.err_msg(
                "E024",
                "'?' condition cannot be f64 (use an explicit comparison like '= $ x 0.0' or 'gt $ x 0.0')",
            ));
        }
        self.consume_or_drop_temp(&cond);

        let saved_states: Vec<VariableState> = self.bindings.iter().map(|b| b.state).collect();
        let saved_live = self.live_owned.clone();
        let outer_stmts = std::mem::take(&mut self.stmts);

        // Then branch
        let then_val = self.lower_expr(then_expr)?;
        let then_states: Vec<VariableState> = self.bindings.iter().map(|b| b.state).collect();
        let mut then_live = self.live_owned.clone();
        let mut then_stmts = std::mem::take(&mut self.stmts);

        // Restore before else branch
        for (b, st) in self.bindings.iter_mut().zip(saved_states.iter()) {
            b.state = *st;
        }
        self.live_owned = saved_live;

        // Else branch
        let else_val = self.lower_expr(else_expr)?;
        let else_states: Vec<VariableState> = self.bindings.iter().map(|b| b.state).collect();
        let mut else_live = self.live_owned.clone();
        let mut else_stmts = std::mem::take(&mut self.stmts);

        self.stmts = outer_stmts;

        if then_val.ty != HirType::Never
            && else_val.ty != HirType::Never
            && then_states != else_states
        {
            return Err(self.err_msg("E009", "branches of '?' move different sets of outer variables (use '$' to borrow or 'R' to return early)"));
        }

        let (then_block, else_block, res_ty, res_own, res_null, post_live) =
            self.unify_if_branches(
                then_val.clone(),
                &mut then_stmts,
                &mut then_live,
                else_val.clone(),
                &mut else_stmts,
                &mut else_live,
            );
        if then_val.ty != HirType::Never && else_val.ty != HirType::Never {
            let compat = |v: &LoweredVal| {
                (v.is_null_sentinel && res_ty.is_pointer_like())
                    || res_ty.accepts(&v.ty)
                    || v.ty.accepts(&res_ty)
                    || (res_ty.is_f64() && matches!(v.ty, HirType::Int | HirType::Money | HirType::Bool))
            };
            if !compat(&then_val) || !compat(&else_val) {
                return Err(self.err_msg(
                    "E024",
                    format!(
                        "? branches produce incompatible types: {} vs {}",
                        then_val.ty.name(),
                        else_val.ty.name()
                    ),
                ));
            }
        }

        if then_val.ty != HirType::Never {
            for (b, st) in self.bindings.iter_mut().zip(then_states.iter()) {
                b.state = *st;
            }
        } else if else_val.ty != HirType::Never {
            for (b, st) in self.bindings.iter_mut().zip(else_states.iter()) {
                b.state = *st;
            }
        }

        let res_id = self.emit_let(
            res_ty.clone(),
            HirRvalue::If(Box::new(HirIf {
                cond: cond.id,
                then_block,
                else_block,
            })),
        );
        self.live_owned = post_live;
        let res = LoweredVal {
            id: res_id,
            ty: res_ty,
            own: res_own,
            is_null_sentinel: res_null,
            is_shared_borrow: then_val.is_shared_borrow || else_val.is_shared_borrow,
        };
        self.push_live_owned_if_needed(&res);
        Ok(res)
    }

    fn lower_return(&mut self, val_expr: &Expr) -> Result<LoweredVal, CompileError> {
        if self.in_sub_fn {
            return Err(self.err_msg("E029", "early return 'R' cannot be used inside a trap (^) or parallel task"));
        }
        let mut val = self.lower_expr(val_expr)?;
        if val.ty == HirType::Never {
            return Ok(val);
        }
        if !(val.is_null_sentinel && self.hir_return_type.is_pointer_like())
            && !self.hir_return_type.accepts(&val.ty)
        {
            let line = self
                .env
                .expr_lines
                .get(&(val_expr as *const Expr as usize))
                .copied()
                .unwrap_or(self.current_line);
            return Err(CompileError::with_message(
                "E024",
                format!(
                    "early return in '{}' has type {}; expected {}",
                    self.fn_name,
                    val.ty.name(),
                    self.return_type.name()
                ),
                &self.env.filename,
                line,
            ));
        }
        if self.return_type.returns_ptr() && !val.is_null_sentinel {
            val = self.coerce_to_owned(val);
        }
        if val.own == Ownership::Owned {
            self.remove_live_owned(val.id);
        }
        if self.return_type.is_f64() && !val.ty.is_f64() {
            let conv = self.emit_let(HirType::F64, HirRvalue::IntToFloat(val.id));
            val = LoweredVal {
                id: conv,
                ty: HirType::F64,
                own: Ownership::Scalar,
                is_null_sentinel: false,
                is_shared_borrow: false,
            };
        }
        let drops: Vec<LocalId> = self.live_owned.drain(..).collect();
        for local in drops.into_iter().rev() {
            self.emit_drop(local);
        }
        self.stmts.push(HirStmt::Return { val: val.id });
        Ok(LoweredVal {
            id: val.id,
            ty: HirType::Never,
            own: Ownership::Scalar,
            is_null_sentinel: false,
            is_shared_borrow: false,
        })
    }

    fn lower_match(
        &mut self,
        scrut_expr: &Expr,
        arms: &[(Expr, Expr)],
        default_expr: &Expr,
    ) -> Result<LoweredVal, CompileError> {
        let scrut = self.lower_expr(scrut_expr)?;
        if scrut.ty == HirType::Never {
            return Ok(scrut);
        }
        let drop_scrutinee = scrut.own == Ownership::Owned && scrut.ty.is_refcounted();
        let saved_states: Vec<VariableState> = self.bindings.iter().map(|b| b.state).collect();
        let pat_base_live = self.live_owned.clone();
        let mut arm_base_live = pat_base_live.clone();
        if drop_scrutinee {
            if let Some(pos) = arm_base_live.iter().rposition(|&d| d == scrut.id) {
                arm_base_live.remove(pos);
            }
        }
        let outer_stmts = std::mem::take(&mut self.stmts);

        struct RawArm {
            pat_stmts: Vec<HirStmt>,
            pat_val: LocalId,
            pat_is_null: bool,
            pat_drop: Option<LocalId>,
            body_val: LoweredVal,
            body_stmts: Vec<HirStmt>,
            body_states: Vec<VariableState>,
            body_live: Vec<LocalId>,
        }

        let mut raw_arms = Vec::with_capacity(arms.len());
        for (pat_expr, body_expr) in arms {
            for (b, st) in self.bindings.iter_mut().zip(saved_states.iter()) {
                b.state = *st;
            }
            self.live_owned = pat_base_live.clone();
            let pat = self.lower_expr(pat_expr)?;
            let pat_states: Vec<VariableState> = self.bindings.iter().map(|b| b.state).collect();
            let pat_stmts = std::mem::take(&mut self.stmts);
            if pat.ty != HirType::Never && pat_states != saved_states {
                self.stmts = outer_stmts;
                return Err(self.err_msg("E009", "match pattern cannot consume or move variables"));
            }
            let pat_compatible = pat.ty == HirType::Never
                || (pat.is_null_sentinel && scrut.ty.is_pointer_like())
                || match (&scrut.ty, &pat.ty) {
                    (HirType::Str | HirType::Json, HirType::Str | HirType::Json | HirType::DynRef)
                    | (HirType::DynRef, HirType::Str | HirType::Json)
                    | (HirType::Bytes, HirType::Bytes)
                    | (
                        HirType::Int | HirType::Money | HirType::Bool | HirType::F64,
                        HirType::Int | HirType::Money | HirType::Bool | HirType::F64,
                    )
                    | (HirType::Handle, HirType::Handle) => true,
                    (HirType::Shape(a), HirType::Shape(b)) => a == b,
                    _ => false,
                };
            if !pat_compatible {
                self.stmts = outer_stmts;
                let line = self
                    .env
                    .expr_lines
                    .get(&(pat_expr as *const Expr as usize))
                    .copied()
                    .unwrap_or(self.current_line);
                return Err(CompileError::with_message(
                    "E024",
                    format!(
                        "match pattern has type {}; expected {} to match scrutinee",
                        pat.ty.name(),
                        scrut.ty.name()
                    ),
                    &self.env.filename,
                    line,
                ));
            }
            let pat_drop = (pat.own == Ownership::Owned && pat.ty.is_refcounted()).then_some(pat.id);

            for (b, st) in self.bindings.iter_mut().zip(saved_states.iter()) {
                b.state = *st;
            }
            self.live_owned = arm_base_live.clone();
            let body_val = self.lower_expr(body_expr)?;
            let body_states: Vec<VariableState> = self.bindings.iter().map(|b| b.state).collect();
            let body_live = self.live_owned.clone();
            let body_stmts = std::mem::take(&mut self.stmts);

            raw_arms.push(RawArm {
                pat_stmts,
                pat_val: pat.id,
                pat_is_null: pat.is_null_sentinel,
                pat_drop,
                body_val,
                body_stmts,
                body_states,
                body_live,
            });
        }

        for (b, st) in self.bindings.iter_mut().zip(saved_states.iter()) {
            b.state = *st;
        }
        self.live_owned = arm_base_live;
        let def_val = self.lower_expr(default_expr)?;
        let def_states: Vec<VariableState> = self.bindings.iter().map(|b| b.state).collect();
        let def_live = self.live_owned.clone();
        let def_stmts = std::mem::take(&mut self.stmts);
        self.stmts = outer_stmts;

        // Check move consistency and branch type compatibility across all non-diverging branches.
        let mut ref_states: Option<Vec<VariableState>> = None;
        for states in raw_arms
            .iter()
            .filter(|a| a.body_val.ty != HirType::Never)
            .map(|a| &a.body_states)
            .chain((def_val.ty != HirType::Never).then_some(&def_states))
        {
            if let Some(prev) = &ref_states {
                if prev != states {
                    return Err(self.err_msg("E009", "match arms move different sets of outer variables"));
                }
            } else {
                ref_states = Some(states.clone());
            }
        }

        let orig_branch_types: Vec<(HirType, bool)> = raw_arms
            .iter()
            .map(|a| (a.body_val.ty.clone(), a.body_val.is_null_sentinel))
            .chain(std::iter::once((def_val.ty.clone(), def_val.is_null_sentinel)))
            .collect();

        let any_shared_arm =
            raw_arms.iter().any(|a| a.body_val.is_shared_borrow) || def_val.is_shared_borrow;
        let mut branches = Vec::with_capacity(raw_arms.len() + 1);
        let mut pat_meta = Vec::with_capacity(raw_arms.len());
        for a in raw_arms {
            pat_meta.push((a.pat_stmts, a.pat_val, a.pat_is_null, a.pat_drop));
            branches.push((a.body_val, a.body_stmts, a.body_live));
        }
        branches.push((def_val, def_stmts, def_live));

        let (mut blocks, res_ty, res_own, res_null, post_live) = self.unify_branches(branches);
        if res_ty != HirType::Never {
            for (ty, is_null) in orig_branch_types {
                if ty == HirType::Never {
                    continue;
                }
                let ok = (is_null && res_ty.is_pointer_like())
                    || res_ty.accepts(&ty)
                    || ty.accepts(&res_ty)
                    || (res_ty.is_f64() && matches!(ty, HirType::Int | HirType::Money | HirType::Bool));
                if !ok {
                    return Err(self.err_msg(
                        "E024",
                        format!("match arms produce incompatible types: expected {}, got {}", res_ty.name(), ty.name()),
                    ));
                }
            }
        }

        if let Some(states) = ref_states {
            for (b, st) in self.bindings.iter_mut().zip(states.iter()) {
                b.state = *st;
            }
        }

        let default_block = blocks.pop().unwrap();
        let hir_arms = pat_meta
            .into_iter()
            .zip(blocks.into_iter())
            .map(|((pat_stmts, pat_val, pat_is_null, pat_drop), body)| {
                crate::compiler::hir::HirMatchArm {
                    pat_stmts,
                    pat_val,
                    pat_is_null,
                    pat_drop,
                    body,
                }
            })
            .collect();

        let res_id = self.emit_let(
            res_ty.clone(),
            HirRvalue::Match(Box::new(HirMatch {
                scrutinee: scrut.id,
                scrut_ty: scrut.ty,
                drop_scrutinee,
                arms: hir_arms,
                default_block,
            })),
        );
        self.live_owned = post_live;
        let res = LoweredVal {
            id: res_id,
            ty: res_ty,
            own: res_own,
            is_null_sentinel: res_null,
            is_shared_borrow: any_shared_arm,
        };
        self.push_live_owned_if_needed(&res);
        Ok(res)
    }

    fn lower_soa_new(&mut self, shape_name: &str, count_expr: &Expr) -> Result<LoweredVal, CompileError> {
        let Some(types) = self.env.shape_types.get(shape_name) else {
            return Err(self.err("E006"));
        };
        let col_types: Vec<u8> = types.iter().copied().map(field_type_to_soa_col).collect();
        let count = self.lower_expr(count_expr)?;
        if count.ty != HirType::Never && !HirType::Int.accepts(&count.ty) {
            return Err(self.err_msg(
                "E024",
                format!("N on '{}' requires int count, got {}", shape_name, count.ty.name()),
            ));
        }
        let unwind_drops = self.live_owned.clone();
        let id = self.emit_let(
            HirType::Shape(shape_name.to_string()),
            HirRvalue::SoaNew {
                col_types,
                count: count.id,
                unwind_drops,
            },
        );
        self.consume_or_drop_temp(&count);
        let res = LoweredVal {
            id,
            ty: HirType::Shape(shape_name.to_string()),
            own: Ownership::Owned,
            is_null_sentinel: false,
            is_shared_borrow: false,
        };
        self.push_live_owned_if_needed(&res);
        Ok(res)
    }

    fn lower_soa_get(&mut self, inst_expr: &Expr, field_name: &str, index_expr: &Expr) -> Result<LoweredVal, CompileError> {
        let inst = self.lower_expr(inst_expr)?;
        let index = self.lower_expr(index_expr)?;
        let HirType::Shape(ref shape_name) = inst.ty else {
            return Err(self.err_msg(
                "E024",
                format!("G on '{}' requires a shape instance, got {}", field_name, inst.ty.name()),
            ));
        };
        if index.ty != HirType::Never && !HirType::Int.accepts(&index.ty) {
            return Err(self.err_msg(
                "E024",
                format!("G on '{}' requires int index, got {}", field_name, index.ty.name()),
            ));
        }
        let fields = self.env.shapes.get(shape_name).ok_or_else(|| self.err_msg("E006", format!("unknown shape '{}'", shape_name)))?;
        let Some(pos) = fields.iter().position(|f| f == field_name) else {
            return Err(self.err_msg(
                "E007",
                format!("shape '{}' has no field '{}' (available fields: {})", shape_name, field_name, fields.join(", ")),
            ));
        };
        let ft = self
            .env
            .shape_types
            .get(shape_name)
            .and_then(|ts| ts.get(pos))
            .copied()
            .unwrap_or(FieldType::Int);
        let ret_ty = HirType::from_field_type(ft);
        let unwind_drops = self.live_owned.clone();
        let loaded_id = self.emit_let(
            ret_ty.clone(),
            HirRvalue::SoaGet {
                inst: inst.id,
                field_idx: (pos + 1) as u64,
                is_f64: ft == FieldType::F64,
                index: index.id,
                unwind_drops,
            },
        );
        self.consume_or_drop_temp(&index);
        let mut res = LoweredVal {
            id: loaded_id,
            ty: ret_ty,
            own: if matches!(ft, FieldType::Str | FieldType::Bytes | FieldType::Json) {
                Ownership::Borrowed
            } else {
                Ownership::Scalar
            },
            is_null_sentinel: false,
            is_shared_borrow: inst.is_shared_borrow,
        };
        if inst.own == Ownership::Owned && res.ty.is_refcounted() {
            // Preserve loaded string/bytes before dropping the temporary instance.
            res = self.coerce_to_owned(res);
        }
        self.consume_or_drop_temp(&inst);
        Ok(res)
    }

    fn lower_soa_set(
        &mut self,
        inst_expr: &Expr,
        field_name: &str,
        index_expr: &Expr,
        val_expr: &Expr,
    ) -> Result<LoweredVal, CompileError> {
        let inst = self.lower_expr(inst_expr)?;
        let index = self.lower_expr(index_expr)?;
        let val = self.lower_expr(val_expr)?;

        let HirType::Shape(ref shape_name) = inst.ty else {
            return Err(self.err_msg(
                "E024",
                format!("S on '{}' requires a shape instance, got {}", field_name, inst.ty.name()),
            ));
        };
        if index.ty != HirType::Never && !HirType::Int.accepts(&index.ty) {
            return Err(self.err_msg(
                "E024",
                format!("S on '{}' requires int index, got {}", field_name, index.ty.name()),
            ));
        }
        if self.in_concurrent_task && inst.is_shared_borrow {
            return Err(self.err_msg(
                "E032",
                format!(
                    "cannot mutate captured shape '{}' field '{}' via 'S' inside concurrent task; return values to fan-in or send via chan",
                    shape_name, field_name
                ),
            ));
        }
        let fields = self.env.shapes.get(shape_name).ok_or_else(|| self.err_msg("E006", format!("unknown shape '{}'", shape_name)))?;
        let Some(pos) = fields.iter().position(|f| f == field_name) else {
            return Err(self.err_msg(
                "E007",
                format!("shape '{}' has no field '{}' (available fields: {})", shape_name, field_name, fields.join(", ")),
            ));
        };
        let ft = self
            .env
            .shape_types
            .get(shape_name)
            .and_then(|ts| ts.get(pos))
            .copied()
            .unwrap_or(FieldType::Int);
        let is_ptr = matches!(ft, FieldType::Str | FieldType::Bytes | FieldType::Json);
        let want_hir = HirType::from_field_type(ft);
        if !(val.is_null_sentinel && is_ptr) && val.ty != HirType::Never && !want_hir.accepts(&val.ty) {
            return Err(self.err_msg(
                "E024",
                format!(
                    "field '{}' of shape '{}' is {}; cannot store {}",
                    field_name,
                    shape_name,
                    ft.name(),
                    val.ty.name()
                ),
            ));
        }

        let stored_val = if ft == FieldType::F64 && !val.ty.is_f64() {
            let id = self.coerce_to_f64(val.clone());
            LoweredVal {
                id,
                ty: HirType::F64,
                own: Ownership::Scalar,
                is_null_sentinel: false,
                is_shared_borrow: false,
            }
        } else {
            val.clone()
        };

        let (final_stored, transferred, unwind_drops) =
            if is_ptr && !val.is_null_sentinel && val.own != Ownership::Static {
                let owned = self.coerce_to_owned(stored_val);
                let unwind_drops = self.live_owned.clone();
                if owned.own == Ownership::Owned {
                    self.remove_live_owned(owned.id);
                }
                (owned, true, unwind_drops)
            } else {
                (stored_val, false, self.live_owned.clone())
            };

        self.emit_let(
            final_stored.ty.clone(),
            HirRvalue::SoaSet {
                inst: inst.id,
                field_idx: (pos + 1) as u64,
                is_f64: ft == FieldType::F64,
                is_ptr,
                index: index.id,
                val: final_stored.id,
                unwind_drops,
            },
        );
        self.consume_or_drop_temp(&index);

        let mut res = LoweredVal {
            id: final_stored.id,
            ty: final_stored.ty,
            own: if transferred {
                Ownership::Borrowed
            } else {
                final_stored.own
            },
            is_null_sentinel: final_stored.is_null_sentinel,
            is_shared_borrow: inst.is_shared_borrow,
        };
        if inst.own == Ownership::Owned && transferred && res.ty.is_refcounted() {
            res = self.coerce_to_owned(res);
        }
        self.consume_or_drop_temp(&inst);
        Ok(res)
    }

    fn lower_soa_append(&mut self, inst_expr: &Expr) -> Result<LoweredVal, CompileError> {
        let inst = self.lower_expr(inst_expr)?;
        let HirType::Shape(ref shape_name) = inst.ty else {
            return Err(self.err_msg(
                "E024",
                format!("A requires a shape instance, got {}", inst.ty.name()),
            ));
        };
        if self.in_concurrent_task && inst.is_shared_borrow {
            return Err(self.err_msg(
                "E032",
                format!(
                    "cannot append to captured shape '{}' via 'A' inside concurrent task; return values to fan-in or send via chan",
                    shape_name
                ),
            ));
        }
        let unwind_drops = self.live_owned.clone();
        let id = self.emit_let(
            HirType::Int,
            HirRvalue::SoaAppend {
                inst: inst.id,
                unwind_drops,
            },
        );
        self.consume_or_drop_temp(&inst);
        Ok(LoweredVal {
            id,
            ty: HirType::Int,
            own: Ownership::Scalar,
            is_null_sentinel: false,
            is_shared_borrow: false,
        })
    }

    fn lower_json_pack(&mut self, e: &Expr) -> Result<LoweredVal, CompileError> {
        let inst = self.lower_expr(e)?;
        let csv = self.shape_fields_csv(&inst, "jp")?;
        let csv_id = self.emit_let(HirType::Str, HirRvalue::StrConst(csv));
        let res_id = self.emit_let(
            HirType::Str,
            HirRvalue::RuntimeCall {
                op: RuntimeOp::JsonPack,
                args: vec![inst.id, csv_id],
            },
        );
        self.consume_or_drop_temp(&inst);
        let res = LoweredVal {
            id: res_id,
            ty: HirType::Str,
            own: Ownership::Owned,
            is_null_sentinel: false,
            is_shared_borrow: false,
        };
        self.push_live_owned_if_needed(&res);
        Ok(res)
    }

    fn lower_json_pack_row(&mut self, e: &Expr, idx_expr: &Expr) -> Result<LoweredVal, CompileError> {
        let inst = self.lower_expr(e)?;
        let idx = self.lower_expr(idx_expr)?;
        let csv = self.shape_fields_csv(&inst, "jpo")?;
        if idx.ty != HirType::Never && !HirType::Int.accepts(&idx.ty) {
            eprintln!("note: jpo index must be int, got {}", idx.ty.name());
            return Err(self.err("E024"));
        }
        let csv_id = self.emit_let(HirType::Str, HirRvalue::StrConst(csv));
        let res_id = self.emit_let(
            HirType::Str,
            HirRvalue::RuntimeCall {
                op: RuntimeOp::JsonPackRow,
                args: vec![inst.id, csv_id, idx.id],
            },
        );
        self.consume_or_drop_temp(&idx);
        self.consume_or_drop_temp(&inst);
        let res = LoweredVal {
            id: res_id,
            ty: HirType::Str,
            own: Ownership::Owned,
            is_null_sentinel: false,
            is_shared_borrow: false,
        };
        self.push_live_owned_if_needed(&res);
        Ok(res)
    }

    fn lower_json_pack_rows(&mut self, e: &Expr) -> Result<LoweredVal, CompileError> {
        let inst = self.lower_expr(e)?;
        let csv = self.shape_fields_csv(&inst, "jpa")?;
        let csv_id = self.emit_let(HirType::Str, HirRvalue::StrConst(csv));
        let res_id = self.emit_let(
            HirType::Str,
            HirRvalue::RuntimeCall {
                op: RuntimeOp::JsonPackRows,
                args: vec![inst.id, csv_id],
            },
        );
        self.consume_or_drop_temp(&inst);
        let res = LoweredVal {
            id: res_id,
            ty: HirType::Str,
            own: Ownership::Owned,
            is_null_sentinel: false,
            is_shared_borrow: false,
        };
        self.push_live_owned_if_needed(&res);
        Ok(res)
    }

    fn lower_json_unpack(&mut self, e: &Expr, shape_name: &str) -> Result<LoweredVal, CompileError> {
        let json = self.lower_expr(e)?;
        self.expect_text(&json, "ju (JSON unpack)", e)?;
        let csv = typed_fields_csv(&self.env.shapes, &self.env.shape_types, shape_name)
            .ok_or_else(|| self.err("E006"))?;
        let csv_id = self.emit_let(HirType::Str, HirRvalue::StrConst(csv));
        let ty = HirType::Shape(shape_name.to_string());
        let res_id = self.emit_let(
            ty.clone(),
            HirRvalue::RuntimeCall {
                op: RuntimeOp::JsonUnpack,
                args: vec![json.id, csv_id],
            },
        );
        self.consume_or_drop_temp(&json);
        let res = LoweredVal {
            id: res_id,
            ty,
            own: Ownership::Owned,
            is_null_sentinel: false,
            is_shared_borrow: false,
        };
        self.push_live_owned_if_needed(&res);
        Ok(res)
    }

    fn lower_join(&mut self, left: &Expr, right: &Expr, key: &str, out: &str) -> Result<LoweredVal, CompileError> {
        let l = self.lower_expr(left)?;
        let r = self.lower_expr(right)?;
        let shape_info = |v: &LoweredVal, which: &str| -> Result<(Vec<String>, Vec<FieldType>), CompileError> {
            if let HirType::Shape(ref s) = v.ty {
                if let (Some(f), Some(t)) = (self.env.shapes.get(s), self.env.shape_types.get(s)) {
                    return Ok((f.clone(), t.clone()));
                }
            }
            eprintln!(
                "note: jn cannot tell the shape of the {} input; bind it from N, ju, db query, db get, jn or a function returning one",
                which
            );
            Err(self.err("E027"))
        };
        let (lf, lt) = shape_info(&l, "left")?;
        let (rf, rt) = shape_info(&r, "right")?;
        let of = self.env.shapes.get(out).cloned().ok_or_else(|| {
            eprintln!("note: jn output shape '{}' is not declared", out);
            self.err("E027")
        })?;
        let ot = self
            .env
            .shape_types
            .get(out)
            .cloned()
            .unwrap_or_else(|| vec![FieldType::Int; of.len()]);
        let plan = join_plan(&lf, &lt, &rf, &rt, key, &of, &ot).map_err(|e| {
            eprintln!("note: {}", e);
            self.err("E027")
        })?;
        let lk_id = self.emit_let(HirType::Int, HirRvalue::IntConst(plan.left_key as i64));
        let rk_id = self.emit_let(HirType::Int, HirRvalue::IntConst(plan.right_key as i64));
        let plan_id = self.emit_let(HirType::Str, HirRvalue::StrConst(plan.encode()));
        let ty = HirType::Shape(out.to_string());
        let res_id = self.emit_let(
            ty.clone(),
            HirRvalue::RuntimeCall {
                op: RuntimeOp::ShapeJoin,
                args: vec![l.id, r.id, lk_id, rk_id, plan_id],
            },
        );
        self.consume_or_drop_temp(&l);
        self.consume_or_drop_temp(&r);
        let res = LoweredVal {
            id: res_id,
            ty,
            own: Ownership::Owned,
            is_null_sentinel: false,
            is_shared_borrow: false,
        };
        self.push_live_owned_if_needed(&res);
        Ok(res)
    }

    fn lower_soa_map(
        &mut self,
        inst_expr: &Expr,
        field_name: &str,
        func_expr: &Expr,
    ) -> Result<LoweredVal, CompileError> {
        let inst = self.lower_expr(inst_expr)?;
        let HirType::Shape(ref shape_name) = inst.ty else {
            return Err(self.err("E006"));
        };
        let fields = self.env.shapes.get(shape_name).ok_or_else(|| self.err("E006"))?;
        let Some(pos) = fields.iter().position(|f| f == field_name) else {
            eprintln!("note: shape '{}' has no field '{}'", shape_name, field_name);
            return Err(self.err("E007"));
        };
        let field_idx = pos + 1;
        let col_types: Vec<u8> = self
            .env
            .shape_types
            .get(shape_name)
            .map(|ts| ts.iter().copied().map(field_type_to_soa_col).collect())
            .unwrap_or_else(|| vec![crate::compiler::hir::SOA_COL_INT; fields.len()]);
        let Expr::Identifier(name) = func_expr else {
            return Err(self.err_msg("E012", "map expects a named function identifier"));
        };
        let Some(&fn_arity) = self.env.functions.get(name) else {
            return Err(self.err("E010"));
        };
        let resolved = self.env.resolve_func_name(name);
        if self.env.templates.contains_key(&resolved) || self.env.templates.contains_key(name) {
            return Err(self.err_msg(
                "E024",
                format!("map callback '{}' cannot be an expand template", name),
            ));
        }
        if fn_arity != 1 {
            return Err(self.err_msg(
                "E024",
                format!("map callback '{}' must take 1 parameter, got {}", name, fn_arity),
            ));
        }
        let field_ft = self
            .env
            .shape_types
            .get(shape_name)
            .and_then(|ts| ts.get(pos))
            .copied()
            .unwrap_or(FieldType::Int);
        let field_hir = HirType::from_field_type(field_ft);
        if let Some(ptys) = self.env.lookup_param_types(name, &resolved) {
            if ptys.len() != 1 {
                return Err(self.err_msg(
                    "E024",
                    format!("map callback '{}' must take 1 parameter, got {}", name, ptys.len()),
                ));
            }
            let p_hir = HirType::from_param_type(&ptys[0]);
            let arg_ok = p_hir.accepts(&field_hir)
                || (p_hir.is_f64() && matches!(field_hir, HirType::Int | HirType::Money | HirType::Bool))
                || (field_hir.is_f64() && matches!(p_hir, HirType::Int | HirType::Money | HirType::Bool));
            if !arg_ok {
                return Err(self.err_msg(
                    "E024",
                    format!(
                        "map callback '{}' parameter is {}, incompatible with field '{}' ({})",
                        name,
                        p_hir.name(),
                        field_name,
                        field_hir.name()
                    ),
                ));
            }
        }
        if let Some(ret_pt) = self.env.lookup_return_type(name, &resolved) {
            let r_hir = HirType::from_param_type(ret_pt);
            let ret_ok = field_hir.accepts(&r_hir)
                || (field_hir.is_f64() && matches!(r_hir, HirType::Int | HirType::Money | HirType::Bool))
                || (r_hir.is_f64() && matches!(field_hir, HirType::Int | HirType::Money | HirType::Bool));
            if !ret_ok {
                return Err(self.err_msg(
                    "E024",
                    format!(
                        "map callback '{}' returns {}, incompatible with field '{}' ({})",
                        name,
                        r_hir.name(),
                        field_name,
                        field_hir.name()
                    ),
                ));
            }
        }
        let func_name = Some(resolved);

        let unwind_drops = self.live_owned.clone();
        let res_id = self.emit_let(
            inst.ty.clone(),
            HirRvalue::SoaMap(Box::new(HirSoaMap {
                inst: inst.id,
                col_types,
                field_idx,
                func_name,
                unwind_drops,
                kernel: None,
            })),
        );
        let res = LoweredVal {
            id: res_id,
            ty: inst.ty.clone(),
            own: Ownership::Owned,
            is_null_sentinel: false,
            is_shared_borrow: false,
        };
        self.push_live_owned_if_needed(&res);
        self.consume_or_drop_temp(&inst);
        Ok(res)
    }

    fn lower_soa_filter(&mut self, inst_expr: &Expr, func_expr: &Expr) -> Result<LoweredVal, CompileError> {
        let inst = self.lower_expr(inst_expr)?;
        let HirType::Shape(ref shape_name) = inst.ty else {
            return Err(self.err("E006"));
        };
        let fields = self.env.shapes.get(shape_name).ok_or_else(|| self.err("E006"))?;
        let col_types: Vec<u8> = self
            .env
            .shape_types
            .get(shape_name)
            .map(|ts| ts.iter().copied().map(field_type_to_soa_col).collect())
            .unwrap_or_else(|| vec![crate::compiler::hir::SOA_COL_INT; fields.len()]);
        let Expr::Identifier(name) = func_expr else {
            return Err(self.err_msg("E012", "flt expects a named function identifier"));
        };
        let Some(&fn_arity) = self.env.functions.get(name) else {
            return Err(self.err("E010"));
        };
        let resolved = self.env.resolve_func_name(name);
        if self.env.templates.contains_key(&resolved) || self.env.templates.contains_key(name) {
            return Err(self.err_msg(
                "E024",
                format!("flt predicate '{}' cannot be an expand template", name),
            ));
        }
        if fn_arity != fields.len() {
            return Err(self.err_msg(
                "E024",
                format!(
                    "flt predicate '{}' must take {} parameters for shape '{}', got {}",
                    name,
                    fields.len(),
                    shape_name,
                    fn_arity
                ),
            ));
        }
        if let Some(ptys) = self.env.lookup_param_types(name, &resolved) {
            if ptys.len() != fields.len() {
                return Err(self.err_msg(
                    "E024",
                    format!(
                        "flt predicate '{}' must take {} parameters for shape '{}', got {}",
                        name,
                        fields.len(),
                        shape_name,
                        ptys.len()
                    ),
                ));
            }
            if let Some(ftypes) = self.env.shape_types.get(shape_name) {
                for (idx, (pt, &ft)) in ptys.iter().zip(ftypes.iter()).enumerate() {
                    let p_hir = HirType::from_param_type(pt);
                    let c_hir = HirType::from_field_type(ft);
                    let ok = p_hir.accepts(&c_hir)
                        || (p_hir.is_f64() && matches!(c_hir, HirType::Int | HirType::Money | HirType::Bool))
                        || (c_hir.is_f64() && matches!(p_hir, HirType::Int | HirType::Money | HirType::Bool));
                    if !ok {
                        return Err(self.err_msg(
                            "E024",
                            format!(
                                "flt predicate '{}' parameter {} ({}) is incompatible with field '{}' ({})",
                                name,
                                idx + 1,
                                p_hir.name(),
                                fields[idx],
                                c_hir.name()
                            ),
                        ));
                    }
                }
            }
        }
        if let Some(ret_pt) = self.env.lookup_return_type(name, &resolved) {
            let r_hir = HirType::from_param_type(ret_pt);
            if !matches!(r_hir, HirType::Int | HirType::Bool | HirType::Money) {
                return Err(self.err_msg(
                    "E024",
                    format!("flt predicate '{}' must return bool/int, got {}", name, r_hir.name()),
                ));
            }
        }
        let pred_name = Some(resolved);

        let unwind_drops = self.live_owned.clone();
        let res_id = self.emit_let(
            inst.ty.clone(),
            HirRvalue::SoaFilter(Box::new(HirSoaFilter {
                inst: inst.id,
                col_types,
                pred_name,
                unwind_drops,
            })),
        );
        let res = LoweredVal {
            id: res_id,
            ty: inst.ty.clone(),
            own: Ownership::Owned,
            is_null_sentinel: false,
            is_shared_borrow: false,
        };
        self.push_live_owned_if_needed(&res);
        self.consume_or_drop_temp(&inst);
        Ok(res)
    }

    fn lower_apply(&mut self, func_expr: &Expr, args: &[Expr]) -> Result<LoweredVal, CompileError> {
        let Expr::Identifier(name) = func_expr else {
            if let Expr::DeBruijn(idx) = func_expr {
                let local_name = self
                    .bindings
                    .len()
                    .checked_sub(1 + *idx)
                    .and_then(|i| self.bindings.get(i))
                    .and_then(|b| b.name.as_deref());
                if let Some(local_name) = local_name {
                    return Err(self.err_msg(
                        "E012",
                        format!(
                            "cannot call '{}': '{}' is bound to a local value (only named functions can be called with '@')",
                            local_name, local_name
                        ),
                    ));
                }
                return Err(self.err_msg(
                    "E012",
                    "cannot call a local value (only named functions can be called with '@')",
                ));
            }
            return Err(self.err_msg(
                "E012",
                "only named function calls are supported in '@'",
            ));
        };
        let Some(&expected_arity) = self.env.functions.get(name) else {
            return Err(self.err_msg("E010", format!("unknown function '{}' (not defined or imported)", name)));
        };
        let resolved = self.env.resolve_func_name(name);
        if args.len() != expected_arity {
            let noun = if expected_arity == 1 { "argument" } else { "arguments" };
            let sig = match self.env.format_call_signature(name, &resolved) {
                Some(s) => format!(" ({})", s),
                None => String::new(),
            };
            return Err(self.err_msg(
                "E024",
                format!(
                    "'{}' takes {} {}{}; called with @{}",
                    name,
                    expected_arity,
                    noun,
                    sig,
                    args.len()
                ),
            ));
        }
        if self.env.db_helpers.contains(name) {
            self.verify_db_helper(name, args)?;
        }
        let is_db_mod = self.env.imports.get(name).is_some_and(|m| m == "db");
        let is_db_query = name == "query" && is_db_mod;
        let is_db_call = (name == "query" || name == "exec") && is_db_mod;
        let params_idx = if name == "query" { 3 } else { 2 };
        if is_db_call && args.len() == params_idx + 1 {
            if let Some(Expr::String(sql)) = args.get(1) {
                let shape = self.peek_ast_shape(&args[params_idx]);
                let fields = shape
                    .as_ref()
                    .and_then(|s| self.env.shapes.get(s))
                    .cloned()
                    .unwrap_or_default();
                let known = shape.as_deref().map(|s| (s, fields.as_slice()));
                if let Err(e) = sql_params::resolve(sql, known, self.env.shapes.iter()) {
                    return Err(self.err_msg("E025", e));
                }
            }
        }

        // Rewrite DB helper SQL / column-list string args before lowering operands.
        let effective_args = self.rewrite_db_args(name, args, is_db_mod, is_db_query, is_db_call, params_idx);

        // Lower arguments left-to-right deterministically.
        let lowered_args = self.lower_call_args(&effective_args)?;

        // Type-check lowered arguments against callee parameter types (E024).
        if let Some(types) = self.env.lookup_param_types(name, &resolved) {
            self.check_call_arg_types(name, args, &lowered_args, types)?;
        }

        // Enforce E032: concurrent tasks cannot pass captured outer Shapes to mutating functions.
        if self.in_concurrent_task {
            let mut_flags = self
                .env
                .fn_mutates_shape_param
                .get(name)
                .or_else(|| self.env.fn_mutates_shape_param.get(&resolved));
            if let Some(flags) = mut_flags {
                for (i, (arg_val, &mutates)) in lowered_args.iter().zip(flags.iter()).enumerate() {
                    if mutates && arg_val.is_shared_borrow {
                        return Err(self.err_msg(
                            "E032",
                            format!(
                                "cannot pass captured outer shape as parameter {} to mutating function '{}' inside concurrent task",
                                i + 1,
                                name
                            ),
                        ));
                    }
                }
            }
        }

        // Inline template expansion (`expand` parameters)
        if let Some((params, body)) = self.env.templates.get(&resolved).cloned() {
            let ret_param_ty = self.env.lookup_return_type(name, &resolved).cloned();
            return self.expand_template_call(name, &params, &body, ret_param_ty.as_ref(), lowered_args);
        }

        // Determine return type and ownership
        let ret_param_ty = self
            .env
            .lookup_return_type(name, &resolved)
            .cloned()
            .unwrap_or(ParamType::Kind(FieldType::Int));
        let ret_ty = if is_db_query || (is_db_mod && name == "get" && args.len() == 4) {
            if let Some(Expr::String(s)) = args.get(2) {
                HirType::Shape(s.clone())
            } else {
                HirType::from_param_type(&ret_param_ty)
            }
        } else {
            HirType::from_param_type(&ret_param_ty)
        };

        let is_ffi = self.env.is_ffi(name);
        let param_decls = self.env.lookup_param_types(name, &resolved).map(|s| s.to_vec());

        if is_ffi {
            return self.emit_ffi_call(&resolved, ret_ty, lowered_args, param_decls.as_deref());
        }

        // User / llmlang function call
        let any_shared_arg = self.in_concurrent_task && lowered_args.iter().any(|a| a.is_shared_borrow);
        let mut arg_ids = Vec::with_capacity(lowered_args.len());
        let mut drop_after: Vec<LoweredVal> = Vec::new();

        let callee_readonly = self
            .env
            .fn_readonly_params
            .get(name)
            .or_else(|| self.env.fn_readonly_params.get(&resolved));

        for (i, val) in lowered_args.into_iter().enumerate() {
            let want = param_decls.as_ref().and_then(|v| v.get(i));
            let is_readonly = callee_readonly.and_then(|v| v.get(i)).copied().unwrap_or(false);
            if let Some(want_ty) = want {
                if want_ty.callee_drops() && !is_readonly {
                    let owned = self.coerce_to_owned(val);
                    if owned.own == Ownership::Owned {
                        self.remove_live_owned(owned.id);
                    }
                    arg_ids.push(owned.id);
                    continue;
                }
                let coerced = self.coerce_for_param(val.clone(), want_ty);
                if val.own == Ownership::Owned {
                    drop_after.push(val);
                }
                arg_ids.push(coerced.id);
            } else {
                if val.own == Ownership::Owned {
                    drop_after.push(val.clone());
                }
                arg_ids.push(val.id);
            }
        }

        let unwind_drops = self.live_owned.clone();
        let call_id = self.emit_let(
            ret_ty.clone(),
            HirRvalue::Call(Box::new(HirCall {
                callee: resolved,
                args: arg_ids,
                is_ffi: false,
                unwind_drops,
            })),
        );
        for val in &drop_after {
            self.consume_or_drop_temp(val);
        }
        let res_own = if ret_ty.is_refcounted() {
            Ownership::Owned
        } else {
            Ownership::Scalar
        };
        let is_shared_borrow = any_shared_arg && ret_ty.is_shape();
        let res = LoweredVal {
            id: call_id,
            ty: ret_ty,
            own: res_own,
            is_null_sentinel: false,
            is_shared_borrow,
        };
        self.push_live_owned_if_needed(&res);
        Ok(res)
    }

    fn rewrite_db_args(
        &self,
        name: &str,
        args: &[Expr],
        is_db_mod: bool,
        is_db_query: bool,
        is_db_call: bool,
        params_idx: usize,
    ) -> Vec<Expr> {
        let db_helper = is_db_mod
            && ((name == "insert" && args.len() == 3) || (name == "get" && args.len() == 4));
        let mut effective_args = Vec::with_capacity(args.len());
        for (i, arg) in args.iter().enumerate() {
            let final_arg = if db_helper && (i == 1 || (i == 2 && name == "get")) {
                let fields_of = |e: &Expr| {
                    self.peek_ast_shape(e)
                        .and_then(|s| self.env.shapes.get(&s).cloned())
                        .unwrap_or_default()
                };
                match (name, i, &args[1], &args[2]) {
                    ("insert", 1, Expr::String(table), rows) => {
                        Expr::String(insert_sql(table, &fields_of(rows)))
                    }
                    ("get", 1, Expr::String(table), Expr::String(out)) => {
                        let out_fields = self.env.shapes.get(out).cloned().unwrap_or_default();
                        Expr::String(get_sql(table, &out_fields, &fields_of(&args[3])))
                    }
                    ("get", 2, _, Expr::String(out)) => Expr::String(
                        typed_fields_csv(&self.env.shapes, &self.env.shape_types, out)
                            .unwrap_or_default(),
                    ),
                    _ => arg.clone(),
                }
            } else if is_db_call && i == 1 && args.len() == params_idx + 1 {
                match arg {
                    Expr::String(sql) => {
                        let shape = self.peek_ast_shape(&args[params_idx]);
                        let fields = shape
                            .as_ref()
                            .and_then(|s| self.env.shapes.get(s))
                            .cloned()
                            .unwrap_or_default();
                        let known = shape.as_deref().map(|s| (s, fields.as_slice()));
                        match sql_params::resolve(sql, known, self.env.shapes.iter()) {
                            Ok(Some(rewritten)) => Expr::String(rewritten),
                            _ => arg.clone(),
                        }
                    }
                    _ => arg.clone(),
                }
            } else if is_db_query && i == 2 {
                if let Expr::String(shape_name) = arg {
                    if let Some(csv) = typed_fields_csv(
                        &self.env.shapes,
                        &self.env.shape_types,
                        shape_name,
                    ) {
                        Expr::String(csv)
                    } else {
                        arg.clone()
                    }
                } else {
                    arg.clone()
                }
            } else {
                arg.clone()
            };
            effective_args.push(final_arg);
        }
        effective_args
    }

    fn lower_call_args(&mut self, effective_args: &[Expr]) -> Result<Vec<LoweredVal>, CompileError> {
        let mut lowered_args = Vec::with_capacity(effective_args.len());
        for arg in effective_args {
            lowered_args.push(self.lower_expr(arg)?);
        }
        Ok(lowered_args)
    }

    fn check_call_arg_types(
        &self,
        name: &str,
        args: &[Expr],
        lowered_args: &[LoweredVal],
        types: &[ParamType],
    ) -> Result<(), CompileError> {
        for (i, ((arg_val, arg_ast), want)) in lowered_args
            .iter()
            .zip(args.iter())
            .zip(types.iter())
            .enumerate()
        {
            let want_hir = HirType::from_param_type(want);
            if arg_val.is_null_sentinel && want.returns_ptr() {
                continue;
            }
            if arg_val.is_null_sentinel && matches!(want, ParamType::Fn) && name == "set_guard_deny" {
                continue;
            }
            let arg_line = self
                .env
                .expr_lines
                .get(&(arg_ast as *const Expr as usize))
                .copied()
                .unwrap_or(self.current_line);
            if matches!(want, ParamType::Fn) {
                if let HirType::FnRef(target) = &arg_val.ty {
                    let final_name = self.env.resolve_func_name(target);
                    if self.env.templates.contains_key(&final_name) || self.env.templates.contains_key(target) {
                        return Err(CompileError::with_message(
                            "E024",
                            format!(
                                "parameter {} of '{}' cannot be expand template '{}'",
                                i + 1,
                                name,
                                target
                            ),
                            &self.env.filename,
                            arg_line,
                        ));
                    }
                    if name == "serve_rt" || name == "set_guard_deny" {
                        let bad_sig = match (
                            self.env.lookup_param_types(target, &final_name),
                            self.env.lookup_return_type(target, &final_name),
                        ) {
                            (Some(params), Some(ret)) => {
                                params != [ParamType::Handle]
                                    || !matches!(ret, ParamType::Kind(FieldType::Int))
                            }
                            _ => false,
                        };
                        if bad_sig {
                            return Err(CompileError::with_message(
                                "E024",
                                format!(
                                    "parameter {} of '{}' requires callback '(handle) -> int'; '{}' has incompatible signature",
                                    i + 1,
                                    name,
                                    target
                                ),
                                &self.env.filename,
                                arg_line,
                            ));
                        }
                    }
                    continue;
                }
            }
            if matches!(want, ParamType::AnyShape) {
                if !arg_val.ty.is_shape() {
                    return Err(CompileError::with_message(
                        "E024",
                        format!("parameter {} of '{}' expects a shape instance; got {}", i + 1, name, arg_val.ty.name()),
                        &self.env.filename,
                        arg_line,
                    ));
                }
                continue;
            }
            if arg_val.ty != HirType::Never && !want_hir.accepts(&arg_val.ty) {
                let msg = match (want, &arg_val.ty) {
                    (ParamType::Kind(want_k), HirType::Shape(shape)) => format!(
                        "parameter {} of '{}' expects {}; got {} instance",
                        i + 1,
                        name,
                        want_k.name(),
                        shape
                    ),
                    (ParamType::Kind(want_k), _) => format!(
                        "parameter {} of '{}' expects {}; got {} ({})",
                        i + 1,
                        name,
                        want_k.name(),
                        arg_val.ty.name(),
                        crate::compiler::ast::display::PrettyExpr::new(arg_ast, 0)
                    ),
                    (ParamType::Handle, _) => format!(
                        "parameter {} of '{}' expects handle; got {} ({})",
                        i + 1,
                        name,
                        arg_val.ty.name(),
                        crate::compiler::ast::display::PrettyExpr::new(arg_ast, 0)
                    ),
                    (ParamType::Fn, _) => format!(
                        "parameter {} of '{}' expects fn; got {} ({})",
                        i + 1,
                        name,
                        arg_val.ty.name(),
                        crate::compiler::ast::display::PrettyExpr::new(arg_ast, 0)
                    ),
                    (ParamType::Shape(want_s), HirType::Shape(given_s)) => format!(
                        "parameter {} of '{}' expects {} instance; got {} instance",
                        i + 1,
                        name,
                        want_s,
                        given_s
                    ),
                    (ParamType::Shape(want_s), _) => format!(
                        "parameter {} of '{}' expects {} instance; got {}",
                        i + 1,
                        name,
                        want_s,
                        arg_val.ty.name()
                    ),
                    (ParamType::Chan(_), _) => format!(
                        "parameter {} of '{}' expects {}; got {}",
                        i + 1,
                        name,
                        want.name(),
                        arg_val.ty.name()
                    ),
                    (ParamType::AnyShape, _) => unreachable!(),
                };
                return Err(CompileError::with_message("E024", msg, &self.env.filename, arg_line));
            }
        }
        Ok(())
    }

    fn expand_template_call(
        &mut self,
        fn_name: &str,
        params: &[crate::compiler::ast::Param],
        body: &Expr,
        ret_param_ty: Option<&ParamType>,
        lowered_args: Vec<LoweredVal>,
    ) -> Result<LoweredVal, CompileError> {
        let saved_bindings_len = self.bindings.len();
        let saved_expand = self.expand_map.clone();
        for (param, val) in params.iter().zip(lowered_args.into_iter()) {
            if param.expand {
                self.expand_map.insert(param.name.clone(), self.bindings.len());
            }
            self.bindings.push(Binding {
                id: val.id,
                name: Some(param.name.clone()),
                ty: val.ty,
                own: val.own,
                state: VariableState::Available,
                is_captured: val.is_shared_borrow,
            });
        }
        let mut res = self.lower_expr(body)?;
        if let Some(want_ret) = ret_param_ty {
            let want_hir = HirType::from_param_type(want_ret);
            if res.ty != HirType::Never
                && !(res.is_null_sentinel && want_hir.is_pointer_like())
                && !want_hir.accepts(&res.ty)
            {
                self.bindings.truncate(saved_bindings_len);
                self.expand_map = saved_expand;
                return Err(self.err_msg(
                    "E024",
                    format!(
                        "template '{}' declares return type {}, but expanded body produces {}",
                        fn_name,
                        want_ret.name(),
                        res.ty.name()
                    ),
                ));
            }
        }
        let drained: Vec<Binding> = self.bindings.drain(saved_bindings_len..).collect();
        self.expand_map = saved_expand;
        for b in drained {
            if b.own == Ownership::Owned
                && b.state == VariableState::Available
                && b.ty.is_refcounted()
            {
                if res.ty == HirType::Never {
                    self.remove_live_owned(b.id);
                } else {
                    if res.own == Ownership::Borrowed && res.ty.is_refcounted() {
                        res = self.coerce_to_owned(res);
                    }
                    self.remove_live_owned(b.id);
                    self.emit_drop(b.id);
                }
            }
        }
        Ok(res)
    }

    fn emit_ffi_call(
        &mut self,
        resolved: &str,
        ret_ty: HirType,
        lowered_args: Vec<LoweredVal>,
        param_decls: Option<&[ParamType]>,
    ) -> Result<LoweredVal, CompileError> {
        let mut arg_ids = Vec::with_capacity(lowered_args.len());
        for (i, val) in lowered_args.iter().enumerate() {
            let coerced = if let Some(want) = param_decls.and_then(|v| v.get(i)) {
                self.coerce_for_param(val.clone(), want)
            } else {
                val.clone()
            };
            arg_ids.push(coerced.id);
        }
        let call_id = self.emit_let(
            ret_ty.clone(),
            HirRvalue::Call(Box::new(HirCall {
                callee: resolved.to_string(),
                args: arg_ids,
                is_ffi: true,
                unwind_drops: Vec::new(),
            })),
        );
        for val in &lowered_args {
            self.consume_or_drop_temp(val);
        }
        let res = LoweredVal {
            id: call_id,
            own: if ret_ty.is_refcounted() {
                Ownership::Owned
            } else {
                Ownership::Scalar
            },
            ty: ret_ty,
            is_null_sentinel: false,
            is_shared_borrow: false,
        };
        self.push_live_owned_if_needed(&res);
        Ok(res)
    }

    fn lower_io_read(&mut self, h: &Expr) -> Result<LoweredVal, CompileError> {
        let hv = self.lower_expr(h)?;
        if hv.is_null_sentinel {
            return Err(self.err_msg("E024", "( expects handle, got null 0 (use I io stdin)"));
        }
        if hv.ty != HirType::Never && !HirType::Handle.accepts(&hv.ty) {
            return Err(self.err_msg(
                "E024",
                format!(
                    "( expects handle, got {} ({})",
                    hv.ty.name(),
                    crate::compiler::ast::display::PrettyExpr::new(h, 0)
                ),
            ));
        }
        self.emit_runtime_owned(RuntimeOp::IoRead, vec![hv], HirType::DynRef)
    }

    fn lower_io_write(&mut self, h: &Expr, s: &Expr) -> Result<LoweredVal, CompileError> {
        let hv = self.lower_expr(h)?;
        if hv.is_null_sentinel {
            return Err(self.err_msg("E024", ") expects handle, got null 0 (use I io stdout / stderr)"));
        }
        if hv.ty != HirType::Never && !HirType::Handle.accepts(&hv.ty) {
            return Err(self.err_msg(
                "E024",
                format!(
                    ") expects handle, got {} ({})",
                    hv.ty.name(),
                    crate::compiler::ast::display::PrettyExpr::new(h, 0)
                ),
            ));
        }
        let sv = self.lower_expr(s)?;
        if sv.ty != HirType::Never && !HirType::Str.accepts(&sv.ty) {
            return Err(self.err_msg(
                "E024",
                format!(
                    ") expects str data, got {} ({})",
                    sv.ty.name(),
                    crate::compiler::ast::display::PrettyExpr::new(s, 0)
                ),
            ));
        }
        self.emit_runtime_scalar(RuntimeOp::IoWrite, vec![hv, sv], HirType::Int)
    }

    fn lower_money_op(&mut self, op: &Token, left: &Expr, right: &Expr) -> Result<LoweredVal, CompileError> {
        let lv = self.lower_expr(left)?;
        let rv = self.lower_expr(right)?;
        self.expect_not(&lv, &NOT_MONEY, "money arithmetic", left)?;
        self.expect_not(&rv, &NOT_MONEY, "money arithmetic", right)?;
        let unwind_drops = self.live_owned.clone();
        let res_id = match op {
            Token::Add | Token::Sub | Token::Mul | Token::Div => self.emit_let(
                HirType::Money,
                HirRvalue::MoneyOp {
                    op: op.clone(),
                    lhs: lv.id,
                    rhs: rv.id,
                    unwind_drops,
                },
            ),
            _ => return Err(self.err("E008")),
        };
        self.consume_or_drop_temp(&lv);
        self.consume_or_drop_temp(&rv);
        Ok(LoweredVal {
            id: res_id,
            ty: HirType::Money,
            own: Ownership::Scalar,
            is_null_sentinel: false,
            is_shared_borrow: false,
        })
    }

    fn lower_time_op(&mut self, op: &Token, left: &Expr, right: &Expr) -> Result<LoweredVal, CompileError> {
        let lv = self.lower_expr(left)?;
        let rv = self.lower_expr(right)?;
        let res_id = match op {
            Token::Add | Token::Sub => self.emit_let(
                HirType::Int,
                HirRvalue::TimeOp {
                    op: op.clone(),
                    lhs: lv.id,
                    rhs: rv.id,
                },
            ),
            _ => return Err(self.err("E008")),
        };
        self.consume_or_drop_temp(&lv);
        self.consume_or_drop_temp(&rv);
        Ok(LoweredVal {
            id: res_id,
            ty: HirType::Int,
            own: Ownership::Scalar,
            is_null_sentinel: false,
            is_shared_borrow: false,
        })
    }

    #[inline(never)]
    fn lower_channel_expr(&mut self, expr: &Expr) -> Result<LoweredVal, CompileError> {
        match expr {
            Expr::ChanNew(ty, cap_expr) => {
                if let Some(shape) = ty.referenced_shape() {
                    if !self.env.shapes.contains_key(shape) {
                        return Err(self.err_msg("E006", format!("unknown shape '{}' in chan type", shape)));
                    }
                }
                if let Expr::Integer(n) = &**cap_expr {
                    if !(1..=1_048_576).contains(n) {
                        return Err(self.err_msg(
                            "E031",
                            format!("channel capacity must be in 1..=1048576, got {}", n),
                        ));
                    }
                }
                let cap = self.lower_expr(cap_expr)?;
                if cap.ty != HirType::Never && (cap.ty.is_f64() || !HirType::Int.accepts(&cap.ty)) {
                    return Err(self.err_msg(
                        "E024",
                        format!("chan capacity expects int, got {}", cap.ty.name()),
                    ));
                }
                let elem_ty = HirType::from_param_type(ty);
                let elem_is_ref = elem_ty.is_refcounted();
                let unwind_drops = self.live_owned.clone();
                let id = self.emit_let(
                    HirType::Chan(Box::new(elem_ty.clone())),
                    HirRvalue::ChanNew {
                        cap: cap.id,
                        elem_is_ref,
                        unwind_drops,
                    },
                );
                let ch_ty = HirType::Chan(Box::new(elem_ty));
                let res = LoweredVal {
                    id,
                    ty: ch_ty,
                    own: Ownership::Owned,
                    is_null_sentinel: false,
                    is_shared_borrow: false,
                };
                self.push_live_owned_if_needed(&res);
                Ok(res)
            }
            Expr::ChanSend(ch_expr, val_expr) => self.lower_chan_send_common(ch_expr, val_expr, None),
            Expr::ChanSendTimeout(ch_expr, val_expr, ms_expr) => {
                self.lower_chan_send_common(ch_expr, val_expr, Some(ms_expr))
            }
            Expr::ChanRecv(ch_expr) => self.lower_chan_recv_common(ch_expr, None),
            Expr::ChanRecvTimeout(ch_expr, ms_expr) => {
                self.lower_chan_recv_common(ch_expr, Some(ms_expr))
            }
            Expr::ChanClose(ch_expr) => {
                let ch = self.lower_expr(ch_expr)?;
                if ch.ty != HirType::Never && !matches!(ch.ty, HirType::Chan(_)) {
                    return Err(self.err_msg(
                        "E024",
                        format!("cclose expects chan:<T>, got {}", ch.ty.name()),
                    ));
                }
                self.emit_runtime_scalar(RuntimeOp::ChanClose, vec![ch], HirType::Bool)
            }
            _ => unreachable!(),
        }
    }

    fn lower_chan_send_common(
        &mut self,
        ch_expr: &Expr,
        val_expr: &Expr,
        ms_expr: Option<&Expr>,
    ) -> Result<LoweredVal, CompileError> {
        let ch = self.lower_expr(ch_expr)?;
        let elem_ty = match &ch.ty {
            HirType::Chan(inner) => (**inner).clone(),
            HirType::Never => HirType::Int,
            other => {
                return Err(self.err_msg(
                    "E024",
                    format!(
                        "{} expects chan:<T>, got {}",
                        if ms_expr.is_some() { "csend_to" } else { "csend" },
                        other.name()
                    ),
                ));
            }
        };
        let mut val = self.lower_expr(val_expr)?;
        let type_ok = val.ty == HirType::Never
            || (val.is_null_sentinel && elem_ty.is_pointer_like())
            || (elem_ty.accepts(&val.ty) && !(val.ty.is_f64() && !elem_ty.is_f64()))
            || (elem_ty.is_f64() && matches!(val.ty, HirType::Int | HirType::Money | HirType::Bool));
        if !type_ok {
            return Err(self.err_msg(
                "E024",
                format!(
                    "{} on chan:{} cannot send value of type {}",
                    if ms_expr.is_some() { "csend_to" } else { "csend" },
                    elem_ty.name(),
                    val.ty.name()
                ),
            ));
        }
        if elem_ty.is_f64() && !val.ty.is_f64() && val.ty != HirType::Never {
            let conv = self.coerce_to_f64(val);
            val = LoweredVal {
                id: conv,
                ty: HirType::F64,
                own: Ownership::Scalar,
                is_null_sentinel: false,
                is_shared_borrow: false,
            };
        }
        let timeout_ms = if let Some(m) = ms_expr {
            let mv = self.lower_expr(m)?;
            if mv.ty != HirType::Never && (mv.ty.is_f64() || !HirType::Int.accepts(&mv.ty)) {
                return Err(self.err_msg(
                    "E024",
                    format!("csend_to timeout expects int ms, got {}", mv.ty.name()),
                ));
            }
            Some(mv.id)
        } else {
            None
        };

        if elem_ty.is_refcounted() && !val.is_null_sentinel && val.own != Ownership::Static {
            val = self.coerce_to_owned(val);
            if val.own == Ownership::Owned {
                self.remove_live_owned(val.id);
            }
        } else if val.own == Ownership::Owned {
            self.remove_live_owned(val.id);
        }

        let res_id = self.emit_let(
            HirType::Bool,
            HirRvalue::ChanSend {
                ch: ch.id,
                val: val.id,
                val_is_f64: elem_ty.is_f64(),
                timeout_ms,
            },
        );
        self.consume_or_drop_temp(&ch);
        Ok(LoweredVal {
            id: res_id,
            ty: HirType::Bool,
            own: Ownership::Scalar,
            is_null_sentinel: false,
            is_shared_borrow: false,
        })
    }

    fn lower_chan_recv_common(
        &mut self,
        ch_expr: &Expr,
        ms_expr: Option<&Expr>,
    ) -> Result<LoweredVal, CompileError> {
        let ch = self.lower_expr(ch_expr)?;
        let elem_ty = match &ch.ty {
            HirType::Chan(inner) => (**inner).clone(),
            HirType::Never => HirType::Int,
            other => {
                return Err(self.err_msg(
                    "E024",
                    format!(
                        "{} expects chan:<T>, got {}",
                        if ms_expr.is_some() { "crecv_to" } else { "crecv" },
                        other.name()
                    ),
                ));
            }
        };
        let timeout_ms = if let Some(m) = ms_expr {
            let mv = self.lower_expr(m)?;
            if mv.ty != HirType::Never && (mv.ty.is_f64() || !HirType::Int.accepts(&mv.ty)) {
                return Err(self.err_msg(
                    "E024",
                    format!("crecv_to timeout expects int ms, got {}", mv.ty.name()),
                ));
            }
            Some(mv.id)
        } else {
            None
        };
        let res_id = self.emit_let(
            elem_ty.clone(),
            HirRvalue::ChanRecv {
                ch: ch.id,
                result_is_f64: elem_ty.is_f64(),
                timeout_ms,
            },
        );
        self.consume_or_drop_temp(&ch);
        let own = if elem_ty.is_refcounted() {
            Ownership::Owned
        } else {
            Ownership::Scalar
        };
        let res = LoweredVal {
            id: res_id,
            ty: elem_ty,
            own,
            is_null_sentinel: false,
            is_shared_borrow: false,
        };
        self.push_live_owned_if_needed(&res);
        Ok(res)
    }
}
