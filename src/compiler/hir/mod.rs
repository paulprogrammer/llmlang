use crate::compiler::ast::{FieldType, ParamType};
use crate::compiler::lexer::Token;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

pub mod lower;

pub const SOA_COL_INT: u8 = 0;
pub const SOA_COL_F64: u8 = 1;
pub const SOA_COL_STR: u8 = 2;
pub const SOA_COL_BYTES: u8 = 3;

pub fn field_type_to_soa_col(ft: FieldType) -> u8 {
    match ft {
        FieldType::F64 => SOA_COL_F64,
        FieldType::Str | FieldType::Json => SOA_COL_STR,
        FieldType::Bytes => SOA_COL_BYTES,
        FieldType::Int | FieldType::Money | FieldType::Bool => SOA_COL_INT,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LocalId(pub u32);

/// Deterministic static value type of every expression and binding in HIR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HirType {
    Int,
    Money,
    F64,
    Bool,
    Str,
    Bytes,
    Json,
    Handle,
    Shape(String),
    Chan(Box<HirType>),
    FnRef(String),
    /// Result of `(` (`Expr::Read`): either `str` (file/stdin) or `handle` (accepted HTTP request).
    DynRef,
    Never,
}

impl HirType {
    pub fn from_field_type(ft: FieldType) -> Self {
        match ft {
            FieldType::Int => HirType::Int,
            FieldType::Money => HirType::Money,
            FieldType::F64 => HirType::F64,
            FieldType::Bool => HirType::Bool,
            FieldType::Str => HirType::Str,
            FieldType::Bytes => HirType::Bytes,
            FieldType::Json => HirType::Json,
        }
    }

    pub fn from_param_type(pt: &ParamType) -> Self {
        match pt {
            ParamType::Kind(k) => Self::from_field_type(*k),
            ParamType::Handle => HirType::Handle,
            ParamType::Fn => HirType::FnRef(String::new()),
            ParamType::Shape(s) => HirType::Shape(s.clone()),
            ParamType::Chan(elem) => HirType::Chan(Box::new(Self::from_param_type(elem))),
            ParamType::AnyShape => HirType::Shape(String::new()),
        }
    }

    pub fn to_param_type(&self) -> Option<ParamType> {
        match self {
            HirType::Int => Some(ParamType::Kind(FieldType::Int)),
            HirType::Money => Some(ParamType::Kind(FieldType::Money)),
            HirType::F64 => Some(ParamType::Kind(FieldType::F64)),
            HirType::Bool => Some(ParamType::Kind(FieldType::Bool)),
            HirType::Str => Some(ParamType::Kind(FieldType::Str)),
            HirType::Bytes => Some(ParamType::Kind(FieldType::Bytes)),
            HirType::Json => Some(ParamType::Kind(FieldType::Json)),
            HirType::Handle => Some(ParamType::Handle),
            HirType::Shape(s) if s.is_empty() => Some(ParamType::AnyShape),
            HirType::Shape(s) => Some(ParamType::Shape(s.clone())),
            HirType::Chan(elem) => Some(ParamType::Chan(Box::new(elem.to_param_type()?))),
            HirType::FnRef(_) => Some(ParamType::Fn),
            HirType::DynRef | HirType::Never => None,
        }
    }

    pub fn is_f64(&self) -> bool {
        matches!(self, HirType::F64)
    }

    pub fn is_refcounted(&self) -> bool {
        matches!(
            self,
            HirType::Str
                | HirType::Bytes
                | HirType::Json
                | HirType::Handle
                | HirType::Shape(_)
                | HirType::Chan(_)
                | HirType::DynRef
        )
    }

    pub fn is_shape(&self) -> bool {
        matches!(self, HirType::Shape(_))
    }

    pub fn is_pointer_like(&self) -> bool {
        self.is_refcounted()
    }

    pub fn name(&self) -> Cow<'_, str> {
        match self {
            HirType::Int => Cow::Borrowed("int"),
            HirType::Money => Cow::Borrowed("money"),
            HirType::F64 => Cow::Borrowed("f64"),
            HirType::Bool => Cow::Borrowed("bool"),
            HirType::Str => Cow::Borrowed("str"),
            HirType::Bytes => Cow::Borrowed("bytes"),
            HirType::Json => Cow::Borrowed("json"),
            HirType::Handle => Cow::Borrowed("handle"),
            HirType::Shape(s) if s.is_empty() => Cow::Borrowed("any_shape"),
            HirType::Shape(s) => Cow::Borrowed(s),
            HirType::Chan(elem) => Cow::Owned(format!("chan:{}", elem.name())),
            HirType::FnRef(_) => Cow::Borrowed("fn"),
            HirType::DynRef => Cow::Borrowed("str|handle"),
            HirType::Never => Cow::Borrowed("never"),
        }
    }

    pub fn accepts(&self, given: &HirType) -> bool {
        match (self, given) {
            (HirType::Shape(w), HirType::Shape(g)) => w.is_empty() || w == g,
            (HirType::Handle, HirType::Handle) => true,
            (HirType::Chan(w), HirType::Chan(g)) => w == g,
            (HirType::Str, HirType::Json) | (HirType::Json, HirType::Str) => true,
            (HirType::Str | HirType::Json | HirType::Handle, HirType::DynRef) => true,
            (HirType::Money, HirType::Int) | (HirType::Int, HirType::Money) => true,
            (HirType::Bool, HirType::Int) | (HirType::Int, HirType::Bool) => true,
            (HirType::FnRef(_), HirType::FnRef(_)) => true,
            (a, b) if a == b => true,
            _ => false,
        }
    }
}

