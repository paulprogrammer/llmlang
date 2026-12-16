pub mod display;
use crate::compiler::lexer::Token;

#[derive(Debug, PartialEq, Clone, serde::Serialize, serde::Deserialize)]
pub struct Param {
    pub name: String,
    pub expand: bool, // true if marked with !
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
    Define(String, Vec<Param>, Box<Expr>, bool), // : name (args) body, exported?
    Shape(String, Vec<String>, bool, Vec<Option<FieldType>>), // # name field[:type] ..., exported?, field types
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
