use crate::common::new_parser;
use llmlang::compiler::analysis::sql_params;
use llmlang::compiler::ast::{Expr, FieldType, ParamType};
use llmlang::compiler::ast::display::PrettyExpr;
use llmlang::compiler::hir::lower::lower_module;
use llmlang::compiler::hir::LowerOptions;
use llmlang::compiler::lexer::{Lexer, Token};
use llmlang::compiler::parser::{Parser, MAX_EXPR_DEPTH};
use std::collections::HashMap;
use std::fs;
use std::path::Path;

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn gen_range(&mut self, n: usize) -> usize {
        if n == 0 {
            return 0;
        }
        (self.next_u64() as usize) % n
    }

    fn pick<'a, T>(&mut self, slice: &'a [T]) -> &'a T {
        &slice[self.gen_range(slice.len())]
    }
}

fn check_frontend_no_panic(src: &str, name: &str) {
    let mut parser = match Parser::new(Lexer::new(src), name.to_string()) {
        Ok(p) => p,
        Err(e) => {
            assert!(!e.code.is_empty(), "empty error code on {}: {}", name, e);
            assert!(!e.to_string().is_empty());
            return;
        }
    };
    let exprs = match parser.parse_module() {
        Ok(e) => e,
        Err(e) => {
            assert!(!e.code.is_empty(), "empty error code on {}: {}", name, e);
            assert!(!e.to_string().is_empty());
            return;
        }
    };
    let imported_params: HashMap<_, _> = parser
        .imported_params
        .iter()
        .map(|(s, (_, t))| (s.clone(), t.clone()))
        .collect();
    let imported_returns: HashMap<_, _> = parser
        .imported_returns
        .iter()
        .map(|(s, (_, t))| (s.clone(), t.clone()))
        .collect();
    let mut opts = LowerOptions::default();
    opts.filename = name.to_string();
    opts.imported_params = imported_params;
    opts.imported_returns = imported_returns;
    opts.fn_lines = parser.fn_lines();
    opts.expr_lines = parser.expr_lines;
    if let Err(e) = lower_module(&exprs, &opts) {
        assert!(!e.code.is_empty(), "empty lower error code on {}: {}", name, e);
        assert!(!e.to_string().is_empty());
    }
}

fn gen_random_utf8(rng: &mut Rng, max_len: usize) -> String {
    const CHUNKS: &[&str] = &[
        " ", "\n", "\t", ":", "#", "X", "I", "L", "?", "match", "R", "N", "G", "S", "M", ".",
        "+", "-", "*", "/", "=", "<", "gt", "lt", "&", "|", "xor", "@0", "@1", "@2", "$", ">",
        "~", "^", "!", "%", "💰", "jp", "jpo", "jpa", "ju", "jn", "map", "flt", "rt", "sr", "sc",
        "sp", "str", "int", "f64", "money", "bool", "bytes", "json", "handle", "\"", "\\",
        "\"\"\"", "//", "`", "0", "42", "-1", "3.14", "💰1.25", "foo", "bar_1", "a:int",
        "ü", "€", "\r",
    ];
    let count = 1 + rng.gen_range(max_len.max(1));
    let mut out = String::new();
    for _ in 0..count {
        out.push_str(*rng.pick(CHUNKS));
        if rng.gen_range(4) == 0 {
            out.push(' ');
        }
    }
    out
}

fn gen_token_stream(rng: &mut Rng, len: usize) -> String {
    const TOKS: &[&str] = &[
        ":", "#", "X", "I", "L", "?", "match", "R", "N", "G", "S", "M", ".", "+", "-", "*", "/",
        "=", "<", "gt", "lt", "&", "|", "xor", "@0", "@1", "@2", "@3", "@4", "$", ">", "~", "^",
        "!", "%", "💰", "jp", "jpo", "jpa", "ju", "jn", "map", "flt", "rt", "sr", "sc", "sp", "str",
        "tn", "tns", "tg", "ts", "tz", "env", "fo", "hdr", "http", "srv",
        "main", "f", "x", "y", "z", "Row", "a",
        "0", "1", "-7", "2.5", "\"ok\"", "\"\"\"raw\nline\"\"\"", "💰0.50",
        "x:int", "s:str", "r:Row", "b:bytes", "j:json", "m:money", "d:f64",
    ];
    let mut out = String::new();
    for i in 0..len {
        if i > 0 {
            out.push(if rng.gen_range(6) == 0 { '\n' } else { ' ' });
        }
        out.push_str(*rng.pick(TOKS));
    }
    out
}

