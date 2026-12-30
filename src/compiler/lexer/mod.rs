#[derive(Debug, PartialEq, Clone, serde::Serialize, serde::Deserialize)]
pub enum Token {
    Apply(usize), // @ or @2, @3...
    Add,       // +
    Sub,       // -
    Mul,       // *
    Div,       // /
    Move,      // >
    Borrow,    // $
    MutBorrow, // ~
    Define,    // :
    Shape,     // #
    DeBruijn(usize), // ^0, ^1
    Question,  // ?
    Bang,      // `
    New,       // N
    Get,       // G
    Set,       // S
    Append,    // A
    Export,    // X
    Let,       // L
    Import,    // I
    Return,    // R
    Match,     // match
    Eq,        // =
    Lt,        // lt
    Gt,        // gt
    Ge,        // ge
    Le,        // le
    Ne,        // ne
    Dot,       // .
    BitAnd,    // &
    BitOr,     // |
    BitXor,    // xor
    String(String),
    Len,       // sl
    Cat,       // sc
    StrSub,    // ss
    OtelEmit(usize), // oe
    Loc,       // sf
    Reg,       // sr
    Read,      // (
    Write,     // )
    Str,       // str
    Split,     // sp
    Pack(usize), // jp (Pack/Unpack)
    PackRow,     // jpo inst idx (row-oriented single JSON object)
    PackRows,    // jpa inst (row-oriented JSON array of objects)
    Join, // jn left right "key" "Out"
    Map,       // map
    Filter,    // flt
    Par,       // par
    Fan,       // fan
    ParMap,    // pmap
    Chan,      // chan
    ChanSend,  // csend
    ChanSendTimeout, // csend_to
    ChanRecv,  // crecv
    ChanRecvTimeout, // crecv_to
    ChanClose, // cclose
    Money,     // 💰
    Rem,       // % (truncated remainder)
    Panic,     // !
    Trap,      // ^
    Guard,     // ?!
    LBracket,  // [
    RBracket,  // ]
    TimeNow,   // tn
    TimeNano,  // tns
    TimeZone,  // tz
    TimeGet,   // tg
    TimeSet,   // ts
    Metadata,  // M
    Env,       // env
    HttpClient, // http
    HttpServer, // srv
    FileOpen,   // fo
    Router,     // rt
    HttpHeader, // hdr
    Identifier(String),
    TypedName(Box<(String, String)>), // field:type, no spaces (shape/fn declarations)
    FieldAccess(Box<(String, String)>), // var.field, no spaces (row-0 shape access)
    Integer(i64),
    Float(f64),
    EOF,
}

use crate::compiler::error::CompileError;

#[derive(Clone)]
pub struct Lexer {
    input: Vec<char>,
    char_offsets: Vec<usize>,
    pos: usize,
    pub line: usize,
    pub filename: String,
    pub token_start: usize,
    pub token_end: usize,
    token_start_char: usize,
    token_end_char: usize,
    pub token_line: usize,
}

impl Lexer {
    pub fn new(input: &str) -> Self {
        let mut chars = Vec::with_capacity(input.len());
        let mut char_offsets = Vec::with_capacity(input.len() + 1);
        for (byte_idx, ch) in input.char_indices() {
            chars.push(ch);
            char_offsets.push(byte_idx);
        }
        char_offsets.push(input.len());
        Self {
            input: chars,
            char_offsets,
            pos: 0,
            line: 1,
            filename: String::new(),
            token_start: 0,
            token_end: 0,
            token_start_char: 0,
            token_end_char: 0,
            token_line: 1,
        }
    }

    fn byte_offset(&self, pos: usize) -> usize {
        self.char_offsets[pos]
    }

    pub fn token_text(&self) -> String {
        self.input[self.token_start_char..self.token_end_char]
            .iter()
            .collect()
    }