/// Ownership state of a lowered value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ownership {
    /// Non-pointer scalar value (`int`, `money`, `f64`, `bool`, `FnRef`, `Never`) or null `0`.
    Scalar,
    /// Immortal static string literal emitted by the compiler.
    Static,
    /// Borrowed reference whose lifetime is guaranteed by an active outer binding or container.
    Borrowed,
    /// Owned reference or SoA instance that must be consumed or explicitly dropped.
    Owned,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capture {
    pub outer: LocalId,
    pub inner: LocalId,
    pub ty: HirType,
    pub live: bool,
}

#[derive(Debug, Clone)]
pub struct HirParTask {
    pub num_locals: u32,
    pub body: HirBlock,
    pub result_ty: HirType,
    pub result_is_f64: bool,
    pub result_is_ref: bool,
}

#[derive(Debug, Clone)]
pub struct HirModule {
    pub shapes: Vec<HirShape>,
    pub imports: Vec<HirImport>,
    pub functions: Vec<HirFunction>,
    pub exported_templates: Vec<HirTemplateSig>,
}

#[derive(Debug, Clone)]
pub struct HirShape {
    pub name: String,
    pub fields: Vec<String>,
    pub types: Vec<FieldType>,
    pub exported: bool,
}

#[derive(Debug, Clone)]
pub struct HirImport {
    pub module: String,
    pub symbol: String,
    pub mangled_name: String,
    pub param_types: Vec<ParamType>,
    pub return_type: ParamType,
}

#[derive(Debug, Clone)]
pub struct HirTemplateSig {
    pub name: String,
    pub params: Vec<(String, ParamType)>,
    pub return_type: ParamType,
}

#[derive(Debug, Clone)]
pub struct HirParam {
    pub id: LocalId,
    pub name: String,
    pub ty: HirType,
    pub param_ty: ParamType,
}

#[derive(Debug, Clone)]
pub struct HirFunction {
    pub name: String,
    pub final_name: String,
    pub exported: bool,
    pub is_main: bool,
    pub line: usize,
    pub params: Vec<HirParam>,
    pub return_type: ParamType,
    pub hir_return_type: HirType,
    pub otel_span: Option<String>,
    pub num_locals: u32,
    pub body: HirBlock,
}

#[derive(Debug, Clone)]
pub struct HirBlock {
    pub stmts: Vec<HirStmt>,
    pub result: LocalId,
    pub result_ty: HirType,
}

impl HirBlock {
    pub fn has_early_return(&self) -> bool {
        self.stmts.iter().any(|stmt| match stmt {
            HirStmt::Return { .. } => true,
            HirStmt::Let { rvalue, .. } => rvalue.has_early_return(),
            HirStmt::Drop { .. } => false,
        })
    }
}

impl HirRvalue {
    pub fn has_early_return(&self) -> bool {
        match self {
            HirRvalue::If(b) => b.then_block.has_early_return() || b.else_block.has_early_return(),
            HirRvalue::Match(b) => {
                b.default_block.has_early_return()
                    || b.arms.iter().any(|arm| {
                        arm.body.has_early_return()
                            || arm.pat_stmts.iter().any(|s| match s {
                                HirStmt::Return { .. } => true,
                                HirStmt::Let { rvalue, .. } => rvalue.has_early_return(),
                                HirStmt::Drop { .. } => false,
                            })
                    })
            }
            _ => false,
        }
    }
}