fn collect_corpus() -> Vec<String> {
    let mut files = Vec::new();
    for dir in ["tests/lang", "tests/lang/negative"] {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.extension().and_then(|e| e.to_str()) == Some("llm") {
                    if let Ok(txt) = fs::read_to_string(&p) {
                        files.push(txt);
                    }
                }
            }
        }
    }
    files.sort();
    files
}

fn mutate_corpus(rng: &mut Rng, src: &str) -> String {
    let bytes = src.as_bytes();
    if bytes.is_empty() {
        return String::new();
    }
    match rng.gen_range(4) {
        0 => {
            // Line/byte prefix truncation along char boundary
            let mut end = rng.gen_range(bytes.len() + 1);
            while end > 0 && !src.is_char_boundary(end) {
                end -= 1;
            }
            src[..end].to_string()
        }
        1 => {
            // Token shuffle/swap
            let mut toks: Vec<&str> = src.split_whitespace().collect();
            if toks.len() >= 2 {
                let i = rng.gen_range(toks.len());
                let j = rng.gen_range(toks.len());
                toks.swap(i, j);
            }
            toks.join(" ")
        }
        2 => {
            // Token duplication/deletion
            let toks: Vec<&str> = src.split_whitespace().collect();
            let mut out = Vec::with_capacity(toks.len());
            for tok in toks {
                match rng.gen_range(8) {
                    0 => {} // delete
                    1 => {
                        out.push(tok);
                        out.push(tok);
                    }
                    _ => out.push(tok),
                }
            }
            out.join(" ")
        }
        _ => {
            // Line mutation / splice with generated token fragment
            let mut lines: Vec<String> = src.lines().map(str::to_string).collect();
            if !lines.is_empty() {
                let idx = rng.gen_range(lines.len());
                lines[idx] = gen_token_stream(rng, 8);
            }
            lines.join("\n")
        }
    }
}