    pub fn next_token(&mut self) -> Result<Token, CompileError> {
        self.skip_whitespace_and_comments();

        self.token_line = self.line;
        self.token_start_char = self.pos;
        self.token_start = self.byte_offset(self.pos);
        if self.pos >= self.input.len() {
            self.token_end_char = self.pos;
            self.token_end = self.token_start;
            return Ok(Token::EOF);
        }

        let ch = self.input[self.pos];
        self.pos += 1;

        let tok = match ch {
            '@' => self.lex_arity_token(Token::Apply(1))?,
            '+' => Token::Add,
            // `-1` (no space) is a negative literal; `- a b` is subtraction.
            '-' if self.pos < self.input.len() && self.input[self.pos].is_ascii_digit() => self.lex_number('-')?,
            '-' => Token::Sub,
            '*' => Token::Mul,
            '/' => Token::Div,
            '>' => Token::Move,
            '$' => Token::Borrow,
            '~' => Token::MutBorrow,
            '=' => Token::Eq,
            '<' => Token::Lt,
            '.' => Token::Dot,
            '&' => Token::BitAnd,
            '|' => Token::BitOr,
            ':' => Token::Define,
            '#' => Token::Shape,
            '?' if self.pos < self.input.len() && self.input[self.pos] == '!' => {
                self.pos += 1;
                Token::Guard
            }
            '?' => Token::Question,
            '[' => Token::LBracket,
            ']' => Token::RBracket,
            '!' => Token::Panic,
            '`' => Token::Bang,
            '(' => Token::Read,
            ')' => Token::Write,
            '💰' => Token::Money,
            '%' => {
                self.reject_legacy_money()?;
                Token::Rem
            }
            '^' => self.lex_trap_or_debruijn()?,
            '"' => self.lex_string()?,
            '0'..='9' => self.lex_number(ch)?,
            'a'..='z' | 'A'..='Z' | '_' => self.lex_identifier(ch),
            _ => return Err(CompileError::with_message("E001", format!("unexpected character '{}' (0x{:x})", ch, ch as u32), &self.filename, self.line)),
        };
        self.token_end_char = self.pos;
        self.token_end = self.byte_offset(self.pos);
        Ok(tok)
    }

    /// Before 2.0, `%` was the money prefix. Read as modulo, `%+ a b` would take
    /// `+ a b` as its dividend and run on into the next expression, so the glued
    /// forms are errors that name the replacement. `str` is caught when spaced
    /// too, since text is never a valid modulo operand.
    fn reject_legacy_money(&self) -> Result<(), CompileError> {
        let rest = &self.input[self.pos..];
        let form: String = match rest.first() {
            Some('/') if rest.get(1) == Some(&'/') => return Ok(()), // `%// comment`
            Some(c) if matches!(c, '+' | '-' | '*' | '/') => c.to_string(),
            Some(c) if c.is_ascii_digit() => {
                rest.iter().take_while(|c| c.is_ascii_digit() || **c == '.').collect()
            }
            _ => {
                let word: String = rest
                    .iter()
                    .skip_while(|c| c.is_whitespace())
                    .take_while(|c| c.is_alphanumeric() || **c == '_')
                    .collect();
                if word != "str" {
                    return Ok(());
                }
                word
            }
        };
        // No modulo hint where the spaced form would be invalid too (text, f64).
        let modulo_hint = if form == "str" || form.contains('.') {
            String::new()
        } else {
            format!("; for modulo, put a space after '%': '% {}'", form)
        };
        Err(CompileError::with_message(
            "E033",
            format!("'%{}' is pre-2.0 money syntax; money is now '💰{}'{}", form, form, modulo_hint),
            &self.filename,
            self.token_line,
        ))
    }

    fn lex_arity_token(&mut self, default: Token) -> Result<Token, CompileError> {
        let mut num_str = String::new();
        while self.pos < self.input.len() && self.input[self.pos].is_digit(10) {
            num_str.push(self.input[self.pos]);
            self.pos += 1;
        }
        if num_str.is_empty() {
            Ok(default)
        } else {
            let arity = num_str.parse::<usize>().map_err(|_| {
                CompileError::with_message(
                    "E001",
                    format!("invalid arity literal '@{}'", num_str),
                    &self.filename,
                    self.token_line,
                )
            })?;
            Ok(match default {
                Token::Apply(_) => Token::Apply(arity),
                Token::Pack(_) => Token::Pack(arity),
                _ => default,
            })
        }
    }

    fn skip_whitespace_and_comments(&mut self) {
        while self.pos < self.input.len() {
            let ch = self.input[self.pos];
            if ch.is_whitespace() {
                if ch == '\n' {
                    self.line += 1;
                }
                self.pos += 1;
            } else if ch == '/' && self.pos + 1 < self.input.len() && self.input[self.pos + 1] == '/' {
                self.pos += 2;
                while self.pos < self.input.len() && self.input[self.pos] != '\n' {
                    self.pos += 1;
                }
                if self.pos < self.input.len() && self.input[self.pos] == '\n' {
                    self.pos += 1;
                    self.line += 1;
                }
            } else {
                break;
            }
        }
    }

    fn lex_number(&mut self, first_ch: char) -> Result<Token, CompileError> {
        let mut num_str = first_ch.to_string();
        while self.pos < self.input.len() && (self.input[self.pos].is_digit(10) || self.input[self.pos] == '.') {
            num_str.push(self.input[self.pos]);
            self.pos += 1;
        }

        if num_str.contains('.') {
            let f = num_str.parse::<f64>().map_err(|_| {
                CompileError::with_message(
                    "E001",
                    format!("invalid float literal '{}'", num_str),
                    &self.filename,
                    self.token_line,
                )
            })?;
            if !f.is_finite() {
                return Err(CompileError::with_message(
                    "E001",
                    format!("out-of-range float literal '{}'", num_str),
                    &self.filename,
                    self.token_line,
                ));
            }
            Ok(Token::Float(f))
        } else {
            let i = num_str.parse::<i64>().map_err(|_| {
                CompileError::with_message(
                    "E001",
                    format!("invalid or out-of-range integer literal '{}'", num_str),
                    &self.filename,
                    self.token_line,
                )
            })?;
            Ok(Token::Integer(i))
        }
    }

