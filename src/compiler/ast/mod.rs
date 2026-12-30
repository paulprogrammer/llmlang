use std::borrow::Cow;
pub mod display;
use crate::compiler::lexer::Token;

#[derive(Debug, PartialEq, Clone, serde::Serialize, serde::Deserialize)]
pub struct Param {
    pub name: String,
    pub expand: bool, // true if marked with a backtick (expand`)
    pub ty: ParamType,
}

/// Declared type of a function parameter, return value, or channel element:
/// a scalar/text kind, managed resource handle (`handle`), a shape (whose
/// instances are borrowed when passed to functions), a typed bounded channel
/// (`chan:<Elem>`), or internal `AnyShape` for polymorphic `db` builtins.
#[derive(Debug, PartialEq, Eq, Clone, serde::Serialize, serde::Deserialize)]
pub enum ParamType {
    Kind(FieldType),
    Handle,
    Fn,
    Shape(String),
    Chan(Box<ParamType>),
    AnyShape,
}

impl ParamType {
    /// `int`, `money`, `f64`, `bool`, `str`, `bytes`, `json`, `handle`,
    /// `chan:<elem>`, or a shape name (capitalized). None for anything else.
    pub fn parse(name: &str) -> Option<ParamType> {
        if let Some(elem_str) = name.strip_prefix("chan:") {
            let elem = ParamType::parse(elem_str)?;
            if matches!(elem, ParamType::Chan(_) | ParamType::AnyShape) {
                return None;
            }
            return Some(ParamType::Chan(Box::new(elem)));
        }
        if name == "handle" {
            return Some(ParamType::Handle);
        }
        if let Some(k) = FieldType::parse(name) {
            return Some(ParamType::Kind(k));
        }
        if name.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
            return Some(ParamType::Shape(name.to_string()));
        }
        None
    }

    /// Parses builtin `.llmi` parameter/return types, including internal `any_shape` and `fn`.
    pub fn parse_builtin(name: &str) -> Option<ParamType> {
        match name {
            "any_shape" => Some(ParamType::AnyShape),
            "fn" => Some(ParamType::Fn),
            _ => Self::parse(name),
        }
    }

    pub fn name(&self) -> Cow<'_, str> {
        match self {
            ParamType::Kind(k) => Cow::Borrowed(k.name()),
            ParamType::Handle => Cow::Borrowed("handle"),
            ParamType::Fn => Cow::Borrowed("fn"),
            ParamType::Shape(s) => Cow::Borrowed(s),
            ParamType::Chan(elem) => Cow::Owned(format!("chan:{}", elem.name())),
            ParamType::AnyShape => Cow::Borrowed("any_shape"),
        }
    }

    /// Returns the referenced declared shape name, including through `chan:<Shape>`.
    pub fn referenced_shape(&self) -> Option<&str> {
        match self {
            ParamType::Shape(s) => Some(s),
            ParamType::Chan(inner) => inner.referenced_shape(),
            _ => None,
        }
    }

    /// The callee owns (and drops) values of this type: runtime strings,
    /// byte buffers, managed handles, and typed channels. Numbers are not
    /// references; shape instances are borrowed from the caller.
    pub fn callee_drops(&self) -> bool {
        matches!(
            self,
            ParamType::Kind(FieldType::Str | FieldType::Bytes | FieldType::Json)
                | ParamType::Handle
                | ParamType::Chan(_)
        )
    }

    /// Whether a function returning this type yields a runtime pointer
    /// (string, bytes, managed handle, channel, or shape instance).
    pub fn returns_ptr(&self) -> bool {
        matches!(
            self,
            ParamType::Kind(FieldType::Str | FieldType::Bytes | FieldType::Json)
                | ParamType::Handle
                | ParamType::Chan(_)
                | ParamType::Shape(_)
                | ParamType::AnyShape
        )
    }

    pub fn is_f64(&self) -> bool {
        matches!(self, ParamType::Kind(FieldType::F64))
    }

    /// Whether a parameter or return position of type `self` accepts a value
    /// of type `given`.
    pub fn accepts(&self, given: &ParamType) -> bool {
        match (self, given) {
            (ParamType::Kind(w), ParamType::Kind(g)) => w.accepts(*g),
            (ParamType::Handle, ParamType::Handle) => true,
            (ParamType::Fn, ParamType::Fn) => true,
            (ParamType::Shape(w), ParamType::Shape(g)) => w == g,
            (ParamType::Chan(w), ParamType::Chan(g)) => w == g,
            (ParamType::AnyShape, ParamType::Shape(_) | ParamType::AnyShape) => true,
            _ => false,
        }
    }
}

