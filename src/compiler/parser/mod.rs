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
    pub expr_lines: std::collections::HashMap<usize, usize>,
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
            expr_lines: std::collections::HashMap::new(),
        })
    }

    pub fn fn_lines(&self) -> std::collections::HashMap<String, usize> {
        let mut map = std::collections::HashMap::new();
        for sp in &self.top_level_spans {
            if sp.kind == "function" {
                if let Some(ref name) = sp.name {
                    map.insert(name.clone(), sp.start_line);
                    map.insert(format!("{}__guarded", name), sp.start_line);
                }
            }
        }
        map
    }

    fn box_with_line(&mut self, expr: Expr, line: usize) -> Box<Expr> {
        let boxed = Box::new(expr);
        self.expr_lines.insert(&*boxed as *const Expr as usize, line);
        boxed
    }

    fn parse_box(&mut self) -> Result<Box<Expr>, CompileError> {
        let line = self.cur_start_line;
        let expr = self.parse_expr()?;
        Ok(self.box_with_line(expr, line))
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
                Expr::Move(self.parse_box()?)
            }
            Token::Borrow => {
                self.consume()?;
                Expr::Borrow(self.parse_box()?)
            }
            Token::MutBorrow => {
                self.consume()?;
                Expr::MutBorrow(self.parse_box()?)
            }
            Token::Len => {
                self.consume()?;
                Expr::Len(self.parse_box()?)
            }
            Token::StrSub => {
                self.consume()?;
                let s = self.parse_box()?;
                let b = self.parse_box()?;
                let l = self.parse_box()?;
                Expr::Sub(s, b, l)
            }
            Token::Cat => {
                self.consume()?;
                let left = self.parse_box()?;
                let right = self.parse_box()?;
                Expr::Cat(left, right)
            }
            Token::Let => {
                self.consume()?;
                if let Token::TypedName(f, t) = &self.current_token {
                    eprintln!("note: 'L {}:{}': bindings take the type of their value; types are written on shape fields and function parameters", f, t);
                    return Err(self.error("E022"));
                }
                if let Token::Identifier(name) = self.consume()? {
                    let val = self.parse_box()?;
                    self.add_variable(name.clone());
                    let body = self.parse_box()?;
                    if let Some(scope) = self.scopes.last_mut() {
                        scope.pop();
                    }
                    Expr::Let(name, val, body)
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
                let body = self.parse_box();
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
                Expr::Define(name, params, body, false, ret_ty)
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
                let count = self.parse_box()?;
                Expr::New(resolved_name, count)
            }
            Token::Get => {
                self.consume()?;
                let inst = self.parse_box()?;
                let field = if let Token::Identifier(s) = self.consume()? { s } else { return Err(self.error("E002")); };
                let idx = self.parse_box()?;
                Expr::Get(inst, field, idx)
            }
            Token::Set => {
                self.consume()?;
                let inst = self.parse_box()?;
                let field = if let Token::Identifier(s) = self.consume()? { s } else { return Err(self.error("E002")); };
                let idx = self.parse_box()?;
                let val = self.parse_box()?;
                Expr::Set(inst, field, idx, val)
            }
            Token::Question => {
                self.consume()?;
                let cond = self.parse_box()?;
                let t = self.parse_box()?;
                let f = self.parse_box()?;
                Expr::If(cond, t, f)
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
                let tag_line = self.cur_start_line;
                let tag = self.parse_expr()?;
                let val_line = self.cur_start_line;
                let val = self.parse_expr()?;
                let target_line = self.cur_start_line;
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
                Expr::Metadata(
                    self.box_with_line(tag, tag_line),
                    self.box_with_line(val, val_line),
                    self.box_with_line(target, target_line),
                )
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
                        Expr::MoneyStr(self.parse_box()?)
                    }
                    Token::Add | Token::Sub | Token::Mul | Token::Div => {
                        let op = self.consume()?;
                        let left = self.parse_box()?;
                        let right = self.parse_box()?;
                        Expr::MoneyOp(op, left, right)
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
                    Token::Str => "str".to_string(),
                    _ => return Err(self.error("E002")),
                };
                let symbol = if let Token::Identifier(s) = self.consume()? { s } else { return Err(self.error("E002")); };
                self.import_symbol(module, symbol)?
            }
            Token::Apply(arity) => {
                let arity = *arity;
                self.consume()?;
                let func = self.parse_box()?;
                let mut args = Vec::with_capacity(arity);
                let mut arg_lines = Vec::with_capacity(arity);
                for _ in 0..arity {
                    arg_lines.push(self.cur_start_line);
                    args.push(self.parse_expr()?);
                }
                for (slot, line) in args.iter().zip(arg_lines) {
                    self.expr_lines.insert(slot as *const Expr as usize, line);
                }
                Expr::Apply(func, args)
            }
            Token::DeBruijn(index) => {
                let val = *index;
                self.consume()?;
                Expr::DeBruijn(val)
            }
            Token::Loc => {
                self.consume()?;
                let s = self.parse_box()?;
                let p = self.parse_box()?;
                Expr::Loc(s, p)
            }
            Token::Reg => {
                self.consume()?;
                let s = self.parse_box()?;
                let r = self.parse_box()?;
                Expr::Reg(s, r)
            }
            Token::Read => {
                self.consume()?;
                Expr::Read(self.parse_box()?)
            }
            Token::Write => {
                self.consume()?;
                let h = self.parse_box()?;
                let s = self.parse_box()?;
                Expr::Write(h, s)
            }
            Token::Str => {
                self.consume()?;
                Expr::Str(self.parse_box()?)
            }
            Token::Split => {
                self.consume()?;
                let s = self.parse_box()?;
                let d = self.parse_box()?;
                let i = self.parse_box()?;
                Expr::Split(s, d, i)
            }
            Token::Join => {
                self.consume()?;
                let left = self.parse_box()?;
                let right = self.parse_box()?;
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
                Expr::Join(left, right, key, out)
            }
            Token::Pack(arity) => {
                let arity = *arity;
                self.consume()?;
                if arity == 1 {
                    Expr::Pack(self.parse_box()?)
                } else {
                    let s = self.parse_box()?;
                    if let Token::String(shape_name) = self.consume()? {
                        let resolved_name = self.resolve_shape_name(shape_name);
                        Expr::Unpack(s, resolved_name)
                    } else {
                        return Err(self.error("E002"));
                    }
                }
            }
            Token::PackRow => {
                self.consume()?;
                let inst = self.parse_box()?;
                let idx = self.parse_box()?;
                Expr::PackRow(inst, idx)
            }
            Token::PackRows => {
                self.consume()?;
                Expr::PackRows(self.parse_box()?)
            }
            Token::OtelEmit(_) => {
                self.consume()?;
                let t = self.parse_box()?;
                let a1 = self.parse_box()?;
                let a2 = self.parse_box()?;
                let a3 = self.parse_box()?;
                Expr::OtelEmit(t, a1, a2, a3)
            }
            Token::Map => {
                self.consume()?;
                let inst = self.parse_box()?;
                let field = if let Token::String(s) = self.consume()? { s } else { return Err(self.error("E002")); };
                let func = self.parse_box()?;
                Expr::Map(inst, field, func)
            }
            Token::Filter => {
                self.consume()?;
                let inst = self.parse_box()?;
                let func = self.parse_box()?;
                Expr::Filter(inst, func)
            }
            Token::Panic => {
                self.consume()?;
                Expr::Panic(self.parse_box()?)
            }
            Token::Trap => {
                self.consume()?;
                let try_expr = self.parse_box()?;
                let fallback_expr = self.parse_box()?;
                Expr::Trap(try_expr, fallback_expr)
            }
            Token::TimeNow => {
                self.consume()?;
                if let Token::Add | Token::Sub = self.current_token {
                    let op = self.consume()?;
                    let left = self.parse_box()?;
                    let right = self.parse_box()?;
                    Expr::TimeOp(op, left, right)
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
                let t = self.parse_box()?;
                let i = self.parse_box()?;
                Expr::TimeGet(t, i)
            }
            Token::TimeSet => {
                self.consume()?;
                let y = self.parse_box()?;
                let m = self.parse_box()?;
                let d = self.parse_box()?;
                let h = self.parse_box()?;
                let mn = self.parse_box()?;
                let sc = self.parse_box()?;
                Expr::TimeSet(y, m, d, h, mn, sc)
            }
            Token::Env => {
                self.consume()?;
                Expr::Env(self.parse_box()?)
            }
            Token::FileOpen => {
                self.consume()?;
                let path = self.parse_box()?;
                let mode = self.parse_box()?;
                Expr::FileOpen(path, mode)
            }
            Token::HttpClient => {
                self.consume()?;
                let method = self.parse_box()?;
                let url = self.parse_box()?;
                let body = self.parse_box()?;
                Expr::HttpClient(method, url, body)
            }
            Token::HttpServer => {
                self.consume()?;
                let op = self.parse_box()?;
                let arg = self.parse_box()?;
                Expr::HttpServer(op, arg)
            }
            Token::HttpHeader => {
                self.consume()?;
                let req = self.parse_box()?;
                let name = self.parse_box()?;
                Expr::HttpHeader(req, name)
            }
            Token::Router => {
                self.parse_router()?
            }
            Token::Return => {
                self.consume()?;
                Expr::Return(self.parse_box()?)
            }
            Token::Match => {
                self.consume()?;
                let scrutinee = self.parse_box()?;
                let num_arms = match self.consume()? {
                    Token::Integer(n) if n >= 0 => n as usize,
                    _ => {
                        eprintln!("note: match expects a non-negative integer arm count: match <scrutinee> <N> [pat body]... <default>");
                        return Err(self.error("E001"));
                    }
                };
                let mut arms = Vec::with_capacity(num_arms);
                let mut arm_lines = Vec::with_capacity(num_arms);
                for _ in 0..num_arms {
                    let pat_line = self.cur_start_line;
                    let pat = self.parse_expr()?;
                    let body_line = self.cur_start_line;
                    let body = self.parse_expr()?;
                    arms.push((pat, body));
                    arm_lines.push((pat_line, body_line));
                }
                for ((pat, body), (pl, bl)) in arms.iter().zip(arm_lines) {
                    self.expr_lines.insert(pat as *const Expr as usize, pl);
                    self.expr_lines.insert(body as *const Expr as usize, bl);
                }
                let default = self.parse_box()?;
                Expr::Match(scrutinee, arms, default)
            }
            Token::Dot => {
                self.consume()?;
                let e1 = self.parse_box()?;
                let e2 = self.parse_box()?;
                Expr::Seq(e1, e2)
            }
            Token::Add | Token::Sub | Token::Mul | Token::Div |
            Token::Eq | Token::Lt | Token::Gt | 
            Token::BitAnd | Token::BitOr | Token::BitXor => {
                let op = self.consume()?;
                let left = self.parse_box()?;
                let right = self.parse_box()?;
                Expr::BinaryOp(op, left, right)
            }
            _ => return Err(self.error("E001")),
        };
        Ok(res)
    }

    pub fn parse_module(&mut self) -> Result<Vec<Expr>, CompileError> {
        let mut expressions = Vec::new();
        self.top_level_spans.clear();
        self.expr_lines.clear();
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