    fn lex_identifier(&mut self, first_ch: char) -> Token {
        let mut id_str = first_ch.to_string();
        while self.pos < self.input.len() && (self.input[self.pos].is_alphanumeric() || self.input[self.pos] == '_') {
            id_str.push(self.input[self.pos]);
            self.pos += 1;
        }
        // `cents:money` or `q:chan:Job`: a type annotation, written without spaces.
        // `: name` (a definition) always has whitespace before it.
        if self.pos + 1 < self.input.len() && self.input[self.pos] == ':' && self.input[self.pos + 1].is_ascii_alphabetic() {
            self.pos += 1;
            let mut ty = String::new();
            while self.pos < self.input.len() && (self.input[self.pos].is_alphanumeric() || self.input[self.pos] == '_') {
                ty.push(self.input[self.pos]);
                self.pos += 1;
            }
            while ty.split(':').last() == Some("chan")
                && self.pos + 1 < self.input.len()
                && self.input[self.pos] == ':'
                && self.input[self.pos + 1].is_ascii_alphabetic()
            {
                self.pos += 1;
                ty.push(':');
                while self.pos < self.input.len() && (self.input[self.pos].is_alphanumeric() || self.input[self.pos] == '_') {
                    ty.push(self.input[self.pos]);
                    self.pos += 1;
                }
            }
            return Token::TypedName(Box::new((id_str, ty)));
        }
        // `row.field`: row-0 shape field access, written without spaces around `.`.
        if !is_reserved_keyword(&id_str)
            && self.pos + 1 < self.input.len()
            && self.input[self.pos] == '.'
            && (self.input[self.pos + 1].is_ascii_alphabetic() || self.input[self.pos + 1] == '_')
        {
            self.pos += 1;
            let mut field = String::new();
            while self.pos < self.input.len()
                && (self.input[self.pos].is_alphanumeric() || self.input[self.pos] == '_')
            {
                field.push(self.input[self.pos]);
                self.pos += 1;
            }
            return Token::FieldAccess(Box::new((id_str, field)));
        }
        match id_str.as_str() {
            "N" => Token::New,
            "G" => Token::Get,
            "S" => Token::Set,
            "A" => Token::Append,
            "M" => Token::Metadata,
            "X" => Token::Export,
            "L" => Token::Let,
            "I" => Token::Import,
            "R" => Token::Return,
            "match" => Token::Match,
            "map" => Token::Map,
            "flt" => Token::Filter,
            "par" => Token::Par,
            "fan" => Token::Fan,
            "pmap" => Token::ParMap,
            "chan" => Token::Chan,
            "csend" => Token::ChanSend,
            "csend_to" => Token::ChanSendTimeout,
            "crecv" => Token::ChanRecv,
            "crecv_to" => Token::ChanRecvTimeout,
            "cclose" => Token::ChanClose,
            "http" => Token::HttpClient,
            "srv" => Token::HttpServer,
            "rt" => Token::Router,
            "hdr" => Token::HttpHeader,
            "env" => Token::Env,
            "fo" => Token::FileOpen,
            "jp" => Token::Pack(1),
            "jpo" => Token::PackRow,
            "jpa" => Token::PackRows,
            "ju" => Token::Pack(2),
            "jn" => Token::Join,
            "oe" => Token::OtelEmit(4),
            "sl" => Token::Len,
            "sc" => Token::Cat,
            "ss" => Token::StrSub,
            "sf" => Token::Loc,
            "sr" => Token::Reg,
            "sp" => Token::Split,
            "tn" => Token::TimeNow,
            "tns" => Token::TimeNano,
            "tz" => Token::TimeZone,
            "tg" => Token::TimeGet,
            "ts" => Token::TimeSet,
            "str" => Token::Str,
            "gt" => Token::Gt,
            "lt" => Token::Lt,
            "ge" => Token::Ge,
            "le" => Token::Le,
            "ne" => Token::Ne,
            "xor" => Token::BitXor,
            _ => Token::Identifier(id_str),
        }
    }

