use crate::compiler::lexer::{Token, Lexer};
use crate::compiler::ast::{Expr, FieldType, Param, ParamType};
use crate::compiler::error::CompileError;

pub mod guards;

pub trait SignatureResolver {
    fn resolve(&self, module: &str, import_paths: &[String], filename: &str) -> Result<String, String>;
}

pub struct FsSignatureResolver;

impl SignatureResolver for FsSignatureResolver {
    fn resolve(&self, module: &str, import_paths: &[String], filename: &str) -> Result<String, String> {
        if module == "http" {
            return Ok(": get 1 -> str\n: post 2 -> str\n: serve 1 -> handle\n: https_serve 4 -> handle\n: accept 1 -> handle\n: respond 2 -> int\n: decode 1 -> str\n: get_header 2 -> str\n\
: serve_rt 2 -> int\n: set_limit 3 -> int\n: reply 4 -> int\n: body 1 owned -> bytes\n: read_body 2 owned -> bytes\n: body_error 1 -> int\n: fetch 4 owned -> str\n\
: ctx 2 owned\n: set_ctx 3 -> int\n: guard_reset 0 -> int\n: guard_deny 1 -> int\n: set_guard_deny 1 -> int\n".to_string());
        }
        if module == "db" {
            return Ok(": connect 2 -> handle\n: connect_binding 2 -> handle\n: query 4\n: exec 3 -> int\n: insert 3 -> int\n: get 4\n: error 1 -> str\n: null 0\n: is_null 1 -> bool\n".to_string());
        }
        if module == "json" {
            return Ok(": parse 1 -> handle\n: stringify 1 -> str\n: get_int 2 -> int\n: get_float 2 -> f64\n: get_str 2 -> str\n: get_obj 2 owned -> handle\n: get_arr 2 owned -> handle\n: arr_len 1 -> int\n: arr_get 2 owned -> handle\n".to_string());
        }
        if module == "file" {
            return Ok(": open 2 -> handle\n: close 1 -> int\n".to_string());
        }
        if module == "crypto" {
            return Ok(": sign 2 -> str\n: verify 3 -> int\n: encrypt 2 -> str\n: decrypt 2 -> str\n".to_string());
        }
        if module == "cms" {
            return Ok(": unwrap 2 -> str\n".to_string());
        }
        if module == "num" {
            return Ok("@ffi\n: int 1 -> int\n: float 1 -> f64\n: money 1 -> money\n: to_money 1 -> money x:f64\n: to_float 1 -> f64 m:money\n".to_string());
        }
        if module == "err" {
            // Per-task last error set by components (see errors.c).
            return Ok("@ffi\n: code 0 -> int\n: msg 0 owned -> str\n: clear 0 -> int\n: fail 2 -> int\n".to_string());
        }
        if module == "bytes" {
            // core-bytes. `owned` marks functions that return a value the
            // caller must drop (see core-component-abi).
            return Ok("@ffi\n\
: from_str 1 owned -> bytes\n: to_str 1 owned -> str\n: len 1 -> int\n: at 2 -> int\n: slice 3 owned -> bytes\n\
: concat 2 owned -> bytes\n: eq 2 -> bool\n: find 2 -> int\n: rfind 2 -> int\n: b64url 1 owned -> str\n: b64 1 owned -> str\n: from_b64url 1 owned -> bytes\n\
: from_b64 1 owned -> bytes\n: hex 1 owned -> str\n: from_hex 1 owned -> bytes\n: read_file 2 owned -> bytes\n: write_file 2 -> int\n".to_string());
        }
        use std::path::Path;
        let sig_filename = format!("{}.llmi", module);
        let mut found_path = None;

        // 1. Try search paths specified via -I first. A component library
        //    lives in its own directory: <path>/<module>/<module>.llmi.
        for path_str in import_paths {
            let p = Path::new(path_str).join(&sig_filename);
            if p.exists() {
                found_path = Some(p);
                break;
            }
            let p = Path::new(path_str).join(module).join(&sig_filename);
            if p.exists() {
                found_path = Some(p);
                break;
            }
        }

        // 2. Try the directory of the file currently being compiled
        if found_path.is_none() {
            if let Some(parent) = Path::new(filename).parent() {
                let p = parent.join(&sig_filename);
                if p.exists() {
                    found_path = Some(p);
                }
            }
        }

        // 3. Try the current working directory
        if found_path.is_none() {
            let p = Path::new(&sig_filename);
            if p.exists() {
                found_path = Some(p.to_path_buf());
            }
        }

        if let Some(path) = found_path {
            std::fs::read_to_string(path).map_err(|e| e.to_string())
        } else {
            Err("E017".to_string()) // Import module missing
        }
    }
}

