pub mod display;
use crate::compiler::lexer::Token;

#[derive(Debug, PartialEq, Clone, serde::Serialize, serde::Deserialize)]
pub struct Param {
    pub name: String,
    pub expand: bool, // true if marked with a backtick (expand`)
    pub ty: ParamType,
}

/// Declared type of a function parameter or return value: a value kind (the
/// shape field types), a managed resource handle (`handle`), a shape, whose
/// instances are always borrowed, or internal `AnyShape` for polymorphic `db`
/// builtins.
#[derive(Debug, PartialEq, Eq, Clone, serde::Serialize, serde::Deserialize)]
pub enum ParamType {
    Kind(FieldType),
    Handle,
    Shape(String),
    AnyShape,
}

impl ParamType {
    /// `int`, `money`, `f64`, `bool`, `str`, `bytes`, `handle`, or a shape name
    /// (capitalized). None for anything else.
    pub fn parse(name: &str) -> Option<ParamType> {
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

    /// Parses builtin `.llmi` parameter/return types, including internal `any_shape`.
    pub fn parse_builtin(name: &str) -> Option<ParamType> {
        if name == "any_shape" {
            Some(ParamType::AnyShape)
        } else {
            Self::parse(name)
        }
    }

    pub fn name(&self) -> &str {
        match self {
            ParamType::Kind(k) => k.name(),
            ParamType::Handle => "handle",
            ParamType::Shape(s) => s,
            ParamType::AnyShape => "any_shape",
        }
    }

    /// The callee owns (and drops) values of this type: runtime strings,
    /// byte buffers, and managed handles. Numbers are not references; shape
    /// instances are borrowed from the caller.
    pub fn callee_drops(&self) -> bool {
        matches!(
            self,
            ParamType::Kind(FieldType::Str) | ParamType::Kind(FieldType::Bytes) | ParamType::Handle
        )
    }

    /// Whether a function returning this type yields a runtime pointer
    /// (string, bytes, managed handle, or shape instance).
    pub fn returns_ptr(&self) -> bool {
        matches!(
            self,
            ParamType::Kind(FieldType::Str)
                | ParamType::Kind(FieldType::Bytes)
                | ParamType::Handle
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
            (ParamType::Shape(w), ParamType::Shape(g)) => w == g,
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
}

impl FieldType {
    pub const NAMES: &'static str = "int, money, f64, bool, str, bytes";

    pub fn parse(name: &str) -> Option<FieldType> {
        match name {
            "int" => Some(FieldType::Int),
            "money" => Some(FieldType::Money),
            "f64" => Some(FieldType::F64),
            "bool" => Some(FieldType::Bool),
            "str" => Some(FieldType::Str),
            "bytes" => Some(FieldType::Bytes),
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
        }
    }

    /// Whether a value of kind `value` may be stored in a field of this
    /// type. Integers fit int, money (raw fixed-point units) and bool;
    /// comparison results (bool) fit int and bool.
    pub fn accepts(self, value: FieldType) -> bool {
        use FieldType::*;
        match (self, value) {
            (a, b) if a == b => true,
            (Money, Int) | (Int, Money) => true,
            (Bool, Int) | (Int, Bool) => true,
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
    Define(String, Vec<Param>, Box<Expr>, bool, ParamType), // : name:ret (args) body, exported?, ret_ty
    Shape(String, Vec<String>, bool, Vec<FieldType>), // # name field:type ..., exported?, field types
    New(String, Box<Expr>),                 // N shape_name count
    Get(Box<Expr>, String, Box<Expr>),      // G instance field index
    Set(Box<Expr>, String, Box<Expr>, Box<Expr>), // S instance field index value
    If(Box<Expr>, Box<Expr>, Box<Expr>),    // ? cond true_branch false_branch
    Expand(String),                         // ` name (reference to expand param)
    Let(String, Box<Expr>, Box<Expr>),      // L name val body
    Import(String, String, usize),          // I module_alias symbol_name arity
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
    Unpack(Box<Expr>, String),              // ju expr "Shape" (Deserialize / JSON unpack)
    Join(Box<Expr>, Box<Expr>, String, String), // jn left right "key" "Out" (inner equi-join)
    Metadata(Box<Expr>, Box<Expr>, Box<Expr>), // M tag value target
    OtelEmit(Box<Expr>, Box<Expr>, Box<Expr>, Box<Expr>), // oe type arg1 arg2 arg3
    Map(Box<Expr>, String, Box<Expr>),      // map inst "field" func
    Filter(Box<Expr>, Box<Expr>),           // flt inst func
    MoneyOp(Token, Box<Expr>, Box<Expr>),   // % op a b
    MoneyStr(Box<Expr>),                    // % str expr
    TimeOp(Token, Box<Expr>, Box<Expr>),    // tn op T seconds
    TimeZone,                               // tz
    Panic(Box<Expr>),                       // ! message
    Trap(Box<Expr>, Box<Expr>),             // ^ try fallback
    HttpClient(Box<Expr>, Box<Expr>, Box<Expr>), // http method url body
    HttpServer(Box<Expr>, Box<Expr>),       // srv op_code arg
    HttpHeader(Box<Expr>, Box<Expr>),       // hdr req header_name
    FileOpen(Box<Expr>, Box<Expr>),         // fo path mode
}

/// Shared shape-inference logic used by both codegen (`codegen/shape.rs`) and
/// semantic verification (`analysis/verify.rs`). `stack_shapes` is indexed
/// like the runtime stack: index 0 is the bottom, so a De Bruijn index of 0
/// refers to the last element. `fn_shapes` maps a user function to the shape
/// its result has (analysis::function_result_shapes).
pub fn infer_shape_from_stack(
    expr: &Expr,
    stack_shapes: &[Option<String>],
    fn_shapes: &std::collections::HashMap<String, String>,
) -> Option<String> {
    let empty = std::collections::HashMap::new();
    infer_shape_from_stack_with_expand(expr, stack_shapes, fn_shapes, &empty)
}

pub fn infer_shape_from_stack_with_expand(
    expr: &Expr,
    stack_shapes: &[Option<String>],
    fn_shapes: &std::collections::HashMap<String, String>,
    expand_map: &std::collections::HashMap<String, usize>,
) -> Option<String> {
    match expr {
        Expr::New(name, _) => Some(name.clone()),
        Expr::Unpack(_, name) | Expr::Join(_, _, _, name) => Some(name.clone()),
        Expr::Map(e, _, _) => infer_shape_from_stack_with_expand(e, stack_shapes, fn_shapes, expand_map),
        Expr::Filter(e, _) => infer_shape_from_stack_with_expand(e, stack_shapes, fn_shapes, expand_map),
        Expr::Expand(name) => expand_map
            .get(name)
            .and_then(|&idx| stack_shapes.get(idx).cloned().flatten()),
        Expr::DeBruijn(idx) => {
            if *idx < stack_shapes.len() {
                stack_shapes[stack_shapes.len() - 1 - idx].clone()
            } else {
                None
            }
        }
        Expr::Move(inner) | Expr::Borrow(inner) | Expr::MutBorrow(inner) => {
            infer_shape_from_stack_with_expand(inner, stack_shapes, fn_shapes, expand_map)
        }
        // `db query conn sql "Shape" params` and `db get` return rows of that shape.
        Expr::Apply(f, args) => match (&**f, args.get(2)) {
            (Expr::Identifier(name), Some(Expr::String(shape)))
                if name == "query" || (name == "get" && args.len() == 4) =>
            {
                Some(shape.clone())
            }
            (Expr::Identifier(name), _) => fn_shapes.get(name).cloned(),
            _ => None,
        },
        _ => None,
    }
}
