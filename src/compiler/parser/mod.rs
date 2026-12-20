use crate::compiler::lexer::{Token, Lexer};
use crate::compiler::ast::{Expr, FieldType, Param, ParamType};
use crate::compiler::error::CompileError;

pub mod guards;
pub mod router;
pub mod signature;

pub use signature::{parse_signature, FsSignatureResolver, Signature, SignatureResolver};

#[derive(Debug, Clone, PartialEq)]
pub struct TopLevelSpan {
    pub kind: &'static str,
    pub name: Option<String>,
    pub exported: bool,
    pub start_byte: usize,
    pub end_byte: usize,
    pub start_line: usize,
    pub end_line: usize,
    pub body_span: Option<(usize, usize, usize, usize)>,
}

pub struct Parser {
    lexer: Lexer,
    current_token: Token,
    filename: String,
    scopes: Vec<Vec<String>>,
    pub import_paths: Vec<String>,
    pub imported_shapes: Vec<(String, String)>,
    pub resolver: Box<dyn SignatureResolver>,
    pub generated_funcs: Vec<Expr>,
    /// Modules whose `.llmi` declares `@ffi`: C component libraries that
    /// borrow their arguments (the caller keeps ownership and drops).
    pub ffi_modules: std::collections::HashSet<String>,
    /// `M "guard"` sites, for the desugaring pass (guards.rs).
    pub guard_sites: Vec<guards::GuardSite>,
    /// `M "deny"` sites, for the desugaring pass (guards.rs).
    pub deny_sites: Vec<guards::GuardSite>,
    /// Imported function name -> module (E028 on a second module).
    imported_fns: std::collections::HashMap<String, String>,
    /// Imported function name -> (module, declared parameter types). Shape
    /// types name the importer's copy of the shape (`module_Name`).
    pub imported_params: std::collections::HashMap<String, (String, Vec<ParamType>)>,
    /// Declared return types of imported functions, from `.llmi` signatures
    /// (shape types rewritten to `module_Name`).
    pub imported_returns: std::collections::HashMap<String, (String, ParamType)>,
    /// Emit stdout trace lines (`raw_path:`, `path:`, `method:`) in generated
    /// HTTP router dispatchers (`--debug-router` or `LLM_DEBUG_ROUTER=1`).
    pub debug_router: bool,
    /// Function bodies being parsed; a `:` inside one is an error.
    body_depth: usize,
    pub top_level_spans: Vec<TopLevelSpan>,
    cur_start_byte: usize,
    cur_end_byte: usize,
    cur_start_line: usize,
    cur_end_line: usize,
    prev_end_byte: usize,
    prev_end_line: usize,
    last_define_body_span: Option<(usize, usize, usize, usize)>,
}

impl Parser {
    pub fn new(mut lexer: Lexer, filename: String) -> Result<Self, CompileError> {
        lexer.filename = filename.clone();
        let current_token = lexer.next_token()?;
        let cur_start_byte = lexer.token_start;
        let cur_end_byte = lexer.token_end;
        let cur_start_line = lexer.token_line;
        let cur_end_line = lexer.line;
        Ok(Self {
            lexer,
            current_token,
            filename,
            scopes: Vec::new(),
            import_paths: Vec::new(),
            imported_shapes: Vec::new(),
            resolver: Box::new(FsSignatureResolver),
            generated_funcs: Vec::new(),
            body_depth: 0,
            ffi_modules: std::collections::HashSet::new(),
            guard_sites: Vec::new(),
            deny_sites: Vec::new(),
            imported_fns: std::collections::HashMap::new(),
            imported_params: std::collections::HashMap::new(),
            imported_returns: std::collections::HashMap::new(),
            debug_router: false,
            top_level_spans: Vec::new(),
            cur_start_byte,
            cur_end_byte,
            cur_start_line,
            cur_end_line,
            prev_end_byte: 0,
            prev_end_line: 1,
            last_define_body_span: None,
        })
    }