/// Parses `.llmi` text. Function lines are `: name arity [owned] [-> ret_type] [param:type ...]`;
/// shape lines are `# Name field...`; a `@ffi` line marks a C component module.
pub fn parse_signature(content: &str) -> Signature {
    let mut funcs = Vec::new();
    let mut shapes = Vec::new();
    let mut params = std::collections::HashMap::new();
    let mut borrows = std::collections::HashMap::new();
    let mut returns = std::collections::HashMap::new();
    let mut ffi = false;
    for line in content.lines() {
        let line = line.trim();
        if line == "@ffi" {
            ffi = true;
        } else if let Some(rest) = line.strip_prefix(':') {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if parts.len() >= 2 {
                if let Ok(arity) = parts[1].parse::<usize>() {
                    let mut owned = false;
                    let mut typed: Vec<&str> = Vec::new();
                    let mut k = 2;
                    while k < parts.len() {
                        let tok = parts[k];
                        if tok == "owned" {
                            owned = true;
                        } else if tok == "->" && k + 1 < parts.len() {
                            if let Some(rt) = ParamType::parse(parts[k + 1]) {
                                returns.insert(parts[0].to_string(), rt);
                            }
                            k += 1;
                        } else if tok.contains(':') {
                            typed.push(tok);
                        }
                        k += 1;
                    }
                    funcs.push((parts[0].to_string(), arity, owned));
                    // Declared parameter types: one `name:type` per parameter
                    // (`name:_` when untyped). Partial or unreadable lists
                    // are ignored (interfaces are trusted, not verified).
                    if typed.len() == arity && arity > 0 {
                        let types: Vec<Option<ParamType>> = typed
                            .iter()
                            .map(|p| p.split_once(':').and_then(|(_, t)| ParamType::parse(t)))
                            .collect();
                        params.insert(parts[0].to_string(), types);
                        // `name:&`: untyped, and the callee only borrows it.
                        let borrowed: Vec<bool> = typed.iter().map(|p| p.ends_with(":&")).collect();
                        if borrowed.iter().any(|b| *b) {
                            borrows.insert(parts[0].to_string(), borrowed);
                        }
                    }
                }
            }
        } else if line.starts_with('#') {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 2 {
                let name = parts[1].to_string();
                // `field` or `field:type`; an unknown type leaves the field
                // untyped (interfaces are trusted, not verified).
                let mut fields = Vec::new();
                let mut types = Vec::new();
                for p in &parts[2..] {
                    match p.split_once(':') {
                        Some((f, t)) => {
                            fields.push(f.to_string());
                            types.push(FieldType::parse(t));
                        }
                        None => {
                            fields.push(p.to_string());
                            types.push(None);
                        }
                    }
                }
                shapes.push((name, fields, types));
            }
        }
    }
    Signature { funcs, shapes, ffi, params, borrows, returns }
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
    /// Imported functions whose `.llmi` entry is annotated `owned`: they
    /// return a managed value the caller must drop.
    pub owned_imports: Vec<(String, String)>,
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
    pub imported_params: std::collections::HashMap<String, (String, Vec<Option<ParamType>>)>,
    /// Untyped parameters of imported functions that the callee borrows.
    pub imported_borrows: std::collections::HashMap<String, (String, Vec<bool>)>,
    /// Declared or inferred return types of imported functions, from `.llmi`
    /// signatures (shape types rewritten to `module_Name`).
    pub imported_returns: std::collections::HashMap<String, (String, ParamType)>,
    /// Emit stdout trace lines (`raw_path:`, `path:`, `method:`) in generated
    /// HTTP router dispatchers (`--debug-router` or `LLM_DEBUG_ROUTER=1`).
    pub debug_router: bool,
    /// Function bodies being parsed; a `:` inside one is an error.
    body_depth: usize,
}