impl Param {
    pub fn new(name: &str, ty: ParamType) -> Param {
        Param { name: name.to_string(), expand: false, ty }
    }

    pub fn kind(&self) -> Option<FieldType> {
        match &self.ty {
            ParamType::Kind(k) => Some(*k),
            _ => None,
        }
    }

    pub fn shape(&self) -> Option<&str> {
        match &self.ty {
            ParamType::Shape(s) => Some(s),
            _ => None,
        }
    }
}

/// Declared type of a shape field (`# Bill vendor:str cents:money`). Fields
/// without one stay untyped and accept any value.
#[derive(Debug, PartialEq, Eq, Clone, Copy, Hash, serde::Serialize, serde::Deserialize)]
pub enum FieldType {
    Int,
    Money,
    F64,
    Bool,
    Str,
    Bytes,
    Json,
}

impl FieldType {
    pub const NAMES: &'static str = "int, money, f64, bool, str, bytes, json";

    pub fn parse(name: &str) -> Option<FieldType> {
        match name {
            "int" => Some(FieldType::Int),
            "money" => Some(FieldType::Money),
            "f64" => Some(FieldType::F64),
            "bool" => Some(FieldType::Bool),
            "str" => Some(FieldType::Str),
            "bytes" => Some(FieldType::Bytes),
            "json" => Some(FieldType::Json),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            FieldType::Int => "int",
            FieldType::Money => "money",
            FieldType::F64 => "f64",
            FieldType::Bool => "bool",
            FieldType::Str => "str",
            FieldType::Bytes => "bytes",
            FieldType::Json => "json",
        }
    }

    /// Whether a value of kind `value` may be stored in a field of this
    /// type. Integers fit int, money (raw fixed-point units) and bool;
    /// comparison results (bool) fit int and bool; str and json interchange.
    pub fn accepts(self, value: FieldType) -> bool {
        use FieldType::*;
        match (self, value) {
            (a, b) if a == b => true,
            (Money, Int) | (Int, Money) => true,
            (Bool, Int) | (Int, Bool) => true,
            (Str, Json) | (Json, Str) => true,
            _ => false,
        }
    }
}

impl Expr {
    /// For `M tag val M tag2 val2 ... target`: the (tag, value) pairs from
    /// the outside in, and the target underneath.
    pub fn metadata_chain(&self) -> (Vec<(&str, &Expr)>, &Expr) {
        let mut tags = Vec::new();
        let mut cur = self;
        while let Expr::Metadata(tag, val, target) = cur {
            if let Expr::String(t) = &**tag {
                tags.push((t.as_str(), &**val));
            }
            cur = target;
        }
        (tags, cur)
    }

    /// The `M "otel"` span name in a metadata chain, if any.
    pub fn otel_span(&self) -> Option<String> {
        self.metadata_chain().0.into_iter().find_map(|(t, v)| match v {
            Expr::String(s) if t == "otel" => Some(s.clone()),
            _ => None,
        })
    }

    /// The `M "max_fork_depth"` limit in a metadata chain, if any.
    pub fn max_fork_depth(&self) -> Option<usize> {
        self.metadata_chain().0.into_iter().find_map(|(t, v)| match v {
            Expr::Integer(n) if t == "max_fork_depth" && *n > 0 => Some(*n as usize),
            _ => None,
        })
    }
}

#[derive(Debug, PartialEq, Clone, serde::Serialize, serde::Deserialize)]
pub struct FanExpr {
    pub limit: Box<Expr>,
    pub count: Box<Expr>,
    pub idx_name: String,
    pub task_body: Box<Expr>,
    pub acc_name: String,
    pub val_name: String,
    pub init: Box<Expr>,
    pub reduce_body: Box<Expr>,
}