#[test]
fn fuzz_frontend_never_panics() {
    let mut rng = Rng::new(0x5EED_CAFE_BEEF_1234);
    let corpus = collect_corpus();
    assert!(!corpus.is_empty(), "expected corpus files in tests/lang");

    let mut total = 0usize;

    // 1. 700 random UTF-8 / edge inputs
    for i in 0..700 {
        let s = gen_random_utf8(&mut rng, 48);
        check_frontend_no_panic(&s, &format!("fuzz_utf8_{}.llm", i));
        total += 1;
    }

    // 2. 700 random token streams
    for i in 0..700 {
        let len = 1 + rng.gen_range(40);
        let s = gen_token_stream(&mut rng, len);
        check_frontend_no_panic(&s, &format!("fuzz_tok_{}.llm", i));
        total += 1;
    }

    // 3. 700 corpus mutations
    for i in 0..700 {
        let base = rng.pick(&corpus);
        let m = mutate_corpus(&mut rng, base);
        check_frontend_no_panic(&m, &format!("fuzz_mut_{}.llm", i));
        total += 1;
    }

    // 4. Deep nesting tests across MAX_EXPR_DEPTH boundary (legal < 128 and rejected >= 128)
    for &(prefix, tail, depth) in &[
        (": main:int\n    ", "0", 120usize),
        (": main:int\n    ", "0", 130usize),
        (": main:int\n    ", "0", 200usize),
        (": main:int\n    ", "0", 300usize),
    ] {
        let mut s = String::from(prefix);
        for _ in 0..depth {
            s.push_str("+ 1 ");
        }
        s.push_str(tail);
        check_frontend_no_panic(&s, &format!("deep_add_{}.llm", depth));
        total += 1;
    }
    for depth in [120usize, 130, 220] {
        let mut s = String::from(": main:int\n    ");
        for i in 0..depth {
            s.push_str(&format!("L v{} 1 ", i));
        }
        s.push('0');
        check_frontend_no_panic(&s, &format!("deep_let_{}.llm", depth));
        total += 1;

        let mut seq_s = String::from(": main:int\n    ");
        for _ in 0..depth {
            seq_s.push_str(". 0 ");
        }
        seq_s.push('1');
        check_frontend_no_panic(&seq_s, &format!("deep_seq_{}.llm", depth));
        total += 1;

        let mut if_s = String::from(": main:int\n    ");
        for _ in 0..depth {
            if_s.push_str("? 1 2 ");
        }
        if_s.push('3');
        check_frontend_no_panic(&if_s, &format!("deep_if_{}.llm", depth));
        total += 1;
    }

    assert!(total >= 2100);

    // Explicitly verify Parser returns E030 beyond MAX_EXPR_DEPTH
    let mut deep_src = String::from(": main:int\n    ");
    for _ in 0..(MAX_EXPR_DEPTH + 20) {
        deep_src.push_str("+ 1 ");
    }
    deep_src.push('0');
    let mut p = new_parser(Lexer::new(&deep_src), "deep_parse.llm".to_string());
    let parse_err = p.parse_module().unwrap_err();
    assert_eq!(parse_err.code, "E030");

    // Explicitly verify HIR lowerer returns E030 independently of Parser
    let mut ast_expr = Expr::Integer(0);
    for _ in 0..(MAX_EXPR_DEPTH + 20) {
        ast_expr = Expr::BinaryOp(Token::Add, Box::new(Expr::Integer(1)), Box::new(ast_expr));
    }
    let module = vec![Expr::Define(Box::new((
        "main".to_string(),
        Vec::new(),
        Box::new(ast_expr),
        false,
        ParamType::Kind(FieldType::Int),
    )))];
    let lower_err = lower_module(&module, &LowerOptions::default()).unwrap_err();
    assert_eq!(lower_err.code, "E030");
}

fn gen_valid_int_expr(rng: &mut Rng, locals: &[String], depth: usize) -> String {
    if depth >= 5 || rng.gen_range(5) == 0 {
        if !locals.is_empty() && rng.gen_range(3) == 0 {
            let v = rng.pick(locals);
            return format!("$ {}", v);
        }
        let val = (rng.gen_range(400) as i64) - 50;
        return val.to_string();
    }
    match rng.gen_range(7) {
        0..=2 => {
            let op = *rng.pick(&["+", "-", "*", "%", "=", "<", "gt", "&", "|", "xor"]);
            let l = gen_valid_int_expr(rng, locals, depth + 1);
            let r = gen_valid_int_expr(rng, locals, depth + 1);
            format!("{} {} {}", op, l, r)
        }
        3 => {
            let name = format!("v{}", locals.len());
            let val = gen_valid_int_expr(rng, locals, depth + 1);
            let mut next_locals = locals.to_vec();
            next_locals.push(name.clone());
            let body = gen_valid_int_expr(rng, &next_locals, depth + 1);
            format!("L {} {} {}", name, val, body)
        }
        4 => {
            let c = gen_valid_int_expr(rng, locals, depth + 1);
            let t = gen_valid_int_expr(rng, locals, depth + 1);
            let f = gen_valid_int_expr(rng, locals, depth + 1);
            format!("? {} {} {}", c, t, f)
        }
        5 => {
            let s = gen_valid_int_expr(rng, locals, depth + 1);
            let a0 = gen_valid_int_expr(rng, locals, depth + 1);
            let a1 = gen_valid_int_expr(rng, locals, depth + 1);
            let def = gen_valid_int_expr(rng, locals, depth + 1);
            format!("match {} 2 0 {} 1 {} {}", s, a0, a1, def)
        }
        _ => {
            let t = gen_valid_int_expr(rng, locals, depth + 1);
            let f = gen_valid_int_expr(rng, locals, depth + 1);
            format!("^ {} {}", t, f)
        }
    }
}