/// One parsed `.llmi` signature file.
pub struct Signature {
    pub funcs: Vec<(String, usize, bool)>,
    pub shapes: Vec<(String, Vec<String>, Vec<Option<FieldType>>)>,
    pub ffi: bool,
    /// Declared parameter types per function, when the signature has them.
    pub params: std::collections::HashMap<String, Vec<Option<ParamType>>>,
    /// Untyped parameters the callee only borrows (`name:&`), per function.
    pub borrows: std::collections::HashMap<String, Vec<bool>>,
    /// Declared or inferred return type per function (`-> type`).
    pub returns: std::collections::HashMap<String, ParamType>,
}

impl Parser {
    pub fn new(mut lexer: Lexer, filename: String) -> Result<Self, CompileError> {
        lexer.filename = filename.clone();
        let current_token = lexer.next_token()?;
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
            owned_imports: Vec::new(),
            ffi_modules: std::collections::HashSet::new(),
            guard_sites: Vec::new(),
            deny_sites: Vec::new(),
            imported_fns: std::collections::HashMap::new(),
            imported_params: std::collections::HashMap::new(),
            imported_borrows: std::collections::HashMap::new(),
            imported_returns: std::collections::HashMap::new(),
            debug_router: false,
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
        Ok(parse_signature(&content))
    }

    fn error(&self, code: &str) -> CompileError {
        CompileError::new(code, &self.filename, self.lexer.line)
    }