#[derive(Debug, PartialEq, Clone, serde::Serialize, serde::Deserialize)]
pub enum Expr {
    Integer(i64),
    Float(f64),
    DeBruijn(usize),
    Identifier(String),
    BinaryOp(Token, Box<Expr>, Box<Expr>), // +, -, *, /
    Apply(Box<Expr>, Vec<Expr>),           // @ func arg1 arg2 ...
    Move(Box<Expr>),                       // > expr
    Borrow(Box<Expr>),                     // $ expr
    MutBorrow(Box<Expr>),                  // ~ expr
    Define(Box<(String, Vec<Param>, Box<Expr>, bool, ParamType)>), // : name:ret (args) body, exported?, ret_ty
    Shape(Box<(String, Vec<String>, bool, Vec<FieldType>)>), // # name field:type ..., exported?, field types
    New(String, Box<Expr>),                 // N shape_name count
    Get(Box<Expr>, String, Box<Expr>),      // G instance field index
    Set(Box<Expr>, String, Box<Expr>, Box<Expr>), // S instance field index value
    Append(Box<Expr>),                      // A instance (append zeroed row, return index)
    If(Box<Expr>, Box<Expr>, Box<Expr>),    // ? cond true_branch false_branch
    Expand(String),                         // ` name (reference to expand param)
    Let(String, Box<Expr>, Box<Expr>),      // L name val body
    Import(Box<(String, String, usize)>),   // I module_alias symbol_name arity
    String(String),
    Len(Box<Expr>),                         // sl expr
    Cat(Box<Expr>, Box<Expr>),              // sc left right
    Sub(Box<Expr>, Box<Expr>, Box<Expr>),   // ss string start length
    Loc(Box<Expr>, Box<Expr>),              // sf string pattern
    Reg(Box<Expr>, Box<Expr>),              // sr string regex
    Read(Box<Expr>),                        // ( handle
    Write(Box<Expr>, Box<Expr>),            // ) handle string
    Str(Box<Expr>),                         // str int
    Split(Box<Expr>, Box<Expr>, Box<Expr>), // sp string delim index
    TimeNow,                                // tn
    TimeNano,                               // tns
    TimeGet(Box<Expr>, Box<Expr>),          // tg T index
    TimeSet(Box<Expr>, Box<Expr>, Box<Expr>, Box<Expr>, Box<Expr>, Box<Expr>), // ts Y M D H m S
    Env(Box<Expr>),                         // env key
    Seq(Box<Expr>, Box<Expr>),              // . expr1 expr2
    Pack(Box<Expr>),                        // jp expr (Serialize / JSON pack)
    PackRow(Box<Expr>, Box<Expr>),          // jpo inst idx (Row-oriented single JSON object)
    PackRows(Box<Expr>),                    // jpa inst (Row-oriented JSON array of objects)
    Unpack(Box<Expr>, String),              // ju expr "Shape" (Deserialize / JSON unpack)
    Join(Box<(Box<Expr>, Box<Expr>, String, String)>), // jn left right "key" "Out" (inner equi-join)
    Metadata(Box<Expr>, Box<Expr>, Box<Expr>), // M tag value target
    OtelEmit(Box<Expr>, Box<Expr>, Box<Expr>, Box<Expr>), // oe type arg1 arg2 arg3
    Map(Box<Expr>, String, Box<Expr>),      // map inst "field" func
    Filter(Box<Expr>, Box<Expr>),           // flt inst func
    MoneyOp(Token, Box<Expr>, Box<Expr>),   // % op a b
    MoneyStr(Box<Expr>),                    // 💰str expr
    TimeOp(Token, Box<Expr>, Box<Expr>),    // tn op T seconds
    TimeZone,                               // tz
    Panic(Box<Expr>),                       // ! message
    Trap(Box<Expr>, Box<Expr>),             // ^ try fallback
    Return(Box<Expr>),                      // R expr
    Match(Box<Expr>, Vec<(Expr, Expr)>, Box<Expr>), // match scrutinee n [pat body]... default
    HttpClient(Box<Expr>, Box<Expr>, Box<Expr>), // http method url body
    HttpServer(Box<Expr>, Box<Expr>),       // srv op_code arg
    HttpHeader(Box<Expr>, Box<Expr>),       // hdr req header_name
    FileOpen(Box<Expr>, Box<Expr>),         // fo path mode
    Par(Box<Expr>, Vec<(String, Expr)>, Box<Expr>), // par limit N [name expr]... join_body
    Fan(Box<FanExpr>),
    ParMap(Box<Expr>, Box<Expr>, String, Box<Expr>), // pmap limit inst "field" func
    ChanNew(ParamType, Box<Expr>),                   // chan Type cap
    ChanSend(Box<Expr>, Box<Expr>),                  // csend ch val
    ChanSendTimeout(Box<Expr>, Box<Expr>, Box<Expr>), // csend_to ch val ms
    ChanRecv(Box<Expr>),                             // crecv ch
    ChanRecvTimeout(Box<Expr>, Box<Expr>),           // crecv_to ch ms
    ChanClose(Box<Expr>),                            // cclose ch
}
