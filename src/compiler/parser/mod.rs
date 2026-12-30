use crate::compiler::lexer::{Token, Lexer};
use crate::compiler::ast::{Expr, FanExpr, FieldType, Param, ParamType};
use crate::compiler::error::CompileError;

pub mod guards;
pub mod router;
pub mod signature;

pub use signature::{parse_signature, FsSignatureResolver, Signature, SignatureResolver};

pub const MAX_EXPR_DEPTH: usize = 128;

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
    rt_dispatch_counter: usize,
    /// Modules whose `.llmi` declares `@ffi`: C component libraries that
    /// borrow their arguments (the caller keeps ownership and drops).
    pub ffi_modules: std::collections::HashSet<String>,
    /// `M "guard"` sites, for the desugaring pass (guards.rs).
    pub guard_sites: Vec<guards::GuardSite>,
    /// `M "deny"` sites, for the desugaring pass (guards.rs).
    pub deny_sites: Vec<guards::GuardSite>,
    /// Imported function name -> module (E028 on a second module).
    imported_fns: std::collections::HashMap<String, String>,
    /// Imported function name -> declared arity (for optional `@N` calls).
    imported_fn_arities: std::collections::HashMap<String, usize>,
    /// Local top-level function name -> arity (pre-scanned for forward/bare calls).
    local_fn_arities: std::collections::HashMap<String, usize>,
    /// Local top-level function name -> declared parameter types (for callback detection).
    local_fn_params: std::collections::HashMap<String, Vec<ParamType>>,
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
    expr_depth: usize,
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
            rt_dispatch_counter: 0,
            body_depth: 0,
            expr_depth: 0,
            ffi_modules: std::collections::HashSet::new(),
            guard_sites: Vec::new(),
            deny_sites: Vec::new(),
            imported_fns: std::collections::HashMap::new(),
            imported_fn_arities: std::collections::HashMap::new(),
            local_fn_arities: std::collections::HashMap::new(),
            local_fn_params: std::collections::HashMap::new(),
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

    fn fn_param_is_callback(&self, fn_name: &str, idx: usize) -> bool {
        if let Some(params) = self.local_fn_params.get(fn_name) {
            return matches!(params.get(idx), Some(ParamType::Fn));
        }
        if let Some((_, params)) = self.imported_params.get(fn_name) {
            return matches!(params.get(idx), Some(ParamType::Fn));
        }
        false
    }

    pub(super) fn parse_fn_ref_box(&mut self) -> Result<Box<Expr>, CompileError> {
        if let Token::Identifier(s) = &self.current_token {
            let name = s.clone();
            if self.resolve_variable(&name).is_none() {
                let line = self.cur_start_line;
                self.consume()?;
                return Ok(self.box_with_line(Expr::Identifier(name), line));
            }
        }
        self.parse_box()
    }

    fn pre_scan_local_fns(&mut self) {
        self.local_fn_arities.clear();
        self.local_fn_params.clear();
        let mut scan_lexer = self.lexer.clone();
        let mut tok = self.current_token.clone();
        let advance = |lx: &mut Lexer| -> Option<Token> { lx.next_token().ok() };
        loop {
            if tok == Token::EOF {
                break;
            }
            if tok == Token::Define {
                let Some(next) = advance(&mut scan_lexer) else {
                    break;
                };
                if let Token::TypedName(box_fn) = next {
                    let fn_name = box_fn.0;
                    let mut ptypes = Vec::new();
                    let mut next_tok = match advance(&mut scan_lexer) {
                        Some(t) => t,
                        None => break,
                    };
                    while let Token::TypedName(box_pt) = next_tok {
                        let parsed = ParamType::parse(&box_pt.1).unwrap_or(ParamType::Kind(FieldType::Int));
                        ptypes.push(parsed);
                        next_tok = match advance(&mut scan_lexer) {
                            Some(t) => t,
                            None => {
                                self.local_fn_arities.entry(fn_name.clone()).or_insert(ptypes.len());
                                self.local_fn_params.entry(fn_name).or_insert(ptypes);
                                return;
                            }
                        };
                        if next_tok == Token::Bang {
                            next_tok = match advance(&mut scan_lexer) {
                                Some(t) => t,
                                None => {
                                    self.local_fn_arities.entry(fn_name.clone()).or_insert(ptypes.len());
                                    self.local_fn_params.entry(fn_name).or_insert(ptypes);
                                    return;
                                }
                            };
                        }
                    }
                    self.local_fn_arities.entry(fn_name.clone()).or_insert(ptypes.len());
                    self.local_fn_params.entry(fn_name).or_insert(ptypes);
                    tok = next_tok;
                    continue;
                } else {
                    tok = next;
                    continue;
                }
            }
            tok = match advance(&mut scan_lexer) {
                Some(t) => t,
                None => break,
            };
        }
    }

    fn parse_call_args(&mut self, fn_name: Option<&str>, arity: usize) -> Result<Vec<Expr>, CompileError> {
        let cap = arity.min(64);
        let mut args = Vec::with_capacity(cap);
        let mut arg_lines = Vec::with_capacity(cap);
        for i in 0..arity {
            arg_lines.push(self.cur_start_line);
            let is_cb = fn_name.is_some_and(|n| self.fn_param_is_callback(n, i));
            let arg = if is_cb {
                *self.parse_fn_ref_box()?
            } else {
                self.parse_expr()?
            };
            args.push(arg);
        }
        for (slot, line) in args.iter().zip(arg_lines) {
            self.expr_lines.insert(slot as *const Expr as usize, line);
        }
        Ok(args)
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

    fn resolve_param_type(&self, ty: ParamType) -> ParamType {
        match ty {
            ParamType::Shape(n) => ParamType::Shape(self.resolve_shape_name(n)),
            ParamType::Chan(inner) => ParamType::Chan(Box::new(self.resolve_param_type(*inner))),
            other => other,
        }
    }

    fn load_signature(&self, module: &str) -> Result<Signature, CompileError> {
        let content = self
            .resolver
            .resolve(module, &self.import_paths, &self.filename)
            .map_err(|err_code| {
                if err_code == "E017" {
                    self.error_msg(
                        "E017",
                        format!(
                            "module '{}' interface ({}.llmi) not found in import paths; pass -I <path>",
                            module, module
                        ),
                    )
                } else {
                    self.error_msg("E017", err_code)
                }
            })?;
        crate::compiler::parser::signature::parse_signature_detailed(&content)
            .map_err(|(code, msg)| self.error_msg(&code, format!("in {}.llmi: {}", module, msg)))
    }

    fn import_symbol(&mut self, module: String, symbol: String) -> Result<Expr, CompileError> {
        let sig = self.load_signature(&module)?;
        if sig.ffi {
            self.ffi_modules.insert(module.clone());
        }

        // If the symbol is a shape, return it as a Shape expr so codegen registers it
        if let Some((name, fields, types)) = sig.shapes.iter().find(|(name, _, _)| name == &symbol) {
            if let Some((_, prev_mod)) = self.imported_shapes.iter().find(|(sym, _)| sym == name) {
                if prev_mod != &module {
                    return Err(self.error_msg(
                        "E028",
                        format!(
                            "shape '{}' is imported from both '{}' and '{}'",
                            name, prev_mod, module
                        ),
                    ));
                }
            }
            self.imported_shapes.push((name.clone(), module.clone()));
            let mangled_name = format!("{}_{}", module, name);
            Ok(Expr::Shape(Box::new((mangled_name, fields.clone(), false, types.clone()))))
        } else if let Some((_, arity)) = sig.funcs.iter().find(|(name, _)| name == &symbol) {
            if let Some(prev) = self.imported_fns.get(&symbol) {
                if prev != &module {
                    return Err(self.error_msg(
                        "E028",
                        format!(
                            "'{}' is imported from both '{}' and '{}'; keep one import and use the other module's longer form (db query for db get, http fetch for http get)",
                            symbol, prev, module
                        ),
                    ));
                }
            }
            self.imported_fns.insert(symbol.clone(), module.clone());
            self.imported_fn_arities.insert(symbol.clone(), *arity);
            let exported_shapes: Vec<&String> = sig.shapes.iter().map(|(n, _, _)| n).collect();
            fn rewrite_imported_type(
                t: &ParamType,
                module: &str,
                exported_shapes: &[&String],
            ) -> ParamType {
                match t {
                    ParamType::Shape(n) if exported_shapes.contains(&n) => {
                        ParamType::Shape(format!("{}_{}", module, n))
                    }
                    ParamType::Chan(inner) => ParamType::Chan(Box::new(rewrite_imported_type(
                        inner,
                        module,
                        exported_shapes,
                    ))),
                    other => other.clone(),
                }
            }
            if let Some(types) = sig.params.get(&symbol) {
                let types = types
                    .iter()
                    .map(|t| rewrite_imported_type(t, &module, &exported_shapes))
                    .collect();
                self.imported_params.insert(symbol.clone(), (module.clone(), types));
            }
            if let Some(ret_ty) = sig.returns.get(&symbol) {
                let ret_ty = rewrite_imported_type(ret_ty, &module, &exported_shapes);
                self.imported_returns.insert(symbol.clone(), (module.clone(), ret_ty));
            }
            Ok(Expr::Import(Box::new((module, symbol, *arity))))
        } else {
            Err(self.error_msg(
                "E018",
                format!("module '{}' has no symbol named '{}'", module, symbol),
            ))
        }
    }

    fn ensure_builtin_import(&mut self, module: &str, symbol: &str) -> Result<Option<Expr>, CompileError> {
        if let Some(prev) = self.imported_fns.get(symbol) {
            if prev != module {
                return Err(self.error_msg(
                    "E028",
                    format!(
                        "synthesized '{}.{}' conflicts with '{}' already imported from '{}'",
                        module, symbol, symbol, prev
                    ),
                ));
            }
            return Ok(None);
        }
        Ok(Some(self.import_symbol(module.to_string(), symbol.to_string())?))
    }

    pub(super) fn error_msg(&self, code: &str, msg: impl Into<String>) -> CompileError {
        CompileError::with_message(code, msg, &self.filename, self.lexer.line)
    }

    pub(super) fn describe_token(tok: &Token) -> String {
        match tok {
            Token::Identifier(s) => format!("identifier '{}'", s),
            Token::TypedName(b) => format!("'{}:{}'", b.0, b.1),
            Token::Integer(n) => format!("integer {}", n),
            Token::Float(f) => format!("float {}", f),
            Token::String(s) => format!("string \"{}\"", s),
            Token::EOF => "end of file".to_string(),
            Token::New => "reserved keyword 'N'".to_string(),
            Token::Get => "reserved keyword 'G'".to_string(),
            Token::Set => "reserved keyword 'S'".to_string(),
            Token::Append => "reserved keyword 'A'".to_string(),
            Token::Metadata => "reserved keyword 'M'".to_string(),
            Token::Export => "reserved keyword 'X'".to_string(),
            Token::Let => "reserved keyword 'L'".to_string(),
            Token::Import => "reserved keyword 'I'".to_string(),
            Token::Return => "reserved keyword 'R'".to_string(),
            Token::Match => "reserved keyword 'match'".to_string(),
            Token::Par => "reserved keyword 'par'".to_string(),
            Token::Fan => "reserved keyword 'fan'".to_string(),
            Token::ParMap => "reserved keyword 'pmap'".to_string(),
            Token::Chan => "reserved keyword 'chan'".to_string(),
            Token::ChanSend => "reserved keyword 'csend'".to_string(),
            Token::ChanSendTimeout => "reserved keyword 'csend_to'".to_string(),
            Token::ChanRecv => "reserved keyword 'crecv'".to_string(),
            Token::ChanRecvTimeout => "reserved keyword 'crecv_to'".to_string(),
            Token::ChanClose => "reserved keyword 'cclose'".to_string(),
            Token::Ge => "operator 'ge'".to_string(),
            Token::Le => "operator 'le'".to_string(),
            Token::Ne => "operator 'ne'".to_string(),
            Token::Guard => "operator '?!'".to_string(),
            Token::LBracket => "'['".to_string(),
            Token::RBracket => "']'".to_string(),
            Token::FieldAccess(b) => format!("'{}.{}'", b.0, b.1),
            other => format!("token {:?}", other),
        }
    }

    fn consume_ident(&mut self, context: &str) -> Result<String, CompileError> {
        let tok = self.consume()?;
        match tok {
            Token::Identifier(s) => Ok(s),
            other => Err(self.error_msg(
                "E002",
                format!(
                    "expected identifier {}, got {} (reserved keywords: N, G, S, A, M, X, L, I, R, match, par, fan, pmap, chan, csend, csend_to, crecv, crecv_to, cclose)",
                    context,
                    Self::describe_token(&other)
                ),
            )),
        }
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
        if self.expr_depth >= MAX_EXPR_DEPTH {
            return Err(self.error_msg(
                "E030",
                format!("expression nesting exceeds maximum depth ({})", MAX_EXPR_DEPTH),
            ));
        }
        self.expr_depth += 1;
        let res = self.parse_expr_inner();
        self.expr_depth -= 1;
        res
    }

    fn parse_expr_inner(&mut self) -> Result<Expr, CompileError> {
        match &self.current_token {
            Token::Integer(i) => {
                let val = *i;
                self.consume()?;
                Ok(Expr::Integer(val))
            }
            Token::Float(f) => {
                let val = *f;
                self.consume()?;
                Ok(Expr::Float(val))
            }
            Token::TypedName(_) => self.parse_unexpected_token(),
            Token::Identifier(s) => {
                let val = s.clone();
                self.parse_ident_or_call(val)
            }
            Token::FieldAccess(b) => {
                let var = b.0.clone();
                let field = b.1.clone();
                self.parse_field_access(var, field)
            }
            Token::LBracket => self.parse_group(),
            Token::String(s) => {
                let val = s.clone();
                self.consume()?;
                Ok(Expr::String(val))
            }
            Token::DeBruijn(index) => {
                let val = *index;
                self.consume()?;
                Ok(Expr::DeBruijn(val))
            }
            Token::Move => {
                self.consume()?;
                Ok(Expr::Move(self.parse_box()?))
            }
            Token::Borrow => {
                self.consume()?;
                Ok(Expr::Borrow(self.parse_box()?))
            }
            Token::MutBorrow => {
                self.consume()?;
                Ok(Expr::MutBorrow(self.parse_box()?))
            }
            Token::Bang => {
                self.consume()?;
                Ok(Expr::Expand(self.consume_ident("after '`' for expand parameter")?))
            }
            Token::Router => self.parse_router(),
            Token::Return => {
                self.consume()?;
                Ok(Expr::Return(self.parse_box()?))
            }
            Token::Let => self.parse_let(),
            Token::Define => self.parse_define(),
            Token::Shape => self.parse_shape(),
            Token::Metadata => self.parse_metadata(),
            Token::Export => self.parse_export(),
            Token::Money => self.parse_money(),
            Token::Import => self.parse_import(),
            Token::Apply(arity) => {
                let arity = *arity;
                self.parse_apply(arity)
            }
            Token::Question => self.parse_if(),
            Token::Guard => self.parse_guard(),
            Token::Match => self.parse_match(),
            Token::New
            | Token::Get
            | Token::Set
            | Token::Append
            | Token::Join
            | Token::Pack(_)
            | Token::PackRow
            | Token::PackRows
            | Token::Map
            | Token::Filter => self.parse_soa_or_json(),
            Token::Par => self.parse_par(),
            Token::Fan => self.parse_fan(),
            Token::ParMap => self.parse_par_map(),
            Token::Chan => self.parse_chan_new(),
            Token::ChanSend
            | Token::ChanSendTimeout
            | Token::ChanRecv
            | Token::ChanRecvTimeout
            | Token::ChanClose => self.parse_chan_op(),
            Token::Len
            | Token::StrSub
            | Token::Cat
            | Token::Loc
            | Token::Reg
            | Token::Read
            | Token::Write
            | Token::Str
            | Token::Split
            | Token::OtelEmit(_)
            | Token::Panic
            | Token::Trap
            | Token::TimeNow
            | Token::TimeZone
            | Token::TimeNano
            | Token::TimeGet
            | Token::TimeSet
            | Token::Env
            | Token::FileOpen
            | Token::HttpClient
            | Token::HttpServer
            | Token::HttpHeader => self.parse_builtin_expr(),
            Token::Dot
            | Token::Add
            | Token::Sub
            | Token::Mul
            | Token::Div
            | Token::Rem
            | Token::Eq
            | Token::Lt
            | Token::Gt
            | Token::Ge
            | Token::Le
            | Token::Ne
            | Token::BitAnd
            | Token::BitOr
            | Token::BitXor => self.parse_binary_op(),
            _ => self.parse_unexpected_token(),
        }
    }

    #[inline(never)]
    fn parse_ident_or_call(&mut self, val: String) -> Result<Expr, CompileError> {
        if let Some(idx) = self.resolve_variable(&val) {
            self.consume()?;
            Ok(Expr::DeBruijn(idx))
        } else if let Some(arity) = self
            .local_fn_arities
            .get(&val)
            .or_else(|| self.imported_fn_arities.get(&val))
            .copied()
        {
            let fn_line = self.cur_start_line;
            self.consume()?;
            let args = self.parse_call_args(Some(&val), arity)?;
            let callee = self.box_with_line(Expr::Identifier(val), fn_line);
            Ok(Expr::Apply(callee, args))
        } else {
            self.consume()?;
            Ok(Expr::Identifier(val))
        }
    }

    #[inline(never)]
    fn parse_field_access(&mut self, var: String, field: String) -> Result<Expr, CompileError> {
        let line = self.cur_start_line;
        self.consume()?;
        let base = if let Some(idx) = self.resolve_variable(&var) {
            Expr::DeBruijn(idx)
        } else {
            Expr::Identifier(var)
        };
        let base_box = self.box_with_line(base, line);
        let inst = self.box_with_line(Expr::Borrow(base_box), line);
        let zero = self.box_with_line(Expr::Integer(0), line);
        Ok(Expr::Get(inst, field, zero))
    }

    #[inline(never)]
    fn parse_group(&mut self) -> Result<Expr, CompileError> {
        let open_line = self.cur_start_line;
        self.consume()?;
        if self.current_token == Token::RBracket {
            return Err(self.error_msg(
                "E001",
                format!("empty '[]' group at line {} (expected one complete expression)", open_line),
            ));
        }
        let expr = self.parse_expr()?;
        if self.current_token != Token::RBracket {
            return Err(self.error_msg(
                "E001",
                format!(
                    "expected ']' to close '[...]' group opened at line {}, got {} (too many operands or missing '.' between steps)",
                    open_line,
                    Self::describe_token(&self.current_token)
                ),
            ));
        }
        self.consume()?;
        Ok(expr)
    }

    #[inline(never)]
    fn parse_guard(&mut self) -> Result<Expr, CompileError> {
        let line = self.cur_start_line;
        self.consume()?;
        let cond = self.parse_box()?;
        let then_b = self.parse_box()?;
        let else_b = self.box_with_line(Expr::Integer(0), line);
        Ok(Expr::If(cond, then_b, else_b))
    }

    #[inline(never)]
    fn parse_unexpected_token(&self) -> Result<Expr, CompileError> {
        match &self.current_token {
            Token::TypedName(b) => Err(self.error_msg(
                "E022",
                format!(
                    "'{}:{}': types are written on shape fields (# Name {}:{}) and function parameters (: fn {}:{})",
                    b.0, b.1, b.0, b.1, b.0, b.1
                ),
            )),
            Token::RBracket => Err(self.error_msg(
                "E001",
                "unexpected ']' inside '[...]' group: an operator ran out of operands before ']'",
            )),
            other => Err(self.error_msg(
                "E001",
                format!("unexpected {} where an expression was expected", Self::describe_token(other)),
            )),
        }
    }

    #[inline(never)]
    fn parse_let(&mut self) -> Result<Expr, CompileError> {
        self.consume()?;
        if let Token::TypedName(b) = &self.current_token {
            return Err(self.error_msg(
                "E022",
                format!(
                    "'L {}:{}': bindings take the type of their value; types are written on shape fields and function parameters",
                    b.0, b.1
                ),
            ));
        }
        let name = self.consume_ident("after 'L' for binding name")?;
        let val = self.parse_box()?;
        self.add_variable(name.clone());
        let body = self.parse_box()?;
        if let Some(scope) = self.scopes.last_mut() {
            scope.pop();
        }
        Ok(Expr::Let(name, val, body))
    }

    #[inline(never)]
    fn parse_define(&mut self) -> Result<Expr, CompileError> {
        if self.body_depth > 0 {
            // Usually an operator took one operand too many (`- 1` for
            // -1), so the previous body ran on into this definition.
            return Err(self.error_msg(
                "E001",
                "function definition inside another function's body; check the expression above for wrong operand count (write negative numbers as -1 with no space)",
            ));
        }
        self.consume()?;
        let (name, ret_ty) = match self.consume()? {
            Token::Identifier(s) => {
                return Err(self.error_msg(
                    "E022",
                    format!("function '{}' must declare a return type (e.g. ': {}:int ...')", s, s),
                ));
            }
            Token::TypedName(b) => {
                let (s, t) = *b;
                if crate::compiler::lexer::is_reserved_keyword(&s) {
                    return Err(self.error_msg(
                        "E002",
                        format!("expected function name after ':', got reserved keyword '{}'", s),
                    ));
                }
                match ParamType::parse(&t) {
                    Some(ty) => (s, self.resolve_param_type(ty)),
                    None => {
                        return Err(self.error_msg(
                            "E022",
                            format!(
                                "return type '{}:{}': unknown or invalid type '{}' (expected {}, handle, chan:<T>, or a shape name)",
                                s, t, t, FieldType::NAMES
                            ),
                        ));
                    }
                }
            }
            other => {
                return Err(self.error_msg(
                    "E002",
                    format!(
                        "expected function name:return_type after ':', got {}",
                        Self::describe_token(&other)
                    ),
                ));
            }
        };
        self.push_scope();
        let mut params = Vec::new();
        loop {
            let (p_name, ty) = match &self.current_token {
                Token::Identifier(p) => {
                    return Err(self.error_msg(
                        "E022",
                        format!(
                            "parameter '{}' of '{}' must declare a type (e.g. '{}:int', '{}:str', '{}:handle', or '{}:<Shape>')",
                            p, name, p, p, p, p
                        ),
                    ));
                }
                Token::TypedName(b) => {
                    let p = &b.0;
                    let t = &b.1;
                    if crate::compiler::lexer::is_reserved_keyword(p) {
                        return Err(self.error_msg(
                            "E002",
                            format!("parameter of '{}' cannot use reserved keyword '{}'", name, p),
                        ));
                    }
                    match ParamType::parse(t) {
                        // An imported shape is named module_Shape here (including inside chan:<Shape>).
                        Some(ty) => (p.clone(), self.resolve_param_type(ty)),
                        None => {
                            return Err(self.error_msg(
                                "E022",
                                format!(
                                    "parameter '{}:{}' of '{}': unknown or invalid type '{}' (expected {}, handle, chan:<T>, or a shape name)",
                                    p, t, name, t, FieldType::NAMES
                                ),
                            ));
                        }
                    }
                }
                _ => break,
            };
            if params.iter().any(|existing: &Param| existing.name == p_name) {
                return Err(self.error_msg(
                    "E023",
                    format!("function '{}' declares parameter '{}' twice", name, p_name),
                ));
            }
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
        Ok(Expr::Define(Box::new((name, params, body, false, ret_ty))))
    }

    #[inline(never)]
    fn parse_shape(&mut self) -> Result<Expr, CompileError> {
        self.consume()?;
        let name = self.consume_ident("after '#' for shape name")?;
        if !name.starts_with(|c: char| c.is_ascii_uppercase()) {
            return Err(self.error_msg(
                "E022",
                format!("shape name '{}' must start with an uppercase ASCII letter", name),
            ));
        }
        let mut fields: Vec<String> = Vec::new();
        let mut types = Vec::new();
        loop {
            let (field, ty) = match &self.current_token {
                Token::Identifier(f) => {
                    return Err(self.error_msg(
                        "E022",
                        format!("field '{}' of shape '{}' must declare a type (types: {})", f, name, FieldType::NAMES),
                    ));
                }
                Token::TypedName(b) => {
                    let f = &b.0;
                    let t = &b.1;
                    if crate::compiler::lexer::is_reserved_keyword(f) {
                        return Err(self.error_msg(
                            "E002",
                            format!("field of shape '{}' cannot use reserved keyword '{}'", name, f),
                        ));
                    }
                    match FieldType::parse(t) {
                        Some(ft) => (f.clone(), ft),
                        None => {
                            return Err(self.error_msg(
                                "E022",
                                format!("field '{}' of shape '{}' has unknown type '{}' (types: {})", f, name, t, FieldType::NAMES),
                            ));
                        }
                    }
                }
                _ => break,
            };
            if fields.contains(&field) {
                return Err(self.error_msg(
                    "E023",
                    format!("shape '{}' declares field '{}' twice", name, field),
                ));
            }
            fields.push(field);
            types.push(ty);
            self.consume()?;
        }
        Ok(Expr::Shape(Box::new((name, fields, false, types))))
    }

    #[inline(never)]
    fn parse_if(&mut self) -> Result<Expr, CompileError> {
        self.consume()?;
        let cond = self.parse_box()?;
        let t = self.parse_box()?;
        let f = self.parse_box()?;
        Ok(Expr::If(cond, t, f))
    }

    #[inline(never)]
    fn parse_metadata(&mut self) -> Result<Expr, CompileError> {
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
                    Expr::Define(b) if !b.1.is_empty() => {
                        if guards::parse_spec(&spec).is_none() {
                            return Err(self.error_msg(
                                "E026",
                                format!("M \"guard\" \"{}\": expected \"name\" or \"name:arg\" with an identifier name", spec),
                            ));
                        }
                        self.guard_sites.push(guards::GuardSite { handler: b.0.clone(), spec, line: self.lexer.line });
                    }
                    Expr::Define(b) => {
                        return Err(self.error_msg(
                            "E026",
                            format!("guarded function '{}' takes no parameters; its first parameter must be the request", b.0),
                        ));
                    }
                    _ => {
                        return Err(self.error_msg("E026", "M \"guard\" must be attached to a function definition (:)"));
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
                    Expr::Define(b) if !b.1.is_empty() => {
                        if !guards::is_ident(&spec) {
                            return Err(self.error_msg(
                                "E026",
                                format!("M \"deny\" \"{}\": expected a deny handler function name (identifier)", spec),
                            ));
                        }
                        self.deny_sites.push(guards::GuardSite { handler: b.0.clone(), spec, line: self.lexer.line });
                    }
                    Expr::Define(b) => {
                        return Err(self.error_msg(
                            "E026",
                            format!("guarded function '{}' takes no parameters; its first parameter must be the request", b.0),
                        ));
                    }
                    _ => {
                        return Err(self.error_msg("E026", "M \"deny\" must be attached to a function definition (:)"));
                    }
                }
            }
            if tag_str == "test" {
                let mut inner = &target;
                while let Expr::Metadata(_, _, t) = inner {
                    inner = t;
                }
                if !matches!(inner, Expr::Define(..)) {
                    return Err(self.error_msg("E019", "M \"test\" must be attached to a function definition (:)"));
                }
            }
            if tag_str == "max_fork_depth" {
                let mut inner = &target;
                while let Expr::Metadata(_, _, t) = inner {
                    inner = t;
                }
                if !matches!(inner, Expr::Define(..)) {
                    return Err(self.error_msg(
                        "E031",
                        "M \"max_fork_depth\" must be attached to a function definition (:)",
                    ));
                }
                match &val {
                    Expr::Integer(n) if (1..=16).contains(n) => {}
                    other => {
                        return Err(self.error_msg(
                            "E031",
                            format!(
                                "M \"max_fork_depth\" expects an integer literal in 1..=16, got {}",
                                crate::compiler::ast::display::PrettyExpr::new(other, 0)
                            ),
                        ));
                    }
                }
            }
        }
        Ok(Expr::Metadata(
            self.box_with_line(tag, tag_line),
            self.box_with_line(val, val_line),
            self.box_with_line(target, target_line),
        ))
    }

    #[inline(never)]
    fn parse_export(&mut self) -> Result<Expr, CompileError> {
        self.consume()?;
        let mut inner = self.parse_expr()?;
        match &mut inner {
            Expr::Define(b) => b.3 = true,
            Expr::Shape(b) => b.2 = true,
            _ => {
                return Err(self.error_msg(
                    "E015",
                    "X export prefix may only wrap a function (:) or shape (#) definition",
                ))
            }
        }
        Ok(inner)
    }

    #[inline(never)]
    fn parse_money(&mut self) -> Result<Expr, CompileError> {
        self.consume()?;
        match &self.current_token {
            Token::Str => {
                self.consume()?;
                Ok(Expr::MoneyStr(self.parse_box()?))
            }
            Token::Add | Token::Sub | Token::Mul | Token::Div => {
                let op = self.consume()?;
                let left = self.parse_box()?;
                let right = self.parse_box()?;
                Ok(Expr::MoneyOp(op, left, right))
            }
            Token::Integer(i) => {
                let val = *i;
                let scaled = val.checked_mul(10000).ok_or_else(|| {
                    self.error_msg("E001", format!("money literal '💰{}' overflows i64", val))
                })?;
                self.consume()?;
                Ok(Expr::Integer(scaled))
            }
            Token::Float(_) => {
                let raw = self.lexer.token_text();
                let scaled = Self::parse_money_decimal(&raw)
                    .map_err(|msg| self.error_msg("E001", msg))?;
                self.consume()?;
                Ok(Expr::Integer(scaled))
            }
            other => Err(self.error_msg(
                "E002",
                format!("expected '+', '-', '*', '/', 'str', or numeric literal after '💰', got {}", Self::describe_token(&other)),
            )),
        }
    }

    fn parse_money_decimal(raw: &str) -> Result<i64, String> {
        let (neg, rest) = match raw.strip_prefix('-') {
            Some(r) => (true, r),
            None => (false, raw),
        };
        let (whole_str, frac_str) = match rest.split_once('.') {
            Some((w, f)) => (w, f),
            None => (rest, ""),
        };
        if frac_str.len() > 4 {
            return Err(format!(
                "money literal '💰{}' has more than 4 decimal places",
                raw
            ));
        }
        let limit: u64 = if neg {
            (i64::MAX as u64) + 1
        } else {
            i64::MAX as u64
        };
        let whole: u64 = whole_str
            .parse::<u64>()
            .map_err(|_| format!("money literal '💰{}' overflows i64", raw))?;
        let mut frac: u64 = if frac_str.is_empty() {
            0
        } else {
            frac_str
                .parse::<u64>()
                .map_err(|_| format!("invalid money literal '💰{}'", raw))?
        };
        for _ in frac_str.len()..4 {
            frac *= 10;
        }
        let scaled = whole
            .checked_mul(10_000)
            .and_then(|s| s.checked_add(frac))
            .filter(|&mag| mag <= limit)
            .ok_or_else(|| format!("money literal '💰{}' overflows i64", raw))?;
        if neg {
            if scaled == (i64::MAX as u64) + 1 {
                Ok(i64::MIN)
            } else {
                Ok(-(scaled as i64))
            }
        } else {
            Ok(scaled as i64)
        }
    }

    #[inline(never)]
    fn parse_import(&mut self) -> Result<Expr, CompileError> {
        let import_line = self.cur_start_line;
        self.consume()?;
        let module = match self.consume()? {
            Token::Identifier(s) => s,
            Token::HttpClient => "http".to_string(),
            Token::Str => "str".to_string(),
            Token::Env => "env".to_string(),
            other => {
                return Err(self.error_msg(
                    "E002",
                    format!("expected module name identifier after 'I', got {}", Self::describe_token(&other)),
                ))
            }
        };
        let symbol = self.consume_ident("after module name in 'I' import")?;
        let first = self.import_symbol(module.clone(), symbol)?;
        while self.cur_start_line == import_line {
            if matches!(self.current_token, Token::Identifier(_)) {
                let next_sym = self.consume_ident("in grouped 'I' import")?;
                let extra = self.import_symbol(module.clone(), next_sym)?;
                self.generated_funcs.push(extra);
            } else {
                break;
            }
        }
        Ok(first)
    }

    #[inline(never)]
    fn parse_apply(&mut self, arity: usize) -> Result<Expr, CompileError> {
        self.consume()?;
        let func = self.parse_fn_ref_box()?;
        let fn_name = match &*func {
            Expr::Identifier(s) => Some(s.clone()),
            _ => None,
        };
        let args = self.parse_call_args(fn_name.as_deref(), arity)?;
        Ok(Expr::Apply(func, args))
    }

    #[inline(never)]
    fn parse_match(&mut self) -> Result<Expr, CompileError> {
        self.consume()?;
        let scrutinee = self.parse_box()?;
        let num_arms = match self.consume()? {
            Token::Integer(n) if n >= 0 => n as usize,
            other => {
                return Err(self.error_msg(
                    "E001",
                    format!(
                        "match expects a non-negative integer arm count (match <scrutinee> <N> [pat body]... <default>), got {}",
                        Self::describe_token(&other)
                    ),
                ));
            }
        };
        let cap = num_arms.min(64);
        let mut arms = Vec::with_capacity(cap);
        let mut arm_lines = Vec::with_capacity(cap);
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
        Ok(Expr::Match(scrutinee, arms, default))
    }

    #[inline(never)]
    fn parse_soa_or_json(&mut self) -> Result<Expr, CompileError> {
        match &self.current_token {
            Token::New => {
                self.consume()?;
                let name = self.consume_ident("after 'N' for shape name")?;
                let resolved_name = self.resolve_shape_name(name);
                let count = self.parse_box()?;
                Ok(Expr::New(resolved_name, count))
            }
            Token::Get => {
                self.consume()?;
                let inst = self.parse_box()?;
                let field = self.consume_ident("after instance for field name in 'G'")?;
                let idx = self.parse_box()?;
                Ok(Expr::Get(inst, field, idx))
            }
            Token::Set => {
                self.consume()?;
                if let Token::FieldAccess(b) = &self.current_token {
                    let var = b.0.clone();
                    let field = b.1.clone();
                    let line = self.cur_start_line;
                    self.consume()?;
                    let base = if let Some(idx) = self.resolve_variable(&var) {
                        Expr::DeBruijn(idx)
                    } else {
                        Expr::Identifier(var)
                    };
                    let base_box = self.box_with_line(base, line);
                    let inst = self.box_with_line(Expr::Borrow(base_box), line);
                    let zero = self.box_with_line(Expr::Integer(0), line);
                    let val = self.parse_box()?;
                    Ok(Expr::Set(inst, field, zero, val))
                } else {
                    let inst = self.parse_box()?;
                    let field = self.consume_ident("after instance for field name in 'S'")?;
                    let idx = self.parse_box()?;
                    let val = self.parse_box()?;
                    Ok(Expr::Set(inst, field, idx, val))
                }
            }
            Token::Append => {
                self.consume()?;
                let inst = self.parse_box()?;
                Ok(Expr::Append(inst))
            }
            Token::Join => {
                self.consume()?;
                let left = self.parse_box()?;
                let right = self.parse_box()?;
                let key = match self.consume()? {
                    Token::String(k) => k,
                    other => {
                        return Err(self.error_msg(
                            "E027",
                            format!(
                                "jn takes the key as a string literal (\"key\" or \"lkey=rkey\"), got {}",
                                Self::describe_token(&other)
                            ),
                        ));
                    }
                };
                let out = match self.consume()? {
                    Token::String(o) => self.resolve_shape_name(o),
                    other => {
                        return Err(self.error_msg(
                            "E027",
                            format!(
                                "jn takes the output shape as a string literal (jn $ left $ right \"key\" \"Out\"), got {}",
                                Self::describe_token(&other)
                            ),
                        ));
                    }
                };
                Ok(Expr::Join(Box::new((left, right, key, out))))
            }
            Token::Pack(arity) => {
                let arity = *arity;
                self.consume()?;
                if arity == 1 {
                    Ok(Expr::Pack(self.parse_box()?))
                } else {
                    let s = self.parse_box()?;
                    match self.consume()? {
                        Token::String(shape_name) => {
                            let resolved_name = self.resolve_shape_name(shape_name);
                            Ok(Expr::Unpack(s, resolved_name))
                        }
                        other => Err(self.error_msg(
                            "E002",
                            format!("ju expects target shape name as string literal, got {}", Self::describe_token(&other)),
                        )),
                    }
                }
            }
            Token::PackRow => {
                self.consume()?;
                let inst = self.parse_box()?;
                let idx = self.parse_box()?;
                Ok(Expr::PackRow(inst, idx))
            }
            Token::PackRows => {
                self.consume()?;
                Ok(Expr::PackRows(self.parse_box()?))
            }
            Token::Map => {
                self.consume()?;
                let inst = self.parse_box()?;
                let field = match self.consume()? {
                    Token::String(s) => s,
                    other => {
                        return Err(self.error_msg(
                            "E002",
                            format!("map expects field name as string literal, got {}", Self::describe_token(&other)),
                        ))
                    }
                };
                let func = self.parse_fn_ref_box()?;
                Ok(Expr::Map(inst, field, func))
            }
            Token::Filter => {
                self.consume()?;
                let inst = self.parse_box()?;
                let func = self.parse_fn_ref_box()?;
                Ok(Expr::Filter(inst, func))
            }
            _ => unreachable!(),
        }
    }

    #[inline(never)]
    fn parse_par(&mut self) -> Result<Expr, CompileError> {
        self.consume()?;
        let limit = self.parse_box()?;
        let n = match self.consume()? {
            Token::Integer(n) if (1..=64).contains(&n) => n as usize,
            Token::Integer(n) => {
                return Err(self.error_msg(
                    "E031",
                    format!("par branch count must be in 1..=64, got {}", n),
                ));
            }
            other => {
                return Err(self.error_msg(
                    "E001",
                    format!(
                        "par expects integer branch count N (par <limit> <N> [name expr]... <join>), got {}",
                        Self::describe_token(&other)
                    ),
                ));
            }
        };
        let mut branches = Vec::with_capacity(n);
        let mut branch_lines = Vec::with_capacity(n);
        for _ in 0..n {
            let name = self.consume_ident("after par branch count for result binding")?;
            if branches.iter().any(|(existing, _)| existing == &name) {
                return Err(self.error_msg(
                    "E002",
                    format!("duplicate binding '{}' in par expression", name),
                ));
            }
            let expr_line = self.cur_start_line;
            let expr = self.parse_expr()?;
            branches.push((name, expr));
            branch_lines.push(expr_line);
        }
        for ((_, expr), line) in branches.iter().zip(branch_lines) {
            self.expr_lines.insert(expr as *const Expr as usize, line);
        }
        for (name, _) in &branches {
            self.add_variable(name.clone());
        }
        let join_body = self.parse_box()?;
        if let Some(scope) = self.scopes.last_mut() {
            for _ in 0..n {
                scope.pop();
            }
        }
        Ok(Expr::Par(limit, branches, join_body))
    }

    #[inline(never)]
    fn parse_fan(&mut self) -> Result<Expr, CompileError> {
        self.consume()?;
        let limit = self.parse_box()?;
        let count = self.parse_box()?;
        let idx_name = self.consume_ident("for fan index variable")?;
        self.add_variable(idx_name.clone());
        let task_body = self.parse_box();
        if let Some(scope) = self.scopes.last_mut() {
            scope.pop();
        }
        let task_body = task_body?;

        let acc_name = self.consume_ident("for fan accumulator variable")?;
        let val_name = self.consume_ident("for fan task-result variable")?;
        if acc_name == val_name {
            return Err(self.error_msg(
                "E002",
                format!("fan accumulator and value bindings must be distinct (got '{}')", acc_name),
            ));
        }
        let init = self.parse_box()?;
        self.add_variable(idx_name.clone());
        self.add_variable(acc_name.clone());
        self.add_variable(val_name.clone());
        let reduce_body = self.parse_box();
        if let Some(scope) = self.scopes.last_mut() {
            scope.pop();
            scope.pop();
            scope.pop();
        }
        let reduce_body = reduce_body?;

        Ok(Expr::Fan(Box::new(FanExpr {
            limit,
            count,
            idx_name,
            task_body,
            acc_name,
            val_name,
            init,
            reduce_body,
        })))
    }

    #[inline(never)]
    fn parse_par_map(&mut self) -> Result<Expr, CompileError> {
        self.consume()?;
        let limit = self.parse_box()?;
        let inst = self.parse_box()?;
        let field = match self.consume()? {
            Token::String(s) => s,
            other => {
                return Err(self.error_msg(
                    "E002",
                    format!("pmap expects field name as string literal, got {}", Self::describe_token(&other)),
                ))
            }
        };
        let func = self.parse_fn_ref_box()?;
        Ok(Expr::ParMap(limit, inst, field, func))
    }

    #[inline(never)]
    fn parse_chan_new(&mut self) -> Result<Expr, CompileError> {
        self.consume()?;
        let ty_str = match self.consume()? {
            Token::Identifier(s) => s,
            Token::Str => "str".to_string(),
            Token::Chan => {
                return Err(self.error_msg(
                    "E022",
                    "nested channels (chan chan ...) are not allowed",
                ));
            }
            other => {
                return Err(self.error_msg(
                    "E022",
                    format!(
                        "chan expects element type ({}, handle, or Shape), got {}",
                        FieldType::NAMES,
                        Self::describe_token(&other)
                    ),
                ));
            }
        };
        let Some(parsed) = ParamType::parse(&ty_str) else {
            return Err(self.error_msg(
                "E022",
                format!(
                    "chan unknown or invalid element type '{}' (expected {}, handle, or a shape name)",
                    ty_str, FieldType::NAMES
                ),
            ));
        };
        let elem_ty = self.resolve_param_type(parsed);
        let cap = self.parse_box()?;
        Ok(Expr::ChanNew(elem_ty, cap))
    }

    #[inline(never)]
    fn parse_chan_op(&mut self) -> Result<Expr, CompileError> {
        let tok = self.consume()?;
        match tok {
            Token::ChanSend => {
                let ch = self.parse_box()?;
                let val = self.parse_box()?;
                Ok(Expr::ChanSend(ch, val))
            }
            Token::ChanSendTimeout => {
                let ch = self.parse_box()?;
                let val = self.parse_box()?;
                let ms = self.parse_box()?;
                Ok(Expr::ChanSendTimeout(ch, val, ms))
            }
            Token::ChanRecv => Ok(Expr::ChanRecv(self.parse_box()?)),
            Token::ChanRecvTimeout => {
                let ch = self.parse_box()?;
                let ms = self.parse_box()?;
                Ok(Expr::ChanRecvTimeout(ch, ms))
            }
            Token::ChanClose => Ok(Expr::ChanClose(self.parse_box()?)),
            _ => unreachable!(),
        }
    }

    #[inline(never)]
    fn parse_builtin_expr(&mut self) -> Result<Expr, CompileError> {
        match &self.current_token {
            Token::Len => {
                self.consume()?;
                Ok(Expr::Len(self.parse_box()?))
            }
            Token::StrSub => {
                self.consume()?;
                let s = self.parse_box()?;
                let b = self.parse_box()?;
                let l = self.parse_box()?;
                Ok(Expr::Sub(s, b, l))
            }
            Token::Cat => {
                self.consume()?;
                let left = self.parse_box()?;
                let right = self.parse_box()?;
                Ok(Expr::Cat(left, right))
            }
            Token::Loc => {
                self.consume()?;
                let s = self.parse_box()?;
                let p = self.parse_box()?;
                Ok(Expr::Loc(s, p))
            }
            Token::Reg => {
                self.consume()?;
                let s = self.parse_box()?;
                let r = self.parse_box()?;
                Ok(Expr::Reg(s, r))
            }
            Token::Read => {
                self.consume()?;
                Ok(Expr::Read(self.parse_box()?))
            }
            Token::Write => {
                self.consume()?;
                let h = self.parse_box()?;
                let s = self.parse_box()?;
                Ok(Expr::Write(h, s))
            }
            Token::Str => {
                self.consume()?;
                Ok(Expr::Str(self.parse_box()?))
            }
            Token::Split => {
                self.consume()?;
                let s = self.parse_box()?;
                let d = self.parse_box()?;
                let i = self.parse_box()?;
                Ok(Expr::Split(s, d, i))
            }
            Token::OtelEmit(_) => {
                self.consume()?;
                let t = self.parse_box()?;
                let a1 = self.parse_box()?;
                let a2 = self.parse_box()?;
                let a3 = self.parse_box()?;
                Ok(Expr::OtelEmit(t, a1, a2, a3))
            }
            Token::Panic => {
                self.consume()?;
                Ok(Expr::Panic(self.parse_box()?))
            }
            Token::Trap => {
                self.consume()?;
                let try_expr = self.parse_box()?;
                let fallback_expr = self.parse_box()?;
                Ok(Expr::Trap(try_expr, fallback_expr))
            }
            Token::TimeNow => {
                self.consume()?;
                if self.cur_start_byte == self.prev_end_byte
                    && matches!(self.current_token, Token::Add | Token::Sub)
                {
                    let op = self.consume()?;
                    let left = self.parse_box()?;
                    let right = self.parse_box()?;
                    Ok(Expr::TimeOp(op, left, right))
                } else {
                    Ok(Expr::TimeNow)
                }
            }
            Token::TimeZone => {
                self.consume()?;
                Ok(Expr::TimeZone)
            }
            Token::TimeNano => {
                self.consume()?;
                Ok(Expr::TimeNano)
            }
            Token::TimeGet => {
                self.consume()?;
                let t = self.parse_box()?;
                let i = self.parse_box()?;
                Ok(Expr::TimeGet(t, i))
            }
            Token::TimeSet => {
                self.consume()?;
                let y = self.parse_box()?;
                let m = self.parse_box()?;
                let d = self.parse_box()?;
                let h = self.parse_box()?;
                let mn = self.parse_box()?;
                let sc = self.parse_box()?;
                Ok(Expr::TimeSet(y, m, d, h, mn, sc))
            }
            Token::Env => {
                self.consume()?;
                Ok(Expr::Env(self.parse_box()?))
            }
            Token::FileOpen => {
                self.consume()?;
                let path = self.parse_box()?;
                let mode = self.parse_box()?;
                Ok(Expr::FileOpen(path, mode))
            }
            Token::HttpClient => {
                self.consume()?;
                let method = self.parse_box()?;
                let url = self.parse_box()?;
                let body = self.parse_box()?;
                Ok(Expr::HttpClient(method, url, body))
            }
            Token::HttpServer => {
                self.consume()?;
                let op = self.parse_box()?;
                let arg = self.parse_box()?;
                Ok(Expr::HttpServer(op, arg))
            }
            Token::HttpHeader => {
                self.consume()?;
                let req = self.parse_box()?;
                let name = self.parse_box()?;
                Ok(Expr::HttpHeader(req, name))
            }
            _ => unreachable!(),
        }
    }

    #[inline(never)]
    fn parse_binary_op(&mut self) -> Result<Expr, CompileError> {
        let op = self.consume()?;
        let left = self.parse_box()?;
        let right = self.parse_box()?;
        if matches!(op, Token::Dot) {
            Ok(Expr::Seq(left, right))
        } else {
            Ok(Expr::BinaryOp(op, left, right))
        }
    }

    pub fn parse_module(&mut self) -> Result<Vec<Expr>, CompileError> {
        let mut expressions = Vec::new();
        self.top_level_spans.clear();
        self.expr_lines.clear();
        self.pre_scan_local_fns();
        while self.current_token != Token::EOF {
            let start_byte = self.cur_start_byte;
            let start_line = self.cur_start_line;
            self.last_define_body_span = None;
            let expr = self.parse_expr()?;
            let end_byte = self.prev_end_byte;
            let end_line = self.prev_end_line;
            let (_, inner) = expr.metadata_chain();
            let span = match inner {
                Expr::Define(b) => TopLevelSpan {
                    kind: "function",
                    name: Some(b.0.clone()),
                    exported: b.3,
                    start_byte,
                    end_byte,
                    start_line,
                    end_line,
                    body_span: self.last_define_body_span,
                },
                Expr::Shape(b) => TopLevelSpan {
                    kind: "shape",
                    name: Some(b.0.clone()),
                    exported: b.2,
                    start_byte,
                    end_byte,
                    start_line,
                    end_line,
                    body_span: None,
                },
                Expr::Import(..) => TopLevelSpan {
                    kind: "other",
                    name: None,
                    exported: false,
                    start_byte,
                    end_byte,
                    start_line,
                    end_line,
                    body_span: None,
                },
                _ => {
                    return Err(CompileError::with_message(
                        "E001",
                        format!(
                            "unexpected top-level expression at line {} (only definitions ':', shapes '#', imports 'I', exports 'X', and metadata 'M' are allowed at top level; check for extra trailing tokens after a function body)",
                            start_line
                        ),
                        &self.filename,
                        start_line,
                    ));
                }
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
            if let Expr::Import(b) = e {
                let (m, s, _) = b.as_ref();
                if !self.imported_fns.contains_key(s) {
                    let _ = self.import_symbol(m.clone(), s.clone())?;
                }
            }
        }
        Ok(expressions)
    }

    #[cfg(test)]
    pub fn parse_expr_sequence(&mut self) -> Result<Vec<Expr>, CompileError> {
        let mut expressions = Vec::new();
        self.pre_scan_local_fns();
        while self.current_token != Token::EOF {
            let expr = self.parse_expr()?;
            if !self.generated_funcs.is_empty() {
                expressions.extend(self.generated_funcs.drain(..));
            }
            expressions.push(expr);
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
        assert_eq!(parse_src(": f:int\n    : inner:int 1\n").err().map(|e| e.code.clone()), Some("E001".to_string()));
        assert_eq!(parse_src(": f x:int\n    1\n").err().map(|e| e.code.clone()), Some("E022".to_string()));
        assert_eq!(parse_src("# Bad x:int x:str\n").err().map(|e| e.code.clone()), Some("E023".to_string()));
        assert_eq!(parse_src("M \"test\" 1 42\n").err().map(|e| e.code.clone()), Some("E019".to_string()));
        assert_eq!(parse_src("I http get\nI db get\n").err().map(|e| e.code.clone()), Some("E028".to_string()));
        let e002 = parse_src("# R id:int\n").err().unwrap();
        assert_eq!(e002.code, "E002");
        assert!(e002.to_string().contains("reserved keyword 'R'"), "{}", e002);
    }
}