fn roundtrip_module(src: &str) {
    let first = new_parser(Lexer::new(src), "prop.llm".to_string())
        .parse_module()
        .unwrap_or_else(|e| panic!("initial parse failed ({}):\n{}", e, src));
    let printed = first
        .iter()
        .map(|e| PrettyExpr::new(e, 0).to_string())
        .collect::<Vec<_>>()
        .join("\n");
    let second = new_parser(Lexer::new(&printed), "prop.llm".to_string())
        .parse_module()
        .unwrap_or_else(|e| panic!("re-parse failed ({}):\norig:\n{}\nprinted:\n{}", e, src, printed));
    assert_eq!(
        first, second,
        "PrettyExpr roundtrip mismatch.\norig:\n{}\nprinted:\n{}",
        src, printed
    );
}

#[test]
fn pretty_expr_roundtrip_properties() {
    let showcases = [
        // R early return + match (int & str scrutinees)
        ": check:int x:int\n    . ? = $ x 0 R -1 0\n    match $ x 2 1 10 2 20 99",
        ": route_kind:str m:str\n    match $ m 2 \"GET\" \"read\" \"POST\" \"write\" \"other\"",
        // raw multiline string + json param + money + eq on str/bytes
        ": fmt:json raw:bytes\n    L s \"\"\"line 1\n\"quoted\" line 2\"\"\"\n    ? = > s \"abc\" \"true\" \"false\"",
        ": cmp_b:int a:bytes b:bytes\n    = $ a $ b",
        // M "guard" / M "deny"
        "# Req x:int\n: allow_all:int r:Req\n    1\n: deny_std:int r:Req\n    0\nM \"guard\" \"allow_all\"\nM \"deny\" \"deny_std\"\nX : h:int req:Req\n    0",
        // jpo, jpa, jn, flt, map
        "# Lhs k:int a:str\n# Rhs k:int b:str\n# Joined k:int a:str b:str\n: row_ops:str l:Lhs r:Rhs\n    L j jn $ l $ r \"k\" \"Joined\"\n    L one jpo $ j 0\n    . ? = sl $ one 0 \"empty\" $ one\n    jpa > j",
        // floats, money ops, trap/panic
        ": fin:money p:f64\n    ^ + 💰12.50 💰0.25 ! \"fail\"",
    ];
    for s in showcases {
        roundtrip_module(s);
    }

    let mut rng = Rng::new(0xA57_900D_FEED_0001);
    for i in 0..240 {
        let body = gen_valid_int_expr(&mut rng, &["x".to_string(), "y".to_string()], 0);
        let src = if i % 4 == 0 {
            format!(": fn_{}:int x:int y:int\n    . ? < $ x 0 R -1 0\n    {}", i, body)
        } else {
            format!(": fn_{}:int x:int y:int\n    {}", i, body)
        };
        roundtrip_module(&src);
    }

    // Sanity check negative corpus doesn't break unrelated checks
    assert!(Path::new("tests/lang/negative/recursion_depth.llm").exists());
}

#[test]
fn fuzz_sql_params_never_panics() {
    let mut rng = Rng::new(0x51C_F022_7777);
    const TOKENS: &[&str] = &[
        "SELECT ", "FROM t ", "WHERE ", "AND ", "OR ", ":a", ":user_id", ":bad", "::int", "::text",
        ":1", "?", "?1", "$1", "$tag$", "$q$", "'", "''", "\"", "\"\"", "-- line\n", "/* blk */",
        "/*", "*/", "(", ")", ",", ";", "\0", "\n", "ü", " ",
    ];
    let fields = vec!["a".to_string(), "user_id".to_string(), "cents".to_string()];
    for _ in 0..1200 {
        let len = 1 + rng.gen_range(30);
        let mut sql = String::new();
        for _ in 0..len {
            sql.push_str(*rng.pick(TOKENS));
        }
        let scan = sql_params::scan(&sql);
        let _ = sql_params::rewrite(&sql, "Params", &fields);
        for (name, start, end) in scan.named {
            assert!(start < end && end <= sql.len());
            assert_eq!(&sql[start + 1..end], name);
        }
    }
}