    fn push_scope(&mut self) {
        self.scopes.push(Vec::new());
    }

    fn pop_scope(&mut self) {
        self.scopes.pop();
    }

    fn add_variable(&mut self, name: String) {
        if let Some(scope) = self.scopes.last_mut() {
            scope.push(name);
        }
    }

    fn resolve_variable(&self, name: &str) -> Option<usize> {
        let mut index = 0;
        for scope in self.scopes.iter().rev() {
            for (i, var) in scope.iter().rev().enumerate() {
                if var == name {
                    return Some(index + i);
                }
            }
            index += scope.len();
        }
        None
    }

    fn resolve_shape_name(&self, name: String) -> String {
        for (sym, module) in &self.imported_shapes {
            if sym == &name {
                return format!("{}_{}", module, name);
            }
        }
        name
    }

    fn load_signature(&self, module: &str) -> Result<Signature, CompileError> {
        let content = self.resolver.resolve(module, &self.import_paths, &self.filename).map_err(|err_code| {
            self.error(&err_code)
        })?;
        parse_signature(&content).map_err(|err_code| self.error(&err_code))
    }

    fn import_symbol(&mut self, module: String, symbol: String) -> Result<Expr, CompileError> {
        let sig = self.load_signature(&module)?;
        if sig.ffi {
            self.ffi_modules.insert(module.clone());
        }

        // If the symbol is a shape, return it as a Shape expr so codegen registers it
        if let Some((name, fields, types)) = sig.shapes.iter().find(|(name, _, _)| name == &symbol) {
            self.imported_shapes.push((name.clone(), module.clone()));
            let mangled_name = format!("{}_{}", module, name);
            Ok(Expr::Shape(mangled_name, fields.clone(), false, types.clone()))
        } else if let Some((_, arity)) = sig.funcs.iter().find(|(name, _)| name == &symbol) {
            if let Some(prev) = self.imported_fns.get(&symbol) {
                if prev != &module {
                    eprintln!("note: '{}' is imported from both '{}' and '{}'; a call cannot tell them apart. Keep one import and use the other module's longer form (db query for db get, http fetch for http get)", symbol, prev, module);
                    return Err(self.error("E028"));
                }
            }
            self.imported_fns.insert(symbol.clone(), module.clone());
            let exported_shapes: Vec<&String> = sig.shapes.iter().map(|(n, _, _)| n).collect();
            if let Some(types) = sig.params.get(&symbol) {
                let types = types
                    .iter()
                    .map(|t| match t {
                        ParamType::Shape(n) if exported_shapes.contains(&n) => {
                            ParamType::Shape(format!("{}_{}", module, n))
                        }
                        other => other.clone(),
                    })
                    .collect();
                self.imported_params.insert(symbol.clone(), (module.clone(), types));
            }
            if let Some(ret_ty) = sig.returns.get(&symbol) {
                let ret_ty = match ret_ty {
                    ParamType::Shape(n) if exported_shapes.contains(&n) => {
                        ParamType::Shape(format!("{}_{}", module, n))
                    }
                    other => other.clone(),
                };
                self.imported_returns.insert(symbol.clone(), (module.clone(), ret_ty));
            }
            Ok(Expr::Import(module, symbol, *arity))
        } else {
            Err(self.error("E018"))
        }
    }

    fn ensure_builtin_import(&mut self, module: &str, symbol: &str) -> Result<Option<Expr>, CompileError> {
        if self.imported_fns.contains_key(symbol) {
            return Ok(None);
        }
        Ok(Some(self.import_symbol(module.to_string(), symbol.to_string())?))
    }

    fn error(&self, code: &str) -> CompileError {
        CompileError::new(code, &self.filename, self.lexer.line)
    }