    fn lex_trap_or_debruijn(&mut self) -> Result<Token, CompileError> {
        if self.pos < self.input.len() && self.input[self.pos].is_digit(10) {
            let mut num_str = String::new();
            while self.pos < self.input.len() && self.input[self.pos].is_digit(10) {
                num_str.push(self.input[self.pos]);
                self.pos += 1;
            }
            let idx = num_str.parse::<usize>().map_err(|_| {
                CompileError::with_message(
                    "E001",
                    format!("invalid De Bruijn index '^{}'", num_str),
                    &self.filename,
                    self.token_line,
                )
            })?;
            Ok(Token::DeBruijn(idx))
        } else {
            Ok(Token::Trap)
        }
    }

    fn lex_string(&mut self) -> Result<Token, CompileError> {
        if self.pos + 1 < self.input.len()
            && self.input[self.pos] == '"'
            && self.input[self.pos + 1] == '"'
        {
            self.pos += 2;
            return self.lex_raw_multiline_string();
        }
        let start_line = self.line;
        let mut s = String::new();
        while self.pos < self.input.len() && self.input[self.pos] != '"' {
            if self.input[self.pos] == '\\' {
                self.pos += 1;
                if self.pos < self.input.len() {
                    match self.input[self.pos] {
                        'n' => s.push('\n'),
                        't' => s.push('\t'),
                        'r' => s.push('\r'),
                        '\\' => s.push('\\'),
                        '"' => s.push('"'),
                        c => {
                            if c == '\n' {
                                self.line += 1;
                            }
                            s.push(c);
                        }
                    }
                    self.pos += 1;
                }
            } else {
                let ch = self.input[self.pos];
                if ch == '\n' {
                    self.line += 1;
                }
                s.push(ch);
                self.pos += 1;
            }
        }
        if self.pos >= self.input.len() {
            return Err(CompileError::with_message(
                "E000",
                "unterminated string literal",
                &self.filename,
                start_line,
            ));
        }
        self.pos += 1; // consume "
        Ok(Token::String(s))
    }

    fn lex_raw_multiline_string(&mut self) -> Result<Token, CompileError> {
        let start_line = self.line;
        if self.pos < self.input.len() && self.input[self.pos] == '\r' {
            if self.pos + 1 < self.input.len() && self.input[self.pos + 1] == '\n' {
                self.pos += 2;
                self.line += 1;
            }
        } else if self.pos < self.input.len() && self.input[self.pos] == '\n' {
            self.pos += 1;
            self.line += 1;
        }
        let mut s = String::new();
        while self.pos < self.input.len() {
            if self.pos + 2 < self.input.len()
                && self.input[self.pos] == '"'
                && self.input[self.pos + 1] == '"'
                && self.input[self.pos + 2] == '"'
            {
                let mut extra = 0;
                while extra < 2
                    && self.pos + 3 < self.input.len()
                    && self.input[self.pos + 3] == '"'
                {
                    s.push('"');
                    self.pos += 1;
                    extra += 1;
                }
                self.pos += 3;
                return Ok(Token::String(s));
            }
            let ch = self.input[self.pos];
            if ch == '\n' {
                self.line += 1;
            }
            s.push(ch);
            self.pos += 1;
        }
        Err(CompileError::with_message(
            "E000",
            format!("unterminated raw multiline string literal (started at line {})", start_line),
            &self.filename,
            start_line,
        ))
    }

}

/// Returns true if `s` is a reserved exact-word keyword that cannot be used as
/// a function, parameter, or shape field name (even when followed by `:type`).
pub fn is_reserved_keyword(s: &str) -> bool {
    matches!(
        s,
        "N" | "G" | "S" | "A" | "M" | "X" | "L" | "I" | "R"
            | "match" | "map" | "flt" | "par" | "fan" | "pmap"
            | "chan" | "csend" | "csend_to" | "crecv" | "crecv_to" | "cclose"
            | "http" | "srv" | "rt" | "hdr" | "env" | "fo"
            | "jp" | "jpo" | "jpa" | "ju" | "jn" | "oe"
            | "sl" | "sc" | "ss" | "sf" | "sr" | "sp"
            | "tn" | "tns" | "tz" | "tg" | "ts" | "str" | "gt" | "lt" | "ge" | "le" | "ne" | "xor"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_overflow_int_and_malformed_float_with_e001() {
        let mut lex_int = Lexer::new("999999999999999999999999999999");
        let err = lex_int.next_token().unwrap_err();
        assert_eq!(err.code, "E001");

        let mut lex_float = Lexer::new("1.2.3");
        let err = lex_float.next_token().unwrap_err();
        assert_eq!(err.code, "E001");

        let mut lex_arity = Lexer::new("@99999999999999999999999999999 foo");
        let err = lex_arity.next_token().unwrap_err();
        assert_eq!(err.code, "E001");

        let mut lex_db = Lexer::new("^99999999999999999999999999999");
        let err = lex_db.next_token().unwrap_err();
        assert_eq!(err.code, "E001");
    }
}