    fn consume(&mut self) -> Result<Token, CompileError> {
        let tok = self.current_token.clone();
        self.current_token = self.lexer.next_token()?;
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
                    Token::Identifier(s) => (s, None),
                    Token::TypedName(s, t) => match ParamType::parse(&t) {
                        Some(ParamType::Shape(n)) => (s, Some(ParamType::Shape(self.resolve_shape_name(n)))),
                        Some(ty) => (s, Some(ty)),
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
                    // `name` or `name:type` (int, money, f64, bool, str,
                    // bytes, handle, or a shape name).
                    let (p_name, ty) = match &self.current_token {
                        Token::Identifier(p) => (p.clone(), None),
                        Token::TypedName(p, t) => match ParamType::parse(t) {
                            // An imported shape is named module_Shape here.
                            Some(ParamType::Shape(n)) => (p.clone(), Some(ParamType::Shape(self.resolve_shape_name(n)))),
                            Some(ty) => (p.clone(), Some(ty)),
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
                self.body_depth += 1;
                let body = self.parse_expr();
                self.body_depth -= 1;
                let body = body?;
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
                        Token::Identifier(f) => (f.clone(), None),
                        Token::TypedName(f, t) => match FieldType::parse(t) {
                            Some(ft) => (f.clone(), Some(ft)),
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
                let sig = self.load_signature(&module)?;
                if sig.ffi {
                    self.ffi_modules.insert(module.clone());
                }

                // If the symbol is a shape, return it as a Shape expr so codegen registers it
                if let Some((name, fields, types)) = sig.shapes.iter().find(|(name, _, _)| name == &symbol) {
                    self.imported_shapes.push((name.clone(), module.clone()));
                    let mangled_name = format!("{}_{}", module, name);
                    Expr::Shape(mangled_name, fields.clone(), false, types.clone())
                } else if let Some((_, arity, owned)) = sig.funcs.iter().find(|(name, _, _)| name == &symbol) {
                    if let Some(prev) = self.imported_fns.get(&symbol) {
                        if prev != &module {
                            eprintln!("note: '{}' is imported from both '{}' and '{}'; a call cannot tell them apart. Keep one import and use the other module's longer form (db query for db get, http fetch for http get)", symbol, prev, module);
                            return Err(self.error("E028"));
                        }
                    }
                    self.imported_fns.insert(symbol.clone(), module.clone());
                    if *owned {
                        self.owned_imports.push((module.clone(), symbol.clone()));
                    }
                    let exported_shapes: Vec<&String> = sig.shapes.iter().map(|(n, _, _)| n).collect();
                    if let Some(types) = sig.params.get(&symbol) {
                        let types = types
                            .iter()
                            .map(|t| match t {
                                Some(ParamType::Shape(n)) if exported_shapes.contains(&n) => {
                                    Some(ParamType::Shape(format!("{}_{}", module, n)))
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
                    if let Some(b) = sig.borrows.get(&symbol) {
                        self.imported_borrows.insert(symbol.clone(), (module.clone(), b.clone()));
                    }
                    Expr::Import(module, symbol, *arity)
                } else {
                    return Err(self.error("E018"));
                }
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

    fn parse_router(&mut self) -> Result<Expr, CompileError> {
        self.consume()?; // consume Token::Router (rt)
        
        let port_expr = self.parse_expr()?;
        
        let num_routes = match self.consume()? {
            Token::Integer(n) => n,
            _ => return Err(self.error("E001")), // expected integer for route count
        };
        
        let mut routes = Vec::new();
        for _ in 0..num_routes {
            let method = self.parse_expr()?;
            let path = self.parse_expr()?;
            let handler = self.parse_expr()?;
            routes.push((method, path, handler));
        }
        
        let fallback = self.parse_expr()?;
        
        // Generate a unique name for the per-request dispatcher. core-http-server
        // calls it once per request, each on its own task: the dispatcher
        // matches method and path and calls the handler, which consumes req.
        let loop_idx = self.generated_funcs.len() + 1;
        let loop_name = format!("_rt_dispatch_{}", loop_idx);

        // Stack inside the dispatcher (De Bruijn): method 0, path 1,
        // raw_path 2, req 3.
        let mut dispatch_tree = Expr::Apply(Box::new(fallback), vec![Expr::Move(Box::new(Expr::DeBruijn(3)))]);

        for (method_expr, path_expr, handler_expr) in routes.into_iter().rev() {
            let method_pattern = match method_expr {
                Expr::String(s) => format!("^{}$", s),
                _ => return Err(self.error("E001")),
            };

            // Analyze path template and extract dynamic parameter segment indices
            let (path_pattern, param_segment_indices) = match path_expr {
                Expr::String(s) => {
                    let mut pattern_segments = Vec::new();
                    let mut indices = Vec::new();
                    let mut strtok_idx = 0;
                    let segments: Vec<&str> = s.split('/').collect();
                    for seg in segments {
                        if seg.is_empty() {
                            pattern_segments.push("".to_string());
                        } else {
                            if seg.starts_with(':') && seg.len() > 1 {
                                pattern_segments.push("[^/]+".to_string());
                                indices.push(strtok_idx);
                            } else {
                                pattern_segments.push(seg.to_string());
                            }
                            strtok_idx += 1;
                        }
                    }
                    let pattern = format!("^{}$", pattern_segments.join("/"));
                    (pattern, indices)
                }
                _ => return Err(self.error("E001")),
            };

            let method_eq = Expr::Reg(
                Box::new(Expr::Borrow(Box::new(Expr::DeBruijn(0)))), // method is DeBruijn(0)
                Box::new(Expr::String(method_pattern)),
            );
            let path_eq = Expr::Reg(
                Box::new(Expr::Borrow(Box::new(Expr::DeBruijn(1)))), // path is DeBruijn(1)
                Box::new(Expr::String(path_pattern)),
            );
            let cond = Expr::BinaryOp(
                Token::BitAnd,
                Box::new(method_eq),
                Box::new(path_eq),
            );

            // Build arguments list for handler: [> req, sp $ path "/" idx1, ...]
            let mut handler_args = vec![Expr::Move(Box::new(Expr::DeBruijn(3)))]; // req is DeBruijn(3)
            for idx in param_segment_indices {
                let extract_expr = Expr::Split(
                    Box::new(Expr::Borrow(Box::new(Expr::DeBruijn(1)))), // path is DeBruijn(1)
                    Box::new(Expr::String("/".to_string())),
                    Box::new(Expr::Integer(idx as i64)),
                );
                handler_args.push(extract_expr);
            }

            dispatch_tree = Expr::If(
                Box::new(cond),
                Box::new(Expr::Apply(Box::new(handler_expr), handler_args)),
                Box::new(dispatch_tree),
            );
        }

        let dispatch_tree = if self.debug_router {
            let log_raw = Expr::Seq(
                Box::new(Expr::Write(Box::new(Expr::Integer(1)), Box::new(Expr::Cat(Box::new(Expr::String("raw_path: ".to_string())), Box::new(Expr::Borrow(Box::new(Expr::DeBruijn(2)))))))),
                Box::new(Expr::Write(Box::new(Expr::Integer(1)), Box::new(Expr::String("\n".to_string()))))
            );
            let log_path = Expr::Seq(
                Box::new(Expr::Write(Box::new(Expr::Integer(1)), Box::new(Expr::Cat(Box::new(Expr::String("path: ".to_string())), Box::new(Expr::Borrow(Box::new(Expr::DeBruijn(1)))))))),
                Box::new(Expr::Write(Box::new(Expr::Integer(1)), Box::new(Expr::String("\n".to_string()))))
            );
            let log_method = Expr::Seq(
                Box::new(Expr::Write(Box::new(Expr::Integer(1)), Box::new(Expr::Cat(Box::new(Expr::String("method: ".to_string())), Box::new(Expr::Borrow(Box::new(Expr::DeBruijn(0)))))))),
                Box::new(Expr::Write(Box::new(Expr::Integer(1)), Box::new(Expr::String("\n".to_string()))))
            );
            let debug_prints = Expr::Seq(Box::new(log_raw), Box::new(Expr::Seq(Box::new(log_path), Box::new(log_method))));
            Expr::Seq(Box::new(debug_prints), Box::new(dispatch_tree))
        } else {
            dispatch_tree
        };

        // L method srv 1 $ req (req is DeBruijn(2) before method is bound)
        let method_val = Expr::HttpServer(
            Box::new(Expr::Integer(1)),
            Box::new(Expr::Borrow(Box::new(Expr::DeBruijn(2)))),
        );
        let method_let = Expr::Let("method".to_string(), Box::new(method_val), Box::new(dispatch_tree));

        // L path sp $ raw_path "?" 0
        let path_val = Expr::Split(
            Box::new(Expr::Borrow(Box::new(Expr::DeBruijn(0)))),
            Box::new(Expr::String("?".to_string())),
            Box::new(Expr::Integer(0)),
        );
        let path_let = Expr::Let("path".to_string(), Box::new(path_val), Box::new(method_let));

        // L raw_path srv 2 $ req (req is the parameter, DeBruijn(0))
        let raw_path_val = Expr::HttpServer(
            Box::new(Expr::Integer(2)),
            Box::new(Expr::Borrow(Box::new(Expr::DeBruijn(0)))),
        );
        let raw_path_let = Expr::Let("raw_path".to_string(), Box::new(raw_path_val), Box::new(path_let));

        let dispatch_def = Expr::Define(
            loop_name.clone(),
            vec![Param { name: "req".to_string(), expand: false, ty: Some(ParamType::Handle) }],
            Box::new(raw_path_let),
            false,
            None,
        );
        self.generated_funcs.push(Expr::Import("http".to_string(), "serve_rt".to_string(), 2));
        self.generated_funcs.push(dispatch_def);

        // L s srv 0 port  @2 serve_rt > s _rt_dispatch_N
        let server_val = Expr::HttpServer(
            Box::new(Expr::Integer(0)),
            Box::new(port_expr)
        );
        let start_app = Expr::Apply(
            Box::new(Expr::Identifier("serve_rt".to_string())),
            vec![Expr::Move(Box::new(Expr::DeBruijn(0))), Expr::Identifier(loop_name)]
        );
        let entry_expr = Expr::Let(
            "s".to_string(),
            Box::new(server_val),
            Box::new(start_app)
        );

        Ok(entry_expr)
    }

    pub fn parse_module(&mut self) -> Result<Vec<Expr>, CompileError> {
        let mut expressions = Vec::new();
        while self.current_token != Token::EOF {
            let expr = self.parse_expr()?;
            if !self.generated_funcs.is_empty() {
                expressions.extend(self.generated_funcs.drain(..));
            }
            expressions.push(expr);
        }
        let sites = std::mem::take(&mut self.guard_sites);
        let deny_sites = std::mem::take(&mut self.deny_sites);
        guards::desugar(expressions, &self.filename, &sites, &deny_sites)
    }
}