    fn consume(&mut self) -> Result<Token, CompileError> {
        let tok = self.current_token.clone();
        self.prev_end_byte = self.cur_end_byte;
        self.prev_end_line = self.cur_end_line;
        self.current_token = self.lexer.next_token()?;
        self.cur_start_byte = self.lexer.token_start;
        self.cur_end_byte = self.lexer.token_end;
        self.cur_start_line = self.lexer.token_line;
        self.cur_end_line = self.lexer.line;
        Ok(tok)
    }

    pub fn parse_expr(&mut self) -> Result<Expr, CompileError> {
        let res = match &self.current_token {
            Token::Integer(i) => {
                let val = *i;
                self.consume()?;
                Expr::Integer(val)
            }
            Token::Float(f) => {
                let val = *f;
                self.consume()?;
                Expr::Float(val)
            }
            Token::TypedName(f, t) => {
                eprintln!("note: '{}:{}': types are written on shape fields (# Name {}:{}) and function parameters (: fn {}:{})", f, t, f, t, f, t);
                return Err(self.error("E022"));
            }
            Token::Identifier(s) => {
                let val = s.clone();
                if let Some(idx) = self.resolve_variable(&val) {
                    self.consume()?;
                    Expr::DeBruijn(idx)
                } else {
                    self.consume()?;
                    Expr::Identifier(val)
                }
            }
            Token::String(s) => {
                let val = s.clone();
                self.consume()?;
                Expr::String(val)
            }
            Token::Move => {
                self.consume()?;
                Expr::Move(Box::new(self.parse_expr()?))
            }
            Token::Borrow => {
                self.consume()?;
                Expr::Borrow(Box::new(self.parse_expr()?))
            }
            Token::MutBorrow => {
                self.consume()?;
                Expr::MutBorrow(Box::new(self.parse_expr()?))
            }
            Token::Len => {
                self.consume()?;
                Expr::Len(Box::new(self.parse_expr()?))
            }
            Token::StrSub => {
                self.consume()?;
                let s = self.parse_expr()?;
                let b = self.parse_expr()?;
                let l = self.parse_expr()?;
                Expr::Sub(Box::new(s), Box::new(b), Box::new(l))
            }
            Token::Cat => {
                self.consume()?;
                let left = self.parse_expr()?;
                let right = self.parse_expr()?;
                Expr::Cat(Box::new(left), Box::new(right))
            }
            Token::Let => {
                self.consume()?;
                if let Token::TypedName(f, t) = &self.current_token {
                    eprintln!("note: 'L {}:{}': bindings take the type of their value; types are written on shape fields and function parameters", f, t);
                    return Err(self.error("E022"));
                }
                if let Token::Identifier(name) = self.consume()? {
                    let val = self.parse_expr()?;
                    self.add_variable(name.clone());
                    let body = self.parse_expr()?;
                    if let Some(scope) = self.scopes.last_mut() {
                        scope.pop();
                    }
                    Expr::Let(name, Box::new(val), Box::new(body))
                } else {
                    return Err(self.error("E002"));
                }
            }
            Token::Define => {
                if self.body_depth > 0 {
                    // Usually an operator took one operand too many (`- 1` for
                    // -1), so the previous body ran on into this definition.
                    eprintln!("note: function definition inside another function's body; check the expression above for an operator with the wrong number of operands (write negative numbers as -1, with no space)");
                    return Err(self.error("E001"));
                }
                self.consume()?;
                let (name, ret_ty) = match self.consume()? {
                    Token::Identifier(s) => {
                        eprintln!("note: function '{}' must declare a return type (e.g. ': {}:int ...')", s, s);
                        return Err(self.error("E022"));
                    }
                    Token::TypedName(s, t) => match ParamType::parse(&t) {
                        Some(ParamType::Shape(n)) => (s, ParamType::Shape(self.resolve_shape_name(n))),
                        Some(ty) => (s, ty),
                        None => {
                            eprintln!("note: return type '{}:{}': unknown type '{}' (expected {}, handle or a shape name)", s, t, t, FieldType::NAMES);
                            return Err(self.error("E022"));
                        }
                    },
                    _ => return Err(self.error("E002")),
                };
                self.push_scope();
                let mut params = Vec::new();
                loop {
                    let (p_name, ty) = match &self.current_token {
                        Token::Identifier(p) => {
                            eprintln!("note: parameter '{}' of '{}' must declare a type (e.g. '{}:int', '{}:str', '{}:handle', or '{}:<Shape>')", p, name, p, p, p, p);
                            return Err(self.error("E022"));
                        }
                        Token::TypedName(p, t) => match ParamType::parse(t) {
                            // An imported shape is named module_Shape here.
                            Some(ParamType::Shape(n)) => (p.clone(), ParamType::Shape(self.resolve_shape_name(n))),
                            Some(ty) => (p.clone(), ty),
                            None => {
                                eprintln!("note: parameter '{}:{}' of '{}': unknown type '{}' (expected {}, handle or a shape name)", p, t, name, t, FieldType::NAMES);
                                return Err(self.error("E022"));
                            }
                        },
                        _ => break,
                    };
                    self.consume()?;
                    let mut expand = false;
                    if let Token::Bang = self.current_token {
                        self.consume()?;
                        expand = true;
                    }
                    self.add_variable(p_name.clone());
                    params.push(Param { name: p_name, expand, ty });
                }
                let body_start_byte = self.cur_start_byte;
                let body_start_line = self.cur_start_line;
                self.body_depth += 1;
                let body = self.parse_expr();
                self.body_depth -= 1;
                let body = body?;
                if self.body_depth == 0 {
                    self.last_define_body_span = Some((
                        body_start_byte,
                        self.prev_end_byte,
                        body_start_line,
                        self.prev_end_line,
                    ));
                }
                self.pop_scope();
                Expr::Define(name, params, Box::new(body), false, ret_ty)
            }
            Token::Shape => {
                self.consume()?;
                let name = if let Token::Identifier(s) = self.consume()? { s } else { return Err(self.error("E002")); };
                let mut fields: Vec<String> = Vec::new();
                let mut types = Vec::new();
                loop {
                    let (field, ty) = match &self.current_token {
                        Token::Identifier(f) => {
                            eprintln!("note: field '{}' of shape '{}' must declare a type (types: {})", f, name, FieldType::NAMES);
                            return Err(self.error("E022"));
                        }
                        Token::TypedName(f, t) => match FieldType::parse(t) {
                            Some(ft) => (f.clone(), ft),
                            None => {
                                eprintln!("note: field '{}' of shape '{}' has unknown type '{}' (types: {})", f, name, t, FieldType::NAMES);
                                return Err(self.error("E022"));
                            }
                        },
                        _ => break,
                    };
                    if fields.contains(&field) {
                        eprintln!("note: shape '{}' declares field '{}' twice", name, field);
                        return Err(self.error("E023"));
                    }
                    fields.push(field);
                    types.push(ty);
                    self.consume()?;
                }
                Expr::Shape(name, fields, false, types)
            }
            Token::New => {
                self.consume()?;
                let name = if let Token::Identifier(s) = self.consume()? { s } else { return Err(self.error("E002")); };
                let resolved_name = self.resolve_shape_name(name);
                let count = self.parse_expr()?;
                Expr::New(resolved_name, Box::new(count))
            }
            Token::Get => {
                self.consume()?;
                let inst = self.parse_expr()?;
                let field = if let Token::Identifier(s) = self.consume()? { s } else { return Err(self.error("E002")); };
                let idx = self.parse_expr()?;
                Expr::Get(Box::new(inst), field, Box::new(idx))
            }
            Token::Set => {
                self.consume()?;
                let inst = self.parse_expr()?;
                let field = if let Token::Identifier(s) = self.consume()? { s } else { return Err(self.error("E002")); };
                let idx = self.parse_expr()?;
                let val = self.parse_expr()?;
                Expr::Set(Box::new(inst), field, Box::new(idx), Box::new(val))
            }
            Token::Question => {
                self.consume()?;
                let cond = self.parse_expr()?;
                let t = self.parse_expr()?;
                let f = self.parse_expr()?;
                Expr::If(Box::new(cond), Box::new(t), Box::new(f))
            }
            Token::Bang => {
                self.consume()?;
                if let Token::Identifier(name) = self.consume()? {
                    Expr::Expand(name)
                } else {
                    return Err(self.error("E002"));
                }
            }
            Token::Metadata => {
                self.consume()?;
                let tag = self.parse_expr()?;
                let val = self.parse_expr()?;
                let target = self.parse_expr()?;
                if let Expr::String(tag_str) = &tag {
                    if tag_str == "guard" {
                        let mut inner = &target;
                        while let Expr::Metadata(_, _, t) = inner {
                            inner = t;
                        }
                        let spec = match &val {
                            Expr::String(v) => v.clone(),
                            _ => String::new(),
                        };
                        match inner {
                            Expr::Define(name, params, _, _, _) if !params.is_empty() => {
                                if guards::parse_spec(&spec).is_none() {
                                    eprintln!("note: M \"guard\" \"{}\": expected \"name\" or \"name:arg\" with an identifier name", spec);
                                    return Err(self.error("E026"));
                                }
                                self.guard_sites.push(guards::GuardSite { handler: name.clone(), spec, line: self.lexer.line });
                            }
                            Expr::Define(name, _, _, _, _) => {
                                eprintln!("note: guarded function '{}' takes no parameters; its first parameter must be the request", name);
                                return Err(self.error("E026"));
                            }
                            _ => {
                                eprintln!("note: M \"guard\" must be attached to a function definition (:)");
                                return Err(self.error("E026"));
                            }
                        }
                    }
                    if tag_str == "deny" {
                        let mut inner = &target;
                        while let Expr::Metadata(_, _, t) = inner {
                            inner = t;
                        }
                        let spec = match &val {
                            Expr::String(v) => v.clone(),
                            _ => String::new(),
                        };
                        match inner {
                            Expr::Define(name, params, _, _, _) if !params.is_empty() => {
                                if !guards::is_ident(&spec) {
                                    eprintln!("note: M \"deny\" \"{}\": expected a deny handler function name (identifier)", spec);
                                    return Err(self.error("E026"));
                                }
                                self.deny_sites.push(guards::GuardSite { handler: name.clone(), spec, line: self.lexer.line });
                            }
                            Expr::Define(name, _, _, _, _) => {
                                eprintln!("note: guarded function '{}' takes no parameters; its first parameter must be the request", name);
                                return Err(self.error("E026"));
                            }
                            _ => {
                                eprintln!("note: M \"deny\" must be attached to a function definition (:)");
                                return Err(self.error("E026"));
                            }
                        }
                    }
                    if tag_str == "test" {
                        let mut inner = &target;
                        while let Expr::Metadata(_, _, t) = inner {
                            inner = t;
                        }
                        if !matches!(inner, Expr::Define(_, _, _, _, _)) {
                            return Err(self.error("E019"));
                        }
                    }
                }
                Expr::Metadata(Box::new(tag), Box::new(val), Box::new(target))
            }
            Token::Export => {
                self.consume()?;
                let mut inner = self.parse_expr()?;
                match &mut inner {
                    Expr::Define(_, _, _, exported, _) => *exported = true,
                    Expr::Shape(_, _, exported, _) => *exported = true,
                    _ => return Err(self.error("E015")),
                }
                inner
            }
            Token::Money => {
                self.consume()?;
                match &self.current_token {
                    Token::Str => {
                        self.consume()?;
                        Expr::MoneyStr(Box::new(self.parse_expr()?))
                    }
                    Token::Add | Token::Sub | Token::Mul | Token::Div => {
                        let op = self.consume()?;
                        let left = self.parse_expr()?;
                        let right = self.parse_expr()?;
                        Expr::MoneyOp(op, Box::new(left), Box::new(right))
                    }
                    Token::Integer(i) => {
                        let val = *i;
                        self.consume()?;
                        Expr::Integer(val * 10000)
                    }
                    Token::Float(f) => {
                        let val = *f;
                        self.consume()?;
                        Expr::Integer((val * 10000.0) as i64)
                    }
                    _ => return Err(self.error("E002")),
                }
            }
            Token::Import => {
                self.consume()?;
                let module = match self.consume()? {
                    Token::Identifier(s) => s,
                    Token::HttpClient => "http".to_string(),
                    _ => return Err(self.error("E002")),
                };
                let symbol = if let Token::Identifier(s) = self.consume()? { s } else { return Err(self.error("E002")); };
                self.import_symbol(module, symbol)?
            }
            Token::Apply(arity) => {
                let arity = *arity;
                self.consume()?;
                let func = self.parse_expr()?;
                let mut args = Vec::new();
                for _ in 0..arity {
                    args.push(self.parse_expr()?);
                }
                Expr::Apply(Box::new(func), args)
            }
            Token::DeBruijn(index) => {
                let val = *index;
                self.consume()?;
                Expr::DeBruijn(val)
            }
            Token::Loc => {
                self.consume()?;
                let s = self.parse_expr()?;
                let p = self.parse_expr()?;
                Expr::Loc(Box::new(s), Box::new(p))
            }
            Token::Reg => {
                self.consume()?;
                let s = self.parse_expr()?;
                let r = self.parse_expr()?;
                Expr::Reg(Box::new(s), Box::new(r))
            }
            Token::Read => {
                self.consume()?;
                Expr::Read(Box::new(self.parse_expr()?))
            }
            Token::Write => {
                self.consume()?;
                let h = self.parse_expr()?;
                let s = self.parse_expr()?;
                Expr::Write(Box::new(h), Box::new(s))
            }
            Token::Str => {
                self.consume()?;
                Expr::Str(Box::new(self.parse_expr()?))
            }
            Token::Split => {
                self.consume()?;
                let s = self.parse_expr()?;
                let d = self.parse_expr()?;
                let i = self.parse_expr()?;
                Expr::Split(Box::new(s), Box::new(d), Box::new(i))
            }
            Token::Join => {
                self.consume()?;
                let left = self.parse_expr()?;
                let right = self.parse_expr()?;
                let key = match self.consume()? {
                    Token::String(k) => k,
                    _ => {
                        eprintln!("note: jn takes the key as a string literal: jn $ left $ right \"key\" \"Out\" (or \"lkey=rkey\")");
                        return Err(self.error("E027"));
                    }
                };
                let out = match self.consume()? {
                    Token::String(o) => self.resolve_shape_name(o),
                    _ => {
                        eprintln!("note: jn takes the output shape as a string literal: jn $ left $ right \"key\" \"Out\"");
                        return Err(self.error("E027"));
                    }
                };
                Expr::Join(Box::new(left), Box::new(right), key, out)
            }
            Token::Pack(arity) => {
                let arity = *arity;
                self.consume()?;
                if arity == 1 {
                    Expr::Pack(Box::new(self.parse_expr()?))
                } else {
                    let s = self.parse_expr()?;
                    if let Token::String(shape_name) = self.consume()? {
                        let resolved_name = self.resolve_shape_name(shape_name);
                        Expr::Unpack(Box::new(s), resolved_name)
                    } else {
                        return Err(self.error("E002"));
                    }
                }
            }
            Token::PackRow => {
                self.consume()?;
                let inst = self.parse_expr()?;
                let idx = self.parse_expr()?;
                Expr::PackRow(Box::new(inst), Box::new(idx))
            }
            Token::PackRows => {
                self.consume()?;
                Expr::PackRows(Box::new(self.parse_expr()?))
            }
            Token::OtelEmit(_) => {
                self.consume()?;
                let t = self.parse_expr()?;
                let a1 = self.parse_expr()?;
                let a2 = self.parse_expr()?;
                let a3 = self.parse_expr()?;
                Expr::OtelEmit(Box::new(t), Box::new(a1), Box::new(a2), Box::new(a3))
            }
            Token::Map => {
                self.consume()?;
                let inst = self.parse_expr()?;
                let field = if let Token::String(s) = self.consume()? { s } else { return Err(self.error("E002")); };
                let func = self.parse_expr()?;
                Expr::Map(Box::new(inst), field, Box::new(func))
            }
            Token::Filter => {
                self.consume()?;
                let inst = self.parse_expr()?;
                let func = self.parse_expr()?;
                Expr::Filter(Box::new(inst), Box::new(func))
            }
            Token::Panic => {
                self.consume()?;
                Expr::Panic(Box::new(self.parse_expr()?))
            }
            Token::Trap => {
                self.consume()?;
                let try_expr = self.parse_expr()?;
                let fallback_expr = self.parse_expr()?;
                Expr::Trap(Box::new(try_expr), Box::new(fallback_expr))
            }
            Token::TimeNow => {
                self.consume()?;
                if let Token::Add | Token::Sub = self.current_token {
                    let op = self.consume()?;
                    let left = self.parse_expr()?;
                    let right = self.parse_expr()?;
                    Expr::TimeOp(op, Box::new(left), Box::new(right))
                } else {
                    Expr::TimeNow
                }
            }
            Token::TimeZone => {
                self.consume()?;
                Expr::TimeZone
            }
            Token::TimeNano => {
                self.consume()?;
                Expr::TimeNano
            }
            Token::TimeGet => {
                self.consume()?;
                let t = self.parse_expr()?;
                let i = self.parse_expr()?;
                Expr::TimeGet(Box::new(t), Box::new(i))
            }
            Token::TimeSet => {
                self.consume()?;
                let y = self.parse_expr()?;
                let m = self.parse_expr()?;
                let d = self.parse_expr()?;
                let h = self.parse_expr()?;
                let mn = self.parse_expr()?;
                let sc = self.parse_expr()?;
                Expr::TimeSet(Box::new(y), Box::new(m), Box::new(d), Box::new(h), Box::new(mn), Box::new(sc))
            }
            Token::Env => {
                self.consume()?;
                Expr::Env(Box::new(self.parse_expr()?))
            }
            Token::FileOpen => {
                self.consume()?;
                let path = self.parse_expr()?;
                let mode = self.parse_expr()?;
                Expr::FileOpen(Box::new(path), Box::new(mode))
            }
            Token::HttpClient => {
                self.consume()?;
                let method = self.parse_expr()?;
                let url = self.parse_expr()?;
                let body = self.parse_expr()?;
                Expr::HttpClient(Box::new(method), Box::new(url), Box::new(body))
            }
            Token::HttpServer => {
                self.consume()?;
                let op = self.parse_expr()?;
                let arg = self.parse_expr()?;
                Expr::HttpServer(Box::new(op), Box::new(arg))
            }
            Token::HttpHeader => {
                self.consume()?;
                let req = self.parse_expr()?;
                let name = self.parse_expr()?;
                Expr::HttpHeader(Box::new(req), Box::new(name))
            }
            Token::Router => {
                self.parse_router()?
            }
            Token::Dot => {
                self.consume()?;
                let e1 = self.parse_expr()?;
                let e2 = self.parse_expr()?;
                Expr::Seq(Box::new(e1), Box::new(e2))
            }
            Token::Add | Token::Sub | Token::Mul | Token::Div |
            Token::Eq | Token::Lt | Token::Gt | 
            Token::BitAnd | Token::BitOr | Token::BitXor => {
                let op = self.consume()?;
                let left = self.parse_expr()?;
                let right = self.parse_expr()?;
                Expr::BinaryOp(op, Box::new(left), Box::new(right))
            }
            _ => return Err(self.error("E001")),
        };
        Ok(res)
    }