#[derive(Debug, Clone)]
pub enum HirStmt {
    Let {
        id: LocalId,
        ty: HirType,
        rvalue: HirRvalue,
        line: usize,
    },
    Drop {
        local: LocalId,
    },
    Return {
        val: LocalId,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeOp {
    StrLen,
    StrCat,
    StrSub,
    StrLoc,
    StrReg,
    StrEq,
    BytesEq,
    StrSplit,
    IntToStr,
    FloatToStr,
    MoneyToStr,
    IoRead,
    IoWrite,
    FileOpen,
    EnvGet,
    TimeNow,
    TimeNano,
    TimeGet,
    TimeSet,
    TimeZone,
    HttpClient,
    HttpServer,
    HttpHeader,
    OtelEmit,
    AsyncHttp,
    JsonPack,
    JsonPackRow,
    JsonPackRows,
    JsonUnpack,
    ShapeJoin,
    ChanClose,
    ChanLen,
}

#[derive(Debug, Clone)]
pub struct HirMatchArm {
    pub pat_stmts: Vec<HirStmt>,
    pub pat_val: LocalId,
    pub pat_is_null: bool,
    pub pat_drop: Option<LocalId>,
    pub body: HirBlock,
}

#[derive(Debug, Clone)]
pub struct HirSoaMap {
    pub inst: LocalId,
    pub col_types: Vec<u8>,
    pub field_idx: usize,
    pub func_name: Option<String>,
    pub unwind_drops: Vec<LocalId>,
    pub kernel: Option<crate::compiler::analysis::compute::ComputeKernelIr>,
}

#[derive(Debug, Clone)]
pub struct HirSoaFilter {
    pub inst: LocalId,
    pub col_types: Vec<u8>,
    pub pred_name: Option<String>,
    pub unwind_drops: Vec<LocalId>,
}

#[derive(Debug, Clone)]
pub struct HirCall {
    pub callee: String,
    pub args: Vec<LocalId>,
    pub is_ffi: bool,
    pub unwind_drops: Vec<LocalId>,
}

#[derive(Debug, Clone)]
pub struct HirIf {
    pub cond: LocalId,
    pub then_block: HirBlock,
    pub else_block: HirBlock,
}

#[derive(Debug, Clone)]
pub struct HirMatch {
    pub scrutinee: LocalId,
    pub scrut_ty: HirType,
    pub drop_scrutinee: bool,
    pub arms: Vec<HirMatchArm>,
    pub default_block: HirBlock,
}

#[derive(Debug, Clone)]
pub struct HirTrap {
    pub captures: Vec<Capture>,
    pub try_num_locals: u32,
    pub try_block: HirBlock,
    pub fallback_num_locals: u32,
    pub fallback_block: HirBlock,
    pub result_is_f64: bool,
    pub unwind_drops: Vec<LocalId>,
}

#[derive(Debug, Clone)]
pub struct HirParScope {
    pub limit: LocalId,
    pub max_fork_depth: usize,
    pub captures: Vec<Capture>,
    pub tasks: Vec<HirParTask>,
    pub result_locals: Vec<LocalId>,
    pub unwind_drops: Vec<LocalId>,
}

#[derive(Debug, Clone)]
pub struct HirFanScope {
    pub limit: LocalId,
    pub count: LocalId,
    pub init: LocalId,
    pub max_fork_depth: usize,
    pub captures: Vec<Capture>,
    pub task_num_locals: u32,
    pub task_body: HirBlock,
    pub val_is_f64: bool,
    pub val_is_ref: bool,
    pub reduce_num_locals: u32,
    pub reduce_body: HirBlock,
    pub acc_is_f64: bool,
    pub acc_is_ref: bool,
    pub unwind_drops: Vec<LocalId>,
    pub pure_reduction: Option<crate::compiler::analysis::compute::ComputeReduction>,
}

#[derive(Debug, Clone)]
pub struct HirParMap {
    pub limit: LocalId,
    pub max_fork_depth: usize,
    pub inst: LocalId,
    pub col_types: Vec<u8>,
    pub field_idx: usize,
    pub func_name: String,
    pub unwind_drops: Vec<LocalId>,
}

#[derive(Debug, Clone)]
pub enum HirRvalue {
    IntConst(i64),
    FloatConst(f64),
    StrConst(String),
    FnRef(String),
    Use(LocalId),
    Dup(LocalId),
    IntToFloat(LocalId),
    ToInt(LocalId),
    IntBinOp {
        op: Token,
        lhs: LocalId,
        rhs: LocalId,
        unwind_drops: Vec<LocalId>,
    },
    FloatBinOp {
        op: Token,
        lhs: LocalId,
        rhs: LocalId,
    },
    MoneyOp {
        op: Token,
        lhs: LocalId,
        rhs: LocalId,
        unwind_drops: Vec<LocalId>,
    },
    TimeOp {
        op: Token,
        lhs: LocalId,
        rhs: LocalId,
    },
    RuntimeCall {
        op: RuntimeOp,
        args: Vec<LocalId>,
    },
    SoaNew {
        col_types: Vec<u8>,
        count: LocalId,
        unwind_drops: Vec<LocalId>,
    },
    SoaLen {
        inst: LocalId,
    },
    SoaGet {
        inst: LocalId,
        field_idx: u64,
        is_f64: bool,
        index: LocalId,
        unwind_drops: Vec<LocalId>,
    },
    SoaSet {
        inst: LocalId,
        field_idx: u64,
        is_f64: bool,
        is_ptr: bool,
        index: LocalId,
        val: LocalId,
        unwind_drops: Vec<LocalId>,
    },
    SoaAppend {
        inst: LocalId,
        unwind_drops: Vec<LocalId>,
    },
    SoaMap(Box<HirSoaMap>),
    SoaFilter(Box<HirSoaFilter>),
    Call(Box<HirCall>),
    If(Box<HirIf>),
    Match(Box<HirMatch>),
    Panic {
        msg: LocalId,
        unwind_drops: Vec<LocalId>,
    },
    Trap(Box<HirTrap>),
    ParScope(Box<HirParScope>),
    FanScope(Box<HirFanScope>),
    ParMap(Box<HirParMap>),
    ChanNew {
        cap: LocalId,
        elem_is_ref: bool,
        unwind_drops: Vec<LocalId>,
    },
    ChanSend {
        ch: LocalId,
        val: LocalId,
        val_is_f64: bool,
        timeout_ms: Option<LocalId>,
    },
    ChanRecv {
        ch: LocalId,
        result_is_f64: bool,
        timeout_ms: Option<LocalId>,
    },
}

#[derive(Debug, Clone)]
pub struct LowerOptions {
    pub filename: String,
    pub module_name: String,
    pub mangle_prefix: String,
    pub strip_tests: bool,
    pub ffi_modules: HashSet<String>,
    pub imported_params: HashMap<String, Vec<ParamType>>,
    pub imported_returns: HashMap<String, ParamType>,
    pub expr_lines: HashMap<usize, usize>,
    pub fn_lines: HashMap<String, usize>,
}

impl Default for LowerOptions {
    fn default() -> Self {
        Self {
            filename: "main.llm".to_string(),
            module_name: "main".to_string(),
            mangle_prefix: String::new(),
            strip_tests: false,
            ffi_modules: HashSet::new(),
            imported_params: HashMap::new(),
            imported_returns: HashMap::new(),
            expr_lines: HashMap::new(),
            fn_lines: HashMap::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::ast::{Expr, FanExpr, Param, ParamType};
    use crate::compiler::error::CompileError;
    use std::mem::size_of;

    #[test]
    fn compiler_core_type_size_bounds() {
        assert!(
            size_of::<CompileError>() <= size_of::<usize>(),
            "CompileError grew to {} bytes",
            size_of::<CompileError>()
        );
        assert!(
            size_of::<Token>() <= 32,
            "Token grew to {} bytes",
            size_of::<Token>()
        );
        assert!(
            size_of::<Expr>() <= 56,
            "Expr grew to {} bytes",
            size_of::<Expr>()
        );
        assert!(
            size_of::<HirRvalue>() <= 72,
            "HirRvalue grew to {} bytes",
            size_of::<HirRvalue>()
        );
        assert!(
            size_of::<HirStmt>() <= 120,
            "HirStmt grew to {} bytes",
            size_of::<HirStmt>()
        );
    }

    #[test]
    fn boxed_ast_and_token_preserve_serde_json_wire_format() {
        let tok_tn = Token::TypedName(Box::new(("id".into(), "int".into())));
        let json_tn = serde_json::to_string(&tok_tn).unwrap();
        assert_eq!(json_tn, r#"{"TypedName":["id","int"]}"#);
        assert_eq!(serde_json::from_str::<Token>(&json_tn).unwrap(), tok_tn);

        let expr_def = Expr::Define(Box::new((
            "f".into(),
            vec![Param::new("x", ParamType::Kind(FieldType::Int))],
            Box::new(Expr::Borrow(Box::new(Expr::Identifier("x".into())))),
            false,
            ParamType::Kind(FieldType::Int),
        )));
        let json_def = serde_json::to_string(&expr_def).unwrap();
        assert!(json_def.starts_with(r#"{"Define":["f",[{"name":"x""#), "{}", json_def);
        assert_eq!(serde_json::from_str::<Expr>(&json_def).unwrap(), expr_def);

        let expr_fan = Expr::Fan(Box::new(FanExpr {
            limit: Box::new(Expr::Integer(2)),
            count: Box::new(Expr::Integer(3)),
            idx_name: "i".into(),
            task_body: Box::new(Expr::Integer(1)),
            acc_name: "a".into(),
            val_name: "v".into(),
            init: Box::new(Expr::Integer(0)),
            reduce_body: Box::new(Expr::Integer(0)),
        }));
        let json_fan = serde_json::to_string(&expr_fan).unwrap();
        assert!(json_fan.starts_with(r#"{"Fan":{"limit":{"Integer":2}"#), "{}", json_fan);
        assert_eq!(serde_json::from_str::<Expr>(&json_fan).unwrap(), expr_fan);
    }
}
