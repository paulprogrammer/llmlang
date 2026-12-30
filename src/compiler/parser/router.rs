use super::Parser;
use crate::compiler::ast::{Expr, FieldType, Param, ParamType};
use crate::compiler::error::CompileError;
use crate::compiler::lexer::Token;

fn escape_regex_literal(seg: &str) -> String {
    let mut out = String::with_capacity(seg.len());
    for ch in seg.chars() {
        if matches!(
            ch,
            '\\' | '.' | '^' | '$' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Converts a route path template such as `"/users/:id/posts"` into its match
/// regex and the `/`-segment indices to extract for `:param` bindings.
pub(super) fn compile_route_template(template: &str) -> (String, Vec<usize>) {
    let mut pattern_segments = Vec::new();
    let mut indices = Vec::new();
    for (idx, seg) in template.split('/').enumerate() {
        if seg.starts_with(':') && seg.len() > 1 {
            pattern_segments.push("[^/]+".to_string());
            indices.push(idx);
        } else {
            pattern_segments.push(escape_regex_literal(seg));
        }
    }
    (format!("^{}$", pattern_segments.join("/")), indices)
}

impl Parser {
    pub(super) fn parse_router(&mut self) -> Result<Expr, CompileError> {
        self.consume()?; // consume Token::Router (rt)

        let port_expr = self.parse_expr()?;

        let num_routes = match self.consume()? {
            Token::Integer(n) if n >= 0 => n,
            tok => {
                return Err(self.error_msg(
                    "E001",
                    format!(
                        "rt expected non-negative integer route count, got {}",
                        Self::describe_token(&tok)
                    ),
                ))
            }
        };

        let mut routes = Vec::new();
        for _ in 0..num_routes {
            let method = self.parse_expr()?;
            let path = self.parse_expr()?;
            let handler = *self.parse_fn_ref_box()?;
            if !matches!(handler, Expr::Identifier(_)) {
                return Err(self.error_msg(
                    "E012",
                    "rt route handler must be a top-level function identifier",
                ));
            }
            routes.push((method, path, handler));
        }

        let fallback = *self.parse_fn_ref_box()?;
        if !matches!(fallback, Expr::Identifier(_)) {
            return Err(self.error_msg(
                "E012",
                "rt fallback handler must be a top-level function identifier",
            ));
        }

        // Generate a unique name for the per-request dispatcher. core-http-server
        // calls it once per request, each on its own task: the dispatcher
        // matches method and path and calls the handler, which consumes req.
        self.rt_dispatch_counter += 1;
        let loop_name = format!("_rt_dispatch_{}", self.rt_dispatch_counter);

        // Stack inside the dispatcher (De Bruijn): method 0, path 1,
        // raw_path 2, req 3.
        let mut dispatch_tree = Expr::Apply(Box::new(fallback), vec![Expr::Move(Box::new(Expr::DeBruijn(3)))]);

        for (method_expr, path_expr, handler_expr) in routes.into_iter().rev() {
            let method_literal = match method_expr {
                Expr::String(s) => s,
                _ => {
                    return Err(self.error_msg(
                        "E001",
                        "rt route HTTP method must be a string literal (e.g. \"GET\")",
                    ))
                }
            };

            // Analyze path template and extract dynamic parameter segment indices.
            // Static paths without :param match with exact `=`; dynamic templates
            // use anchored regexes so literal routes never consume regex cache slots.
            let (path_literal, path_pattern, param_segment_indices) = match path_expr {
                Expr::String(s) => {
                    let (pat, idxs) = compile_route_template(&s);
                    (s, pat, idxs)
                }
                _ => {
                    return Err(self.error_msg(
                        "E001",
                        "rt route path pattern must be a string literal (e.g. \"/users/:id\")",
                    ))
                }
            };

            let method_eq = Expr::BinaryOp(
                Token::Eq,
                Box::new(Expr::Borrow(Box::new(Expr::DeBruijn(0)))), // method is DeBruijn(0)
                Box::new(Expr::String(method_literal)),
            );
            let path_eq = if param_segment_indices.is_empty() {
                Expr::BinaryOp(
                    Token::Eq,
                    Box::new(Expr::Borrow(Box::new(Expr::DeBruijn(1)))), // path is DeBruijn(1)
                    Box::new(Expr::String(path_literal)),
                )
            } else {
                Expr::Reg(
                    Box::new(Expr::Borrow(Box::new(Expr::DeBruijn(1)))), // path is DeBruijn(1)
                    Box::new(Expr::String(path_pattern)),
                )
            };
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
            if let Some(imp) = self.ensure_builtin_import("io", "stdout")? {
                self.generated_funcs.push(imp);
            }
            let stdout_handle = || Box::new(Expr::Apply(Box::new(Expr::Identifier("stdout".to_string())), vec![]));
            let log_raw = Expr::Seq(
                Box::new(Expr::Write(stdout_handle(), Box::new(Expr::Cat(Box::new(Expr::String("raw_path: ".to_string())), Box::new(Expr::Borrow(Box::new(Expr::DeBruijn(2)))))))),
                Box::new(Expr::Write(stdout_handle(), Box::new(Expr::String("\n".to_string()))))
            );
            let log_path = Expr::Seq(
                Box::new(Expr::Write(stdout_handle(), Box::new(Expr::Cat(Box::new(Expr::String("path: ".to_string())), Box::new(Expr::Borrow(Box::new(Expr::DeBruijn(1)))))))),
                Box::new(Expr::Write(stdout_handle(), Box::new(Expr::String("\n".to_string()))))
            );
            let log_method = Expr::Seq(
                Box::new(Expr::Write(stdout_handle(), Box::new(Expr::Cat(Box::new(Expr::String("method: ".to_string())), Box::new(Expr::Borrow(Box::new(Expr::DeBruijn(0)))))))),
                Box::new(Expr::Write(stdout_handle(), Box::new(Expr::String("\n".to_string()))))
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

        let dispatch_def = Expr::Define(Box::new((
            loop_name.clone(),
            vec![Param { name: "req".to_string(), expand: false, ty: ParamType::Handle }],
            Box::new(raw_path_let),
            false,
            ParamType::Kind(FieldType::Int),
        )));
        if let Some(imp) = self.ensure_builtin_import("http", "serve_rt")? {
            self.generated_funcs.push(imp);
        }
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::lexer::Lexer;

    #[test]
    fn route_template_compiles_params_and_indices() {
        let (pat, idx) = compile_route_template("/users/:id/items/:item");
        assert_eq!(pat, "^/users/[^/]+/items/[^/]+$");
        assert_eq!(idx, vec![2, 4]);

        let (escaped, esc_idx) = compile_route_template("/api/v1.0/users/:id");
        assert_eq!(escaped, r"^/api/v1\.0/users/[^/]+$");
        assert_eq!(esc_idx, vec![4]);
    }

    fn count_reg_exprs(e: &Expr) -> usize {
        match e {
            Expr::Reg(a, b) => 1 + count_reg_exprs(a) + count_reg_exprs(b),
            Expr::Define(b) => count_reg_exprs(&b.2),
            Expr::If(c, a, b) => count_reg_exprs(c) + count_reg_exprs(a) + count_reg_exprs(b),
            Expr::BinaryOp(_, a, b) | Expr::Let(_, a, b) | Expr::Seq(a, b) => {
                count_reg_exprs(a) + count_reg_exprs(b)
            }
            Expr::Apply(f, args) => count_reg_exprs(f) + args.iter().map(count_reg_exprs).sum::<usize>(),
            _ => 0,
        }
    }

    #[test]
    fn parses_router_uses_exact_eq_for_static_routes_and_methods() {
        let static_src = ": h:int r:handle\n    0\n: nf:int r:handle\n    0\n: main:int\n    rt \"8080\" 1 \"GET\" \"/health\" h nf\n";
        let mut parser = Parser::new(Lexer::new(static_src), "rt_static.llm".to_string()).unwrap();
        let exprs = parser.parse_module().unwrap();
        let dispatch = exprs
            .iter()
            .find(|e| matches!(e, Expr::Define(b) if b.0 == "_rt_dispatch_1"))
            .unwrap();
        assert_eq!(count_reg_exprs(dispatch), 0, "static routes must not emit regexes");

        let dyn_src = ": h:int r:handle i:str\n    0\n: nf:int r:handle\n    0\n: main:int\n    rt \"8080\" 1 \"GET\" \"/u/:id\" h nf\n";
        let mut p_dyn = Parser::new(Lexer::new(dyn_src), "rt_dyn.llm".to_string()).unwrap();
        let dyn_exprs = p_dyn.parse_module().unwrap();
        let dyn_dispatch = dyn_exprs
            .iter()
            .find(|e| matches!(e, Expr::Define(b) if b.0 == "_rt_dispatch_1"))
            .unwrap();
        assert_eq!(count_reg_exprs(dyn_dispatch), 1, "only dynamic path pattern uses regex, method uses =");
    }

    #[test]
    fn parses_router_and_rejects_bad_count_or_non_literal_method() {
        let src = ": h:int r:handle i:str\n    0\n: nf:int r:handle\n    0\n: main:int\n    rt \"8080\" 1 \"GET\" \"/u/:id\" h nf\n";
        let mut parser = Parser::new(Lexer::new(src), "rt.llm".to_string()).unwrap();
        let exprs = parser.parse_module().unwrap();
        assert!(exprs.iter().any(|e| matches!(e, Expr::Define(b) if b.0 == "_rt_dispatch_1")));

        let bad_count = ": main:int\n    rt \"8080\" \"one\" nf\n";
        let mut p2 = Parser::new(Lexer::new(bad_count), "bad.llm".to_string()).unwrap();
        assert_eq!(p2.parse_module().err().map(|e| e.code.clone()), Some("E001".to_string()));

        let bad_method = ": main:int\n    rt \"8080\" 1 123 \"/\" h nf\n";
        let mut p3 = Parser::new(Lexer::new(bad_method), "bad2.llm".to_string()).unwrap();
        assert_eq!(p3.parse_module().err().map(|e| e.code.clone()), Some("E001".to_string()));
    }
}