    pub fn parse_module(&mut self) -> Result<Vec<Expr>, CompileError> {
        let mut expressions = Vec::new();
        self.top_level_spans.clear();
        while self.current_token != Token::EOF {
            let start_byte = self.cur_start_byte;
            let start_line = self.cur_start_line;
            self.last_define_body_span = None;
            let expr = self.parse_expr()?;
            let end_byte = self.prev_end_byte;
            let end_line = self.prev_end_line;
            let (_, inner) = expr.metadata_chain();
            let span = match inner {
                Expr::Define(name, _, _, exported, _) => TopLevelSpan {
                    kind: "function",
                    name: Some(name.clone()),
                    exported: *exported,
                    start_byte,
                    end_byte,
                    start_line,
                    end_line,
                    body_span: self.last_define_body_span,
                },
                Expr::Shape(name, _, exported, _) => TopLevelSpan {
                    kind: "shape",
                    name: Some(name.clone()),
                    exported: *exported,
                    start_byte,
                    end_byte,
                    start_line,
                    end_line,
                    body_span: None,
                },
                _ => TopLevelSpan {
                    kind: "other",
                    name: None,
                    exported: false,
                    start_byte,
                    end_byte,
                    start_line,
                    end_line,
                    body_span: None,
                },
            };
            self.top_level_spans.push(span);
            if !self.generated_funcs.is_empty() {
                expressions.extend(self.generated_funcs.drain(..));
            }
            expressions.push(expr);
        }
        let sites = std::mem::take(&mut self.guard_sites);
        let deny_sites = std::mem::take(&mut self.deny_sites);
        let expressions = guards::desugar(expressions, &self.filename, &sites, &deny_sites)?;
        for e in &expressions {
            if let Expr::Import(m, s, _) = e {
                if !self.imported_fns.contains_key(s) {
                    let _ = self.import_symbol(m.clone(), s.clone())?;
                }
            }
        }
        Ok(expressions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_src(src: &str) -> Result<Parser, CompileError> {
        let mut parser = Parser::new(Lexer::new(src), "unit.llm".to_string())?;
        parser.parse_module()?;
        Ok(parser)
    }

    #[test]
    fn records_top_level_and_body_spans_across_exports_and_guards() {
        let src = "# Point x:int y:int\n\
                   : allow:int r:handle\n    1\n\
                   : guard_deny:int r:handle\n    0\n\
                   : guard_reset:int\n    0\n\
                   M \"guard\" \"allow\" X : handler:int req:handle\n    + 1 2\n";
        let parser = parse_src(src).unwrap();
        let shape_sp = parser.top_level_spans.iter().find(|s| s.name.as_deref() == Some("Point")).unwrap();
        assert_eq!(shape_sp.kind, "shape");
        assert_eq!(&src[shape_sp.start_byte..shape_sp.end_byte], "# Point x:int y:int");

        let fn_sp = parser.top_level_spans.iter().find(|s| s.name.as_deref() == Some("handler")).unwrap();
        assert!(fn_sp.exported);
        assert!(src[fn_sp.start_byte..fn_sp.end_byte].starts_with("M \"guard\""));
        let (bs, be, _, _) = fn_sp.body_span.unwrap();
        assert_eq!(&src[bs..be], "+ 1 2");
    }

    #[test]
    fn rejects_invalid_syntax_metadata_and_duplicate_imports() {
        assert_eq!(parse_src(": f:int\n    : inner:int 1\n").err().map(|e| e.code), Some("E001".to_string()));
        assert_eq!(parse_src(": f x:int\n    1\n").err().map(|e| e.code), Some("E022".to_string()));
        assert_eq!(parse_src("# Bad x:int x:str\n").err().map(|e| e.code), Some("E023".to_string()));
        assert_eq!(parse_src("M \"test\" 1 42\n").err().map(|e| e.code), Some("E019".to_string()));
        assert_eq!(parse_src("I http get\nI db get\n").err().map(|e| e.code), Some("E028".to_string()));
    }
}
